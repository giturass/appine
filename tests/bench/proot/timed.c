// Warm-session command timer for benchmark comparison.
// Runs <cmd...> <warmup> times, then <runs> times, measuring each run with CLOCK_MONOTONIC
// and verifying stdout is identical across runs via FNV-1a 64-bit hash.
//
// Usage: timed <warmup> <runs> <cmd> [args...]
#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static double now_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(1);
    }
    return ts.tv_sec * 1e3 + ts.tv_nsec / 1e6;
}

static uint64_t fnv1a_update(uint64_t h, const unsigned char *buf, size_t n) {
    for (size_t i = 0; i < n; i++) {
        h ^= buf[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static double run_once(char **argv, uint64_t *hash_out) {
    int pfd[2];
    if (pipe(pfd) != 0) {
        perror("pipe");
        exit(1);
    }
    double t0 = now_ms();
    pid_t pid = fork();
    if (pid < 0) {
        perror("fork");
        exit(1);
    }
    if (pid == 0) {
        close(pfd[0]);
        dup2(pfd[1], STDOUT_FILENO);
        close(pfd[1]);
        execvp(argv[0], argv);
        perror(argv[0]);
        _exit(127);
    }
    close(pfd[1]);
    uint64_t h = 14695981039346656037ULL;
    unsigned char buf[16384];
    for (;;) {
        ssize_t r = read(pfd[0], buf, sizeof buf);
        if (r > 0) {
            h = fnv1a_update(h, buf, (size_t)r);
        } else if (r == 0) {
            break;
        } else if (errno != EINTR) {
            perror("read");
            exit(1);
        }
    }
    close(pfd[0]);
    int status = 0;
    if (waitpid(pid, &status, 0) < 0) {
        perror("waitpid");
        exit(1);
    }
    double dt = now_ms() - t0;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "timed: command failed (status=%d)\n", status);
        exit(1);
    }
    *hash_out = h;
    return dt;
}

int main(int argc, char **argv) {
    if (argc < 4) {
        fprintf(stderr, "usage: timed <warmup> <runs> <cmd> [args...]\n");
        return 2;
    }
    int warmup = atoi(argv[1]);
    int runs = atoi(argv[2]);
    char **cmd = &argv[3];

    uint64_t expected = 0;
    for (int i = 0; i < warmup; i++) {
        uint64_t h = 0;
        (void)run_once(cmd, &h);
        if (i == 0) expected = h;
    }

    printf("times=");
    for (int i = 0; i < runs; i++) {
        uint64_t h = 0;
        double dt = run_once(cmd, &h);
        if (warmup == 0 && i == 0) expected = h;
        if (h != expected) {
            fprintf(stderr, "timed: stdout hash changed (%016llx vs %016llx)\n",
                    (unsigned long long)h, (unsigned long long)expected);
            return 1;
        }
        printf("%s%.3f", i ? "," : "", dt);
    }
    printf(" hash=%016llx\n", (unsigned long long)expected);
    return 0;
}
