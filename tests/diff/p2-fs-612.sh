# docker-run-options: --privileged
# Exercise Linux 6.12 filesystem interfaces using arm64 syscall numbers.
set -eu
cd /tmp
mkdir -p p2-fs
cd p2-fs
mount -t tmpfs tmpfs .
trap 'cd /tmp && umount -l /tmp/p2-fs' EXIT
cd /tmp/p2-fs
timeout -s KILL 60 python3 - <<'PY'
import ctypes
import errno
import os
import struct
import tempfile
import threading

libc = ctypes.CDLL(None, use_errno=True)
BTIME = 0x800
BASIC = 0x7ff
FORCE = 0x2000

def check(result):
    if result < 0:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code))
    return result

def invalid(result):
    assert result == -1 and ctypes.get_errno() == errno.EINVAL, (result, ctypes.get_errno())

def statx(path, flags=0):
    out = ctypes.create_string_buffer(256)
    check(libc.syscall(291, -100, os.fsencode(path), flags, BASIC | BTIME, out))
    mask, = struct.unpack_from("<I", out)
    return struct.unpack_from("<qI", out, 80) if mask & BTIME else None

for base in [tempfile.mkdtemp(dir="."), tempfile.mkdtemp(dir="/tmp")]:
    for name in ["dir", "file"]:
        path = os.path.join(base, name)
        if name == "dir":
            os.mkdir(path)
        else:
            open(path, "wb").close()
        birth = statx(path)
        assert birth and birth[0] > 0
        if name == "file":
            with open(path, "ab") as stream:
                stream.write(b"change")
        os.chmod(path, 0o700)
        os.utime(path, ns=(1, 2))
        assert statx(path) == birth
        os.rmdir(path) if name == "dir" else os.unlink(path)
    os.rmdir(base)
assert statx("/proc/self") is None
print("rootfs, tmpfs and proc birth times")

for name in ["m", "has:colon", "data", "lower", "upper", "work"]:
    os.mkdir(name)
open("has:colon/visible", "wb").close()
open("data/hidden", "wb").close()

def mount(options):
    return libc.mount(b"overlay", b"m", b"overlay", 0, options)

def options():
    mountpoint = os.path.abspath("m")
    with open("/proc/self/mountinfo") as lines:
        for line in lines:
            fields = line.split()
            if fields[4] == mountpoint:
                return fields[-1].split(",")
    raise AssertionError("missing overlay mount")

def check_layers():
    opts = options()
    assert "lowerdir+=has:colon" in opts and "datadir+=data" in opts, opts
    assert os.listdir("m") == ["visible"]
    assert not os.path.exists("m/hidden")
    check(libc.umount(b"m"))

for mode in ["auto", "null", "on", "off"]:
    layers = "lowerdir=lower:data" if mode == "auto" else "lowerdir=lower,upperdir=upper,workdir=work"
    check(mount((layers + ",verity=off,uuid=" + mode).encode()))
    opts = options()
    assert "verity=off" not in opts
    # A writable overlay can resolve auto to on when its backing filesystem supports UUIDs.
    if mode != "auto":
        assert "uuid=" + mode in opts, (mode, opts)
    else:
        assert not any(opt.startswith("uuid=") for opt in opts), opts
    check(libc.umount(b"m"))
print("overlay verity and UUID modes")

check(mount(b"lowerdir+=has:colon,datadir+=data,metacopy=on"))
check_layers()
for opts in [b"lowerdir=lower:upper,lowerdir+=work", b"datadir+=data,lowerdir+=lower",
             b"datadir+=data,metacopy=on"]:
    invalid(mount(opts))

def context():
    return check(libc.syscall(430, b"overlay", 1))

def setopt(fd, key, value):
    return libc.syscall(431, fd, 1, key, value, 0)

def create(fd):
    return libc.syscall(431, fd, 6, None, None, 0)

fd = context()
check(setopt(fd, b"lowerdir+", b"has:colon"))
check(setopt(fd, b"datadir+", b"data"))
invalid(setopt(fd, b"lowerdir+", b"lower"))
check(setopt(fd, b"metacopy", b"on"))
check(create(fd))
tree = check(libc.syscall(432, fd, 1, 0))
check(libc.syscall(429, tree, b"", -100, b"m", 4))
os.close(tree)
os.close(fd)
check_layers()
fd = context()
check(setopt(fd, b"datadir+", b"data"))
invalid(create(fd))
os.close(fd)
fd = context()
check(setopt(fd, b"lowerdir+", b"lower"))
check(setopt(fd, b"lowerdir", b"lower::data"))
invalid(setopt(fd, b"lowerdir+", b"upper"))
invalid(setopt(fd, b"datadir+", b"data"))
# Linux 6.12 requires explicit metacopy for data-only layers. The rejected
# appends must leave the lowerdir= stack usable on both kernels.
check(setopt(fd, b"metacopy", b"on"))
check(create(fd))
os.close(fd)
# Legacy options retain the backslash protecting the comma. Fsconfig takes the literal name.
for name, marker in [(r"x=y\,z", "legacy"), ("x=y,z", "context")]:
    os.mkdir(name)
    open(os.path.join(name, marker), "wb").close()
check(mount(br"lowerdir+=x=y\,z,lowerdir+=lower"))
assert os.listdir("m") == ["legacy"] and r"lowerdir+=x=y\134\054z" in options()
check(libc.umount(b"m"))
fd = context()
check(setopt(fd, b"lowerdir+", b"x=y,z"))
check(setopt(fd, b"lowerdir+", b"lower"))
check(create(fd))
tree = check(libc.syscall(432, fd, 1, 0))
check(libc.syscall(429, tree, b"", -100, b"m", 4))
os.close(tree)
os.close(fd)
assert os.listdir("m") == ["context"] and r"lowerdir+=x=y\054z" in options()
check(libc.umount(b"m"))
print("overlay layer order, mountinfo and hidden data layers")

# A daemon with a long entry deadline lets every repeated LOOKUP be attributed to a notification.
dev = os.open("/dev/fuse", os.O_RDWR)
opts = b"fd=%d,rootmode=40000,user_id=0,group_id=0" % dev
check(libc.mount(b"p2", b"m", b"fuse", 0, opts))
seen = []
errors = []
released = threading.Event()
reject_statx = False

def message(unique, error=0, body=b""):
    os.write(dev, struct.pack("<IiQ", len(body) + 16, error, unique) + body)

def attr(node):
    mode = 0o40755 if node == 1 else 0o100644
    return struct.pack("<6Q10I", node, 0, 0, 0, 0, 0, 0, 0, 0, mode, 1, 0, 0, 0, 4096, 0)

def daemon():
    try:
        while True:
            try:
                data = os.read(dev, 131072)
            except OSError as e:
                if e.errno == errno.ENODEV:
                    return
                raise
            _, op, unique, node = struct.unpack_from("<IIQQ", data)
            body = data[40:]
            seen.append(op)
            if op == 26:  # INIT
                major, minor, _, flags, flags2 = struct.unpack_from("<5I", body)
                assert major == 7 and minor >= 39 and flags & (1 << 30) and flags2 & 8
                message(unique, body=struct.pack("<4IHHIIHHI28x", 7, 41, 0, 1 << 30, 0, 0, 65536, 1, 0, 0, 8))
            elif op == 1 and body.rstrip(b"\0") == b"file":
                message(unique, body=struct.pack("<4Q2I", 2, 0, 3600, 3600, 0, 0) + attr(2))
            elif op == 3:  # GETATTR
                message(unique, body=struct.pack("<QII", 3600, 0, 0) + attr(node))
            elif op == 52:
                if reject_statx:
                    message(unique, -errno.ENOSYS)
                    continue
                _, _, _, _, mask = struct.unpack("<IIQII", body)
                assert mask & BTIME
                out = bytearray(288)
                struct.pack_into("<Q", out, 0, 3600)
                struct.pack_into("<II", out, 32, BASIC | BTIME, 4096)
                struct.pack_into("<I", out, 48, 1)
                struct.pack_into("<H", out, 60, 0o100644)
                struct.pack_into("<Q", out, 64, node)
                struct.pack_into("<qI", out, 112, 12345, 678)
                message(unique, body=out)
            elif op == 14:  # OPEN
                message(unique, body=struct.pack("<QII", 77, 0, 0))
            elif op in (18, 25):
                message(unique)
                if op == 18:
                    released.set()
            elif op not in (2, 42):
                message(unique, -errno.ENOSYS)
    except BaseException as e:
        errors.append(e)
        os.close(dev)

worker = threading.Thread(target=daemon, daemon=True)
worker.start()
try:
    fd = os.open("m/file", os.O_RDONLY)
    link = "/proc/self/fd/%d" % fd
    def notify(flags):
        message(0, 3, struct.pack("<QII", 1, 4, flags) + b"file\0")
    previous = seen.count(1)
    notify(1)
    assert os.readlink(link) == os.path.abspath("m/file")
    os.stat("m/file")
    assert seen.count(1) == previous + 1
    assert statx("m/file", FORCE) == (12345, 678)
    assert seen.count(52) == 1
    reject_statx = True
    assert statx("m/file", FORCE) is None
    assert seen[-2:] == [52, 3], seen
    assert statx("m/file", FORCE) is None and seen[-1] == 3 and seen.count(52) == 2
    notify(0)
    assert os.readlink(link).endswith(" (deleted)")
    os.close(fd)
    assert released.wait(10), "daemon did not finish RELEASE"
finally:
    check(libc.umount2(b"m", 2))
    worker.join(5)
assert not errors and not worker.is_alive(), errors
os.close(dev)
print("FUSE entry expiration, STATX birth time and GETATTR fallback")
PY
