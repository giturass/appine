# docker-run-options: --privileged
# Compare identities inside each kernel. The container and the guest assign different IDs.
set -eu
python3 -u - <<'PY'
import contextlib
import ctypes
import errno
import os
import select
import socket
import stat
import struct
import threading
import traceback
from pathlib import Path

libc = ctypes.CDLL(None, use_errno=True)
libc.ioctl.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_void_p]

def check(fd, command, arg=0, expected=0, *, alternate=None):
    result = libc.ioctl(fd, command, arg)
    if result == -1:
        result = -ctypes.get_errno()
    assert result in (expected, alternate), (hex(command), result, expected, alternate)

def ns(kind, pid="self"):
    return os.open(f"/proc/{pid}/ns/{kind}", os.O_RDONLY)

@contextlib.contextmanager
def peer(run):
    # Closing the socket releases a child waiting for its parent if a check raises.
    parent, child = socket.socketpair()
    pid = os.fork()
    if pid == 0:
        parent.close()
        try:
            run(child)
        except BaseException:
            traceback.print_exc()
            os._exit(1)
        os._exit(0)
    child.close()
    try:
        yield pid, parent
    finally:
        parent.close()
        assert os.waitpid(pid, 0)[1] == 0

PID_FROM, TGID_FROM, PID_IN, TGID_IN = range(0x8004b706, 0x8004b70a)
INFO, NEXT, PREV = range(0x8010b70a, 0x8010b70d)
SET, GET = 0x40088a01, 0x80088a02
ancestor = ns("pid")
mnt = ns("mnt")

def mount_info():
    nsid = ctypes.c_uint64()
    check(mnt, 0x8008b705, ctypes.byref(nsid))
    count = len(Path("/proc/self/mountinfo").read_bytes().splitlines())
    assert count > 0 and nsid.value > 0
    for size in (16, 24):
        buf = ctypes.create_string_buffer(b"X" * 24, 24)
        check(mnt, 0x8000b70a | size << 16, buf)
        assert struct.unpack_from("<IIQ", buf) == (16, count, nsid.value)
        assert buf.raw[16:] == b"X" * 8

def restricted_mount_walk():
    mount_info()
    for cmd in [NEXT, PREV]:
        check(mnt, cmd, expected=-errno.EPERM)

mount_info()
check(mnt, INFO, expected=-errno.EINVAL)
check(mnt, INFO, 1, -errno.EFAULT)
# Linux 6.12 rejects the short size. Newer nsfs rejects the ioctl encoding.
check(mnt, 0x8008b70a, 1, -errno.EINVAL, alternate=-errno.ENOTTY)
check(ancestor, INFO, 1, -errno.EINVAL)
for cmd in [PID_FROM, TGID_FROM, PID_IN, TGID_IN]:
    check(mnt, cmd, expected=-errno.EINVAL)
    for missing in (0, -1, 0x7fffffff):
        check(ancestor, cmd, missing, -errno.ESRCH)
print("mount namespace info, extensible size and ioctl errors")

ep = select.epoll()
epfd = ep.fileno()
dup = os.dup(epfd)
def params(usecs=0, budget=0, prefer=0, pad=0):
    return struct.pack("<IHBB", usecs, budget, prefer, pad)

def set_params(data, expected=0):
    check(epfd, SET, ctypes.create_string_buffer(data), expected)

def read_params():
    buf = ctypes.create_string_buffer(b"X" * 8, 8)
    check(dup, GET, buf)
    return buf.raw

assert read_params() == params()
set_params(params(0x7fffffff, 65, 1))
assert read_params() == params(0x7fffffff, 65, 1)
for cmd in [GET, SET]:
    check(epfd, cmd, expected=-errno.EFAULT)
    check(epfd, cmd, 1, -errno.EFAULT)
    check(ancestor, cmd, 1, -errno.ENOTTY)

def unprivileged(_):
    os.setuid(65534)
    restricted_mount_walk()
    set_params(params(20, 64, 1))
    for budget in (64, 65):
        for usecs, prefer, pad in [(0, 1, 1), (0x80000000, 1, 0), (0, 2, 0)]:
            set_params(params(usecs, budget, prefer, pad), -errno.EINVAL)
    set_params(params(20, 65, 1), -errno.EPERM)
    assert read_params() == params(20, 64, 1)

with peer(unprivileged):
    pass
assert read_params() == params(20, 64, 1)

def child_user_net(_):
    os.unshare(os.CLONE_NEWUSER | os.CLONE_NEWNET)
    set_params(params(0, 65, 1), -errno.EPERM)

with peer(child_user_net):
    pass
print("shared epoll parameters, validation and initial user namespace capabilities")

def sibling_holder(sock):
    os.unshare(os.CLONE_NEWPID)
    with peer(lambda gate: gate.recv(1)) as (pid, _):
        sock.sendall(struct.pack("<i", pid))
        sock.recv(1)

def nested(sock):
    assert os.getpid() == 1
    restricted_mount_walk()
    for cmd in (PID_FROM, TGID_FROM, PID_IN, TGID_IN):
        check(sibling, cmd, 1, -errno.ESRCH)

    # The inherited proc mount numbers the worker and leader in the outer namespace.
    # Keep both threads alive until the parent has checked the reverse translation.
    done = threading.Event()
    thread = threading.Thread(target=done.wait)
    thread.start()
    try:
        local = thread.native_id
        outer_pid = int(os.readlink("/proc/self"))
        outer_tid, = {int(t) for t in os.listdir("/proc/self/task")} - {outer_pid}
        check(ancestor, PID_FROM, outer_tid, local)
        check(ancestor, TGID_FROM, outer_tid, 1)
        check(ancestor, PID_IN, local, outer_tid)
        check(ancestor, TGID_IN, local, outer_pid)
        sock.sendall(f"{local} {outer_tid}\n".encode())
        sock.recv(1)
    finally:
        done.set()
        thread.join()

with peer(sibling_holder) as (_, holder):
    sibling = ns("pid", struct.unpack("<i", holder.recv(4, socket.MSG_WAITALL))[0])
    os.unshare(os.CLONE_NEWPID)
    with peer(nested) as (pid, sock):
        target = ns("pid", pid)
        with sock.makefile("rwb", buffering=0) as stream:
            local, outer = map(int, stream.readline().split())
            assert outer != pid and local != 1
            check(target, PID_FROM, local, outer)
            check(target, TGID_FROM, local, pid)
            check(target, PID_IN, outer, local)
            check(target, TGID_IN, outer, 1)
            stream.write(b"x")
        assert os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT).si_status == 0
        for cmd in (PID_FROM, TGID_FROM):
            check(target, cmd, 1, pid)
        for cmd in (PID_IN, TGID_IN):
            check(target, cmd, pid, 1)
    for cmd, arg in [(PID_FROM, 1), (TGID_FROM, 1), (PID_IN, pid), (TGID_IN, pid)]:
        check(target, cmd, arg, -errno.ESRCH)
print("PID namespace translations for workers, siblings and unreaped leaders")

# The container's cgroup can accumulate swap charges. Compare the format of its peak.
cg = Path("/sys/fs/cgroup")
for name in ["memory.swap.peak", "cpuset.cpus.exclusive"]:
    assert stat.S_IMODE((cg / name).stat().st_mode) == 0o644
assert (cg / "memory.swap.peak").read_text().strip().isdecimal()
assert (cg / "cpuset.cpus.exclusive").read_text() == "\n"

def rejects(path, data, expected):
    try:
        path.write_bytes(data)
    except OSError as exc:
        assert exc.errno == expected, (path.name, data, exc.errno, expected)
    else:
        raise AssertionError((path.name, data, "write succeeded"))

with contextlib.ExitStack() as cleanup:
    def child_cgroup(name):
        path = cg / f"p2-{os.getpid()}-{name}"
        path.mkdir()
        cleanup.callback(path.rmdir)
        return path

    control = cg / "cgroup.subtree_control"
    missing = sorted({"memory", "cpuset"} - set(control.read_text().split()))
    if missing:
        # A Docker namespace root must be empty before it can delegate domain controllers.
        parked = child_cgroup("processes")
        procs = cg / "cgroup.procs"
        for pid in procs.read_text().split():
            (parked / "cgroup.procs").write_text(pid)
            cleanup.callback(procs.write_text, pid)
        control.write_text(" ".join("+" + name for name in missing))
        cleanup.callback(control.write_text, " ".join("-" + name for name in missing))

    first = child_cgroup("a")
    second = child_cgroup("b")
    peak = first / "memory.swap.peak"
    for payload in (b"", b"1\n", b"\xff\xfe"):
        with peak.open("r+b", buffering=0) as f:
            assert f.write(payload) == len(payload)
            f.seek(0)
            assert f.read() == b"0\n"

    exclusive = first / "cpuset.cpus.exclusive"
    sibling = second / "cpuset.cpus.exclusive"
    for value in ("0", "0-0"):
        exclusive.write_text(value)
        assert exclusive.read_text() == "0\n"
    for invalid, error in [(b"1-0", errno.EINVAL), (b"abc", errno.EINVAL), (b"999", errno.ERANGE)]:
        rejects(exclusive, invalid, error)
    rejects(sibling, b"0", errno.EINVAL)
    assert exclusive.read_text() == "0\n" and sibling.read_text() == "\n"
    exclusive.write_text("\n")
    assert exclusive.read_text() == "\n"
    sibling.write_text("0")
    assert sibling.read_text() == "0\n"

print("child swap peak resets and sibling-exclusive CPUs")
PY
