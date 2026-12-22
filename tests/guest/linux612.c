/* Linux 6.12 ABI checks for vectored and AIO reads, epoll error ordering, FUSE device
 * cloning and loop block sizes. Run as root in the guest store. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/signalfd.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/timerfd.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

#define CHECK(cond, ...)                                                                           \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            printf("FAIL: ");                                                                      \
            printf(__VA_ARGS__);                                                                   \
            printf(" (errno %d)\n", errno);                                                        \
            exit(1);                                                                               \
        }                                                                                          \
    } while (0)

/* The kernel's struct iocb (linux/aio_abi.h), which musl does not provide */
struct iocb {
    uint64_t aio_data;
    uint32_t aio_key, aio_rw_flags;
    uint16_t aio_lio_opcode;
    int16_t aio_reqprio;
    uint32_t aio_fildes;
    uint64_t aio_buf, aio_nbytes;
    int64_t aio_offset;
    uint64_t aio_reserved2;
    uint32_t aio_flags, aio_resfd;
};
struct io_event {
    uint64_t data, obj;
    int64_t res, res2;
};
enum { IOCB_CMD_PREAD, IOCB_CMD_PWRITE, IOCB_CMD_PREADV = 7 };
#define FUSE_DEV_IOC_CLONE 0x8004e500
#define LOOP_SET_FD 0x4C00
#define LOOP_CLR_FD 0x4C01
#define LOOP_SET_BLOCK_SIZE 0x4C09
#define LOOP_CTL_REMOVE 0x4C81
#define LOOP_CTL_GET_FREE 0x4C82

static void ok(const char *name)
{
    printf("ok %s\n", name);
    fflush(stdout);
}

static void make_ready(int fd, int timer)
{
    if (timer) {
        struct itimerspec once = {.it_value = {0, 1}};
        CHECK(timerfd_settime(fd, 0, &once, NULL) == 0, "arm timerfd");
    } else {
        CHECK(raise(SIGUSR1) == 0, "queue SIGUSR1");
    }
    struct pollfd p = {.fd = fd, .events = POLLIN};
    CHECK(poll(&p, 1, 1000) == 1 && (p.revents & POLLIN), "wait for record");
}

static void aio_request(unsigned long ctx, int fd, int op, void *buf, size_t len, long expected)
{
    struct iocb c = {.aio_lio_opcode = op, .aio_fildes = fd,
                     .aio_buf = (uintptr_t)buf, .aio_nbytes = len};
    struct iocb *one[] = {&c};
    long n = syscall(SYS_io_submit, ctx, 1, one);
    if (op == IOCB_CMD_PWRITE) {
        CHECK(n == -1 && errno == EINVAL, "AIO write rejected at submission");
        return;
    }
    CHECK(n == 1, "submit AIO read");
    struct io_event e;
    struct timespec timeout = {1, 0};
    CHECK(syscall(SYS_io_getevents, ctx, 1, 1, &e, &timeout) == 1 && e.res == expected,
          "AIO read completion, expected %ld", expected);
}

static void record_reads(void)
{
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    CHECK(sigprocmask(SIG_BLOCK, &mask, NULL) == 0, "block SIGUSR1");
    int timer = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    int sig = signalfd(-1, &mask, SFD_NONBLOCK);
    CHECK(timer >= 0 && sig >= 0, "open record descriptors");
    unsigned long ctx = 0;
    CHECK(syscall(SYS_io_setup, 4, &ctx) == 0, "io_setup");
    for (int i = 0; i < 2; i++) {
        int fd = i == 0 ? timer : sig;
        union { uint64_t count; struct signalfd_siginfo info; } record = {0};
        size_t size = fd == timer ? sizeof record.count : sizeof record.info;
        size_t half = size / 2;
        struct iovec split[] = {{&record, half}, {(char *)&record + half, half - 1}};
        make_ready(fd, fd == timer);
        CHECK(readv(fd, split, 2) == -1 && errno == EINVAL, "short split record");
        split[1].iov_len++;
        CHECK(readv(fd, split, 2) == (ssize_t)size, "split record");
        CHECK(fd == timer ? record.count == 1 : record.info.ssi_signo == SIGUSR1, "record data");
        for (int vec = 0; vec < 2; vec++) {
            int op = vec ? IOCB_CMD_PREADV : IOCB_CMD_PREAD;
            void *buf = vec ? (void *)split : (void *)&record;
            size_t len = vec ? 2 : size;
            aio_request(ctx, fd, op, buf, len, -EAGAIN);
            make_ready(fd, fd == timer);
            aio_request(ctx, fd, op, buf, len, size);
        }
        aio_request(ctx, fd, IOCB_CMD_PWRITE, &record, size, 0);
        ok(fd == timer ? "timerfd readv and AIO" : "signalfd readv and AIO");
    }
    CHECK(syscall(SYS_io_destroy, ctx) == 0, "io_destroy");
    close(timer);
    close(sig);
}

static void epoll_wait_order(void)
{
    errno = 0;
    long r = syscall(SYS_epoll_pwait, 999, (void *)(1UL << 50), 1, 0, NULL, 8);
    CHECK(r == -1 && errno == EFAULT, "epoll_pwait with a bad buffer and a bad fd returned %ld", r);
    ok("epoll_wait with a bad buffer and a bad fd: EFAULT");
}

static void fuse_clone(void)
{
    int fd = open("/dev/fuse", O_RDWR);
    int other = open("/dev/fuse", O_RDWR);
    CHECK(fd >= 0 && other >= 0, "open /dev/fuse");
    uint32_t old = fd;
    CHECK(ioctl(other, FUSE_DEV_IOC_CLONE, &old) == -1 && errno == EINVAL,
          "FUSE_DEV_IOC_CLONE from an unattached /dev/fuse");
    ok("FUSE_DEV_IOC_CLONE from an unattached /dev/fuse: EINVAL");
    close(other);
    close(fd);
}

static void loop_block_size(void)
{
    int ctl = open("/dev/loop-control", O_RDWR);
    CHECK(ctl >= 0, "open /dev/loop-control");
    int n = ioctl(ctl, LOOP_CTL_GET_FREE);
    CHECK(n >= 0, "LOOP_CTL_GET_FREE");
    const char *node = "/tmp/linux612-loop", *backing = "/tmp/linux612-backing";
    unlink(node);
    CHECK(mknod(node, S_IFBLK | 0600, makedev(7, n)) == 0, "mknod");
    int file = open(backing, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(file >= 0 && ftruncate(file, 65536) == 0, "the backing file");
    int dev = open(node, O_RDWR);
    CHECK(dev >= 0, "open the loop device");
    CHECK(ioctl(dev, LOOP_SET_FD, file) == 0, "LOOP_SET_FD");
    CHECK(ioctl(dev, LOOP_SET_BLOCK_SIZE, 8192) == -1 && errno == EINVAL, "block size 8192");
    ok("a loop block size of 8192: EINVAL");
    CHECK(ioctl(dev, LOOP_SET_BLOCK_SIZE, 4096) == 0, "block size 4096");
    ok("a loop block size of 4096");
    CHECK(ioctl(dev, LOOP_CLR_FD, 0) == 0, "LOOP_CLR_FD");
    close(dev);
    close(file);
    /* Kernels after 6.1 unbind at the last close, a little later (EBUSY until then) */
    for (int i = 0; i < 100 && ioctl(ctl, LOOP_CTL_REMOVE, n) == -1 && errno == EBUSY; i++)
        usleep(20000);
    close(ctl);
    unlink(node);
    unlink(backing);
}

int main(void)
{
    record_reads();
    epoll_wait_order();
    fuse_clone();
    loop_block_size();
    printf("all ok\n");
    return 0;
}
