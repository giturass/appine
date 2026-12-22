# docker-run-options: --privileged
# Linux 6.12 pidfds. Check numeric identities within each kernel, since pid and ns allocation differ.
set -eu
cd /tmp
cat > clone-pidfd.c <<'C'
#define _GNU_SOURCE
#include <assert.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <unistd.h>

#define PIDFD_THREAD O_EXCL
enum { STACK_SIZE = 65536, TIMEOUT_MS = 5000 };
static char stack[STACK_SIZE] __attribute__((aligned(16)));
static int gate[2];

// musl's public clone wrapper rejects CLONE_THREAD. The child needs only read and exit;
// keep it on its own stack and away from the parent's libc thread state.
#define STR1(x) #x
#define STR(x) STR1(x)
extern long clone_worker(unsigned long flags, void *sp, int *pidfd, long unused, long gate_fd);
__asm__(".text\n"
        "clone_worker:\n"
        "mov x8, #" STR(SYS_clone) "\n"
        "svc #0\n"
        "cbnz x0, 1f\n"
        "mov x0, x4\n"
        "sub sp, sp, #16\n"
        "mov x1, sp\n"
        "mov x2, #1\n"
        "mov x8, #" STR(SYS_read) "\n"
        "svc #0\n"
        "mov x0, #0\n"
        "mov x8, #" STR(SYS_exit) "\n"
        "svc #0\n"
        "1: ret\n");

int main(void)
{
    int fd = -1;
    assert(pipe(gate) == 0);
    long tid = clone_worker(CLONE_VM | CLONE_SIGHAND | CLONE_THREAD | CLONE_PIDFD,
                            stack + sizeof stack, &fd, 0, gate[0]);
    assert(tid > 0 && fd >= 0);
    assert(fcntl(fd, F_GETFL) == (O_RDWR | PIDFD_THREAD));
    assert(fcntl(fd, F_GETFD) == FD_CLOEXEC);
    struct pollfd p = { .fd = fd, .events = POLLIN | POLLRDNORM };
    assert(poll(&p, 1, 0) == 0);
    assert(write(gate[1], "x", 1) == 1);
    assert(poll(&p, 1, TIMEOUT_MS) == 1 && p.revents == (POLLIN | POLLRDNORM | POLLHUP));
    puts("CLONE_PIDFD thread exit");
}
C
gcc -O2 -Wall -o clone-pidfd clone-pidfd.c
./clone-pidfd

python3 -u - <<'PY'
import array
import ctypes
import errno
import fcntl
import os
import select
import signal
import socket
import threading
import time

libc = ctypes.CDLL(None, use_errno=True)
# arm64 syscall numbers in asm-generic/unistd.h
SYS_EXIT, SYS_PIDFD_SEND_SIGNAL, SYS_PIDFD_GETFD, SYS_PROCESS_MRELEASE = 93, 424, 438, 448
PIDFD_THREAD = os.O_EXCL
THREAD, THREAD_GROUP, PROCESS_GROUP = 1, 2, 4
CLONE_FILES, CLONE_NEWUTS, CLONE_NEWPID, CLONE_NEWTIME = 0x400, 0x04000000, 0x20000000, 0x80
NS_GET_NSTYPE, NS_GET_MNTNS_ID = 0xb703, 0x8008b705
PIDFD_IOCTL_BASE = 0xff00
NS_REQUEST = {name: PIDFD_IOCTL_BASE + nr for nr, name in enumerate((
    'cgroup', 'ipc', 'mnt', 'net', 'pid', 'pid_for_children', 'time', 'time_for_children',
    'user', 'uts'), 1)}
UNKNOWN_IOCTL = PIDFD_IOCTL_BASE + 99
READABLE = select.POLLIN | select.POLLRDNORM
HUNG_UP = READABLE | select.POLLHUP
REMOTE_FD = 123
TIMEOUT_MS = 5000
UID_NOBODY = 65534
CHILD_TIMEOUT = 30


def syscall(nr, *args):
    result = libc.syscall(nr, *args)
    if result == -1:
        raise OSError(ctypes.get_errno(), os.strerror(ctypes.get_errno()))
    return result


def error(expected, fn, *args, alternate=None):
    try:
        fn(*args)
    except OSError as e:
        assert e.errno in (expected, alternate), (fn, e.errno, expected, alternate)
    else:
        raise AssertionError((fn, expected))


def send(fd, sig=0, scope=0):
    return syscall(SYS_PIDFD_SEND_SIGNAL, fd, sig, 0, scope)


def poll(fd, timeout=0):
    p = select.poll()
    p.register(fd, READABLE)
    result = p.poll(timeout)
    return result[0][1] if result else 0


def fdinfo(fd, pid, flags):
    with open(f'/proc/self/fdinfo/{fd}') as f:
        fields = dict(line.strip().split(':', 1) for line in f)
    assert int(fields['Pid']) == pid and int(fields['NSpid'].split()[0]) == pid, fields
    assert int(fields['flags'], 8) == os.O_CLOEXEC | os.O_RDWR | flags
    assert fcntl.fcntl(fd, fcntl.F_GETFL) == os.O_RDWR | flags
    assert fcntl.fcntl(fd, fcntl.F_GETFD) == fcntl.FD_CLOEXEC


def read_ready(fd, size):
    assert select.select([fd], [], [], TIMEOUT_MS / 1000)[0], 'child handshake timed out'
    return os.read(fd, size)


def wait_ok(pid):
    assert os.waitpid(pid, 0) == (pid, 0)


def child(fn):
    pid = os.fork()
    if pid == 0:
        try:
            signal.alarm(CHILD_TIMEOUT)
            fn()
        except BaseException:
            import traceback
            traceback.print_exc()
            os._exit(1)
        os._exit(0)
    return pid


def nsfd(fd, name):
    return fcntl.ioctl(fd, NS_REQUEST[name], 0)


def own_namespaces():
    fd = os.pidfd_open(os.getpid())
    for name in NS_REQUEST:
        new = nsfd(fd, name)
        old = os.open('/proc/self/ns/' + name, os.O_RDONLY)
        assert os.fstat(new).st_ino == os.fstat(old).st_ino
        assert fcntl.fcntl(new, fcntl.F_GETFD) == fcntl.FD_CLOEXEC
        assert fcntl.fcntl(new, fcntl.F_GETFL) == os.O_RDONLY
        assert fcntl.ioctl(new, NS_GET_NSTYPE) == fcntl.ioctl(old, NS_GET_NSTYPE)
        if name == 'mnt':
            ids = [array.array('Q', [0]), array.array('Q', [0])]
            for handle, out in zip((old, new), ids):
                fcntl.ioctl(handle, NS_GET_MNTNS_ID, out)
            assert ids[0][0] != 0 and ids[0] == ids[1]
        if name == 'uts':
            os.setns(new)
        os.close(old)
        os.close(new)
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGUSR1})
    self_thread = os.pidfd_open(os.getpid(), PIDFD_THREAD)
    si_user, si_tkill = 0, -6
    for handle, scope, expected in [(fd, 0, si_user), (self_thread, 0, si_tkill),
                                    (fd, THREAD, si_tkill), (self_thread, THREAD_GROUP, si_user)]:
        send(handle, signal.SIGUSR1, scope)
        assert signal.sigwaitinfo({signal.SIGUSR1}).si_code == expected
    error(errno.EINVAL, fcntl.ioctl, fd, NS_REQUEST['uts'], 123)
    error(errno.ENOTTY, fcntl.ioctl, fd, UNKNOWN_IOCTL, 0)
    regular = os.open('/etc/passwd', os.O_RDONLY)
    error(errno.ENOTTY, fcntl.ioctl, regular, NS_REQUEST['uts'], 0)

    def unprivileged():
        os.setuid(UID_NOBODY)
        error(errno.EACCES, nsfd, fd, 'uts')
    wait_ok(child(unprivileged))

    os.unshare(CLONE_NEWPID | CLONE_NEWTIME)
    for name in ['pid', 'time']:
        active, future = nsfd(fd, name), nsfd(fd, name + '_for_children')
        assert os.fstat(active).st_ino != os.fstat(future).st_ino
        assert fcntl.ioctl(active, NS_GET_NSTYPE) == fcntl.ioctl(future, NS_GET_NSTYPE)
    wait_ok(child(lambda: error(errno.EINVAL, send, fd)))
    print('namespace descriptors, children and access')


wait_ok(child(own_namespaces))

# The parent controls each exit separately. Both the worker and its leader keep signals blocked
# so that /proc exposes private and shared pending signals without a delivery race.
worker_gate = os.pipe()
leader_gate = os.pipe()
ready = os.pipe()
worker_name = b'pidfd-worker'
signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGUSR1, signal.SIGUSR2, signal.SIGTERM})


def target():
    os.setpgid(0, 0)
    def worker():
        os.unshare(CLONE_FILES | CLONE_NEWUTS)
        socket.sethostname(worker_name)
        fd = os.open('/dev/null', os.O_RDONLY)
        os.dup2(fd, REMOTE_FD)
        os.write(ready[1], str(threading.get_native_id()).encode() + b'\n')
        os.read(worker_gate[0], 1)
    threading.Thread(target=worker).start()
    os.read(leader_gate[0], 1)
    syscall(SYS_EXIT, 0)


pid = child(target)
tid = int(read_ready(ready[0], 32))
proc = os.pidfd_open(pid)
leader = os.pidfd_open(pid, PIDFD_THREAD)
flags = PIDFD_THREAD | os.O_NONBLOCK
worker = os.pidfd_open(tid, flags)
# A live non-leader requires PIDFD_THREAD. Linux 6.12 returns EINVAL, newer pidfs ENOENT.
error(errno.EINVAL, os.pidfd_open, tid, alternate=errno.ENOENT)
fdinfo(proc, pid, 0)
fdinfo(leader, pid, PIDFD_THREAD)
fdinfo(worker, tid, flags)
assert [poll(fd) for fd in [leader, proc, worker]] == [0, 0, 0]
error(errno.ECHILD, os.waitid, os.P_PIDFD, worker, os.WEXITED)
assert os.waitid(os.P_PIDFD, leader, os.WEXITED | os.WNOHANG) is None
error(errno.ESRCH, syscall, SYS_PROCESS_MRELEASE, worker, 0)
error(errno.EINVAL, syscall, SYS_PROCESS_MRELEASE, leader, 0)
copy = syscall(SYS_PIDFD_GETFD, worker, REMOTE_FD, 0)
assert os.fstat(copy).st_rdev == os.stat('/dev/null').st_rdev
error(errno.EBADF, syscall, SYS_PIDFD_GETFD, leader, REMOTE_FD, 0)
uts = nsfd(worker, 'uts')
assert os.fstat(uts).st_ino == os.stat(f'/proc/{tid}/ns/uts').st_ino
assert os.fstat(uts).st_ino != os.fstat(nsfd(leader, 'uts')).st_ino
os.setns(worker, CLONE_NEWUTS)
assert socket.gethostname().encode() == worker_name


def pending(tid, field, sig):
    with open(f'/proc/{tid}/status') as f:
        mask = next(line.split()[1] for line in f if line.startswith(field + ':'))
    return bool(int(mask, 16) & (1 << (sig - 1)))


procdir = os.open(f'/proc/{tid}', os.O_DIRECTORY)
send(worker, signal.SIGUSR1)
assert pending(tid, 'SigPnd', signal.SIGUSR1) and not pending(tid, 'ShdPnd', signal.SIGUSR1)
send(procdir, signal.SIGUSR2, THREAD)
assert pending(tid, 'SigPnd', signal.SIGUSR2)
send(procdir, signal.SIGTERM)
assert pending(pid, 'ShdPnd', signal.SIGTERM)
send(worker, signal.SIGUSR2, THREAD_GROUP)
assert pending(pid, 'ShdPnd', signal.SIGUSR2)
for invalid in [3, 5, 6, 7, 8]:
    error(errno.EINVAL, send, worker, 0, invalid)
for fd in [worker, procdir]:
    error(errno.ESRCH, send, fd, 0, PROCESS_GROUP)

member_gate = os.pipe()
member_pid = child(lambda: os.read(member_gate[0], 1))
os.setpgid(member_pid, pid)
member = os.pidfd_open(member_pid)
error(errno.ESRCH, send, member, 0, PROCESS_GROUP)
send(leader, signal.SIGUSR1, PROCESS_GROUP)
assert all(pending(p, 'ShdPnd', signal.SIGUSR1) for p in [pid, member_pid])
os.write(member_gate[1], b'x')
wait_ok(member_pid)
print('thread fd table, UTS namespace, wait and signal scopes')

def wait_leader_exit(pid):
    deadline = time.monotonic() + TIMEOUT_MS / 1000
    while open(f'/proc/{pid}/stat').read().rsplit(')', 1)[1].split()[0] != 'Z':
        assert time.monotonic() < deadline
        time.sleep(.001)


os.write(leader_gate[1], b'x')
wait_leader_exit(pid)
assert poll(leader) == poll(proc) == 0
fdinfo(leader, pid, PIDFD_THREAD)
assert send(leader, 0, THREAD) == 0
error(errno.ESRCH, nsfd, leader, 'uts')
os.write(worker_gate[1], b'x')
assert poll(worker, TIMEOUT_MS) == HUNG_UP
assert poll(proc, TIMEOUT_MS) == poll(leader) == READABLE
fdinfo(worker, -1, flags)
fdinfo(proc, pid, 0)
fdinfo(leader, pid, PIDFD_THREAD)
error(errno.ESRCH, nsfd, worker, 'uts')
error(errno.ESRCH, nsfd, proc, 'uts')
assert send(proc, 0, PROCESS_GROUP) == 0
# Wait for HUP alone while another thread consumes the zombie. A guard pipe makes a
# missed reap wake observable even if a later wake would rescan and find the pidfd ready.
guard = os.pipe()
observed = threading.Event()
reaped = []


def reap():
    time.sleep(.05)
    reaped.append(os.waitid(os.P_PIDFD, leader, os.WEXITED).si_pid)
    if not observed.wait(TIMEOUT_MS / 1000):
        os.write(guard[1], b'x')


with select.epoll() as ep:
    ep.register(proc, 0)
    ep.register(guard[0], select.EPOLLIN)
    assert ep.poll(0) == []
    reaper = threading.Thread(target=reap)
    reaper.start()
    try:
        assert ep.poll(2 * TIMEOUT_MS / 1000) == [(proc, select.EPOLLHUP)]
    finally:
        observed.set()
        reaper.join()
assert reaped == [pid]
assert poll(proc) == poll(leader) == HUNG_UP
fdinfo(proc, -1, 0)
error(errno.ESRCH, nsfd, proc, 'uts')
print('leader exit, worker exit, zombie and reap')

# When the last worker execs, the old leader pidfd follows the replacement task.
exec_gate = os.pipe()
exec_ready = os.pipe()


def exec_target():
    def worker():
        os.write(exec_ready[1], str(threading.get_native_id()).encode() + b'\n')
        os.read(exec_gate[0], 1)
        os.dup2(exec_gate[0], 0)
        os.dup2(exec_ready[1], 1)
        os.execl('/bin/sh', 'sh', '-c', 'printf r; read answer')
    threading.Thread(target=worker).start()
    syscall(SYS_EXIT, 0)


pid = child(exec_target)
tid = int(read_ready(exec_ready[0], 32))
wait_leader_exit(pid)
leader = os.pidfd_open(pid, PIDFD_THREAD)
worker = os.pidfd_open(tid, PIDFD_THREAD)
os.write(exec_gate[1], b'x')
assert read_ready(exec_ready[0], 1) == b'r'
assert poll(leader) == 0 and poll(worker) == HUNG_UP
fdinfo(leader, pid, PIDFD_THREAD)
fdinfo(worker, -1, PIDFD_THREAD)
os.close(nsfd(leader, 'uts'))
error(errno.ESRCH, nsfd, worker, 'uts')
os.write(exec_gate[1], b'x\n')
wait_ok(pid)
print('worker exec takes over the leader pid')

# SIGCHLD ignored: the child is reaped as soon as it exits.
signal.signal(signal.SIGCHLD, signal.SIG_IGN)
gate = os.pipe()
pid = child(lambda: os.read(gate[0], 1))
fd = os.pidfd_open(pid)
os.write(gate[1], b'x')
assert poll(fd, TIMEOUT_MS) == HUNG_UP
fdinfo(fd, -1, 0)
print('auto-reap')
PY
