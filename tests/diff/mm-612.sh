# Exercise Linux 6.12 memory-management interfaces on arm64.
set -eu
cd /tmp
cat > mm-612.c <<'C'
#define _GNU_SOURCE
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/shm.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_mseal
#define SYS_mseal 462
#endif
#ifndef PR_SET_MDWE
#define PR_SET_MDWE 65
#define PR_GET_MDWE 66
#endif
#ifndef PR_MDWE_REFUSE_EXEC_GAIN
#define PR_MDWE_REFUSE_EXEC_GAIN 1
#endif
#ifndef PR_MDWE_NO_INHERIT
#define PR_MDWE_NO_INHERIT 2
#endif
#ifndef PR_GET_AUXV
#define PR_GET_AUXV 0x41555856
#endif
#ifndef MAP_DROPPABLE
#define MAP_DROPPABLE 0x08
#endif
#ifndef SHM_EXEC
#define SHM_EXEC 0100000
#endif
#ifndef MAP_FIXED_NOREPLACE
#define MAP_FIXED_NOREPLACE 0x100000
#endif

enum { PAGE = 4096, RW = PROT_READ | PROT_WRITE, RX = PROT_READ | PROT_EXEC };
#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "line %d: %s (errno %d)\n", __LINE__, #expr, errno); \
    exit(1); \
} } while (0)
#define FAILS(expr, err) CHECK((expr) == -1 && errno == (err))
#define FAILS_PTR(expr, err) CHECK((expr) == (void *)-1 && errno == (err))

static void wait_ok(pid_t child) {
    int status;
    CHECK(child > 0);
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

static long seal(void *addr, size_t len, unsigned flags) {
    return syscall(SYS_mseal, addr, len, flags);
}

static char *anonymous(size_t pages, int prot) {
    char *p = mmap(NULL, pages * PAGE, prot, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED);
    return p;
}

/* Select individual tokens: later native kernels can report additional VmFlags. */
static int vm_flag(const void *addr, const char *flag) {
    FILE *f = fopen("/proc/self/smaps", "r");
    CHECK(f);
    char line[1024];
    int in = 0, found = -1;
    while (fgets(line, sizeof line, f)) {
        unsigned long start, end;
        if (sscanf(line, "%lx-%lx", &start, &end) == 2) {
            in = start <= (uintptr_t)addr && (uintptr_t)addr < end;
        } else if (in && strncmp(line, "VmFlags:", 8) == 0) {
            found = 0;
            for (char *s = strtok(line + 8, " \t\n"); s; s = strtok(NULL, " \t\n"))
                if (strcmp(s, flag) == 0) found = 1;
            break;
        }
    }
    fclose(f);
    CHECK(found >= 0);
    return found;
}

static void sealing(void) {
    char *p = anonymous(3, RW);
    CHECK(munmap(p + PAGE, PAGE) == 0);
    FAILS(seal(p, 3 * PAGE, 0), ENOMEM);
    CHECK(mprotect(p, PAGE, PROT_READ) == 0);
    CHECK(mprotect(p + 2 * PAGE, PAGE, PROT_READ) == 0);
    CHECK(seal(p + PAGE, 0, 0) == 0);
    FAILS(seal(p + 1, 0, 0), EINVAL);
    FAILS(seal(p, PAGE, 1), EINVAL);

    CHECK(mmap(p + PAGE, PAGE, RW, MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == p + PAGE);
    CHECK(seal(p + 2 * PAGE, 1, 0) == 0);
    CHECK(seal(p + 2 * PAGE, PAGE, 0) == 0);
    CHECK(vm_flag(p + 2 * PAGE, "sl"));
    p[PAGE] = 'S';
    FAILS(munmap(p + PAGE, 2 * PAGE), EPERM);
    CHECK(p[PAGE] == 'S');
    FAILS_PTR(mmap(p + PAGE, 2 * PAGE, RW, MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0), EPERM);
    CHECK(p[PAGE] == 'S');
    FAILS_PTR(mmap(p + 2 * PAGE, PAGE, RW, MAP_FIXED_NOREPLACE | MAP_PRIVATE | MAP_ANONYMOUS, -1, 0), EEXIST);
    FAILS(mprotect(p + PAGE, 2 * PAGE, PROT_READ), EPERM);
    CHECK(!vm_flag(p + PAGE, "wr"));
    FAILS(mprotect(p + 2 * PAGE, PAGE, PROT_READ), EPERM);
    FAILS(madvise(p + 2 * PAGE, PAGE, MADV_DONTNEED), EPERM);
    FAILS_PTR(mremap(p + 2 * PAGE, PAGE, PAGE, MREMAP_MAYMOVE), EPERM);
    FAILS_PTR(mremap(p, PAGE, PAGE, MREMAP_MAYMOVE | MREMAP_FIXED, p + 2 * PAGE), EPERM);
    pid_t child = fork();
    if (child == 0) {
        FAILS(munmap(p + 2 * PAGE, PAGE), EPERM);
        _exit(0);
    }
    wait_ok(child);
}

static long mdwe_get(void) {
    return prctl(PR_GET_MDWE, 0L, 0L, 0L, 0L);
}

static long mdwe_set(int flags) {
    return prctl(PR_SET_MDWE, (long)flags, 0L, 0L, 0L);
}

static void mdwe_test(int flags) {
    const int inherited = flags & PR_MDWE_NO_INHERIT ? 0 : flags;
    CHECK(mdwe_get() == 0);
    FAILS(mdwe_set(PR_MDWE_NO_INHERIT), EINVAL);
    FAILS(mdwe_set(4), EINVAL);
    CHECK(mdwe_set(0) == 0 && mdwe_set(flags) == 0 && mdwe_set(flags) == 0);
    CHECK(mdwe_get() == flags);
    FAILS(mdwe_set(0), EPERM);
    FAILS(mdwe_set(flags ^ PR_MDWE_NO_INHERIT), EPERM);
    FAILS_PTR(mmap(NULL, PAGE, RW | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0), EACCES);
    char *p = anonymous(1, RX);
    CHECK(mprotect(p, PAGE, PROT_EXEC) == 0);
    FAILS(mprotect(p, PAGE, RW | PROT_EXEC), EACCES);
    CHECK(mprotect(p, PAGE, RW) == 0);
    FAILS(mprotect(p, PAGE, RX), EACCES);

    int id = shmget(IPC_PRIVATE, PAGE, IPC_CREAT | 0700);
    CHECK(id >= 0);
    FAILS_PTR(shmat(id, NULL, SHM_EXEC), EACCES);
    void *seg = shmat(id, NULL, SHM_EXEC | SHM_RDONLY);
    CHECK(seg != (void *)-1);
    CHECK(shmctl(id, IPC_RMID, NULL) == 0 && shmdt(seg) == 0);

    pid_t child = fork();
    if (child == 0) _exit(mdwe_get() != inherited);
    wait_ok(child);
    /* Exec the task that set MDWE so fork cannot mask NO_INHERIT at exec. */
    execl("/tmp/mm-612", "mm-612", inherited ? "inherit" : "clear", (char *)NULL);
    CHECK(0);
}

static void auxv(void) {
    uint64_t cached[256], copy[256];
    int fd = open("/proc/self/auxv", O_RDONLY);
    CHECK(fd >= 0);
    ssize_t n = read(fd, cached, sizeof cached);
    CHECK(n > 0 && n < (ssize_t)sizeof cached && n % (2 * sizeof(uint64_t)) == 0);
    CHECK(close(fd) == 0);
    long total = prctl(PR_GET_AUXV, 0L, 0L, 0L, 0L);
    CHECK(total >= n && total < (long)sizeof copy);
    memset(copy, 0xab, sizeof copy);
    CHECK(prctl(PR_GET_AUXV, copy, (long)sizeof copy, 0L, 0L) == total);
    CHECK(memcmp(copy, cached, n) == 0 && ((unsigned char *)copy)[total] == 0xab);
    unsigned long i = 0;
    while (i < (size_t)n / sizeof *copy && copy[i] != AT_PAGESZ) i += 2;
    CHECK(i < (size_t)n / sizeof *copy && copy[i + 1] == PAGE);
    memset(copy, 0xab, sizeof copy);
    CHECK(prctl(PR_GET_AUXV, copy, 7L, 0L, 0L) == total);
    CHECK(memcmp(copy, cached, 7) == 0 && ((unsigned char *)copy)[7] == 0xab);
    FAILS(prctl(PR_GET_AUXV, 1L, 1L, 0L, 0L), EFAULT);
    FAILS(prctl(PR_GET_AUXV, 0L, 0L, 1L, 0L), EINVAL);
}

static void droppable(void) {
    const int flags = MAP_DROPPABLE | MAP_ANONYMOUS;
    int rejected[] = { MAP_LOCKED, MAP_PRIVATE, MAP_SHARED, MAP_GROWSDOWN, MAP_HUGETLB };
    for (size_t i = 0; i < sizeof rejected / sizeof rejected[0]; ++i)
        FAILS_PTR(mmap(NULL, PAGE, RW, flags | rejected[i], -1, 0), EINVAL);
    int fd = open("/tmp/mm-612", O_RDONLY);
    CHECK(fd >= 0);
    FAILS_PTR(mmap(NULL, PAGE, PROT_READ, MAP_DROPPABLE, fd, 0), EINVAL);
    CHECK(close(fd) == 0);
    CHECK(mlockall(MCL_FUTURE) == 0);
    char *p = mmap(NULL, PAGE, RW, flags, -1, 0);
    CHECK(p != MAP_FAILED);
    CHECK(!vm_flag(p, "lo"));
    CHECK(munlockall() == 0 && mlock(p, PAGE) == 0);
    CHECK(!vm_flag(p, "lo") && !vm_flag(p, "ac") && vm_flag(p, "nr"));
    CHECK(vm_flag(p, "wf") && vm_flag(p, "dd") && vm_flag(p, "dp"));
    FAILS(madvise(p, PAGE, MADV_KEEPONFORK), EINVAL);
    FAILS(madvise(p, PAGE, MADV_DODUMP), EINVAL);
    *p = 'D';
    pid_t child = fork();
    if (child == 0) _exit(*p != 0 || !vm_flag(p, "dp"));
    wait_ok(child);
    CHECK(*p == 'D');
}

struct query {
    uint64_t size, flags, addr;
    uint64_t start, end, vma_flags, page_size, offset, inode;
    uint32_t major, minor, name_size, id_size;
    uint64_t name_addr, id_addr;
};
_Static_assert(sizeof(struct query) == 104, "procmap_query ABI");
#define MAPS_QUERY _IOWR('f', 17, struct query)
enum { READABLE = 1, WRITABLE = 2, EXECUTABLE = 4, SHARED = 8, NEXT = 16, FILE_BACKED = 32 };

static struct query query_at(const void *addr, uint64_t flags) {
    return (struct query){.size = sizeof(struct query), .flags = flags, .addr = (uintptr_t)addr};
}

static void procmap(void) {
    const char path[] = "/tmp/mm-612-map.dat";
    char name[128];
    char *p = anonymous(4, PROT_NONE);
    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
    CHECK(fd >= 0 && ftruncate(fd, 2 * PAGE) == 0);
    char *file = mmap(p + 2 * PAGE, PAGE, RW, MAP_SHARED | MAP_FIXED, fd, PAGE);
    CHECK(file == p + 2 * PAGE && close(fd) == 0);
    CHECK(mprotect(p + PAGE, PAGE, PROT_READ) == 0);
    CHECK(munmap(p, PAGE) == 0);

    int maps = open("/proc/self/maps", O_RDONLY);
    CHECK(maps >= 0);
    struct query q = query_at(p, 0);
    FAILS(ioctl(maps, MAPS_QUERY, &q), ENOENT);
    q.flags = NEXT;
    CHECK(ioctl(maps, MAPS_QUERY, &q) == 0);
    CHECK(q.start == (uintptr_t)(p + PAGE) && q.end == (uintptr_t)file);
    CHECK(q.page_size == PAGE && q.vma_flags == READABLE && q.inode == 0 && q.offset == 0);
    q = query_at(p + PAGE, FILE_BACKED);
    FAILS(ioctl(maps, MAPS_QUERY, &q), ENOENT);
    q.flags |= NEXT | READABLE | WRITABLE | SHARED;
    q.name_addr = (uintptr_t)name;
    q.name_size = sizeof name;
    CHECK(ioctl(maps, MAPS_QUERY, &q) == 0);
    CHECK(q.start == (uintptr_t)file && q.end == q.start + PAGE);
    CHECK(q.offset == PAGE && q.inode != 0 && q.vma_flags == (READABLE | WRITABLE | SHARED));
    CHECK(q.name_size == sizeof path && memcmp(name, path, sizeof path) == 0);
    q = query_at(file, EXECUTABLE);
    FAILS(ioctl(maps, MAPS_QUERY, &q), ENOENT);

    q = query_at(&q, 0);
    q.name_addr = (uintptr_t)name;
    q.name_size = 1;
    FAILS(ioctl(maps, MAPS_QUERY, &q), ENAMETOOLONG);
    q.name_size = sizeof name;
    CHECK(ioctl(maps, MAPS_QUERY, &q) == 0);
    CHECK(q.name_size == sizeof "[stack]" && memcmp(name, "[stack]", sizeof "[stack]") == 0);
    q.name_addr = 1;
    FAILS(ioctl(maps, MAPS_QUERY, &q), EFAULT);
    q = query_at(file, UINT64_C(1) << 63);
    FAILS(ioctl(maps, MAPS_QUERY, &q), EINVAL);
    q = query_at(file, 0);
    struct { struct query q; uint64_t extra; } ext = {q, 1};
    ext.q.size = sizeof ext;
    FAILS(ioctl(maps, MAPS_QUERY, &ext), E2BIG);
    ext.extra = 0;
    CHECK(ioctl(maps, MAPS_QUERY, &ext) == 0 && ext.q.start == (uintptr_t)file);
    q.size = 23;
    FAILS(ioctl(maps, MAPS_QUERY, &q), EINVAL);

    /* The linker emits the same build ID on every run; query its offset-zero mapping. */
    fd = open("/tmp/mm-612", O_RDONLY);
    CHECK(fd >= 0);
    void *header = mmap(NULL, PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
    CHECK(header != MAP_FAILED && close(fd) == 0);
    static const unsigned char expected[] = {0x31, 0x41, 0x59, 0x26, 0x53, 0x58, 0x97, 0x93};
    unsigned char id[sizeof expected];
    q = query_at(header, FILE_BACKED);
    q.id_addr = (uintptr_t)id;
    q.id_size = 1;
    FAILS(ioctl(maps, MAPS_QUERY, &q), ENAMETOOLONG);
    q.id_size = sizeof id;
    CHECK(ioctl(maps, MAPS_QUERY, &q) == 0);
    CHECK(q.id_size == sizeof id && memcmp(id, expected, sizeof id) == 0);
    CHECK(close(maps) == 0);

    fd = open("/proc/self/smaps", O_RDONLY);
    CHECK(fd >= 0);
    FAILS(ioctl(fd, MAPS_QUERY, &q), ENOTTY);
    CHECK(close(fd) == 0);

    int done[2];
    CHECK(pipe(done) == 0);
    pid_t child = fork();
    if (child == 0) {
        close(done[1]);
        char byte;
        _exit(read(done[0], &byte, 1) != 0);
    }
    CHECK(child > 0 && close(done[0]) == 0);
    char proc[64];
    snprintf(proc, sizeof proc, "/proc/%d/maps", (int)child);
    fd = open(proc, O_RDONLY);
    CHECK(fd >= 0 && close(done[1]) == 0);
    wait_ok(child);
    q = query_at(p + PAGE, 0);
    FAILS(ioctl(fd, MAPS_QUERY, &q), ESRCH);
    CHECK(close(fd) == 0);
}

int main(int argc, char **argv) {
    if (argc == 2) {
        int inherited = strcmp(argv[1], "inherit") == 0 ? PR_MDWE_REFUSE_EXEC_GAIN : 0;
        CHECK(mdwe_get() == inherited);
        return 0;
    }
    sealing();
    puts("mseal ok");
    auxv();
    puts("auxv ok");
    droppable();
    puts("droppable ok");
    procmap();
    puts("procmap ok");
    int masks[] = {PR_MDWE_REFUSE_EXEC_GAIN, PR_MDWE_REFUSE_EXEC_GAIN | PR_MDWE_NO_INHERIT};
    for (size_t i = 0; i < sizeof masks / sizeof masks[0]; i++) {
        pid_t child = fork();
        if (child == 0) mdwe_test(masks[i]);
        wait_ok(child);
    }
    puts("mdwe ok");
    return 0;
}
C
gcc -std=c11 -Wall -Wextra -Werror -O1 -Wl,--build-id=0x3141592653589793 -o mm-612 mm-612.c
./mm-612
