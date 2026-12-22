# docker-run-options: --privileged
# Unix pidfd options and ancillary data, restricted syslog actions and filesystem ID updates.
set -eu
python3 -u - <<'PY'
import ctypes as C
import errno
import fcntl
import os
import resource
import select
import signal
import socket as S
import struct

libc = C.CDLL(None, use_errno=True)
SOL = S.SOL_SOCKET
SO_PASSPIDFD, SO_PEERPIDFD, SCM_PIDFD = 76, 77, 4
UNKNOWN_OPT = 99999
NONZERO_OPT = 7
AUTOBIND_ADDR_LEN = 6
NOFILE_LIMIT = 32
ROOT_ID, FS_ID, UNCHANGED = 0, 1000, -1
SUID_DUMP_USER = 1
INT = struct.Struct("=i")
UCRED = struct.Struct("=iii")
CMSG_HDR_LEN = S.CMSG_LEN(0)
ROOM = S.CMSG_SPACE(UCRED.size) + 2 * S.CMSG_SPACE(INT.size)
TRUNCATION_SIZES = (
    0,
    8,
    CMSG_HDR_LEN,
    CMSG_HDR_LEN + 2,
    S.CMSG_LEN(INT.size),
    S.CMSG_SPACE(INT.size),
)
TYPES = (S.SOCK_STREAM, S.SOCK_DGRAM, S.SOCK_SEQPACKET)
# Newer pidfs implementations can open descriptors on a reaped process.
kernel = tuple(map(int, os.uname().release.split(".")[:2]))

def expect_error(code, operation, *args):
    try:
        operation(*args)
    except OSError as e:
        assert e.errno == code, (operation, e)
    else:
        raise AssertionError((operation, "succeeded"))

def check_pidfd(fd):
    assert fd >= 0
    assert fcntl.fcntl(fd, fcntl.F_GETFD) == fcntl.FD_CLOEXEC
    assert fcntl.fcntl(fd, fcntl.F_GETFL) == os.O_RDWR
    return fd

def receive(sock, size=1, room=ROOM, flags=0):
    data, controls, result, _ = sock.recvmsg(size, room, flags)
    assert all(level == SOL for level, _, _ in controls)
    return data, [(kind, value) for _, kind, value in controls], result

def pid_value(controls):
    [(kind, raw)] = controls
    assert kind == SCM_PIDFD
    return INT.unpack(raw)[0]

def exited(fd):
    poll = select.poll()
    poll.register(fd, select.POLLIN)
    return bool(poll.poll(0))

def check_reaped(value):
    if value >= 0:
        assert kernel > (6, 12) and exited(check_pidfd(value))
        os.close(value)
    else:
        assert value == -errno.EINVAL

for domain, kind in [(S.AF_INET, S.SOCK_STREAM), (S.AF_NETLINK, S.SOCK_RAW),
                     (S.AF_UNIX, S.SOCK_STREAM)]:
    with S.socket(domain, kind) as sock:
        for option in (SO_PASSPIDFD, SO_PEERPIDFD, UNKNOWN_OPT):
            expect_error(errno.EINVAL, sock.setsockopt, SOL, option, b"")
        # Later kernels restrict this option to Unix sockets.
        try:
            initial = sock.getsockopt(SOL, SO_PASSPIDFD)
        except OSError as e:
            assert kernel > (6, 12) and domain != S.AF_UNIX and e.errno == errno.EOPNOTSUPP
            expect_error(errno.EOPNOTSUPP, sock.setsockopt, SOL, SO_PASSPIDFD, 1)
        else:
            assert initial == 0
            sock.setsockopt(SOL, SO_PASSPIDFD, NONZERO_OPT)
            assert sock.getsockopt(SOL, SO_PASSPIDFD) == 1
        expect_error(errno.ENOPROTOOPT, sock.setsockopt, SOL, SO_PEERPIDFD, 1)
        expect_error(errno.ENOPROTOOPT, sock.setsockopt, SOL, UNKNOWN_OPT, 1)
        try:
            sock.getsockopt(SOL, SO_PEERPIDFD)
        except OSError as e:
            assert e.errno == errno.ENODATA or (
                kernel > (6, 12) and domain != S.AF_UNIX and e.errno == errno.EOPNOTSUPP
            ), (domain, e)
        else:
            raise AssertionError((domain, "SO_PEERPIDFD succeeded"))
print("socket option access")

for kind in TYPES:
    with S.socket(S.AF_UNIX, kind) as sock:
        expect_error(errno.ENODATA, sock.getsockopt, SOL, SO_PEERPIDFD)
    a, b = S.socketpair(type=kind)
    with a, b:
        # Short SO_PEERPIDFD optlen (< sizeof(int)) changed on post-6.12 kernels and is
        # pinned in Rust unit tests; compare full-sized and oversized buffers here.
        for room in (INT.size, INT.size * 2):
            raw = a.getsockopt(SOL, SO_PEERPIDFD, room)
            assert len(raw) == INT.size
            os.close(check_pidfd(INT.unpack(raw)[0]))
        b.setsockopt(SOL, SO_PASSPIDFD, 1)
        expect_error(errno.EINVAL, a.sendmsg, [b"x"], [(SOL, SCM_PIDFD, INT.pack(0))])
        for flags in (0, S.MSG_CMSG_CLOEXEC):
            b.setsockopt(SOL, S.SO_PASSCRED, 1)
            a.sendmsg([b"x"], [(SOL, S.SCM_RIGHTS, INT.pack(a.fileno()))])
            data, controls, result = receive(b, flags=flags)
            assert data == b"x" and result == flags
            assert [k for k, _ in controls] == [S.SCM_CREDENTIALS, S.SCM_RIGHTS, SCM_PIDFD]
            assert UCRED.unpack(controls[0][1]) == (os.getpid(), os.getuid(), os.getgid())
            right = INT.unpack(controls[1][1])[0]
            assert os.get_inheritable(right) == (flags == 0)
            os.close(right)
            os.close(check_pidfd(INT.unpack(controls[2][1])[0]))
        if kind == S.SOCK_DGRAM:
            unspec = struct.pack("H", S.AF_UNSPEC)
            assert libc.connect(a.fileno(), unspec, len(unspec)) == 0
            os.close(check_pidfd(a.getsockopt(SOL, SO_PEERPIDFD)))
    print(kind.name, "socketpair and control ordering")

for kind in TYPES:
    with S.socket(S.AF_UNIX, kind) as server, S.socket(S.AF_UNIX, kind) as client:
        server.bind(b"\0pidfd-server")
        client.setsockopt(SOL, SO_PASSPIDFD, 1)
        if kind == S.SOCK_DGRAM:
            client.sendto(b"x", server.getsockname())
            assert len(client.getsockname()) == AUTOBIND_ADDR_LEN
            client.connect(server.getsockname())
            for sock in (server, client):
                expect_error(errno.ENODATA, sock.getsockopt, SOL, SO_PEERPIDFD)
            continue
        server.setsockopt(SOL, SO_PASSPIDFD, 1)
        server.listen()
        os.close(check_pidfd(server.getsockopt(SOL, SO_PEERPIDFD)))
        client.connect(server.getsockname())
        assert len(client.getsockname()) == AUTOBIND_ADDR_LEN
        os.close(check_pidfd(client.getsockopt(SOL, SO_PEERPIDFD)))
        # Receive the write queued before accept with the inherited option.
        client.setsockopt(SOL, SO_PASSPIDFD, 0)
        client.send(b"x")
        accepted, _ = server.accept()
        with accepted:
            assert accepted.getsockopt(SOL, SO_PASSPIDFD) == 1
            os.close(check_pidfd(accepted.getsockopt(SOL, SO_PEERPIDFD)))
            os.close(check_pidfd(pid_value(receive(accepted)[1])))
        # Neither endpoint requests credentials when the connector writes to the embryo.
        server.setsockopt(SOL, SO_PASSPIDFD, 0)
        with S.socket(S.AF_UNIX, kind) as other:
            other.connect(server.getsockname())
            other.send(b"y")
            accepted, _ = server.accept()
            with accepted:
                accepted.setsockopt(SOL, SO_PASSPIDFD, 1)
                data, controls, _ = receive(accepted)
                assert data == b"y"
                os.close(check_pidfd(pid_value(controls)))
print("listen, autobind, accept inheritance and embryo")

a, b = S.socketpair(type=S.SOCK_DGRAM)
with a, b:
    for enabled in (None, SO_PASSPIDFD, S.SO_PASSCRED):
        if enabled:
            a.setsockopt(SOL, enabled, 1)
        a.send(b"x")
        if enabled:
            a.setsockopt(SOL, enabled, 0)
    a.sendmsg([b"x"], [(SOL, S.SCM_CREDENTIALS, UCRED.pack(os.getpid(), os.getuid(), os.getgid()))])
    b.setsockopt(SOL, SO_PASSPIDFD, 1)
    assert receive(b)[1] == []
    for _ in range(3):
        os.close(check_pidfd(pid_value(receive(b)[1])))
    for credentials in (False, True):
        b.setsockopt(SOL, S.SO_PASSCRED, int(credentials))
        prefix = S.CMSG_SPACE(UCRED.size) if credentials else 0
        for space in TRUNCATION_SIZES:
            before = os.dup(a.fileno())
            os.close(before)
            a.send(b"x")
            data, controls, flags = receive(b, room=prefix + space)
            assert data == b"x"
            if credentials:
                assert controls.pop(0)[0] == S.SCM_CREDENTIALS
            if space < S.CMSG_LEN(INT.size):
                assert not controls and flags == S.MSG_CTRUNC
            else:
                assert flags == 0
                os.close(check_pidfd(pid_value(controls)))
            after = os.dup(a.fileno())
            assert before == after
            os.close(after)
print("pre-sent stamps and truncation")

# An explicit SCM_CREDENTIALS stamp pins the declared process before delivery is enabled.
a, b = S.socketpair(type=S.SOCK_DGRAM)
with a, b:
    read_end, write_end = os.pipe()
    child = os.fork()
    if child == 0:
        os.close(write_end)
        os.read(read_end, 1)
        os._exit(0)
    os.close(read_end)
    try:
        a.sendmsg([b"x"], [(SOL, S.SCM_CREDENTIALS, UCRED.pack(child, os.getuid(), os.getgid()))])
        b.setsockopt(SOL, SO_PASSPIDFD, 1)
        fd = check_pidfd(pid_value(receive(b)[1]))
        with open(f"/proc/self/fdinfo/{fd}") as info:
            assert any(line.split() == ["Pid:", str(child)] for line in info)
        os.close(fd)
    finally:
        os.close(write_end)
        os.waitpid(child, 0)
print("explicit sender identity")

a, b = S.socketpair()
with a, b:
    b.setsockopt(SOL, SO_PASSPIDFD, 1)
    a.send(b"a")
    child = os.fork()
    if child == 0:
        a.send(b"b")
        os._exit(0)
    assert os.waitpid(child, 0)[1] == 0
    fds = []
    for size, flags in [(0, 0), (2, S.MSG_PEEK), (2, S.MSG_PEEK), (2, 0)]:
        data, controls, _ = receive(b, size=size, flags=flags)
        assert data == (b"a" if size else b"")
        fds.append(check_pidfd(pid_value(controls)))
    assert len(set(fds)) == len(fds)
    for fd in fds:
        os.close(fd)
    data, controls, _ = receive(b)
    assert data == b"b"
    check_reaped(pid_value(controls))
print("zero length, fresh peeks, stream boundary and reaped sender")

with S.socket(S.AF_UNIX, S.SOCK_STREAM) as listener:
    listener.bind(b"\0pidfd-exit")
    listener.listen()
    child = os.fork()
    if child == 0:
        with S.socket(S.AF_UNIX, S.SOCK_STREAM) as client:
            client.connect(listener.getsockname())
        os._exit(0)
    peer, _ = listener.accept()
    with peer:
        os.waitid(os.P_PID, child, os.WEXITED | os.WNOWAIT)
        zombie = check_pidfd(peer.getsockopt(SOL, SO_PEERPIDFD))
        assert exited(zombie)
        signal.pidfd_send_signal(zombie, 0)
        os.close(zombie)
        os.waitpid(child, 0)
        try:
            result = peer.getsockopt(SOL, SO_PEERPIDFD)
        except OSError as e:
            result = -e.errno
        check_reaped(result)
print("zombie and reaped peer")

a, b = S.socketpair(type=S.SOCK_DGRAM)
with a, b:
    b.setsockopt(SOL, SO_PASSPIDFD, 1)
    a.send(b"x")
    limits = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (NOFILE_LIMIT, limits[1]))
    fillers = []
    try:
        while True:
            fillers.append(os.dup(a.fileno()))
    except OSError as e:
        assert e.errno == errno.EMFILE
    try:
        expect_error(errno.EMFILE, b.getsockopt, SOL, SO_PEERPIDFD)
        data, controls, flags = receive(b)
        assert (data, pid_value(controls), flags) == (b"x", -errno.EMFILE, 0)
    finally:
        for fd in fillers:
            os.close(fd)
        resource.setrlimit(resource.RLIMIT_NOFILE, limits)
print("descriptor exhaustion")

PR_GET_DUMPABLE, PR_SET_DUMPABLE = 3, 4
PR_SET_PDEATHSIG, PR_GET_PDEATHSIG = 1, 2
for setfs, setres, setre in [(libc.setfsuid, os.setresuid, os.setreuid),
                            (libc.setfsgid, os.setresgid, os.setregid)]:
    for args, expected in [
        ((UNCHANGED, UNCHANGED, UNCHANGED), FS_ID),
        ((ROOT_ID, UNCHANGED, UNCHANGED), FS_ID),
        ((UNCHANGED, ROOT_ID, UNCHANGED), ROOT_ID),
        ((UNCHANGED, UNCHANGED, ROOT_ID), FS_ID),
        ((UNCHANGED, UNCHANGED), ROOT_ID),
        ((ROOT_ID, UNCHANGED), ROOT_ID),
        ((UNCHANGED, ROOT_ID), ROOT_ID),
    ]:
        setfs(FS_ID)
        assert setfs(UNCHANGED) == FS_ID
        assert libc.prctl(PR_SET_DUMPABLE, SUID_DUMP_USER) == 0
        assert libc.prctl(PR_SET_PDEATHSIG, signal.SIGTERM) == 0
        (setres if len(args) == 3 else setre)(*args)
        assert setfs(UNCHANGED) == expected
        death = C.c_int()
        assert libc.prctl(PR_GET_PDEATHSIG, C.byref(death)) == 0
        assert death.value == (signal.SIGTERM if expected else 0)
        if expected:
            assert libc.prctl(PR_GET_DUMPABLE) == SUID_DUMP_USER
        setfs(ROOT_ID)
print("filesystem UID/GID, dumpability and parent-death signal")

CAP_VERSION_3 = 0x20080522
CAP_SYS_ADMIN = 21
SYSLOG_ACTION_OPEN, SYSLOG_ACTION_READ_ALL, SYSLOG_ACTION_SIZE_UNREAD = 1, 3, 9
header = (C.c_uint32 * 2)(CAP_VERSION_3, 0)
mask = 1 << CAP_SYS_ADMIN
caps = (C.c_uint32 * 6)(mask, mask, 0, 0, 0, 0)
with open("/proc/sys/kernel/dmesg_restrict") as f:
    restricted = int(f.read())
assert libc.capset(header, caps) == 0
for action in (SYSLOG_ACTION_OPEN, SYSLOG_ACTION_SIZE_UNREAD):
    assert libc.klogctl(action, None, 0) == -1 and C.get_errno() == errno.EPERM
expect_error(errno.EPERM, os.open, "/proc/kmsg", os.O_RDONLY | os.O_NONBLOCK)
buf = C.create_string_buffer(1)
assert libc.klogctl(SYSLOG_ACTION_READ_ALL, buf, 0) == (-1 if restricted else 0)
if restricted:
    assert C.get_errno() == errno.EPERM
    expect_error(errno.EPERM, os.open, "/dev/kmsg", os.O_RDONLY | os.O_NONBLOCK)
print("restricted syslog with CAP_SYS_ADMIN")
PY
