#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(cond, msg)                                                                           \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            fprintf(stderr, "FAIL line %d (%s): errno=%d (%s)\n", __LINE__, msg, errno,            \
                    strerror(errno));                                                              \
            exit(1);                                                                               \
        }                                                                                          \
    } while (0)

static int memfd_create_wrap(const char *name, unsigned int flags) {
    return (int)syscall(SYS_memfd_create, name, flags);
}

static int connect_path(const char *path) {
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0)
        return -1;
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, path, sizeof(addr.sun_path) - 1);
    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        int e = errno;
        close(fd);
        errno = e;
        return -1;
    }
    return fd;
}

static void send_with_fd(int sock, const void *buf, size_t len, int send_fd) {
    struct iovec iov = {.iov_base = (void *)buf, .iov_len = len};
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;

    char cbuf[CMSG_SPACE(sizeof(int))];
    if (send_fd >= 0) {
        memset(cbuf, 0, sizeof(cbuf));
        msg.msg_control = cbuf;
        msg.msg_controllen = sizeof(cbuf);
        struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
        cm->cmsg_level = SOL_SOCKET;
        cm->cmsg_type = SCM_RIGHTS;
        cm->cmsg_len = CMSG_LEN(sizeof(int));
        memcpy(CMSG_DATA(cm), &send_fd, sizeof(int));
    }
    ssize_t n = sendmsg(sock, &msg, MSG_NOSIGNAL);
    CHECK(n == (ssize_t)len, "sendmsg exact len");
}

static ssize_t recv_with_fd(int sock, void *buf, size_t len, int *out_fd, int flags) {
    struct iovec iov = {.iov_base = buf, .iov_len = len};
    char cbuf[CMSG_SPACE(sizeof(int))];
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof(cbuf);

    ssize_t n = recvmsg(sock, &msg, flags);
    if (out_fd) {
        *out_fd = -1;
        if (n >= 0) {
            for (struct cmsghdr *cm = CMSG_FIRSTHDR(&msg); cm; cm = CMSG_NXTHDR(&msg, cm)) {
                if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS &&
                    cm->cmsg_len >= CMSG_LEN(sizeof(int))) {
                    memcpy(out_fd, CMSG_DATA(cm), sizeof(int));
                    break;
                }
            }
        }
    }
    return n;
}

static void run_disabled(void) {
    struct stat st;
    errno = 0;
    CHECK(lstat("/run/appine/wayland-0", &st) == -1 && errno == ENOENT,
          "wayland-0 absent when disabled");
    errno = 0;
    CHECK(connect_path("/run/appine/wayland-0") == -1 && errno == ENOENT,
          "connect fails ENOENT when disabled");
    printf("all ok\n");
}

static void run_bridge(void) {
    // 1. Verify /run/appine (0755) and /run/appine/wayland-0 (S_IFSOCK | 0666).
    struct stat st;
    CHECK(lstat("/run/appine", &st) == 0, "stat /run/appine");
    CHECK(S_ISDIR(st.st_mode) && (st.st_mode & 0777) == 0755, "/run/appine mode 0755");
    CHECK(lstat("/run/appine/wayland-0", &st) == 0, "stat /run/appine/wayland-0");
    CHECK(S_ISSOCK(st.st_mode) && (st.st_mode & 0777) == 0666, "wayland-0 S_IFSOCK 0666");

    // Set up /run/user/1000/wayland-0 -> /run/appine/wayland-0 and drop to UID/GID 1000.
    CHECK(mkdir("/run/user", 0755) == 0 || errno == EEXIST, "mkdir /run/user");
    CHECK(mkdir("/run/user/1000", 0700) == 0 || errno == EEXIST, "mkdir /run/user/1000");
    CHECK(chown("/run/user/1000", 1000, 1000) == 0, "chown /run/user/1000");
    unlink("/run/user/1000/wayland-0");
    CHECK(symlink("/run/appine/wayland-0", "/run/user/1000/wayland-0") == 0, "symlink wayland-0");
    CHECK(setgid(1000) == 0, "setgid(1000)");
    CHECK(setuid(1000) == 0, "setuid(1000)");

    int fd = connect_path("/run/user/1000/wayland-0");
    CHECK(fd >= 0, "uid 1000 connect via symlink");

    // Verify SO_PEERCRED and getpeername.
    struct ucred cred;
    socklen_t clen = sizeof(cred);
    CHECK(getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &cred, &clen) == 0, "SO_PEERCRED");
    CHECK(cred.pid == 1 && cred.uid == 0 && cred.gid == 0, "SO_PEERCRED is init root");

    struct sockaddr_un peer;
    socklen_t plen = sizeof(peer);
    CHECK(getpeername(fd, (struct sockaddr *)&peer, &plen) == 0, "getpeername");
    CHECK(strcmp(peer.sun_path, "/run/appine/wayland-0") == 0, "peer path matches");

    // 2. Guest -> Host memfd zero-copy + Host -> Guest keymap memfd mmap.
    int shm = memfd_create_wrap("wl-shm", MFD_CLOEXEC);
    CHECK(shm >= 0, "memfd_create");
    CHECK(ftruncate(shm, 8192) == 0, "ftruncate shm");
    uint8_t *shm_map = mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_SHARED, shm, 0);
    CHECK(shm_map != MAP_FAILED, "mmap guest shm");
    for (int i = 0; i < 4096; i++)
        shm_map[i] = (uint8_t)((i * 37) & 0xff);

    send_with_fd(fd, "MEMFD", 5, shm);
    char reply[32];
    int km_fd = -1;
    ssize_t rn = recv_with_fd(fd, reply, sizeof(reply), &km_fd, MSG_CMSG_CLOEXEC);
    CHECK(rn == 6 && memcmp(reply, "KEYMAP", 6) == 0, "recv KEYMAP");
    CHECK(km_fd >= 0, "received keymap fd");
    CHECK((fcntl(km_fd, F_GETFD) & FD_CLOEXEC) != 0, "keymap fd has FD_CLOEXEC");

    struct stat km_st;
    CHECK(fstat(km_fd, &km_st) == 0 && S_ISREG(km_st.st_mode) && km_st.st_size > 16, "fstat keymap");
    char *km_priv = mmap(NULL, (size_t)km_st.st_size, PROT_READ, MAP_PRIVATE, km_fd, 0);
    CHECK(km_priv != MAP_FAILED, "mmap keymap MAP_PRIVATE");
    CHECK(memcmp(km_priv, "xkb_keymap {", 12) == 0, "keymap private content");
    char *km_shared = mmap(NULL, (size_t)km_st.st_size, PROT_READ, MAP_SHARED, km_fd, 0);
    CHECK(km_shared != MAP_FAILED, "mmap keymap MAP_SHARED");
    CHECK(memcmp(km_shared, "xkb_keymap {", 12) == 0, "keymap shared content");
    errno = 0;
    CHECK(mmap(NULL, (size_t)km_st.st_size, PROT_READ | PROT_WRITE, MAP_SHARED, km_fd, 0) ==
                  MAP_FAILED &&
              errno == EACCES,
          "keymap MAP_SHARED PROT_WRITE rejected EACCES");
    char km_read[12];
    CHECK(read(km_fd, km_read, sizeof(km_read)) == 12 && memcmp(km_read, "xkb_keymap {", 12) == 0,
          "read keymap fd");
    munmap(km_priv, (size_t)km_st.st_size);
    munmap(km_shared, (size_t)km_st.st_size);
    close(km_fd);
    munmap(shm_map, 8192);
    close(shm);

    // 3. Guest -> Host pipe (wl_data_offer.receive): 128 KiB streamed + epoll added BEFORE sendmsg.
    int paste_p[2];
    CHECK(pipe2(paste_p, O_CLOEXEC | O_NONBLOCK) == 0, "pipe2 paste");
    int ep = epoll_create1(EPOLL_CLOEXEC);
    CHECK(ep >= 0, "epoll_create1");
    struct epoll_event eev;
    eev.events = EPOLLIN | EPOLLET;
    eev.data.u64 = 101;
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, paste_p[0], &eev) == 0, "epoll_ctl add paste_p[0]");

    CHECK(write(paste_p[1], "PRE:", 4) == 4, "write guest prefix");
    send_with_fd(fd, "PASTE", 5, paste_p[1]);
    close(paste_p[1]);

    size_t want_total = 4 + 131072;
    uint8_t *paste_buf = malloc(want_total + 16);
    CHECK(paste_buf != NULL, "malloc paste_buf");
    size_t got_total = 0;
    int saw_eof = 0;
    while (!saw_eof) {
        struct epoll_event evs[2];
        int nr = epoll_wait(ep, evs, 2, 5000);
        CHECK(nr >= 1, "epoll_wait paste");
        for (;;) {
            ssize_t r = read(paste_p[0], paste_buf + got_total, want_total + 16 - got_total);
            if (r > 0) {
                got_total += (size_t)r;
            } else if (r == 0) {
                saw_eof = 1;
                break;
            } else if (errno == EAGAIN) {
                break;
            } else {
                CHECK(0, "read paste_p[0]");
            }
        }
    }
    CHECK(got_total == want_total, "paste total bytes == 4 + 128KiB");
    CHECK(memcmp(paste_buf, "PRE:", 4) == 0, "paste guest prefix preserved first");
    for (size_t i = 0; i < 131072; i++) {
        CHECK(paste_buf[4 + i] == (uint8_t)((i * 13 + 7) & 0xff), "paste streamed byte match");
    }
    free(paste_buf);
    close(paste_p[0]);

    // 4. Host -> Guest pipe (wl_data_source.send): write 128 KiB blocking + close -> EOF.
    send_with_fd(fd, "COPY", 4, -1);
    int copy_fd = -1;
    rn = recv_with_fd(fd, reply, sizeof(reply), &copy_fd, MSG_CMSG_CLOEXEC);
    CHECK(rn == 6 && memcmp(reply, "COPYFD", 6) == 0, "recv COPYFD");
    CHECK(copy_fd >= 0, "received copy write pipe");

    uint8_t *copy_buf = malloc(131072);
    CHECK(copy_buf != NULL, "malloc copy_buf");
    for (size_t i = 0; i < 131072; i++)
        copy_buf[i] = (uint8_t)((i * 29 + 3) & 0xff);
    size_t sent_copy = 0;
    while (sent_copy < 131072) {
        ssize_t w = write(copy_fd, copy_buf + sent_copy, 131072 - sent_copy);
        CHECK(w > 0, "blocking write to host pipe");
        sent_copy += (size_t)w;
    }
    close(copy_fd);
    free(copy_buf);

    rn = recv_with_fd(fd, reply, sizeof(reply), NULL, 0);
    CHECK(rn == 6 && memcmp(reply, "COPYOK", 6) == 0, "host verified 128KiB copy + EOF");

    // 5. ppoll + epoll LT/ET on HostStream socket.
    send_with_fd(fd, "POLL", 4, -1);
    struct pollfd pfd = {.fd = fd, .events = POLLIN, .revents = 0};
    CHECK(poll(&pfd, 1, 5000) == 1 && (pfd.revents & POLLIN), "poll wakes on P1");
    rn = recv(fd, reply, 2, 0);
    CHECK(rn == 2 && memcmp(reply, "P1", 2) == 0, "recv P1");

    eev.events = EPOLLIN | EPOLLET;
    eev.data.u64 = 202;
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, fd, &eev) == 0, "epoll_ctl add wayland fd ET");
    send_with_fd(fd, "ETGO", 4, -1);
    struct epoll_event out_ev;
    CHECK(epoll_wait(ep, &out_ev, 1, 5000) == 1 && (out_ev.events & EPOLLIN), "ET wakes on P2");
    // Read only 2 of 4 bytes of "P2XX" so data remains unread, then ask host for "P3".
    rn = recv(fd, reply, 2, MSG_DONTWAIT);
    CHECK(rn == 2 && memcmp(reply, "P2", 2) == 0, "partial recv P2");
    CHECK(epoll_wait(ep, &out_ev, 1, 0) == 0, "ET quiet before next arrival");
    send_with_fd(fd, "ET2", 3, -1);
    CHECK(epoll_wait(ep, &out_ev, 1, 5000) == 1 && (out_ev.events & EPOLLIN),
          "ET re-fires on P3 while P2 tail still queued");
    rn = recv(fd, reply, 4, 0);
    CHECK(rn == 2 && memcmp(reply, "XX", 2) == 0, "recv P2 tail");
    rn = recv(fd, reply, 4, 0);
    CHECK(rn == 2 && memcmp(reply, "P3", 2) == 0, "recv P3");
    close(ep);

    // 6. SIGKILL cleanup: child connects, notifies host, gets SIGKILLed; host observes close().
    pid_t child = fork();
    CHECK(child >= 0, "fork child");
    if (child == 0) {
        int cfd = connect_path("/run/user/1000/wayland-0");
        if (cfd < 0)
            _exit(2);
        send_with_fd(cfd, "KILLME", 6, -1);
        for (;;)
            pause();
    }
    // Wait until host saw KILLME from child.
    rn = recv(fd, reply, 6, 0);
    CHECK(rn == 6 && memcmp(reply, "ARMED!", 6) == 0, "host saw child KILLME");
    CHECK(kill(child, SIGKILL) == 0, "SIGKILL child");
    int status = 0;
    CHECK(waitpid(child, &status, 0) == child && WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL,
          "reaped SIGKILLed child");
    send_with_fd(fd, "CHK", 3, -1);
    rn = recv(fd, reply, 6, 0);
    CHECK(rn == 6 && memcmp(reply, "CLOSED", 6) == 0, "host observed SIGKILL close()");

    close(fd);
    printf("all ok\n");
}

int main(int argc, char **argv) {
    CHECK(argc == 2, "usage: display <disabled|bridge>");
    if (strcmp(argv[1], "disabled") == 0) {
        run_disabled();
    } else if (strcmp(argv[1], "bridge") == 0) {
        run_bridge();
    } else {
        fprintf(stderr, "unknown mode: %s\n", argv[1]);
        return 2;
    }
    return 0;
}
