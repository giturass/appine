# Linux 6.12 futex2 ABI and interoperability with classic and vector waiters.
set -eu
cd /tmp
cat > futex2-612.c <<'C'
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

enum {
    NR_WAITV = 449, NR_WAKE = 454, NR_WAIT = 455, NR_REQUEUE = 456,
    WAIT_BITSET = 9, WAKE_BITSET = 10, CMP_REQUEUE = 4, PRIVATE = 0x80,
    U32 = 2, PRIVATE_U32 = U32 | PRIVATE, UNKNOWN = 0x1000, BAD_CLOCK = 999,
    WAIT_SECONDS = 10, RETRIES = 3000
};
#define TOO_WIDE (UINT64_C(1) << 32)
#define BAD_PTR ((void *)(uintptr_t)1)

struct entry {
    uint64_t val, addr;
    uint32_t flags, reserved;
};
_Static_assert(sizeof(struct entry) == 24, "futex_waitv entry size");

static struct entry entry(const void *word, uint64_t val, unsigned flags)
{
    return (struct entry){.val = val, .addr = (uintptr_t)word, .flags = flags};
}

static long result(long ret)
{
    return ret == -1 ? -errno : ret;
}

static long wake(const void *addr, uint64_t mask, int nr, unsigned flags)
{
    return result(syscall(NR_WAKE, addr, mask, nr, flags));
}

static long wait_word(const void *addr, uint64_t val, uint64_t mask, unsigned flags,
                      const struct timespec *time, int clock)
{
    return result(syscall(NR_WAIT, addr, val, mask, flags, time, clock));
}

static long requeue(const struct entry *pair, unsigned flags, int nr, int move)
{
    return result(syscall(NR_REQUEUE, pair, flags, nr, move));
}

static long waitv(const struct entry *vec, unsigned nr, const struct timespec *time, int clock)
{
    return result(syscall(NR_WAITV, vec, nr, 0, time, clock));
}

static const char *error_name(long ret)
{
    switch (-ret) {
    case EINVAL: return "EINVAL";
    case EFAULT: return "EFAULT";
    case EAGAIN: return "EAGAIN";
    case ETIMEDOUT: return "ETIMEDOUT";
    case EINTR: return "EINTR";
    case ENOSYS: return "ENOSYS";
    default: return NULL;
    }
}

static void check(const char *label, long ret, long expected)
{
    const char *name = error_name(ret);
    if (name)
        printf("%s = %s\n", label, name);
    else
        printf("%s = %ld\n", label, ret);
    if (ret != expected) {
        fprintf(stderr, "%s expected %ld\n", label, expected);
        exit(1);
    }
}

static void validation(void)
{
    uint32_t words[2] = {0};
    unsigned char *base = (void *)words;
    struct timespec past = {0}, invalid = {.tv_nsec = -1};
    struct entry pair[] = {entry(words, 1, PRIVATE_U32), entry(words + 1, 0, PRIVATE_U32)};
    unsigned bad = PRIVATE_U32 | UNKNOWN;
    check("wake unknown flags", wake(words, 1, 0, bad), -EINVAL);
    check("wait unknown flags before timeout", wait_word(words, 1, 1, bad, BAD_PTR, CLOCK_REALTIME), -EINVAL);
    pair[0].flags = bad;
    check("requeue unknown entry flags", requeue(pair, 0, 0, 0), -EINVAL);
    check("waitv unknown entry flags", waitv(pair, 1, NULL, BAD_CLOCK), -EINVAL);
    for (int offset = 1; offset <= 2; offset++) {
        printf("alignment +%d\n", offset);
        void *addr = base + offset;
        pair[0] = entry(addr, 1, PRIVATE_U32);
        check("wake unaligned", wake(addr, 1, 0, PRIVATE_U32), -EINVAL);
        check("wait unaligned", wait_word(addr, 1, 1, PRIVATE_U32, NULL, BAD_CLOCK), -EINVAL);
        check("requeue unaligned", requeue(pair, 0, 0, 0), -EINVAL);
        check("waitv unaligned", waitv(pair, 1, NULL, BAD_CLOCK), -EINVAL);
    }
    check("wake zero mask", wake(words, 0, 1, PRIVATE_U32), -EINVAL);
    check("wake wide mask", wake(words, TOO_WIDE, 1, PRIVATE_U32), -EINVAL);
    check("wake NULL private", wake(NULL, 1, 1, PRIVATE_U32), 0);
    check("wake NULL shared", wake(NULL, 1, 1, U32), -EFAULT);
    check("wait zero mask", wait_word(words, 1, 0, PRIVATE_U32, NULL, BAD_CLOCK), -EINVAL);
    check("wait wide value before timeout", wait_word(words, TOO_WIDE, 1, PRIVATE_U32, BAD_PTR, CLOCK_REALTIME), -EINVAL);
    check("wait wide mask before timeout", wait_word(words, 1, TOO_WIDE, PRIVATE_U32, BAD_PTR, CLOCK_REALTIME), -EINVAL);
    check("wait clock before timeout", wait_word(words, 1, 1, PRIVATE_U32, BAD_PTR, BAD_CLOCK), -EINVAL);
    check("wait timeout before zero mask", wait_word(words, 1, 0, PRIVATE_U32, BAD_PTR, CLOCK_MONOTONIC), -EFAULT);
    check("wait timeout before alignment", wait_word(base + 1, 1, 1, PRIVATE_U32, BAD_PTR, CLOCK_MONOTONIC), -EFAULT);
    check("wait invalid timespec", wait_word(words, 0, 1, PRIVATE_U32, &invalid, CLOCK_REALTIME), -EINVAL);
    check("wait NULL timeout ignores clock", wait_word(words, 1, 1, PRIVATE_U32, NULL, BAD_CLOCK), -EAGAIN);
    check("wait mismatch before expiry", wait_word(words, 1, 1, PRIVATE_U32, &past, CLOCK_MONOTONIC), -EAGAIN);
    check("wait expired monotonic", wait_word(words, 0, 1, PRIVATE_U32, &past, CLOCK_MONOTONIC), -ETIMEDOUT);
    check("wait expired realtime", wait_word(words, 0, 1, PRIVATE_U32, &past, CLOCK_REALTIME), -ETIMEDOUT);

    check("requeue flags before pointer", requeue(BAD_PTR, UNKNOWN, 0, 0), -EINVAL);
    check("requeue NULL vector", requeue(NULL, 0, 0, 0), -EINVAL);
    check("requeue bad vector before count", requeue(BAD_PTR, 0, -1, 0), -EFAULT);
    pair[0] = entry(words, 0, PRIVATE_U32);
    check("requeue negative wake count", requeue(pair, 0, -1, 0), -EINVAL);
    check("requeue negative move count", requeue(pair, 0, 0, -1), -EINVAL);
    pair[1].reserved = 1;
    check("requeue reserved field", requeue(pair, 0, 0, 0), -EINVAL);
    pair[1] = entry(words + 1, TOO_WIDE, PRIVATE_U32);
    check("requeue wide destination value", requeue(pair, 0, 0, 0), -EINVAL);
    pair[1] = entry(words + 1, 1, U32);
    check("requeue mixed keys", requeue(pair, 0, 0, 0), -EINVAL);
    pair[1].flags = PRIVATE_U32;
    check("requeue ignores destination value", requeue(pair, 0, 0, 0), 0);
    pair[0].val = TOO_WIDE;
    check("requeue wide source value", requeue(pair, 0, 0, 0), -EINVAL);
    check("waitv wide value", waitv(pair, 1, NULL, BAD_CLOCK), -EINVAL);
    pair[0].val = 1;
    check("requeue compares with zero counts", requeue(pair, 0, 0, 0), -EAGAIN);
    check("waitv mismatch before expiry", waitv(pair, 1, &past, CLOCK_MONOTONIC), -EAGAIN);
    pair[0].val = 0;
    check("waitv expired", waitv(pair, 1, &past, CLOCK_MONOTONIC), -ETIMEDOUT);
    pair[0] = entry(NULL, 0, U32);
    pair[1].val = TOO_WIDE;
    check("waitv validates vector before resolving keys", waitv(pair, 2, NULL, BAD_CLOCK), -EINVAL);
}

enum wait_api { CLASSIC, SINGLE, VECTOR };
struct waiter {
    pthread_t thread;
    uint32_t *addr;
    unsigned mask, flags;
    enum wait_api api;
    long ret;
};

static void *wait_thread(void *arg)
{
    struct waiter *w = arg;
    struct timespec time;
    if (clock_gettime(CLOCK_MONOTONIC, &time))
        abort();
    time.tv_sec += WAIT_SECONDS;
    if (w->api == CLASSIC)
        w->ret = result(syscall(SYS_futex, w->addr, WAIT_BITSET | (w->flags & PRIVATE),
                                0, &time, NULL, w->mask));
    else if (w->api == SINGLE)
        w->ret = wait_word(w->addr, 0, w->mask, w->flags, &time, CLOCK_MONOTONIC);
    else {
        uint32_t other = 0;
        struct entry vec[] = {entry(&other, 0, w->flags), entry(w->addr, 0, w->flags)};
        w->ret = waitv(vec, 2, &time, CLOCK_MONOTONIC);
    }
    return NULL;
}

/* A successful classic compare-requeue proves that the waiter is on the requested key.
 * It can also move an individual waiter to a common queue to establish a known FIFO order. */
static void queued_on(uint32_t *from, uint32_t *to, unsigned flags)
{
    for (int i = 0; i < RETRIES; i++) {
        long n = result(syscall(SYS_futex, from, CMP_REQUEUE | (flags & PRIVATE), 0, 1, to, 0));
        if (n == 1)
            return;
        if (n != 0)
            check("synchronizing queued waiter", n, 1);
        usleep(1000);
    }
    check("timed out synchronizing queued waiter", 0, 1);
}

static void start(struct waiter *w, enum wait_api api, uint32_t *addr, uint32_t *queue,
                  unsigned flags, unsigned mask)
{
    *w = (struct waiter){.api = api, .addr = addr, .flags = flags, .mask = mask};
    if (pthread_create(&w->thread, NULL, wait_thread, w))
        abort();
    queued_on(addr, queue, flags);
}

static void finish(struct waiter *w, const char *label, long expected)
{
    if (pthread_join(w->thread, NULL))
        abort();
    check(label, w->ret, expected);
}

static void wake_counts(void)
{
    uint32_t words[3] = {0}, queue = 0;
    struct waiter w[3];
    for (int i = 0; i < 3; i++)
        start(&w[i], CLASSIC, &words[i], &queue, PRIVATE_U32, 2);
    check("wake zero with three waiters", wake(&queue, 2, 0, PRIVATE_U32), 0);
    check("wake wrong key", wake(&queue, 2, 2, U32), 0);
    check("wake bitset miss", wake(&queue, 1, 2, PRIVATE_U32), 0);
    check("wake negative with three waiters", wake(&queue, 2, -1, PRIVATE_U32), 1);
    check("wake two with two waiters", wake(&queue, 2, 2, PRIVATE_U32), 2);
    for (int i = 0; i < 3; i++)
        finish(&w[i], "classic wait after futex2 wake", 0);
}

static void requeue_waiters(uint32_t *rw, uint32_t *alias, unsigned flags)
{
    struct waiter first, second;
    struct entry pair[] = {entry(alias, 0, flags), entry(alias, 1, flags)};
    start(&first, VECTOR, rw, rw, flags, UINT32_MAX);
    start(&second, SINGLE, rw + 2, rw, flags, 2);
    check("same-address requeue", requeue(pair, 0, 0, 2), 2);
    pair[1].addr = (uintptr_t)(alias + 1);
    check("wake one and move one", requeue(pair, 0, 1, 1), 2);
    finish(&first, "waitv index after requeue wake", 1);
    check("moved waiter absent at source", wake(alias, 2, 1, flags), 0);
    check("moved waiter retains bitset", wake(alias + 1, 1, 1, flags), 0);
    check("classic wake at destination", result(syscall(SYS_futex, rw + 1,
          WAKE_BITSET | (flags & PRIVATE), 1, NULL, NULL, 2)), 1);
    finish(&second, "futex2 wait after classic wake", 0);
}

static atomic_int handled;
static void handler(int sig)
{
    (void)sig;
    atomic_store(&handled, 1);
}

static void signal_wait(int restart)
{
    uint32_t word = 0;
    struct waiter w;
    struct sigaction sa = {.sa_handler = handler, .sa_flags = restart ? SA_RESTART : 0};
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, NULL))
        abort();
    atomic_store(&handled, 0);
    start(&w, SINGLE, &word, &word, PRIVATE_U32, 1);
    if (pthread_kill(w.thread, SIGUSR1))
        abort();
    if (restart) {
        for (int i = 0; i < RETRIES && !atomic_load(&handled); i++)
            usleep(1000);
        check("restart handler ran", atomic_load(&handled), 1);
        queued_on(&word, &word, PRIVATE_U32);
        check("wake restarted timed wait", wake(&word, 1, 1, PRIVATE_U32), 1);
    }
    finish(&w, restart ? "timed wait SA_RESTART" : "timed wait interrupted", restart ? 0 : -EINTR);
}

int main(void)
{
    setbuf(stdout, NULL);
    validation();
    wake_counts();
    uint32_t words[3] = {0};
    puts("private requeue and waitv");
    requeue_waiters(words, words, PRIVATE_U32);
    puts("shared memfd requeue through read-only alias");
    long size = sysconf(_SC_PAGESIZE);
    int fd = memfd_create("futex2", 0);
    if (fd < 0 || ftruncate(fd, size))
        abort();
    uint32_t *rw = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    uint32_t *ro = mmap(NULL, size, PROT_READ, MAP_SHARED, fd, 0);
    if (rw == MAP_FAILED || ro == MAP_FAILED)
        abort();
    *rw = 0;
    requeue_waiters(rw, ro, U32);
    munmap(ro, size);
    munmap(rw, size);
    close(fd);
    signal_wait(0);
    signal_wait(1);
    return 0;
}
C
gcc -O2 -Wall -Wextra -Werror -pthread futex2-612.c -o futex2-612
./futex2-612
