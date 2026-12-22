#!/usr/bin/env python3
"""Route A benchmark runner: Native (chroot) vs Appine (Tier 1) vs PRoot 5.4.0.

Runs inside the `appine-proot-bench` ARM64 Linux container with:
  - /work   mounted to repository root
  - /bench  mounted to a VM-local Docker volume (`appine-proot-bench`)

Every environment runs from the exact same rootfs tarball on the same local ext4 volume.
"""

import argparse
import hashlib
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

WORK = Path("/work")
BENCH = Path("/bench")
APPINE_RUN = WORK / "target/linux-arm64/release/appine-run"
PROOT_BIN = Path("/usr/local/bin/proot")
OUT_DIR = WORK / "target/proot-bench"

BASE_ENV = [
    "PATH=/usr/sbin:/usr/bin:/sbin:/bin",
    "HOME=/root",
    "TERM=xterm-256color",
    "LANG=C",
]

BENCH_CFLAGS = [
    "-O2",
    "-std=c11",
    "-static",
    "-no-pie",
    "-fno-pie",
    "-nostdlib",
    "-ffreestanding",
    "-mgeneral-regs-only",
    "-fno-stack-protector",
    "-mbranch-protection=none",
    "-fno-tree-loop-distribute-patterns",
    "-fno-asynchronous-unwind-tables",
    "-Wall",
    "-Wextra",
    "-Werror",
    "-Wl,--build-id=none",
]

PYTHON_LOOP_SRC = r"""
import json

def sieve(limit):
    flags = bytearray(b"\x01") * (limit + 1)
    flags[0] = flags[1] = 0
    i = 2
    while i * i <= limit:
        if flags[i]:
            flags[i*i:limit+1:i] = bytearray(len(flags[i*i:limit+1:i]))
        i += 1
    return sum(flags)

acc = 0
for _ in range(12):
    acc += sieve(120000)

data = [{"id": i, "k": f"item_{i}", "vals": [i % 7, i % 13, i * 3]} for i in range(4000)]
s = json.dumps(data)
parsed = json.loads(s)
acc += len(s) + parsed[-1]["id"]
print(acc)
"""

LUA_LOOP_SRC = r"""
local function sieve(limit)
    local flags = {}
    for i = 2, limit do flags[i] = true end
    local i = 2
    while i * i <= limit do
        if flags[i] then
            for j = i * i, limit, i do flags[j] = false end
        end
        i = i + 1
    end
    local count = 0
    for k = 2, limit do
        if flags[k] then count = count + 1 end
    end
    return count
end

local acc = 0
for _ = 1, 10 do
    acc = acc + sieve(120000)
end
local t = {}
for i = 1, 80000 do
    t[i] = (i * 1103515245 + 12345) % 2147483648
end
table.sort(t)
print(acc + (t[1] % 1000) + (t[80000] % 1000))
"""

NODE_COMPUTE_SRC = r"""
function sieve(limit) {
    const flags = new Uint8Array(limit + 1).fill(1);
    flags[0] = flags[1] = 0;
    for (let i = 2; i * i <= limit; i++) {
        if (flags[i]) {
            for (let j = i * i; j <= limit; j += i) flags[j] = 0;
        }
    }
    let c = 0;
    for (let i = 2; i <= limit; i++) c += flags[i];
    return c;
}
let acc = 0;
for (let r = 0; r < 40; r++) acc += sieve(200000);
const arr = [];
for (let i = 0; i < 8000; i++) arr.push({id: i, name: "item_" + i, v: [i % 7, i % 13]});
const s = JSON.stringify(arr);
const p = JSON.parse(s);
console.log(acc + s.length + p[p.length - 1].id);
"""

SQLITE_BENCH_SQL = r"""
PRAGMA synchronous = NORMAL;
CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    cat INTEGER NOT NULL,
    val INTEGER NOT NULL,
    tag TEXT NOT NULL
);
WITH RECURSIVE cnt(x) AS (
    SELECT 1
    UNION ALL
    SELECT x + 1 FROM cnt WHERE x < 15000
)
INSERT INTO items(id, cat, val, tag)
SELECT x, x % 64, (x * 2654435761) % 100000, 'tag_' || (x % 256)
FROM cnt;
CREATE INDEX idx_items_cat_val ON items(cat, val);
SELECT cat, COUNT(*), SUM(val), MIN(val), MAX(val)
FROM items
WHERE val BETWEEN 10000 AND 80000
GROUP BY cat
ORDER BY cat
LIMIT 10;
UPDATE items SET val = val + 1 WHERE cat < 16;
DELETE FROM items WHERE cat >= 48;
SELECT COUNT(*), SUM(val) FROM items;
"""

GO_MOD_SRC = """module benchapp

go 1.21
"""

GO_MAIN_SRC = r"""package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net/http"
	"sort"
)

type Entry struct {
	ID   int    `json:"id"`
	Name string `json:"name"`
	Hash string `json:"hash"`
}

func main() {
	_ = http.StatusOK
	entries := make([]Entry, 0, 200)
	for i := 0; i < 200; i++ {
		sum := sha256.Sum256([]byte(fmt.Sprintf("entry-%d", i)))
		entries = append(entries, Entry{
			ID:   i,
			Name: fmt.Sprintf("item-%03d", i),
			Hash: hex.EncodeToString(sum[:8]),
		})
	}
	sort.Slice(entries, func(i, j int) bool { return entries[i].Hash < entries[j].Hash })
	b, err := json.Marshal(entries)
	if err != nil {
		panic(err)
	}
	total := sha256.Sum256(b)
	fmt.Printf("%x\n", total[:8])
}
"""

JAVA_HELLO_SRC = r"""public class Hello {
    public static void main(String[] args) {
        long s = 0;
        for (int i = 1; i <= 100000; i++) s += (i * 31L) ^ (i >>> 3);
        System.out.println("ok:" + s);
    }
}
"""


def run_host(cmd, *, cwd=None, env=None, capture=True, check=True):
    res = subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
        text=False,
        check=False,
    )
    if check and res.returncode != 0:
        err = res.stderr.decode(errors="replace") if res.stderr else ""
        out = res.stdout.decode(errors="replace") if res.stdout else ""
        raise RuntimeError(f"command {cmd!r} failed (rc={res.returncode}):\n{out}\n{err}")
    return res


def mount_native_pseudo():
    rootfs = BENCH / "rootfs"
    for sub, fstype, src in [
        ("proc", "proc", "proc"),
        ("sys", "sysfs", "sysfs"),
        ("dev", "bind", "/dev"),
    ]:
        target = rootfs / sub
        target.mkdir(parents=True, exist_ok=True)
        rc = subprocess.run(["mountpoint", "-q", str(target)]).returncode
        if rc != 0:
            if fstype == "bind":
                run_host(["mount", "--bind", src, str(target)])
            else:
                run_host(["mount", "-t", fstype, src, str(target)])


def unmount_native_pseudo():
    rootfs = BENCH / "rootfs"
    if not rootfs.exists():
        return
    for sub in ("dev", "sys", "proc"):
        target = rootfs / sub
        if target.exists() and subprocess.run(["mountpoint", "-q", str(target)]).returncode == 0:
            subprocess.run(["umount", "-l", str(target)], check=False)


def setup_environments(rebuild=False):
    stamp = Path(os.environ.get("BENCH_STAMP", str(BENCH / ".ready-v2")))
    if stamp.exists() and not rebuild:
        mount_native_pseudo()
        print("[setup] Using existing prepared /bench environments (pass --rebuild to recreate)")
        return

    base_tar = OUT_DIR / "rootfs-base.tar"
    if not base_tar.exists():
        sys.exit(f"ERROR: {base_tar} missing (export appine-difftest:latest first)")

    unmount_native_pseudo()
    # Clean any previous files on /bench to keep VM volume usage minimal.
    for p in BENCH.iterdir():
        if p.is_dir():
            shutil.rmtree(p)
        else:
            p.unlink()

    print("[setup] Building static benchmark binaries...")
    stage = OUT_DIR / "stage"
    if stage.exists():
        shutil.rmtree(stage)
    bin_dir = stage / "benchdata/bin"
    bin_dir.mkdir(parents=True)

    # 1. Freestanding CPU benchmarks from tests/bench/programs.
    # Add a 4-byte initialized data pad and 4 KiB max-page-size so PRoot 5.4.0's user-space
    # ELF loader does not hit SIGBUS on a FileSiz=0 .bss-only PT_LOAD segment (while keeping
    # .text strictly R-X and .data/.bss strictly RW-).
    prog_dir = WORK / "tests/bench/programs"
    pad_c = stage / "proot_data_pad.c"
    pad_c.write_text("int _proot_data_pad = 1;\n")
    for name in ("sha256", "lz", "sort", "crc32", "vm"):
        out = bin_dir / name
        run_host(
            [
                "gcc",
                *BENCH_CFLAGS,
                "-Wl,-z,max-page-size=4096",
                "-o",
                str(out),
                str(prog_dir / f"{name}.c"),
                str(prog_dir / "rt.c"),
                str(pad_c),
            ]
        )

    # 2. fsbench, sysbench, timed (static musl)
    run_host(
        ["musl-gcc", "-O2", "-static", "-o", str(bin_dir / "fsbench"), str(WORK / "tests/crash/fsbench.c")]
    )
    for helper in ("sysbench", "timed"):
        run_host(
            [
                "musl-gcc",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-static",
                "-o",
                str(bin_dir / helper),
                str(WORK / f"tests/bench/proot/{helper}.c"),
            ]
        )

    # 3. C source tree (core/engine C engine: 14 real .c files, ~16k LOC)
    csrc = stage / "benchdata/csrc"
    (csrc / "src/c").mkdir(parents=True)
    (csrc / "include/appine").mkdir(parents=True)
    for p in (WORK / "core/engine/src/c").glob("*"):
        if p.is_file():
            shutil.copy2(p, csrc / "src/c" / p.name)
    shutil.copy2(WORK / "core/engine/include/appine/engine.h", csrc / "include/appine/engine.h")

    # 4. Real source repo (~890 files) initialized as git repo
    print("[setup] Preparing git benchmark repo...")
    repo = stage / "benchdata/repo"
    repo.mkdir(parents=True)
    for sub in ("core", "hosts", "tests", "docs", ".agents"):
        src = WORK / sub
        if src.exists():
            shutil.copytree(
                src,
                repo / sub,
                ignore=shutil.ignore_patterns(".git", "target", "__pycache__", "screenshots"),
            )
    run_host(["git", "init", "-q"], cwd=repo)
    run_host(["git", "config", "user.name", "Bench"], cwd=repo)
    run_host(["git", "config", "user.email", "bench@example.com"], cwd=repo)
    run_host(["git", "add", "-A"], cwd=repo)
    run_host(["git", "commit", "-q", "-m", "initial bench snapshot"], cwd=repo)

    # 5. Scripts, Go app, Java class, 16 MiB blob
    scripts_dir = stage / "benchdata/scripts"
    scripts_dir.mkdir(parents=True)
    (scripts_dir / "python_loop.py").write_text(PYTHON_LOOP_SRC)
    (scripts_dir / "lua_loop.lua").write_text(LUA_LOOP_SRC)
    (scripts_dir / "node_compute.js").write_text(NODE_COMPUTE_SRC)
    (scripts_dir / "sqlite_bench.sql").write_text(SQLITE_BENCH_SQL)

    goapp = stage / "benchdata/goapp"
    goapp.mkdir(parents=True)
    (goapp / "go.mod").write_text(GO_MOD_SRC)
    (goapp / "main.go").write_text(GO_MAIN_SRC)

    java_dir = stage / "benchdata/java"
    java_dir.mkdir(parents=True)
    (java_dir / "Hello.java").write_text(JAVA_HELLO_SRC)

    # Deterministic 16 MiB semi-compressible blob (text-like repeated structured blocks + PRNG noise)
    print("[setup] Generating 16 MiB gzip input blob...")
    blob_path = stage / "benchdata/blob16m.bin"
    with open(blob_path, "wb") as f:
        seed = 0x123456789ABCDEF0
        chunk = bytearray(65536)
        template = b"appine-proot-benchmark-record-payload-0123456789abcdef\n"
        tlen = len(template)
        for blk in range(256):  # 256 * 64 KiB = 16 MiB
            for i in range(0, 65536, 64):
                seed = (seed * 6364136223846793005 + 1442695040888963407) & 0xFFFFFFFFFFFFFFFF
                if (seed & 3) == 0:
                    for j in range(64):
                        chunk[i + j] = (seed >> ((j & 7) * 8)) & 0xFF
                else:
                    for j in range(64):
                        chunk[i + j] = template[(i + j + blk) % tlen]
            f.write(chunk)

    # 6. Extract base rootfs directly to /bench/rootfs, add /benchdata, compile Hello.java
    rootfs = BENCH / "rootfs"
    rootfs.mkdir(parents=True)
    print("[setup] Extracting base rootfs tar to /bench/rootfs...")
    run_host(["tar", "-xf", str(base_tar), "-C", str(rootfs)])
    base_tar.unlink(missing_ok=True)
    shutil.copytree(stage / "benchdata", rootfs / "benchdata")
    shutil.rmtree(stage)
    (rootfs / "root").mkdir(exist_ok=True)
    (rootfs / "root/.gitconfig").write_text("[safe]\n\tdirectory = *\n")
    (rootfs / "tmp").mkdir(exist_ok=True)
    os.chmod(rootfs / "tmp", 0o1777)

    # Precompile Hello.java using the rootfs's own javac
    print("[setup] Precompiling Hello.java inside rootfs...")
    mount_native_pseudo()
    try:
        run_host(
            [
                "chroot",
                str(rootfs),
                "/usr/bin/env",
                "-i",
                *BASE_ENV,
                "javac",
                "/benchdata/java/Hello.java",
            ]
        )
    finally:
        unmount_native_pseudo()

    # 7. Pack unified tar.gz onto host target dir and import identical rootfs into Appine store
    full_tar_gz = OUT_DIR / "rootfs-full.tar.gz"
    print("[setup] Packing unified rootfs-full.tar.gz (gzip -1)...")
    run_host(["tar", "-I", "gzip -1", "-cf", str(full_tar_gz), "-C", str(rootfs), "."])

    appine_store = BENCH / "appine"
    print("[setup] Importing rootfs into Appine store (/bench/appine)...")
    run_host([str(APPINE_RUN), "--rootfs", str(appine_store), "--import", str(full_tar_gz)])
    full_tar_gz.unlink(missing_ok=True)

    (BENCH / "proot-tmp").mkdir(exist_ok=True)
    mount_native_pseudo()

    # Smoke-test all 4 engines
    print("[setup] Smoke-testing all 4 environments...")
    for eng in ("native", "appine", "proot", "proot-l"):
        res = exec_engine(eng, ["/bin/sh", "-c", "echo ready"])
        assert res.returncode == 0 and res.stdout.strip() == b"ready", (
            f"smoke test failed for {eng}: rc={res.returncode} out={res.stdout!r} err={res.stderr!r}"
        )
    stamp.write_text("ok\n")
    print("[setup] All 4 environments ready and verified!")


def engine_cmd(engine, guest_argv):
    if engine == "native":
        return ["chroot", str(BENCH / "rootfs"), "/usr/bin/env", "-i", *BASE_ENV, *guest_argv]
    if engine == "appine":
        cmd = [str(APPINE_RUN), "--tier", "1", "--rootfs", str(BENCH / "appine")]
        for kv in BASE_ENV:
            cmd.extend(["--env", kv])
        cmd.extend(guest_argv)
        return cmd
    if engine in ("proot", "proot-l", "proot-noseccomp"):
        extra = ["-l"] if engine == "proot-l" else []
        return [
            str(PROOT_BIN),
            "-r",
            str(BENCH / "rootfs"),
            "-0",
            *extra,
            "-b",
            "/dev",
            "-b",
            "/proc",
            "-b",
            "/sys",
            "-w",
            "/",
            "/usr/bin/env",
            "-i",
            *BASE_ENV,
            *guest_argv,
        ]
    raise ValueError(f"unknown engine {engine}")


def tar_cp_rm_cmd(tmp_dir, *, echo_ok=True):
    tail = " && echo ok" if echo_ok else ""
    return [
        "/bin/sh",
        "-c",
        f"rm -rf {tmp_dir} && mkdir -p {tmp_dir} && tar cf {tmp_dir}/r.tar -C /benchdata repo && "
        f"mkdir {tmp_dir}/x && tar xf {tmp_dir}/r.tar -C {tmp_dir}/x && "
        f"cp -r {tmp_dir}/x/repo {tmp_dir}/c && rm -rf {tmp_dir}{tail}",
    ]


def gcc_compile_cmd(jobs, tmp_dir, *, count_objs=True):
    if jobs == 1:
        body = (
            f'for f in src/c/*.c; do gcc -O2 -std=c17 -Iinclude -c "$f" '
            f'-o "{tmp_dir}/$(basename "$f").o" || exit 1; done'
        )
    else:
        body = (
            f'printf "%s\\n" src/c/*.c | xargs -n1 -P{jobs} sh -c '
            f'\'gcc -O2 -std=c17 -Iinclude -c "$1" -o "{tmp_dir}/$(basename "$1").o"\' _'
        )
    count = f" && ls {tmp_dir}/*.o | wc -l" if count_objs else ""
    return [
        "/bin/sh",
        "-c",
        f"rm -rf {tmp_dir} && mkdir {tmp_dir} && cd /benchdata/csrc && {body}{count} && rm -rf {tmp_dir}",
    ]


def engine_host_env(engine):
    env = os.environ.copy()
    env["PROOT_TMP_DIR"] = str(BENCH / "proot-tmp")
    if engine == "proot-noseccomp":
        env["PROOT_NO_SECCOMP"] = "1"
    else:
        env.pop("PROOT_NO_SECCOMP", None)
    return env


def exec_engine(engine, guest_argv, timeout=300):
    cmd = engine_cmd(engine, guest_argv)
    env = engine_host_env(engine)
    return subprocess.run(
        cmd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )


def summarize(samples_ms):
    s = sorted(samples_ms)
    return {
        "samples_ms": [round(x, 3) for x in samples_ms],
        "min_ms": round(s[0], 3),
        "median_ms": round(statistics.median(s), 3),
        "max_ms": round(s[-1], 3),
    }


def run_cold_suite(engines, runs=5):
    cases = [
        ("cold-true", ["/bin/true"]),
        ("cold-sh", ["/bin/sh", "-c", "echo ok"]),
        ("cold-node", ["/usr/bin/node", "-e", "console.log(1+1)"]),
    ]
    results = {}
    print("\n=== Group 0: Cold Start (fresh host process per run, alternating) ===")
    for name, argv in cases:
        per_eng = {e: [] for e in engines}
        hashes = {}
        failed = {}
        # 1 unmeasured warmup to prime host dcache/pagecache
        for e in engines:
            r = exec_engine(e, argv)
            if r.returncode != 0:
                failed[e] = f"rc={r.returncode}: {r.stderr.decode(errors='replace')[:200]}"
        for _ in range(runs):
            for e in engines:
                if e in failed:
                    continue
                t0 = time.perf_counter()
                r = exec_engine(e, argv)
                dt = (time.perf_counter() - t0) * 1e3
                if r.returncode != 0:
                    failed[e] = f"rc={r.returncode}: {r.stderr.decode(errors='replace')[:200]}"
                    continue
                h = hashlib.sha256(r.stdout).hexdigest()[:16]
                if e in hashes and hashes[e] != h:
                    failed[e] = f"stdout changed ({hashes[e]} vs {h})"
                hashes[e] = h
                per_eng[e].append(dt)
        ref_hash = hashes.get("native")
        row = {}
        for e in engines:
            if e in failed:
                row[e] = {"error": failed[e]}
            else:
                if ref_hash and hashes.get(e) != ref_hash:
                    row[e] = {"error": f"stdout mismatch vs native ({hashes[e]} != {ref_hash})"}
                else:
                    row[e] = summarize(per_eng[e])
        results[name] = row
        print_row(name, row, engines)
    return results


def run_timed_case(name, guest_argv, engines, warmup=1, runs=5, timeout=300):
    row = {}
    ref_hash = None
    for e in engines:
        try:
            r = exec_engine(
                e,
                ["/benchdata/bin/timed", str(warmup), str(runs), *guest_argv],
                timeout=timeout,
            )
        except subprocess.TimeoutExpired:
            row[e] = {"error": f"timeout ({timeout}s)"}
            continue
        if r.returncode != 0:
            err = r.stderr.decode(errors="replace").strip().splitlines()
            tail = err[-1] if err else f"rc={r.returncode}"
            row[e] = {"error": f"rc={r.returncode}: {tail[:180]}"}
            continue
        out = r.stdout.decode(errors="replace").strip()
        m = re.search(r"times=([0-9.,]+)\s+hash=([0-9a-f]+)", out)
        if not m:
            row[e] = {"error": f"bad timed output: {out[:160]}"}
            continue
        samples = [float(x) for x in m.group(1).split(",")]
        h = m.group(2)
        if e == "native":
            ref_hash = h
        elif ref_hash is not None and h != ref_hash:
            row[e] = {"error": f"hash mismatch ({h} != {ref_hash})"}
            continue
        row[e] = summarize(samples)
    print_row(name, row, engines)
    return row


def run_sysbench_suite(engines, warmup=1, runs=5):
    cases = [
        ("sys-getpid", ["getpid", "200000"]),
        ("sys-clock", ["clock", "200000"]),
        ("sys-stat", ["stat", "50000", "/etc/alpine-release"]),
        ("sys-open-close", ["open_close", "20000", "/etc/alpine-release"]),
        ("sys-pipe-rw", ["pipe_rw", "50000"]),
        ("sys-spawn", ["spawn", "200"]),
        ("sys-fork-cow", ["fork_cow", "100", "16"]),
    ]
    all_engines = [*engines, "proot-noseccomp"]
    results = {}
    print("\n=== Group 2a: Syscall & Spawn Microbenchmarks (warm session, internal clock) ===")
    for name, args in cases:
        row = {}
        ref_hash = None
        arg_str = " ".join(args)
        total = warmup + runs
        script = f"i=0; while [ $i -lt {total} ]; do /benchdata/bin/sysbench {arg_str} || exit 1; i=$((i+1)); done"
        for e in all_engines:
            try:
                r = exec_engine(e, ["/bin/sh", "-c", script], timeout=300)
            except subprocess.TimeoutExpired:
                row[e] = {"error": "timeout"}
                continue
            if r.returncode != 0:
                row[e] = {"error": f"rc={r.returncode}: {r.stderr.decode(errors='replace')[:160]}"}
                continue
            lines = [ln.strip() for ln in r.stdout.decode().splitlines() if ln.strip()]
            if len(lines) != total:
                row[e] = {"error": f"expected {total} lines, got {len(lines)}"}
                continue
            samples = []
            h_ok = True
            h_val = None
            for idx, ln in enumerate(lines):
                m = re.match(r"ms=([0-9.]+)\s+hash=([0-9]+)", ln)
                if not m:
                    h_ok = False
                    break
                if idx >= warmup:
                    samples.append(float(m.group(1)))
                h_val = m.group(2)
            if not h_ok:
                row[e] = {"error": f"parse error: {lines[:2]}"}
                continue
            if e == "native":
                ref_hash = h_val
            elif ref_hash is not None and h_val != ref_hash:
                row[e] = {"error": f"hash mismatch ({h_val} != {ref_hash})"}
                continue
            row[e] = summarize(samples)
        results[name] = row
        print_row(name, row, all_engines)
    return results


def run_fsbench_suite(engines, n=500, warmup=1, runs=3):
    """Run fsbench alternating across engines per round to neutralize virtual-disk fsync jitter."""
    print(f"\n=== Group 3a: fsbench (n={n}, alternating rounds, internal clock) ===")
    cmd = ["/bin/sh", "-c", f"rm -rf /tmp/fsb && /benchdata/bin/fsbench /tmp/fsb {n}"]
    pat = re.compile(
        r"create\s+([0-9.]+)\s+ms\s+replace\s+([0-9.]+)\s+ms\s+fsync\s+([0-9.]+)\s+ms\s+rm\s+([0-9.]+)\s+ms"
    )
    subkeys = ("create", "replace", "fsync", "rm")
    buckets = {e: {k: [] for k in subkeys} for e in engines}
    errors = {}

    for idx in range(warmup + runs):
        for e in engines:
            if e in errors:
                continue
            r = exec_engine(e, cmd, timeout=300)
            if r.returncode != 0:
                errors[e] = f"rc={r.returncode}: {r.stderr.decode(errors='replace')[:160]}"
                continue
            out = r.stdout.decode(errors="replace").strip()
            m = pat.search(out)
            if not m:
                errors[e] = f"parse error: {out[:160]}"
                continue
            if idx >= warmup:
                for ki, k in enumerate(subkeys):
                    buckets[e][k].append(float(m.group(ki + 1)))

    per_sub = {f"fsbench-{k}": {} for k in subkeys}
    for e in engines:
        for k in subkeys:
            per_sub[f"fsbench-{k}"][e] = (
                {"error": errors[e]} if e in errors else summarize(buckets[e][k])
            )
    for k in subkeys:
        print_row(f"fsbench-{k}", per_sub[f"fsbench-{k}"], engines)
    return per_sub


def run_resource_suite(engines):
    """Measure host-level Max RSS, user/sys CPU, and context switches via GNU time -v."""
    print("\n=== Group 5: Host Resource Usage (GNU /usr/bin/time -v) ===")
    cases = [
        ("res-bench-lz", ["/benchdata/bin/lz", "160"]),
        ("res-sys-stat", ["/benchdata/bin/sysbench", "stat", "50000", "/etc/alpine-release"]),
        ("res-tar-cp-rm", tar_cp_rm_cmd("/tmp/rt", echo_ok=False)),
        ("res-gcc-j4", gcc_compile_cmd(4, "/tmp/ro", count_objs=False)),
        (
            "res-git-status",
            [
                "/bin/sh",
                "-c",
                "cd /benchdata/repo && i=0; while [ $i -lt 20 ]; do git status --porcelain >/dev/null; i=$((i+1)); done",
            ],
        ),
    ]
    results = {}
    for name, argv in cases:
        row = {}
        for e in engines:
            cmd = ["/usr/bin/time", "-v", *engine_cmd(e, argv)]
            r = subprocess.run(
                cmd,
                env=engine_host_env(e),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=300,
            )
            err = r.stderr.decode(errors="replace")
            if r.returncode != 0:
                row[e] = {"error": f"rc={r.returncode}"}
                continue

            def grab(pat, cast=float):
                m = re.search(pat, err)
                return cast(m.group(1)) if m else None

            row[e] = {
                "user_s": grab(r"User time \(seconds\):\s*([0-9.]+)"),
                "sys_s": grab(r"System time \(seconds\):\s*([0-9.]+)"),
                "max_rss_kb": grab(r"Maximum resident set size \(kbytes\):\s*([0-9]+)", int),
                "vol_cs": grab(r"Voluntary context switches:\s*([0-9]+)", int),
                "invol_cs": grab(r"Involuntary context switches:\s*([0-9]+)", int),
            }
        results[name] = row
        parts = []
        for e in engines:
            d = row[e]
            if "error" in d:
                parts.append(f"{e}=ERR")
            else:
                rss_mb = (d["max_rss_kb"] or 0) / 1024.0
                parts.append(
                    f"{e}: u={d['user_s']:.2f}s s={d['sys_s']:.2f}s rss={rss_mb:.1f}MB vcs={d['vol_cs']}"
                )
        print(f"  {name:<16} | " + " | ".join(parts))
    return results


def print_row(name, row, engines):
    nat = row.get("native", {}).get("median_ms")
    cells = []
    for e in engines:
        d = row.get(e, {})
        if "error" in d:
            cells.append(f"{e}=ERR({d['error'][:30]})")
        elif "median_ms" in d:
            ms = d["median_ms"]
            if e == "native" or not nat:
                cells.append(f"{e}={ms:.1f}ms")
            else:
                cells.append(f"{e}={ms:.1f}ms ({ms/nat:.2f}x)")
    print(f"  {name:<16} | " + " | ".join(cells))


def host_meta():
    uname = run_host(["uname", "-a"]).stdout.decode().strip()
    proot_ver = run_host([str(PROOT_BIN), "--version"]).stdout.decode(errors="replace")
    accel = next((ln.strip() for ln in proot_ver.splitlines() if "accelerators" in ln), "unknown")
    ver_line = next((ln.strip() for ln in proot_ver.splitlines() if "5." in ln), "proot 5.4.0")
    cpuinfo = Path("/proc/cpuinfo").read_text() if Path("/proc/cpuinfo").exists() else ""
    ncpu = os.cpu_count()
    return {
        "uname": uname,
        "ncpu": ncpu,
        "proot_version": ver_line,
        "proot_accelerators": accel,
        "cpu_implementer": next(
            (ln.strip() for ln in cpuinfo.splitlines() if "CPU implementer" in ln), ""
        ),
        "cpu_part": next((ln.strip() for ln in cpuinfo.splitlines() if "CPU part" in ln), ""),
    }


ALL_GROUPS = ("cold_start", "compute", "syscalls_spawn", "filesystem", "developer", "resources")


def compute_summary(groups, engines):
    """Compute per-category geometric means relative to native."""
    summary = {}
    print("\n=== Category Geometric Means (vs Native = 1.00x) ===")
    for gname, g in groups.items():
        if gname == "resources":
            continue
        logs = {e: [] for e in engines if e != "native"}
        for row in g.values():
            nat = row.get("native", {}).get("median_ms")
            if not nat:
                continue
            for e in logs:
                v = row.get(e, {}).get("median_ms")
                if v:
                    logs[e].append(math.log(v / nat))
        gsum = {
            e: round(math.exp(sum(vals) / len(vals)), 2) if vals else None
            for e, vals in logs.items()
        }
        summary[gname] = gsum
        parts = [f"{e}={v:.2f}x" for e, v in gsum.items() if v is not None]
        print(f"  {gname:<16} | " + " | ".join(parts))
    return summary


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--rebuild", action="store_true", help="Rebuild /bench environments from scratch")
    ap.add_argument("--quick", action="store_true", help="Fewer measured iterations for quick smoke test")
    ap.add_argument("--setup-only", action="store_true", help="Only setup /bench environments")
    ap.add_argument(
        "--only",
        choices=ALL_GROUPS,
        action="append",
        help="Run only the named benchmark group(s) (may be repeated)",
    )
    ap.add_argument(
        "--output",
        type=Path,
        default=OUT_DIR / "results.json",
        help="Path to write JSON results (default: target/proot-bench/results.json)",
    )
    args = ap.parse_args()

    if not APPINE_RUN.exists():
        sys.exit(f"ERROR: {APPINE_RUN} not found. Build release appine-run first.")

    setup_environments(rebuild=args.rebuild)
    if args.setup_only:
        return

    selected = set(args.only) if args.only else set(ALL_GROUPS)
    engines = ["native", "appine", "proot", "proot-l"]
    runs_fast = 2 if args.quick else 5
    runs_med = 2 if args.quick else 3

    all_results = {
        "meta": host_meta(),
        "engines": engines,
        "groups": {},
    }

    try:
        if "cold_start" in selected:
            all_results["groups"]["cold_start"] = run_cold_suite(engines, runs=runs_fast)

        if "compute" in selected:
            print("\n=== Group 1: Pure CPU & Compute (warm session) ===")
            g1 = {}
            g1["bench-sha256"] = run_timed_case("bench-sha256", ["/benchdata/bin/sha256", "4000"], engines, 1, runs_fast)
            g1["bench-lz"] = run_timed_case("bench-lz", ["/benchdata/bin/lz", "160"], engines, 1, runs_fast)
            g1["bench-sort"] = run_timed_case("bench-sort", ["/benchdata/bin/sort", "24"], engines, 1, runs_fast)
            g1["bench-crc32"] = run_timed_case("bench-crc32", ["/benchdata/bin/crc32", "2000"], engines, 1, runs_fast)
            g1["bench-vm"] = run_timed_case("bench-vm", ["/benchdata/bin/vm", "8000000"], engines, 1, runs_fast)
            g1["gzip-16m"] = run_timed_case(
                "gzip-16m",
                ["/bin/sh", "-c", "busybox gzip -c /benchdata/blob16m.bin | wc -c"],
                engines,
                1,
                runs_med,
            )
            g1["python-loop"] = run_timed_case(
                "python-loop", ["python3", "/benchdata/scripts/python_loop.py"], engines, 1, runs_med
            )
            g1["lua-loop"] = run_timed_case(
                "lua-loop", ["lua5.4", "/benchdata/scripts/lua_loop.lua"], engines, 1, runs_med
            )
            g1["node-compute"] = run_timed_case(
                "node-compute", ["node", "/benchdata/scripts/node_compute.js"], engines, 1, runs_med
            )
            all_results["groups"]["compute"] = g1

        if "syscalls_spawn" in selected:
            g2 = run_sysbench_suite(engines, warmup=1, runs=runs_fast)
            print("\n=== Group 2b: Shell Spawning & Pipelines (warm session) ===")
            g2["sh-spawn-100"] = run_timed_case(
                "sh-spawn-100",
                ["/bin/sh", "-c", "i=0; while [ $i -lt 100 ]; do /bin/true; i=$((i+1)); done; echo 100"],
                engines,
                1,
                runs_med,
            )
            g2["sh-pipe-50"] = run_timed_case(
                "sh-pipe-50",
                [
                    "/bin/sh",
                    "-c",
                    "i=0; s=0; while [ $i -lt 50 ]; do n=$(cat /etc/services | wc -l); s=$((s+n)); i=$((i+1)); done; echo $s",
                ],
                engines,
                1,
                runs_med,
            )
            all_results["groups"]["syscalls_spawn"] = g2

        if "filesystem" in selected:
            g3 = run_fsbench_suite(engines, n=500, warmup=1, runs=runs_med)
            print("\n=== Group 3b: Filesystem Trees & Git (warm session) ===")
            g3["find-usr"] = run_timed_case(
                "find-usr", ["/bin/sh", "-c", "find /usr -type f | wc -l"], engines, 1, runs_fast
            )
            g3["tar-cp-rm"] = run_timed_case(
                "tar-cp-rm", tar_cp_rm_cmd("/tmp/t", echo_ok=True), engines, 1, runs_med
            )
            g3["git-status"] = run_timed_case(
                "git-status",
                ["/bin/sh", "-c", "cd /benchdata/repo && git status --porcelain && git rev-parse --short HEAD"],
                engines,
                1,
                runs_fast,
            )
            g3["git-grep"] = run_timed_case(
                "git-grep",
                ["/bin/sh", "-c", 'cd /benchdata/repo && git grep -c "fn " | wc -l'],
                engines,
                1,
                runs_fast,
            )
            all_results["groups"]["filesystem"] = g3

        if "developer" in selected:
            print("\n=== Group 4: Real-World Mixed Developer Workloads (warm session) ===")
            g4 = {}
            g4["gcc-compile-j1"] = run_timed_case(
                "gcc-compile-j1", gcc_compile_cmd(1, "/tmp/o"), engines, 1, runs_med, timeout=600
            )
            g4["gcc-compile-j4"] = run_timed_case(
                "gcc-compile-j4", gcc_compile_cmd(4, "/tmp/o"), engines, 1, runs_med, timeout=600
            )
            g4["gcc-compile-j8"] = run_timed_case(
                "gcc-compile-j8", gcc_compile_cmd(8, "/tmp/o"), engines, 1, runs_med, timeout=600
            )
            g4["go-build"] = run_timed_case(
                "go-build",
                [
                    "/bin/sh",
                    "-c",
                    "rm -rf /tmp/gocache /tmp/gobin && cd /benchdata/goapp && "
                    "CGO_ENABLED=0 GOCACHE=/tmp/gocache GOPATH=/tmp/gopath go build -o /tmp/gobin . && "
                    "/tmp/gobin && rm -rf /tmp/gocache /tmp/gobin",
                ],
                engines,
                1,
                runs_med,
                timeout=600,
            )
            g4["node-startup"] = run_timed_case(
                "node-startup", ["node", "-e", "console.log(1+1)"], engines, 1, runs_fast
            )
            g4["sqlite-mem"] = run_timed_case(
                "sqlite-mem",
                ["/bin/sh", "-c", "sqlite3 :memory: < /benchdata/scripts/sqlite_bench.sql"],
                engines,
                1,
                runs_med,
            )
            g4["sqlite-file"] = run_timed_case(
                "sqlite-file",
                [
                    "/bin/sh",
                    "-c",
                    "rm -f /tmp/sq.db && sqlite3 /tmp/sq.db < /benchdata/scripts/sqlite_bench.sql && rm -f /tmp/sq.db",
                ],
                engines,
                1,
                runs_med,
            )
            g4["java-startup"] = run_timed_case(
                "java-startup", ["java", "-cp", "/benchdata/java", "Hello"], engines, 1, runs_med
            )
            all_results["groups"]["developer"] = g4

        if "resources" in selected:
            all_results["groups"]["resources"] = run_resource_suite(engines)

        all_results["summary"] = compute_summary(all_results["groups"], engines)

        out_file = args.output
        out_file.parent.mkdir(parents=True, exist_ok=True)
        out_file.write_text(json.dumps(all_results, indent=2) + "\n")
        print(f"\n[done] Wrote full results to {out_file}")
    finally:
        unmount_native_pseudo()


if __name__ == "__main__":
    main()
