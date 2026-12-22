# docker-run-options: --privileged
# Linux 6.12 procfs and per-mm state, including mapped root in a child IPC namespace.
set -eu
cd /tmp
cat > p2.c <<'C'
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(x) do { if (!(x)) { fprintf(stderr, "line %d: %s (errno %d)\n", __LINE__, #x, errno); exit(1); } } while (0)
#define FAILS(x, err) CHECK((x) == -1 && errno == (err))
enum { PAGE = 4096, SET_MERGE = 67, GET_MERGE = 68, GET_REG = 512 };
static void wait_ok(pid_t pid) {
    int st;
    CHECK(pid > 0 && waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

static void scan_pages(void) {
    char *p = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED);
    p[0] = p[2*PAGE] = p[3*PAGE] = 1;
    CHECK(munmap(p + PAGE, PAGE) == 0 && mprotect(p + 2*PAGE, PAGE, PROT_NONE) == 0);
    uint64_t a = (uintptr_t)p, regions[4][3] = {0};
    uint64_t scan[12] = {96, 0, a, a + 4*PAGE - 1, 0, (uintptr_t)regions, 4, 0, 0, 0, 0, 2};
    int fd = open("/proc/self/pagemap", O_RDONLY);
    CHECK(fd >= 0);
    CHECK(ioctl(fd, 0xc0606610, scan) == 2 && scan[4] == a + 4*PAGE);
    CHECK(regions[0][0] == a && regions[0][1] == a + PAGE && regions[0][2] == 2);
    CHECK(regions[1][0] == a + 2*PAGE && regions[1][1] == a + 4*PAGE && regions[1][2] == 2);
    scan[6] = 1;
    CHECK(ioctl(fd, 0xc0606610, scan) == 1 && scan[4] == a + 2*PAGE);
    scan[1] = 1;
    CHECK(ioctl(fd, 0xc0606610, scan) == 0 && scan[4] == a + 4*PAGE);
    scan[1] = 2;
    FAILS(ioctl(fd, 0xc0606610, scan), EPERM);
    scan[2] = a + PAGE;
    scan[3] = a + 2*PAGE;
    CHECK(ioctl(fd, 0xc0606610, scan) == 0 && scan[4] == scan[3]);
    close(fd);
}

static void check_field(const char *path, const char *key) {
    FILE *fp = fopen(path, "r");
    CHECK(fp);
    char line[256];
    unsigned long value;
    while (fgets(line, sizeof line, fp))
        if (!strncmp(line, key, strlen(key)) && sscanf(line + strlen(key), "%lu", &value) == 1) {
            fclose(fp);
            return;
        }
    CHECK(0);
}

static int merge_flag(const void *addr) {
    FILE *fp = fopen("/proc/self/smaps", "r");
    CHECK(fp);
    char line[512];
    int in = 0;
    while (fgets(line, sizeof line, fp)) {
        unsigned long lo, hi;
        if (sscanf(line, "%lx-%lx", &lo, &hi) == 2) in = lo <= (uintptr_t)addr && (uintptr_t)addr < hi;
        if (in && !strncmp(line, "VmFlags:", 8)) {
            fclose(fp);
            for (char *p = strtok(line + 8, " \t\n"); p; p = strtok(NULL, " \t\n"))
                if (!strcmp(p, "mg")) return 1;
            return 0;
        }
    }
    CHECK(0);
    return 0;
}

static void proc_mm(void) {
    char *p = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED && !merge_flag(p));
    CHECK(prctl(GET_MERGE, 0L, 0L, 0L, 0L) == 0);
    CHECK(prctl(SET_MERGE, 7L, 0L, 0L, 0L) == 0 && merge_flag(p));
    pid_t pid = fork();
    if (!pid) {
        CHECK(prctl(GET_MERGE, 0L, 0L, 0L, 0L) == 1 && merge_flag(p));
        execl("/tmp/p2", "p2", "exec", NULL);
        _exit(1);
    }
    wait_ok(pid);
    CHECK(prctl(SET_MERGE, 0L, 0L, 0L, 0L) == 0 && !merge_flag(p));
    CHECK(syscall(SYS_membarrier, 0, 0, 0) & GET_REG);
    CHECK(syscall(SYS_membarrier, GET_REG, 0, 0) == 0);
    CHECK(syscall(SYS_membarrier, 16, 0, 0) == 0);
    CHECK(syscall(SYS_membarrier, GET_REG, 0, 0) == 16);
    FAILS(syscall(SYS_membarrier, GET_REG, 1, 0), EINVAL);
    check_field("/proc/meminfo", "Zswap:");
    check_field("/proc/meminfo", "Zswapped:");
    check_field("/proc/meminfo", "SecPageTables:");
    check_field("/proc/self/smaps", "KSM:");
    check_field("/proc/self/smaps_rollup", "KSM:");
    CHECK(syscall(SYS_sched_get_priority_min, 7) == 0 && syscall(SYS_sched_get_priority_max, 7) == 0);
    struct sched_param param = {0};
    // Kernels built with sched_ext may accept the policy even without a loaded BPF scheduler.
    if (syscall(SYS_sched_setscheduler, 0, 7, &param) == 0) {
        CHECK(syscall(SYS_sched_getscheduler, 0) == 7);
        CHECK(syscall(SYS_sched_setscheduler, 0, 0, &param) == 0);
    } else CHECK(errno == EINVAL);
}

static void ipc_files(unsigned owner, int writable) {
    const char *paths[] = {"/proc/sys/kernel/shmmax", "/proc/sys/fs/mqueue/queues_max"};
    for (unsigned i = 0; i < 2; i++) {
        struct stat st;
        CHECK(stat(paths[i], &st) == 0 && st.st_uid == owner && st.st_gid == owner);
        int fd = open(paths[i], O_WRONLY);
        if (writable) { CHECK(fd >= 0); close(fd); }
        else CHECK(fd == -1 && errno == EACCES);
    }
}

static void capabilities(unsigned effective) {
    struct { unsigned version; int pid; } hdr = {0x20080522, 0};
    struct { unsigned eff, perm, inh; } data[2] = {{effective, effective, 0}, {0}};
    CHECK(syscall(SYS_capset, &hdr, data) == 0);
}

static void ipc_child(int sock, int newipc) {
    CHECK(unshare(CLONE_NEWUSER | (newipc ? CLONE_NEWIPC : 0)) == 0);
    char token = 'x';
    CHECK(write(sock, &token, 1) == 1 && read(sock, &token, 1) == 1);
    CHECK(setresgid(0, 0, 0) == 0 && setresuid(0, 0, 0) == 0);
    ipc_files(newipc ? 0 : 65534, newipc);
    if (newipc) {
        pid_t child = fork();
        if (!child) {
            CHECK(seteuid(1) == 0);
            capabilities(1U << 24); // CAP_SYS_RESOURCE
            ipc_files(0, 0);
            _exit(0);
        }
        wait_ok(child);
        capabilities(0);
        ipc_files(0, 1);
    }
    _exit(0);
}

static void ipc_namespace(int newipc) {
    int pair[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
    pid_t child = fork();
    if (!child) { close(pair[0]); ipc_child(pair[1], newipc); }
    CHECK(child > 0);
    close(pair[1]);
    char token, path[80];
    CHECK(read(pair[0], &token, 1) == 1);
    const char *maps[] = {"uid_map", "gid_map"};
    for (unsigned i = 0; i < 2; i++) {
        snprintf(path, sizeof path, "/proc/%d/%s", child, maps[i]);
        int fd = open(path, O_WRONLY);
        CHECK(fd >= 0 && write(fd, "0 1000 2\n", 9) == 9);
        close(fd);
    }
    if (newipc) {
        pid_t observer = fork();
        if (!observer) {
            snprintf(path, sizeof path, "/proc/%d/ns/ipc", child);
            int fd = open(path, O_RDONLY);
            CHECK(fd >= 0 && setns(fd, CLONE_NEWIPC) == 0);
            ipc_files(1000, 0);
            _exit(0);
        }
        wait_ok(observer);
    }
    CHECK(write(pair[0], &token, 1) == 1);
    wait_ok(child);
    close(pair[0]);
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "exec")) {
        CHECK(prctl(GET_MERGE, 0L, 0L, 0L, 0L) == 1);
        return 0;
    }
    scan_pages();
    proc_mm();
    ipc_files(0, 1);
    ipc_namespace(0);
    ipc_namespace(1);
    puts("pagemap, process controls, memory counters, scheduling and IPC permissions passed");
}
C
gcc -Wall -Wextra -O2 -o p2 p2.c
./p2
