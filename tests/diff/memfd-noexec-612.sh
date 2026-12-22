# docker-run-options: --privileged
# The first write runs only after unshare(CLONE_NEWPID) and fork into the new namespace.
set -eu
python3 -u - <<'PY'
import ctypes as C
import errno
import fcntl
import os
import socket
import traceback

libc = C.CDLL(None, use_errno=True)
path = "/proc/sys/vm/memfd_noexec"
NEWPID, NEWUSER = 0x20000000, 0x10000000
ALLOW, NOEXEC, EXEC = 2, 8, 16

def checked(rc):
    if rc < 0:
        raise OSError(C.get_errno(), os.strerror(C.get_errno()))
    return rc

def child(fn, flags=0):
    pid = os.fork()
    if pid == 0:
        try:
            if flags:
                checked(libc.unshare(flags))
                child(fn)  # The first fork after CLONE_NEWPID enters the new namespace.
            else:
                fn()
        except BaseException:
            traceback.print_exc()
            os._exit(1)
        os._exit(0)
    if os.waitpid(pid, 0)[1] != 0:
        raise RuntimeError("child failed")

def result(fn, *args):
    try:
        return fn(*args)
    except OSError as exc:
        return errno.errorcode[exc.errno]

def scope():
    with open(path, "rb") as f:
        return int(f.read())

def put(value):
    fd = os.open(path, os.O_WRONLY)
    try:
        return os.write(fd, value)
    finally:
        os.close(fd)

def memfd(flags, name=b"scope"):
    fd = checked(libc.memfd_create(name, flags))
    try:
        return oct(os.fstat(fd).st_mode & 0o777), fcntl.fcntl(fd, 1034)
    finally:
        os.close(fd)

def writable():
    fd = os.open(path, os.O_WRONLY)
    os.close(fd)
    return "ok"

def perms(label, held):
    st = os.stat(path)
    print(label, oct(st.st_mode & 0o777), st.st_uid, st.st_gid, scope(),
          result(writable), result(put, b"0"), result(os.pwrite, held, b"0", 5))

def mapped(outer_id, held):
    # Ubuntu restricts capabilities in user namespaces created by an ordinary user.
    # Create the namespace as root and let its privileged parent install both maps.
    parent, worker = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    pid = os.fork()
    if pid == 0:
        parent.close()
        checked(libc.unshare(NEWUSER))
        # The inherited proc mount uses the outer PID namespace.
        worker.sendall(os.readlink("/proc/self").encode())
        assert worker.recv(1) == b"!"
        worker.close()
        os.setgid(0)
        os.setuid(0)
        assert os.getuid() == 0 and os.getgid() == 0
        perms(f"userns only maps to {outer_id}", held)
        child(lambda: perms(f"userns root maps to {outer_id}", held), NEWPID)
        os._exit(0)
    worker.close()
    with parent:
        proc_pid = int(parent.recv(32))
        for leaf in ("uid_map", "gid_map"):
            with open(f"/proc/{proc_pid}/{leaf}", "w") as f:
                f.write(f"0 {outer_id} 1")
        parent.sendall(b"!")
    assert os.waitpid(pid, 0)[1] == 0

def drop_admin(held):
    header = (C.c_uint32 * 2)(0x20080522, 0)
    data = (C.c_uint32 * 6)()
    checked(libc.capget(header, data))
    data[0] &= ~(1 << 21)
    checked(libc.capset(header, data))
    perms("root without SYS_ADMIN", held)

def unprivileged(held):
    os.setgid(1000)
    os.setuid(1000)
    perms("uid 1000", held)

def hierarchy():
    held = os.open(path, os.O_RDWR)
    request_r, request_w = os.pipe()
    reply_r, reply_w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(request_w)
        os.close(reply_r)
        def observe():
            for step in range(4):
                if os.read(request_r, 1) != b"?":
                    raise RuntimeError("parent closed pipe")
                print("existing child", os.pread(held, 8, 0), scope(), result(memfd, 0),
                      result(memfd, EXEC), result(os.pwrite, held, b"0", 0))
                if step == 2:
                    print("ignored data", os.pwrite(held, b"abc", 4))
                os.write(reply_w, b"!")
        try:
            child(observe, NEWPID)
        except BaseException:
            traceback.print_exc()
            os._exit(1)
        os._exit(0)
    os.close(request_r)
    os.close(reply_w)
    # Child is alive before the first raise. Reuse the inherited, already-open descriptor.
    for value in (0, 1, 2, 0):
        put(str(value).encode())
        os.write(request_w, b"?")
        assert os.read(reply_r, 1) == b"!"
    assert os.waitpid(pid, 0)[1] == 0
    os.close(held)
    os.close(request_w)
    os.close(reply_r)

def probe():
    assert os.getpid() == 1
    fd = os.open(path, os.O_RDWR)
    print("default", scope())
    for fn in (drop_admin, unprivileged):
        child(lambda: fn(fd))
    for outer_id in (0, 1000):
        mapped(outer_id, fd)
    hierarchy()
    for value in (0, 1, 2):
        print("set", value, put(str(value).encode()), scope())
        for flags in (0, ALLOW, EXEC, EXEC | ALLOW, NOEXEC, NOEXEC | ALLOW, EXEC | NOEXEC):
            print("memfd", value, flags, result(memfd, flags))
        for flags in (EXEC | NOEXEC, 0x8000 | EXEC, EXEC, NOEXEC):
            print("null name", value, flags, result(memfd, flags, None))
    for value in (b"2", b"1", b"1", b"0", b"2", b"0", b"-1", b"3", b"99", b"abc",
                  b"+1", b"0x2", b"01", b"1x", b"1 2", b" "):
        print("input", value, result(put, value), scope())
    print("offsets", os.write(fd, b"1"), os.write(fd, b"abc"),
          os.lseek(fd, 0, os.SEEK_CUR), scope(), os.pread(fd, 1, 0), os.pread(fd, 1, 1))
    def inherited():
        print("born at 1", scope(), result(put, b"0"), os.pwrite(fd, b"2", 0),
              os.pread(fd, 8, 0), scope())
    child(inherited, NEWPID)
    print("parent after child write", scope())
    os.close(fd)

child(probe, NEWPID)
PY
