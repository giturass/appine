# docker-run-options: --privileged
# In a fresh namespace both sides start with untouched counters and private sysctls and tables.
set -eu
unshare -n python3 - <<'PY'
import ctypes
import errno
import os
from pathlib import Path
import socket
import stat
import struct
import subprocess


def expect_errno(code, operation, *args):
    try:
        operation(*args)
    except OSError as exc:
        assert exc.errno == code, (args, exc)
    else:
        raise AssertionError((args, "expected", code))


names, values = [line.split()[1:] for line in Path("/proc/net/netstat").read_text().splitlines()
                 if line.startswith("TcpExt:")]
assert len(names) == len(values)
counters = dict(zip(names, values))
for key in ("TCPPLBRehash", "TCPAORequired", "TCPAOBad", "TCPAOKeyNotFound",
            "TCPAOGood", "TCPAODroppedIcmps"):
    assert counters[key] == "0", key

for family, kind in [(socket.AF_INET, socket.SOCK_STREAM), (socket.AF_INET6, socket.SOCK_STREAM),
                     (socket.AF_INET, socket.SOCK_DGRAM), (socket.AF_UNIX, socket.SOCK_DGRAM),
                     (socket.AF_NETLINK, socket.SOCK_RAW)]:
    with socket.socket(family, kind) as s:
        expect_errno(errno.ENOPROTOOPT, s.getsockopt, socket.SOL_SOCKET, 80)

# optlen is the size of one tcp_ao_getsockopt record. nkeys and get_all are input fields.
def get_keys(s, nkeys):
    query = bytearray(304 * max(1, nkeys))
    struct.pack_into("=IH", query, 272, nkeys, 4)
    size = ctypes.c_uint(304)
    buf = (ctypes.c_char * len(query)).from_buffer(query)
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.getsockopt(s.fileno(), socket.IPPROTO_TCP, 41, buf, ctypes.byref(size)) < 0:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code))
    assert size.value == 304
    return struct.unpack_from("=I", query, 272)[0], query


with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
    key = bytearray(288)
    struct.pack_into("=H", key, 0, socket.AF_INET)
    key[4:8] = socket.inet_aton("127.0.0.1")
    key[128:138] = b"hmac(sha1)"
    key[202:205] = bytes((32, 1, 2))  # prefix, sndid, rcvid
    key[207] = 80
    key[208:] = bytes(range(1, 81))
    try:
        s.setsockopt(socket.IPPROTO_TCP, 38, key)
    except OSError as exc:
        assert exc.errno == errno.ENOPROTOOPT, exc
        expect_errno(errno.ENOPROTOOPT, get_keys, s, 1)
        print("TCP-AO unsupported by host")
    else:
        # A second key also checks that optlen is a stride rather than the entire array size.
        key[203:205] = bytes((3, 4))
        s.setsockopt(socket.IPPROTO_TCP, 38, key)
        assert get_keys(s, 0)[0] == 2
        matched, records = get_keys(s, 2)
        assert matched == 2
        assert {records[278], records[304 + 278]} == {1, 3}
        for off in (0, 304):
            assert records[off + 283] == 80 and records[off + 192:off + 272] == key[208:]
        print("TCP-AO keys round-tripped")


def check_knob(path, default, lo, hi):
    assert stat.S_IMODE(path.stat().st_mode) == 0o644, path
    assert int(path.read_text()) == default, path
    for value in (lo, hi):
        path.write_text(str(value))
        assert int(path.read_text()) == value, (path, value)
    for value in (lo - 1, hi + 1):
        expect_errno(errno.EINVAL, path.write_text, str(value))
        assert int(path.read_text()) == hi, path


net = Path("/proc/sys/net")
intmax = 2**31 - 1
for scope in ("all", "default"):
    for name, default, lo, hi in [
        ("accept_ra_min_lft", 0, -2**31, intmax), ("regen_min_advance", 2, -2**31, intmax),
        ("ra_honor_pio_life", 0, 0, 1), ("ra_honor_pio_pflag", 0, 0, 1),
    ]:
        check_knob(net / "ipv6/conf" / scope / name, default, lo, hi)

for name, default, lo, hi in [
    ("fib_multipath_hash_seed", 0, 0, 2**32 - 1), ("icmp_msgs_burst", 50, 0, intmax),
    ("icmp_msgs_per_sec", 1000, 0, intmax), ("tcp_backlog_ack_defer", 1, 0, 1),
    ("tcp_plb_cong_thresh", 128, 0, 256), ("tcp_plb_enabled", 0, 0, 1),
    ("tcp_plb_idle_rehash_rounds", 3, 0, 31), ("tcp_plb_rehash_rounds", 12, 0, 31),
    ("tcp_plb_suspend_rto_sec", 60, 0, 255), ("tcp_rto_min_us", 200000, 1, intmax),
    ("tcp_shrink_window", 0, 0, 1), ("tcp_syn_linear_timeouts", 4, 0, 127),
    ("udp_child_hash_entries", 0, 0, 65536),
]:
    check_knob(net / "ipv4" / name, default, lo, hi)
udp_hash = net / "ipv4/udp_hash_entries"
assert stat.S_IMODE(udp_hash.stat().st_mode) == 0o444 and int(udp_hash.read_text()) < 0
expect_errno(errno.EACCES, udp_hash.write_text, "1")
rmem = net / "ipv4/tcp_rmem"
rmem.write_text("8192 4096 6291456")
expect_errno(errno.EINVAL, rmem.write_text, "4095")
assert list(map(int, rmem.read_text().split())) == [8192, 4096, 6291456]


def message(typ, flags, seq, payload):
    return struct.pack("=IHHII", 16 + len(payload), typ, flags, seq, 0) + payload


def attr(typ, payload):
    size = len(payload) + 4
    return struct.pack("=HH", size, typ) + payload + bytes(-size % 4)


def messages(data, seq):
    while data:
        size, typ, flags, reply_seq, _ = struct.unpack_from("=IHHII", data)
        assert reply_seq == seq and 16 <= size <= len(data)
        yield typ, data[16:size]
        data = data[(size + 3) & ~3:]


def dump(s, typ, payload):
    s.send(message(typ, 0x301, 8, payload))
    datagrams = []
    while True:
        group = list(messages(s.recv(65536), 8))
        assert group and all(t != 2 for t, _ in group), group
        datagrams.append(group)
        if group[-1][0] == 3:
            assert struct.unpack_from("=i", group[-1][1])[0] == 0
            return datagrams


def attrs(data):
    result = {}
    while data:
        size, typ = struct.unpack_from("=HH", data)
        assert 4 <= size <= len(data)
        result[typ] = data[4:size]
        data = data[(size + 3) & ~3:]
    return result


with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 12) as nft:
    nft.settimeout(3)
    ipv4 = struct.pack("!BBH", socket.AF_INET, 0, 0)
    batch = struct.pack("!BBH", 0, 0, 10)

    def update(name, flags=None, expected=0):
        body = ipv4 + attr(1, name + b"\0")
        if flags is not None:
            body += attr(2, struct.pack("!I", flags))
        nft.send(message(16, 1, 1, batch) + message(0xa00, 0x405, 2, body) +
                 message(17, 1, 3, batch))
        [(typ, payload)] = messages(nft.recv(65536), 2)
        assert typ == 2 and struct.unpack_from("=i", payload)[0] == -expected, (name, flags)

    def tables():
        groups = dump(nft, 0xa01, ipv4)
        assert [t for t, _ in groups[-1]] == [3]
        rows = [attrs(body[4:]) for group in groups[:-1] for t, body in group if t == 0xa00]
        return {a[1].rstrip(b"\0"): struct.unpack("!I", a[2])[0] for a in rows}

    update(b"p2", 4)
    assert tables() == {b"p2": 4}
    update(b"p2", 5)
    update(b"p2")
    assert tables() == {b"p2": 5}
    update(b"p2", 4)
    update(b"p2", 0, errno.EOPNOTSUPP)
    update(b"plain")
    update(b"plain", 4, errno.EOPNOTSUPP)
    update(b"invalid", 8, errno.EOPNOTSUPP)
    assert tables() == {b"p2": 4, b"plain": 0}

subprocess.run("nft add chain ip p2 c".split(), check=True)
subprocess.run("nft add rule ip p2 c udp dport 4789 vxlan ip daddr 192.0.2.1 accept".split(),
               check=True)
listing = subprocess.check_output("nft list chain ip p2 c".split())
assert b"vxlan ip daddr 192.0.2.1 accept" in listing, listing

with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 0) as rtnl:
    rtnl.settimeout(3)
    for family in (socket.AF_INET, socket.AF_UNSPEC):
        [rules] = dump(rtnl, 34, bytes([family]) + bytes(11))
        assert len(rules) > 1 and all(t == 32 for t, _ in rules[:-1])
    links = dump(rtnl, 18, bytes(16))
    assert [t for t, _ in links[-1]] == [3]
    assert links[:-1] and all(t == 16 for group in links[:-1] for t, _ in group)

print("Linux 6.12 networking checks passed")
PY
