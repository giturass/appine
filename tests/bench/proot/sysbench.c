// Syscall and process-spawning microbenchmarks for Native vs Appine vs PRoot comparison.
// Statically linked with musl-gcc so the exact same binary runs in all environments.
//
// Usage:
//   sysbench getpid <n>
//   sysbench clock <n>
//   sysbench stat <n> <path>
//   sysbench open_close <n> <path>
//   sysbench pipe_rw <n>
//   sysbench spawn <n>
//   sysbench fork_cow <n> <mb>
#define _GNU_SOURCE
#include <fcntl.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

static double now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(1);
    }
    return ts.tv_sec * 1e3 + ts.tv_nsec / 1e6;
}

static void bench_getpid(long n) {
    uint64_t acc = 0;
    double t0 = now_ms();
    for (long i = 0; i < n; i++) {
        long pid = syscall(SYS_getpid);
        acc += (uint64_t)(pid > 0 ? 1 : 0);
    }
    double dt = now_ms() - t0;
    printf("ms=%.3f hash=%llu\n", dt, (unsigned long long)acc);
}

static void bench_clock(long n) {
    struct timespec ts;
    uint64_t acc = 0;
    double t0 = now_ms();
    for (long i = 0; i < n; i++) {
        if (syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &ts) != 0) {
            perror("SYS_clock_gettime");
            exit(1);
        }
        acc += (uint64_t)(ts.tv_sec >= 0 ? 1 : 0);
    }
    double dt = now_ms() - t0;
    printf("ms=%.3f hash=%llu\n", dt, (unsigned long long)acc);
}

static void bench_stat(long n, const char *path) {
    struct stat st;
    uint64_t acc = 0;
    double t0 = now_ms();
    for (long i = 0; i < n; i++) {
        if (fstatat(AT_FDCWD, path, &st, 0) != 0) {
            perror(path);
            exit(1);
        }
        acc += (uint64_t)st.st_size;
    }
    double dt = now_ms() - t0;
    printf("ms=%.3f hash=%llu\n", dt, (unsigned long long)acc);
}

static void bench_open_close(long n, const char *path) {
    uint64_t acc = 0;
    double t0 = now_ms();
    for (long i = 0; i < n; i++) {
        int fd = openat(AT_FDCWD, path, O_RDONLY);
        if (fd < 0) {
            perror(path);
            exit(1);
        }
        acc += (uint64_t)(fd >= 0 ? 1 : 0);
        if (close(fd) != 0) {
            perror("close");
            exit(1);
        }
    }
    double dt = now_ms() - t0;
    printf("ms=%.3f hash=%llu\n", dt, (unsigned long long)acc);
}

static void bench_pipe_rw(long n) {
    int fds[2];
    if (pipe(fds) != 0) {
        perror("pipe");
        exit(1);
    }
    unsigned char wbuf[64], rbuf[64];
    for (int i = 0; i < 64; i++) wbuf[i] = (unsigned char)(i * 3 + 1);
    uint64_t acc = 0;
    double t0 = now_ms();
    for (long i = 0; i < n; i++) {
        if (write(fds[1], wbuf, sizeof wbuf) != sizeof wbuf) {
            perror("write");
            exit(1);
        }
        if (read(fds[0], rbuf, sizeof rbuf) != sizeof rbuf) {
            perror("read");
            exit(1);
        }
        acc += rbuf[i & 63];
    }
    double dt = now_ms() - t0;
    close(fds[0]);
    close(fds[1]);
    printf("ms=%.3f hash=%llu\n", dt, (unsigned long long)acc);
}

static void bench_spawn(long n) {
    char *argv[] = {"/bin/true", NULL};
    uint64_t acc = 0;
    double t0 = now_ms();
    for (long i = 0; i < n; i++) {
        pid_t pid = 0;
        int rc = posix_spawn(&pid, "/bin/true", NULL, NULL, argv, environ);
        if (rc != 0) {
            fprintf(stderr, "posix_spawn: %s\n", strerror(rc));
            exit(1);
        }
        int status = 0;
        if (waitpid(pid, &status, 0) < 0 || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            fprintf(stderr, "waitpid failed (status=%d)\n", status);
            exit(1);
        }
        acc++;
    }
    double dt = now_ms() - t0;
    printf("ms=%.3f hash=%llu\n", dt, (unsigned long long)acc);
}

static void bench_fork_cow(long n, long mb) {
    size_t len = (size_t)mb * 1024 * 1024;
    unsigned char *buf = malloc(len);
    if (!buf) {
        perror("malloc");
        exit(1);
    }
    for (size_t off = 0; off < len; off += 4096) {
        buf[off] = (unsigned char)(off >> 12);
    }
    uint64_t acc = 0;
    double t0 = now_ms();
    for (long i = 0; i < n; i++) {
        pid_t pid = fork();
        if (pid < 0) {
            perror("fork");
            exit(1);
        }
        if (pid == 0) {
            // Touch one page in the child to trigger a single CoW fault.
            buf[0] ^= 1;
            _exit(0);
        }
        int status = 0;
        if (waitpid(pid, &status, 0) < 0 || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            fprintf(stderr, "waitpid failed\n");
            exit(1);
        }
        acc += buf[0];
    }
    double dt = now_ms() - t0;
    free(buf);
    printf("ms=%.3f hash=%llu\n", dt, (unsigned long long)acc);
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: sysbench <cmd> <n> [arg]\n");
        return 2;
    }
    const char *cmd = argv[1];
    long n = atol(argv[2]);
    if (strcmp(cmd, "getpid") == 0) {
        bench_getpid(n);
    } else if (strcmp(cmd, "clock") == 0) {
        bench_clock(n);
    } else if (strcmp(cmd, "stat") == 0 && argc >= 4) {
        bench_stat(n, argv[3]);
    } else if (strcmp(cmd, "open_close") == 0 && argc >= 4) {
        bench_open_close(n, argv[3]);
    } else if (strcmp(cmd, "pipe_rw") == 0) {
        bench_pipe_rw(n);
    } else if (strcmp(cmd, "spawn") == 0) {
        bench_spawn(n);
    } else if (strcmp(cmd, "fork_cow") == 0 && argc >= 4) {
        bench_fork_cow(n, atol(argv[3]));
    } else {
        fprintf(stderr, "unknown command: %s\n", cmd);
        return 2;
    }
    return 0;
}
