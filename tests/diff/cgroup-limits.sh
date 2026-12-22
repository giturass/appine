# docker-run-options: --privileged
# cgroup limits (docs/rounds/164-cgroup-limits.md): pids.max stops fork and thread creation,
# pids.current counts zombies, where pids.events records events, migration ignores the limit,
# disabling and re-enabling the controller returns to the defaults; exceeding memory.max kills
# processes, memory.events (accumulated upwards) and .local, lowering memory.max kills those over
# it, memory.oom.group kills the whole group, memory several processes share counts once
# against memory.max, and cpu.max keeps its period when only a quota is written. The native side
# is a privileged container whose
# root is not the real root, and controllers cannot be enabled while it has processes, so first
# move all processes into init as docker-in-docker does (Appine's root is the real root, and
# does the same). For memory only the event counts are compared (max is the number of times the
# limit was hit, which Linux counts on every allocation, so the exact numbers are not compared)
cd /sys/fs/cgroup
mkdir init
for p in $(cat cgroup.procs); do echo $p > init/cgroup.procs 2>/dev/null; done
echo "+pids +memory" > cgroup.subtree_control && echo "root subtree: $(cat cgroup.subtree_control)"

mkdir t
echo "t controllers: $(cat t/cgroup.controllers)"
echo "+pids +memory" > t/cgroup.subtree_control
mkdir t/p t/p/q
pids_state() {
    for dir in "$@"; do
        printf '%s: current %s peak %s events %s local %s\n' "$dir" \
            "$(cat "$dir/pids.current")" "$(cat "$dir/pids.peak")" \
            "$(cat "$dir/pids.events")" "$(cat "$dir/pids.events.local")"
    done
}
echo "p: max $(cat t/p/pids.max)"
pids_state t/p t
for f in pids.max pids.peak pids.events.local; do
    [ -e t/p/q/$f ] || echo "q has no $f"
done
stat -c '%A %n' t/p/pids.peak
for v in -1 4194305 abc 4194304 max 3; do
    echo $v > t/p/pids.max && echo "pids.max $v ok"
done
# Zombies count, threads count, and over the limit pthread_create and fork are EAGAIN; those in q
# count against p
cat > /tmp/pids.c <<'C'
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static void *idle(void *a) { pause(); return a; }

static void current(const char *what)
{
    char b[32] = "";
    FILE *f = fopen("/sys/fs/cgroup/t/p/pids.current", "r");
    fgets(b, sizeof b, f);
    fclose(f);
    printf("%s: %s", what, b);
    fflush(stdout);
}

int main(void)
{
    current("start");
    pid_t c = fork();
    if (c == 0)
        _exit(0);
    usleep(200000);
    current("with a zombie");
    waitpid(c, NULL, 0);
    current("reaped");
    pthread_t t[3];
    for (int i = 0; i < 3; i++) {
        int e = pthread_create(&t[i], NULL, idle, NULL);
        printf("thread %d: %s\n", i, e ? strerror(e) : "ok");
    }
    current("threads");
    c = fork();
    printf("fork: %s\n", c < 0 ? strerror(errno) : "ok");
    if (c == 0)
        _exit(0);
    return 0;
}
C
gcc -pthread -o /tmp/pids /tmp/pids.c
sh -c 'echo $$ > /sys/fs/cgroup/t/p/q/cgroup.procs; exec /tmp/pids'
pids_state t/p t
# Migrating in ignores the limit
sleep 100 & s1=$!
sleep 100 & s2=$!
sleep 100 & s3=$!
sleep 100 & s4=$!
for s in $s1 $s2 $s3 $s4; do echo $s > t/p/cgroup.procs; done
pids_state t/p t
kill $s1 $s2 $s3 $s4
wait 2>/dev/null
pids_state t/p t
# Re-enable after reaping the sleeps. The child starts fresh and the parent keeps its history.
echo "-pids" > t/cgroup.subtree_control && echo "+pids" > t/cgroup.subtree_control
echo "p after re-enable: max $(cat t/p/pids.max)"
pids_state t/p t
echo 3 > t/p/pids.max
# fork fails in the shell: ash reports an error and exits, leaving two sleeps behind
sh -c 'echo $$ > /sys/fs/cgroup/t/p/cgroup.procs; for i in 1 2 3; do sleep 100 & done; echo unreachable'
echo "shell status $?"
pids_state t/p t
kill $(cat t/p/cgroup.procs)

# Keep directory watches across controller enable, disable and re-enable. O_PATH pins
# the notifying dentries without registering an event-file reader on either directory.
mkdir t/nest t/nest/child
python3 - <<'PY' || exit 1
import ctypes, errno, os, select, struct, time
from pathlib import Path

IN_MODIFY = 0x2
event_header = struct.Struct('iIII')

def hit_pids_max():
    try:
        pid = os.fork()
    except OSError as e:
        if e.errno == errno.EAGAIN:
            return
        raise
    if pid == 0:
        os._exit(0)
    os.waitpid(pid, 0)
    raise AssertionError('pids.max allowed the fork')

def wait_for_modify(fd, expected):
    missing = expected.copy()
    deadline = time.monotonic() + 2
    while select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
        events = os.read(fd, 4096)
        offset = 0
        while offset < len(events):
            wd, mask, _, size = event_header.unpack_from(events, offset)
            offset += event_header.size
            name = events[offset:offset + size].rstrip(b'\0')
            if mask & IN_MODIFY and name in (b'pids.events', b'pids.events.local'):
                assert (wd, name) in expected, (wd, name)
                missing.discard((wd, name))
            offset += size
        if not missing:
            return
    raise TimeoutError(f'missing IN_MODIFY for {missing!r}')

def watch(fd, directory):
    wd = libc.inotify_add_watch(fd, os.fsencode(directory), IN_MODIFY)
    if wd < 0:
        raise OSError(ctypes.get_errno(), f'cannot watch {directory}')
    return wd

def pids_counts(directory):
    return tuple(int((directory / name).read_text().split()[-1])
                 for name in ('pids.events', 'pids.events.local', 'pids.peak'))

with open('t/p/pids.peak', 'r+b', buffering=0) as peak:
    try:
        peak.write(b'1')
    except OSError as e:
        if e.errno != errno.EINVAL:
            raise
        print('child pids.peak write: EINVAL')
    else:
        raise AssertionError('child pids.peak accepted a write')

libc = ctypes.CDLL(None, use_errno=True)
parent = Path('t/nest')
child = parent / 'child'
control = parent / 'cgroup.subtree_control'
fd = libc.inotify_init1(os.O_NONBLOCK)
if fd < 0:
    raise OSError(ctypes.get_errno(), 'inotify_init1')
parent_wd, child_wd = watch(fd, parent), watch(fd, child)
for cycle in range(2):
    control.write_text('+pids')
    pins = [os.open(directory / name, os.O_PATH) for directory in (parent, child)
            for name in ('pids.events', 'pids.events.local')]
    stats = dict(line.split() for line in (parent / 'cgroup.stat').read_text().splitlines())
    assert (stats['nr_subsys_pids'], stats['nr_subsys_memory']) == ('2', '1')
    (child / 'pids.max').write_text('1')
    (child / 'cgroup.procs').write_text('0')
    hit_pids_max()
    wait_for_modify(fd, {(child_wd, b'pids.events'), (child_wd, b'pids.events.local'),
                         (parent_wd, b'pids.events')})
    assert pids_counts(child) == (1, 1, 1)
    assert pids_counts(parent) == (2 * cycle + 1, cycle, 1)

    (parent / 'pids.max').write_text('1')
    (child / 'pids.max').write_text('max')
    hit_pids_max()
    wait_for_modify(fd, {(parent_wd, b'pids.events'), (parent_wd, b'pids.events.local')})
    assert pids_counts(child) == (1, 1, 2)
    assert pids_counts(parent) == (2 * cycle + 2, cycle + 1, 1)
    print('cycle', cycle + 1, 'child and parent limits, peaks and notifications verified')
    for pin in pins:
        os.close(pin)
    Path('init/cgroup.procs').write_text('0')
    (parent / 'pids.max').write_text('max')
    control.write_text('-pids')
PY
rmdir t/nest/child t/nest

# memory.max: exceeding it kills the process (swap.max is set to 0, so nothing is swapped out even
# on hosts with swap)
cat > /tmp/eat.c <<'C'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv)
{
    int mb = argc > 1 ? atoi(argv[1]) : 512;
    for (int i = 0; i < mb; i++)
        memset(malloc(1 << 20), 1, 1 << 20);
    // With an argument it waits to be killed after allocating, at most 10 seconds (so the test
    // case does not hang if it is not killed)
    if (argc > 1) {
        puts("allocated");
        fflush(stdout);
        sleep(10);
        puts("not killed");
        return 0;
    }
    puts("survived");
    return 0;
}
C
gcc -o /tmp/eat /tmp/eat.c
# When the second argument is exact, compare the oom count, otherwise only whether it is greater
# than 0 (when memory.max is lowered, Linux records it repeatedly while waiting for the process
# to exit)
events() {
    awk -v exact="${2:-}" '{ v[$1] = $2 } END {
        oom = exact ? v["oom"] : (v["oom"] > 0 ? ">0" : "0")
        printf "max>0 %d oom %s oom_kill %d oom_group_kill %d\n", (v["max"] > 0), oom, v["oom_kill"], v["oom_group_kill"]
    }' $1
}
mkdir t/m
echo "m: max $(cat t/m/memory.max) $(events t/m/memory.events exact)"
echo 32M > t/m/memory.max && echo 0 > t/m/memory.swap.max && echo "m max $(cat t/m/memory.max)"
sh -c 'echo $$ > /sys/fs/cgroup/t/m/cgroup.procs; exec /tmp/eat'
echo "eat status $?"
echo "m events: $(events t/m/memory.events exact)"
echo "m local: $(events t/m/memory.events.local exact)"
echo "t events: $(events t/memory.events)"
echo "t local: $(events t/memory.events.local)"
peak=$(cat t/m/memory.peak)
echo "m peak over 16M: $((peak > 16 * 1024 * 1024))"
stat -c '%A %n' t/m/memory.peak
python3 - <<'PYTHON' || exit 1
import errno
import os

with open('/sys/fs/cgroup/memory.peak', 'r+b', buffering=0) as root:
    try:
        root.write(b'1')
    except OSError as e:
        if e.errno != errno.EPERM:
            raise
        print('root memory.peak write: EPERM')
    else:
        raise AssertionError('namespace root allowed a memory.peak reset')

# Linux keeps the reset watermark on the open file description.
with open('t/m/memory.peak', 'r+b', buffering=0) as peak:
    for data in (b'1\n', b'abc', b'\xff\xfe'):
        assert peak.write(data) == len(data)
        assert int(os.pread(peak.fileno(), 64, 0)) < 16 * 1024 * 1024
        print('m peak below 16M after', repr(data))
PYTHON
# Lowering memory.max: a process already over it is killed
mkdir t/w
echo 0 > t/w/memory.swap.max
rm -f /tmp/ready
mkfifo /tmp/ready
sh -c 'echo $$ > /sys/fs/cgroup/t/w/cgroup.procs; exec /tmp/eat 48' > /tmp/ready &
w=$!
read line < /tmp/ready
echo "w: $line"
echo 16M > t/w/memory.max && echo "lowered"
# Linux kills it during the write, Appine a little later: whether ash prints Killed depends on
# whether it has ended when ash waits for it
wait $w 2>/dev/null
echo "w status $?"
echo "w events: $(events t/w/memory.events)"
rm /tmp/ready
# memory.oom.group: the whole group is killed, and the chosen one is counted twice in oom_kill
mkdir t/g
echo 32M > t/g/memory.max
echo 0 > t/g/memory.swap.max
echo 1 > t/g/memory.oom.group
sh -c 'echo $$ > /sys/fs/cgroup/t/g/cgroup.procs; sleep 10 & /tmp/eat; echo "eat in group $?"; wait; echo "sleep $?"'
echo "group shell status $?"
echo "g events: $(events t/g/memory.events exact)"
# Memory several processes share counts once, as Linux charges each page to one cgroup: 64 MiB of
# shared memory and 32 MiB of private memory written by one process and read by four forked
# children (which borrow the private pages until they write them) stay below a 150 MiB memory.max
mkdir t/s
echo 150M > t/s/memory.max
echo 0 > t/s/memory.swap.max
cat > /tmp/share.c <<'C'
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

int main(void)
{
    size_t len = 64 << 20;
    char *shared = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    char *private = mmap(NULL, len / 2, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    memset(shared, 1, len);
    memset(private, 2, len / 2);
    for (int i = 0; i < 4; i++)
        if (fork() == 0) {
            long sum = 0;
            for (size_t o = 0; o < len; o += 4096)
                sum += shared[o];
            for (size_t o = 0; o < len / 2; o += 4096)
                sum += private[o];
            // Long enough for the OOM killer, which polls, to look
            sleep(1);
            _exit(sum == (long)(len / 4096 + len / 4096) ? 0 : 1);
        }
    int done = 0, status;
    while (wait(&status) > 0)
        done += WIFEXITED(status) && WEXITSTATUS(status) == 0;
    printf("children done: %d\n", done);
    return 0;
}
C
gcc -O1 -o /tmp/share /tmp/share.c
sh -c 'echo $$ > /sys/fs/cgroup/t/s/cgroup.procs; exec /tmp/share'
echo "share status $?"
echo "s events: $(events t/s/memory.events exact)"
echo "t events: $(events t/memory.events)"
echo "root events: $(events memory.events)"

# cpu.max (recorded only): a quota alone keeps the period already set, as cpu_max_write starts
# from the current one
echo "+cpu" > cgroup.subtree_control && echo "+cpu" > t/cgroup.subtree_control && mkdir t/c
for v in "50000 200000" 30000 max "max 100000" 20000 500 "max 999"; do
    echo "$v" > t/c/cpu.max && echo "cpu.max '$v': $(cat t/c/cpu.max)"
done
