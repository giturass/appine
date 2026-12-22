# docker-run-options: --privileged
# Compare relationships between mounts, since IDs and the boot mount trees differ.
set -eu
work=$(mktemp -d /tmp/mount-612.XXXXXX)
trap 'rm -rf "$work"' EXIT
cd "$work"
cat > mount.c <<'C'
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

enum {
    nr_move_mount = 429, nr_fsopen, nr_fsconfig, nr_fsmount, nr_fspick,
    nr_statmount = 457, nr_listmount,
    cmd_string = 1, cmd_create = 6, cmd_reconfigure, cmd_create_excl,
    empty_source = 4, set_group = 0x100, beneath = 0x200,
    attr_nosuid = 2, attr_nodev = 4, reverse = 1,
    handle_unique = 1, handle_fid = 0x200, tmpfs_magic = 0x01021994,
    statx_mount = 0x1000, statx_unique = 0x4000,
    sb_basic = 1, mnt_basic = 2, propagate_from = 4, mnt_root = 8,
    mnt_point = 16, fs_type = 32, ns_id = 64, mnt_options = 128,
};
#define NS_MOUNT_ID _IOR(0xb7, 5, uint64_t)
#define LSMT_ROOT_ID UINT64_MAX
#define CHECK(x) do { if (!(x)) { fprintf(stderr, "line %d: %s (errno %d)\n", __LINE__, #x, errno); exit(1); } } while (0)
#define FAILS(call, err) CHECK((call) == -1 && errno == (err))

struct request { uint32_t size, spare; uint64_t mount, param, ns; };
struct result {
    uint32_t size, opts;
    uint64_t mask;
    uint32_t major, minor;
    uint64_t magic;
    uint32_t sb_flags, type;
    uint64_t id, parent;
    uint32_t old_id, old_parent;
    uint64_t attrs, prop, peer, master, from;
    uint32_t root, point;
    uint64_t ns, spare[49];
    char strings[2048];
};
_Static_assert(__builtin_offsetof(struct result, strings) == 512, "statmount ABI");

static long list(uint64_t id, uint64_t cursor, uint64_t ns, uint64_t *ids, size_t count, int flags)
{
    struct request q = { sizeof q, 0, id, cursor, ns };
    return syscall(nr_listmount, &q, ids, count, flags);
}

static long query(uint64_t id, uint64_t mask, uint64_t ns, struct result *s, size_t size)
{
    struct request q = { sizeof q, 0, id, mask, ns };
    return syscall(nr_statmount, &q, s, size, 0);
}

static uint64_t mount_id(int fd, const char *path, unsigned mask)
{
    struct statx st;
    CHECK(syscall(SYS_statx, fd, path, AT_EMPTY_PATH, mask, &st) == 0);
    CHECK((st.stx_mask & (statx_mount | statx_unique)) == (mask & statx_unique ? statx_unique : statx_mount));
    return st.stx_mnt_id;
}

static void handles(const char *path, uint64_t unique, uint32_t legacy)
{
    struct { unsigned bytes; int type; char handle[128]; } handle;
    for (int fid = 0; fid <= handle_fid; fid += handle_fid) {
        uint64_t mount = UINT64_MAX;
        handle.bytes = sizeof handle.handle;
        CHECK(syscall(SYS_name_to_handle_at, AT_FDCWD, path, &handle, &mount, handle_unique | fid) == 0);
        CHECK(mount == unique);
        mount = UINT64_MAX;
        handle.bytes = sizeof handle.handle;
        CHECK(syscall(SYS_name_to_handle_at, AT_FDCWD, path, &handle, &mount, fid) == 0);
        CHECK((uint32_t)mount == legacy && (mount >> 32) == UINT32_MAX);
    }
}

static int nsfd(const char *path, uint64_t *id)
{
    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0 && ioctl(fd, NS_MOUNT_ID, id) == 0);
    return fd;
}

int main(void)
{
    uint64_t old_ns, own_ns, ids[4];
    int old_fd = nsfd("/proc/self/ns/mnt", &old_ns);
    uint64_t old_root = mount_id(AT_FDCWD, "/", statx_unique);
    CHECK(unshare(CLONE_NEWNS) == 0);
    CHECK(mount(NULL, "/", NULL, MS_PRIVATE | MS_REC, NULL) == 0);
    int own_fd = nsfd("/proc/self/ns/mnt", &own_ns);
    CHECK(own_ns != old_ns);
    int pid_fd = open("/proc/self/ns/pid", O_RDONLY);
    CHECK(pid_fd >= 0);
    FAILS(ioctl(pid_fd, NS_MOUNT_ID, ids), EINVAL);
    struct result s = {0};
    CHECK(query(old_root, ns_id, old_ns, &s, sizeof s) == 0 && s.ns == old_ns);
    CHECK(list(LSMT_ROOT_ID, 0, old_ns, ids, 1, 0) == 1);

    CHECK(mkdir("base", 0700) == 0);
    CHECK(mount("tmpfs", "base", "tmpfs", 0, "size=1m") == 0);
    uint64_t base = mount_id(AT_FDCWD, "base", statx_unique | statx_mount);
    uint64_t legacy = mount_id(AT_FDCWD, "base", statx_mount);
    handles("base", base, (uint32_t)legacy);
    CHECK(mkdir("base/top", 0700) == 0 && mkdir("base/plain", 0700) == 0);
    CHECK(mount("tmpfs", "base/top", "tmpfs", 0, "size=1m") == 0);
    uint64_t top = mount_id(AT_FDCWD, "base/top", statx_unique);
    CHECK(top > base);
    CHECK(list(base, 0, own_ns, ids, 4, 0) == 1 && ids[0] == top);
    CHECK(list(LSMT_ROOT_ID, 0, 0, NULL, 0, 0) == 0);
    FAILS(query(LSMT_ROOT_ID, ns_id, 0, &s, sizeof s), ENOENT);
    FAILS(query(top, fs_type, 0, &s, sizeof s - sizeof s.strings), EOVERFLOW);

    int ctx = syscall(nr_fsopen, "tmpfs", 1);
    CHECK(ctx >= 0 && fcntl(ctx, F_GETFL) == O_RDWR && fcntl(ctx, F_GETFD) == FD_CLOEXEC);
    char buf[256];
    struct stat st;
    CHECK(fstat(ctx, &st) == 0 && st.st_mode == 0600);
    FAILS(read(ctx, buf, sizeof buf), ENODATA);
    FAILS(lseek(ctx, 0, SEEK_SET), ESPIPE);
    FAILS(syscall(nr_fsmount, ctx, 0, 0), EINVAL);
    CHECK(syscall(nr_fsconfig, ctx, cmd_string, "size", "2m", 0) == 0);
    CHECK(syscall(nr_fsconfig, ctx, cmd_create, NULL, NULL, 0) == 0);
    FAILS(syscall(nr_fsconfig, ctx, cmd_create, NULL, NULL, 0), EBUSY);
    int tree = syscall(nr_fsmount, ctx, 1, attr_nosuid | attr_nodev);
    CHECK(tree >= 0);
    FAILS(syscall(nr_fsmount, ctx, 0, 0), EBUSY);
    uint64_t under = mount_id(tree, "", statx_unique);
    CHECK(under > top);
    CHECK(close(openat(tree, "marker", O_CREAT | O_WRONLY, 0600)) == 0);
    FAILS(syscall(nr_move_mount, tree, "", AT_FDCWD, "base/plain", empty_source | beneath), EINVAL);
    FAILS(syscall(nr_move_mount, tree, "", AT_FDCWD, "/", empty_source | beneath), EINVAL);
    FAILS(syscall(nr_move_mount, tree, "", AT_FDCWD, "base/top", empty_source | beneath | set_group), EINVAL);
    CHECK(syscall(nr_move_mount, tree, "", AT_FDCWD, "base/top", empty_source | beneath) == 0);
    CHECK(mount_id(AT_FDCWD, "base/top", statx_unique) == top);
    FAILS(access("base/top/marker", F_OK), ENOENT);
    CHECK(list(base, 0, 0, ids, 1, 0) == 1 && ids[0] == top);
    CHECK(list(base, top, 0, ids, 1, 0) == 1 && ids[0] == under);
    CHECK(list(base, 0, 0, ids, 1, reverse) == 1 && ids[0] == under);
    CHECK(list(base, under, 0, ids, 1, reverse) == 1 && ids[0] == top);
    CHECK(list(under, 0, 0, ids, 4, 0) == 1 && ids[0] == top);
    CHECK(umount("base/top") == 0 && access("base/top/marker", F_OK) == 0);

    uint64_t all = sb_basic | mnt_basic | propagate_from | mnt_root | mnt_point | fs_type | ns_id | mnt_options;
    CHECK(query(under, all, 0, &s, sizeof s) == 0 && s.mask == all);
    CHECK(s.ns == own_ns && s.id == under && s.parent == base && s.old_parent == legacy);
    CHECK(s.magic == tmpfs_magic && s.prop == MS_PRIVATE && !s.peer && !s.master && !s.from);
    CHECK((s.attrs & (attr_nosuid | attr_nodev)) == (attr_nosuid | attr_nodev));
    CHECK(!strcmp(s.strings + s.root, "/") && !strcmp(s.strings + s.type, "tmpfs"));
    CHECK(strstr(s.strings + s.point, "/base/top") && strstr(s.strings + s.opts, "size=2048k"));
    int pick = syscall(nr_fspick, AT_FDCWD, "base/top", 0);
    CHECK(pick >= 0);
    FAILS(syscall(nr_fsmount, pick, 0, 0), EBUSY);
    CHECK(syscall(nr_fsconfig, pick, cmd_string, "size", "4m", 0) == 0);
    CHECK(syscall(nr_fsconfig, pick, cmd_reconfigure, NULL, NULL, 0) == 0);
    CHECK(query(under, mnt_options, 0, &s, sizeof s) == 0 && strstr(s.strings + s.opts, "size=4096k"));
    int singleton = syscall(nr_fsopen, "sysfs", 0);
    CHECK(singleton >= 0);
    FAILS(syscall(nr_fsconfig, singleton, cmd_create_excl, NULL, NULL, 0), EBUSY);
    close(singleton); close(pick); close(tree); close(ctx);
    CHECK(umount("base/top") == 0);
    CHECK(mount("tmpfs", "base/top", "tmpfs", 0, NULL) == 0);
    CHECK(mount_id(AT_FDCWD, "base/top", statx_unique) > under);
    CHECK(umount("base/top") == 0 && umount("base") == 0);
    close(old_fd); close(own_fd); close(pid_fd);
    puts("mount IDs, namespace queries, beneath moves and filesystem contexts passed");
    return 0;
}
C
gcc -Wall -Wextra -Werror -o mount-test mount.c
./mount-test
