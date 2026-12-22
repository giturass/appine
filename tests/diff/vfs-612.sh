# docker-run-options: --privileged
# Compare Linux 6.12 VFS/file ABI additions: tmpfs noswap and O_DIRECT, fcntl
# F_DUPFD_QUERY/F_CREATED_QUERY, fchmodat2, openat/openat2 O_CREAT|O_DIRECTORY
# and RESOLVE_CACHED, and cachestat validation/wrapping.
# Host-config/post-6.12-dependent cases (tmpfs quota, map_shadow_stack #453)
# stay in Rust unit tests so this script matches both 6.12 and newer CI kernels.
set -eu
cd "$(mktemp -d /tmp/vfs-612.XXXXXX)"
python3 -u - <<'PY'
import ctypes as C
import errno
import fcntl
import os
import socket
import struct

libc = C.CDLL(None, use_errno=True)
libc.syscall.restype = C.c_long

SYS_FCNTL = 25
SYS_OPENAT = 56
SYS_OPENAT2 = 437
SYS_CACHESTAT = 451
SYS_FCHMODAT2 = 452

AT_FDCWD = -100
AT_SYMLINK_NOFOLLOW = 0x100
AT_EMPTY_PATH = 0x1000
F_DUPFD_QUERY = 1027
F_CREATED_QUERY = 1028
RESOLVE_CACHED = 0x20
IN_ATTRIB = 0x4
MS_RDONLY = 1
MS_REMOUNT = 32
MS_BIND = 4096

def report(label, rc, *, close=False):
    if rc < 0:
        result = errno.errorcode[C.get_errno()]
    elif close:
        os.close(rc)
        result = "ok"
    else:
        result = rc
    print(label, result)
    return rc

def chmodat(fd, path, flags):
    return libc.syscall(SYS_FCHMODAT2, fd, path, 0o710, flags)

def mount(target, flags=0, options=None, source=b"tmpfs"):
    return libc.mount(source, target, b"tmpfs", C.c_ulong(flags), options)

def options(target):
    target = os.path.abspath(target)
    with open("/proc/self/mountinfo") as table:
        return next(row.split()[-1] for row in table if row.split()[4] == target)

def query(label, fd, cmd, arg):
    report(label, libc.syscall(SYS_FCNTL, fd, cmd, C.c_ulong(arg)))

def cache(label, fd, offset, length, flags=0):
    stats = (C.c_uint64 * 5)(*[99] * 5)
    region = None if offset is None else (C.c_uint64 * 2)(offset, length)
    rc = report(label, libc.syscall(SYS_CACHESTAT, fd, region, stats, flags))
    if rc == 0:
        print("pages", *stats)

os.mkdir("mnt")
os.mkdir("ro")
if mount(b"mnt", options=b"noswap"):
    raise OSError(C.get_errno(), "mount tmpfs with noswap")
print("mounted", options("mnt"))
report("remount noswap", mount(b"mnt", MS_REMOUNT, b"noswap"))
report("resize", mount(b"mnt", MS_REMOUNT, b"size=4M"))
print("resized", options("mnt"))
report("noswap=1", mount(b"ro", options=b"noswap=1"))
if mount(b"ro"):
    raise OSError(C.get_errno(), "mount ordinary tmpfs")
report("add noswap", mount(b"ro", MS_REMOUNT, b"noswap"))
if libc.umount(b"ro"):
    raise OSError(C.get_errno(), "unmount ordinary tmpfs")

fd = os.open("mnt/file", os.O_CREAT | os.O_RDWR | os.O_DIRECT, 0o644)
print("tmpfs direct", bool(fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_DIRECT))
alias = os.dup(fd)
existing = os.open("mnt/file", os.O_CREAT | os.O_RDWR, 0o600)
path = os.open("mnt/file", os.O_PATH)
procfd = f"/proc/self/fd/{fd}".encode()
pipe = os.pipe()[0]
sock = socket.socket(socket.AF_UNIX)
for label, other in [
    ("create", fd), ("dup", alias), ("existing", existing), ("path", path),
    ("proc reopen", os.open(procfd, os.O_RDONLY)),
    ("unnamed direct", os.open("mnt", os.O_TMPFILE | os.O_RDWR | os.O_DIRECT, 0o600)),
    ("memfd", os.memfd_create("anon")), ("pipe", pipe),
]:
    query("created " + label, other, F_CREATED_QUERY, 42)
for label, first, second in [
    ("self", fd, fd), ("dup", fd, alias), ("independent", fd, existing),
    ("high bits", fd, (1 << 32) | alias), ("path dup", path, os.dup(path)),
    ("other path", fd, path), ("bad", path, -1),
]:
    query("same " + label, first, F_DUPFD_QUERY, second)

os.symlink("file", "mnt/link")
if mount(b"ro", MS_BIND, source=b"mnt") or mount(b"ro", MS_BIND | MS_REMOUNT | MS_RDONLY, source=b"mnt"):
    raise OSError(C.get_errno(), "create read-only bind")
report("invalid chmod flags and path", chmodat(AT_FDCWD, None, 1))
for name in [b"mnt/file", b"mnt/link", b"ro/link", b"/proc/self", procfd]:
    report(
        "nofollow " + ("proc fd" if name == procfd else name.decode()),
        chmodat(AT_FDCWD, name, AT_SYMLINK_NOFOLLOW),
    )
report("follow link", chmodat(AT_FDCWD, b"mnt/link", 0))
for label, target in [
    ("file", fd), ("path", path), ("dir", os.open("mnt", os.O_PATH)),
    ("symlink", os.open("mnt/link", os.O_PATH | os.O_NOFOLLOW)),
    ("ro file", os.open("ro/file", os.O_PATH)),
    ("ro link", os.open("ro/link", os.O_PATH | os.O_NOFOLLOW)),
    ("pipe", pipe), ("socket", sock.fileno()), ("cwd", AT_FDCWD),
]:
    report("empty " + label, chmodat(target, b"", AT_EMPTY_PATH))
print("file mode", oct(os.fstat(fd).st_mode & 0o777))
events = libc.inotify_init1(os.O_NONBLOCK)
for name, target in [(b"mnt/file", path), (b".", AT_FDCWD)]:
    watch = libc.inotify_add_watch(events, name, IN_ATTRIB)
    if watch < 0:
        raise OSError(C.get_errno(), "inotify_add_watch")
    report("watched chmod", chmodat(target, b"", AT_EMPTY_PATH))
    wd, mask, _, _ = struct.unpack("iIII", os.read(events, 16))
    print("attrib event", wd == watch, hex(mask))
os.close(events)

both = os.O_CREAT | os.O_DIRECTORY
report("openat bad path", libc.syscall(SYS_OPENAT, AT_FDCWD, None, both, 0o600), close=True)
report("openat O_PATH", libc.syscall(SYS_OPENAT, AT_FDCWD, b"mnt", both | os.O_PATH, 0o600), close=True)
dirfd = os.open("mnt", os.O_DIRECTORY)
for label, name, flags, resolve in [
    ("bad path", None, both, 0), ("cached directory", b".", os.O_DIRECTORY, RESOLVE_CACHED),
    ("cached create", b"file", os.O_CREAT, RESOLVE_CACHED),
    ("cached trunc", b"file", os.O_TRUNC, RESOLVE_CACHED),
    ("cached tmpfile", b".", os.O_TMPFILE | os.O_RDWR, RESOLVE_CACHED),
]:
    how = (C.c_uint64 * 3)(flags, 0, resolve)
    report("openat2 " + label, libc.syscall(SYS_OPENAT2, dirfd, name, how, C.sizeof(how)), close=True)

cache("bad fd", -1, None, 0, 1)
cache("path fd", path, None, 0, 1)
cache("bad range", existing, None, 0, 1)
cache("bad flags", existing, 0, 0, 1)
cache("pipe", pipe, 0, 0)
cache("socket", sock.fileno(), 0, 0)
os.write(existing, b"a" * 8192)
cache("wrap backwards", existing, 4096, 2**64 - 4095)
cache("wrap in first page", existing, 2, 2**64 - 1)
cache("wrap in page beyond EOF", existing, 8195, 2**64 - 1)

uid, gid = os.getuid(), os.getgid()
os.unshare(os.CLONE_NEWUSER | os.CLONE_NEWNS)
for name, mapping in [("uid_map", f"0 {uid} 1"), ("setgroups", "deny"), ("gid_map", f"0 {gid} 1")]:
    with open("/proc/self/" + name, "w") as out:
        out.write(mapping)
os.mkdir("user")
report("userns mount", mount(b"user"))
report("userns noswap", mount(b"user", options=b"noswap"))
PY
