// Minimal standalone Wayland SHM guest client (zero external library dependencies) that
// exercises /run/appine/wayland-0 end-to-end against `appine-wayland`:
// - UID 1000 connect via /run/user/1000/wayland-0 symlink
// - wl_display.get_registry / sync, global binding
// - wl_keyboard.keymap memfd over SCM_RIGHTS + mmap verification
// - wp_fractional_scale_v1 preferred_scale verification
// - zxdg_toplevel_decoration_v1 SERVER_SIDE negotiation
// - xdg_toplevel initial configure/ack handshake
// - Frame 1: sealed F_SEAL_SHRINK 120x80 4-quadrant XRGB8888 buffer + wl_surface.frame + release
// - Frame 2: buffer reuse + partial damage_buffer(10, 12, 16, 12) yellow patch
// - Frame 3: dynamic output resize configure -> 160x100 unsealed cyan buffer
// - Clean shutdown upon receiving xdg_toplevel.close
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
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

static size_t align4(size_t n) {
    return (n + 3u) & ~3u;
}

typedef struct {
    int fd;
    uint32_t next_id;
    uint8_t rx_buf[65536];
    size_t rx_len;
    int rx_fds[32];
    size_t rx_fd_count;
} WlConn;

static uint32_t wl_alloc(WlConn *c) {
    return c->next_id++;
}

static void wl_send_msg(WlConn *c, uint32_t obj, uint16_t op, const void *payload, size_t plen,
                        int send_fd) {
    uint8_t buf[1024];
    size_t total = 8 + plen;
    CHECK(total <= sizeof(buf) && (total % 4) == 0, "valid outgoing message size");
    uint32_t word = ((uint32_t)total << 16) | (uint32_t)op;
    memcpy(buf, &obj, 4);
    memcpy(buf + 4, &word, 4);
    if (plen > 0)
        memcpy(buf + 8, payload, plen);

    struct iovec iov = {.iov_base = buf, .iov_len = total};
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

    ssize_t n = sendmsg(c->fd, &msg, MSG_NOSIGNAL);
    CHECK(n == (ssize_t)total, "sendmsg wayland request");
}

static void wl_read_more(WlConn *c) {
    struct pollfd pfd = {.fd = c->fd, .events = POLLIN, .revents = 0};
    int pr = poll(&pfd, 1, 10000);
    CHECK(pr == 1, "poll wayland socket");

    struct iovec iov = {.iov_base = c->rx_buf + c->rx_len,
                        .iov_len = sizeof(c->rx_buf) - c->rx_len};
    char cbuf[CMSG_SPACE(sizeof(int) * 8)];
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf;
    msg.msg_controllen = sizeof(cbuf);

    ssize_t n = recvmsg(c->fd, &msg, MSG_CMSG_CLOEXEC);
    CHECK(n > 0, "recvmsg wayland event");
    c->rx_len += (size_t)n;

    for (struct cmsghdr *cm = CMSG_FIRSTHDR(&msg); cm; cm = CMSG_NXTHDR(&msg, cm)) {
        if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS) {
            size_t count = (cm->cmsg_len - CMSG_LEN(0)) / sizeof(int);
            for (size_t i = 0; i < count; i++) {
                CHECK(c->rx_fd_count < 32, "rx_fd queue room");
                int rfd = -1;
                memcpy(&rfd, CMSG_DATA(cm) + i * sizeof(int), sizeof(int));
                c->rx_fds[c->rx_fd_count++] = rfd;
            }
        }
    }
}

typedef struct {
    uint32_t obj;
    uint16_t op;
    uint16_t plen;
    uint8_t payload[512];
} WlEvent;

static void wl_next_event(WlConn *c, WlEvent *ev) {
    for (;;) {
        if (c->rx_len >= 8) {
            uint32_t obj = 0, word = 0;
            memcpy(&obj, c->rx_buf, 4);
            memcpy(&word, c->rx_buf + 4, 4);
            size_t size = word >> 16;
            uint16_t op = (uint16_t)(word & 0xffffu);
            CHECK(size >= 8 && size <= sizeof(c->rx_buf), "valid incoming event size");
            if (c->rx_len >= size) {
                ev->obj = obj;
                ev->op = op;
                ev->plen = (uint16_t)(size - 8);
                CHECK(ev->plen <= sizeof(ev->payload), "event fits buffer");
                if (ev->plen > 0)
                    memcpy(ev->payload, c->rx_buf + 8, ev->plen);
                memmove(c->rx_buf, c->rx_buf + size, c->rx_len - size);
                c->rx_len -= size;
                return;
            }
        }
        wl_read_more(c);
    }
}

static int wl_pop_fd(WlConn *c) {
    CHECK(c->rx_fd_count > 0, "expected incoming SCM_RIGHTS fd");
    int fd = c->rx_fds[0];
    memmove(&c->rx_fds[0], &c->rx_fds[1], (c->rx_fd_count - 1) * sizeof(int));
    c->rx_fd_count--;
    return fd;
}

static uint32_t rd_u32(const uint8_t *p, size_t *off) {
    uint32_t v = 0;
    memcpy(&v, p + *off, 4);
    *off += 4;
    return v;
}

static int32_t rd_i32(const uint8_t *p, size_t *off) {
    return (int32_t)rd_u32(p, off);
}

static const char *rd_str(const uint8_t *p, size_t *off) {
    uint32_t len = rd_u32(p, off);
    CHECK(len > 0, "non-null string");
    const char *s = (const char *)(p + *off);
    *off += align4(len);
    return s;
}

static size_t wr_u32(uint8_t *p, size_t off, uint32_t v) {
    memcpy(p + off, &v, 4);
    return off + 4;
}

static size_t wr_i32(uint8_t *p, size_t off, int32_t v) {
    return wr_u32(p, off, (uint32_t)v);
}

static size_t wr_str(uint8_t *p, size_t off, const char *s) {
    uint32_t len = (uint32_t)strlen(s) + 1;
    off = wr_u32(p, off, len);
    memcpy(p + off, s, len);
    size_t padded = align4(len);
    if (padded > len)
        memset(p + off + len, 0, padded - len);
    return off + padded;
}

static void bind_global(WlConn *c, uint32_t reg, uint32_t name, const char *iface, uint32_t ver,
                        uint32_t new_id) {
    uint8_t p[128];
    size_t off = 0;
    off = wr_u32(p, off, name);
    off = wr_str(p, off, iface);
    off = wr_u32(p, off, ver);
    off = wr_u32(p, off, new_id);
    wl_send_msg(c, reg, 0, p, off, -1); // wl_registry.bind
}

static uint32_t make_shm_buffer(WlConn *c, uint32_t shm_id, int w, int h, int seal_shrink,
                                uint32_t **out_map, int *out_fd) {
    size_t stride = (size_t)w * 4;
    size_t size = stride * (size_t)h;
    unsigned int flags = MFD_CLOEXEC | (seal_shrink ? MFD_ALLOW_SEALING : 0);
    int fd = memfd_create_wrap("guest-shm", flags);
    CHECK(fd >= 0, "memfd_create");
    CHECK(ftruncate(fd, (off_t)size) == 0, "ftruncate");
    if (seal_shrink) {
        CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK) == 0, "F_ADD_SEALS F_SEAL_SHRINK");
    }
    uint32_t *map = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK(map != MAP_FAILED, "mmap shm");
    *out_map = map;
    *out_fd = fd;

    uint32_t pool = wl_alloc(c);
    uint8_t p[32];
    size_t off = 0;
    off = wr_u32(p, off, pool);
    off = wr_i32(p, off, (int32_t)size);
    wl_send_msg(c, shm_id, 0, p, off, fd); // wl_shm.create_pool

    uint32_t buf = wl_alloc(c);
    off = 0;
    off = wr_u32(p, off, buf);
    off = wr_i32(p, off, 0);
    off = wr_i32(p, off, w);
    off = wr_i32(p, off, h);
    off = wr_i32(p, off, (int32_t)stride);
    off = wr_u32(p, off, 1); // WL_SHM_FORMAT_XRGB8888
    wl_send_msg(c, pool, 0, p, off, -1); // wl_shm_pool.create_buffer
    return buf;
}

int main(void) {
    // Drop to UID/GID 1000 and connect through /run/user/1000/wayland-0 -> /run/appine/wayland-0.
    CHECK(mkdir("/run/user", 0755) == 0 || errno == EEXIST, "mkdir /run/user");
    CHECK(mkdir("/run/user/1000", 0700) == 0 || errno == EEXIST, "mkdir /run/user/1000");
    CHECK(chown("/run/user/1000", 1000, 1000) == 0, "chown /run/user/1000");
    unlink("/run/user/1000/wayland-0");
    CHECK(symlink("/run/appine/wayland-0", "/run/user/1000/wayland-0") == 0, "symlink wayland-0");
    CHECK(setgid(1000) == 0, "setgid 1000");
    CHECK(setuid(1000) == 0, "setuid 1000");

    int sock = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    CHECK(sock >= 0, "socket");
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strcpy(addr.sun_path, "/run/user/1000/wayland-0");
    CHECK(connect(sock, (struct sockaddr *)&addr, sizeof(addr)) == 0, "connect wayland-0");

    WlConn conn;
    memset(&conn, 0, sizeof(conn));
    conn.fd = sock;
    conn.next_id = 2;

    // 1. Registry + sync
    uint32_t reg = wl_alloc(&conn);
    uint8_t p[128];
    size_t off = wr_u32(p, 0, reg);
    wl_send_msg(&conn, 1, 1, p, off, -1); // wl_display.get_registry
    uint32_t sync1 = wl_alloc(&conn);
    off = wr_u32(p, 0, sync1);
    wl_send_msg(&conn, 1, 0, p, off, -1); // wl_display.sync

    uint32_t g_comp = 0, g_shm = 0, g_seat = 0, g_xdg = 0, g_dec = 0, g_fs = 0;
    uint32_t v_comp = 0, v_seat = 0, v_xdg = 0;

    WlEvent ev;
    for (;;) {
        wl_next_event(&conn, &ev);
        CHECK(!(ev.obj == 1 && ev.op == 0), "unexpected wl_display.error");
        if (ev.obj == reg && ev.op == 0) {
            size_t ro = 0;
            uint32_t name = rd_u32(ev.payload, &ro);
            const char *iface = rd_str(ev.payload, &ro);
            uint32_t ver = rd_u32(ev.payload, &ro);
            if (strcmp(iface, "wl_compositor") == 0) {
                g_comp = name;
                v_comp = ver;
            } else if (strcmp(iface, "wl_shm") == 0) {
                g_shm = name;
            } else if (strcmp(iface, "wl_seat") == 0) {
                g_seat = name;
                v_seat = ver;
            } else if (strcmp(iface, "xdg_wm_base") == 0) {
                g_xdg = name;
                v_xdg = ver;
            } else if (strcmp(iface, "zxdg_decoration_manager_v1") == 0) {
                g_dec = name;
            } else if (strcmp(iface, "wp_fractional_scale_manager_v1") == 0) {
                g_fs = name;
            }
        } else if (ev.obj == sync1 && ev.op == 0) {
            break;
        }
    }
    CHECK(g_comp && g_shm && g_seat && g_xdg && g_dec && g_fs, "all required globals advertised");

    uint32_t comp_id = wl_alloc(&conn);
    uint32_t shm_id = wl_alloc(&conn);
    uint32_t seat_id = wl_alloc(&conn);
    uint32_t xdg_wm = wl_alloc(&conn);
    uint32_t dec_mgr = wl_alloc(&conn);
    uint32_t fs_mgr = wl_alloc(&conn);
    bind_global(&conn, reg, g_comp, "wl_compositor", v_comp, comp_id);
    bind_global(&conn, reg, g_shm, "wl_shm", 1, shm_id);
    bind_global(&conn, reg, g_seat, "wl_seat", v_seat, seat_id);
    bind_global(&conn, reg, g_xdg, "xdg_wm_base", v_xdg, xdg_wm);
    bind_global(&conn, reg, g_dec, "zxdg_decoration_manager_v1", 1, dec_mgr);
    bind_global(&conn, reg, g_fs, "wp_fractional_scale_manager_v1", 1, fs_mgr);

    // 2. Bind wl_keyboard and verify keymap memfd via mmap.
    uint32_t kb_id = wl_alloc(&conn);
    off = wr_u32(p, 0, kb_id);
    wl_send_msg(&conn, seat_id, 1, p, off, -1); // wl_seat.get_keyboard

    // 3. Create wl_surface, wp_fractional_scale_v1, xdg_surface, xdg_toplevel, decoration.
    uint32_t surf_id = wl_alloc(&conn);
    off = wr_u32(p, 0, surf_id);
    wl_send_msg(&conn, comp_id, 0, p, off, -1); // create_surface

    uint32_t fs_id = wl_alloc(&conn);
    off = wr_u32(p, 0, fs_id);
    off = wr_u32(p, off, surf_id);
    wl_send_msg(&conn, fs_mgr, 1, p, off, -1); // get_fractional_scale

    uint32_t xdg_surf = wl_alloc(&conn);
    off = wr_u32(p, 0, xdg_surf);
    off = wr_u32(p, off, surf_id);
    wl_send_msg(&conn, xdg_wm, 2, p, off, -1); // get_xdg_surface

    uint32_t toplevel = wl_alloc(&conn);
    off = wr_u32(p, 0, toplevel);
    wl_send_msg(&conn, xdg_surf, 1, p, off, -1); // get_toplevel

    off = wr_str(p, 0, "Guest SHM");
    wl_send_msg(&conn, toplevel, 2, p, off, -1); // set_title
    off = wr_str(p, 0, "appine.guest.shm");
    wl_send_msg(&conn, toplevel, 3, p, off, -1); // set_app_id

    uint32_t dec_id = wl_alloc(&conn);
    off = wr_u32(p, 0, dec_id);
    off = wr_u32(p, off, toplevel);
    wl_send_msg(&conn, dec_mgr, 1, p, off, -1); // get_toplevel_decoration

    // Initial empty commit to trigger configure.
    wl_send_msg(&conn, surf_id, 6, NULL, 0, -1); // wl_surface.commit

    int saw_keymap = 0, saw_fs = 0, saw_dec = 0;
    int32_t cfg_w = 0, cfg_h = 0;
    uint32_t cfg_serial = 0;
    while (!cfg_serial || !saw_keymap || !saw_fs || !saw_dec) {
        wl_next_event(&conn, &ev);
        CHECK(!(ev.obj == 1 && ev.op == 0), "unexpected wl_display.error");
        if (ev.obj == kb_id && ev.op == 0) { // wl_keyboard.keymap
            size_t ro = 0;
            uint32_t fmt = rd_u32(ev.payload, &ro);
            uint32_t sz = rd_u32(ev.payload, &ro);
            CHECK(fmt == 1 && sz > 64, "keymap format XKB_V1 and size");
            int km_fd = wl_pop_fd(&conn);
            char *km = mmap(NULL, sz, PROT_READ, MAP_PRIVATE, km_fd, 0);
            CHECK(km != MAP_FAILED, "mmap keymap");
            CHECK(memcmp(km, "xkb_keymap {", 12) == 0 && km[sz - 1] == '\0', "valid NUL keymap");
            munmap(km, sz);
            close(km_fd);
            saw_keymap = 1;
        } else if (ev.obj == fs_id && ev.op == 0) { // preferred_scale
            size_t ro = 0;
            uint32_t scale120 = rd_u32(ev.payload, &ro);
            CHECK(scale120 == 240, "preferred_scale == 240");
            saw_fs = 1;
        } else if (ev.obj == dec_id && ev.op == 0) { // decoration configure
            size_t ro = 0;
            uint32_t mode = rd_u32(ev.payload, &ro);
            CHECK(mode == 2, "decoration mode SERVER_SIDE");
            saw_dec = 1;
        } else if (ev.obj == toplevel && ev.op == 0) { // xdg_toplevel.configure
            size_t ro = 0;
            cfg_w = rd_i32(ev.payload, &ro);
            cfg_h = rd_i32(ev.payload, &ro);
        } else if (ev.obj == xdg_surf && ev.op == 0) { // xdg_surface.configure
            size_t ro = 0;
            cfg_serial = rd_u32(ev.payload, &ro);
        }
    }
    CHECK(cfg_w == 120 && cfg_h == 80, "initial configure 120x80");

    // Ack initial configure.
    off = wr_u32(p, 0, cfg_serial);
    wl_send_msg(&conn, xdg_surf, 4, p, off, -1); // ack_configure

    // 4. Frame 1: 120x80 sealed F_SEAL_SHRINK 4-quadrant buffer (XRGB8888: 0x00RRGGBB).
    uint32_t *px1 = NULL;
    int fd1 = -1;
    uint32_t buf1 = make_shm_buffer(&conn, shm_id, 120, 80, 1, &px1, &fd1);
    for (int y = 0; y < 80; y++) {
        for (int x = 0; x < 120; x++) {
            uint32_t col;
            if (x < 60 && y < 40)
                col = 0x00ff0000u; // red
            else if (x >= 60 && y < 40)
                col = 0x0000ff00u; // green
            else if (x < 60 && y >= 40)
                col = 0x000000ffu; // blue
            else
                col = 0x00ffffffu; // white
            px1[y * 120 + x] = col;
        }
    }
    uint32_t frame_cb = wl_alloc(&conn);
    off = wr_u32(p, 0, frame_cb);
    wl_send_msg(&conn, surf_id, 3, p, off, -1); // wl_surface.frame
    off = wr_u32(p, 0, buf1);
    off = wr_i32(p, off, 0);
    off = wr_i32(p, off, 0);
    wl_send_msg(&conn, surf_id, 1, p, off, -1); // wl_surface.attach
    wl_send_msg(&conn, surf_id, 6, NULL, 0, -1); // wl_surface.commit

    // Wait for both wl_buffer.release and wl_callback.done (host VSync).
    int saw_rel1 = 0, saw_vsync1 = 0;
    while (!saw_rel1 || !saw_vsync1) {
        wl_next_event(&conn, &ev);
        CHECK(!(ev.obj == 1 && ev.op == 0), "unexpected wl_display.error");
        if (ev.obj == buf1 && ev.op == 0)
            saw_rel1 = 1;
        else if (ev.obj == frame_cb && ev.op == 0)
            saw_vsync1 = 1;
    }

    // 5. Frame 2: reuse buf1, paint yellow (0x00ffff00) patch at (10, 12, 16, 12) + damage_buffer.
    for (int y = 12; y < 24; y++) {
        for (int x = 10; x < 26; x++) {
            px1[y * 120 + x] = 0x00ffff00u; // yellow
        }
    }
    off = wr_u32(p, 0, buf1);
    off = wr_i32(p, off, 0);
    off = wr_i32(p, off, 0);
    wl_send_msg(&conn, surf_id, 1, p, off, -1); // attach
    off = wr_i32(p, 0, 10);
    off = wr_i32(p, off, 12);
    off = wr_i32(p, off, 16);
    off = wr_i32(p, off, 12);
    wl_send_msg(&conn, surf_id, 9, p, off, -1); // damage_buffer
    wl_send_msg(&conn, surf_id, 6, NULL, 0, -1); // commit

    // Wait for dynamic resize configure (160x100).
    int32_t new_w = 0, new_h = 0;
    uint32_t new_serial = 0;
    while (new_w != 160 || new_h != 100 || !new_serial) {
        wl_next_event(&conn, &ev);
        CHECK(!(ev.obj == 1 && ev.op == 0), "unexpected wl_display.error");
        if (ev.obj == toplevel && ev.op == 0) {
            size_t ro = 0;
            new_w = rd_i32(ev.payload, &ro);
            new_h = rd_i32(ev.payload, &ro);
            new_serial = 0;
        } else if (ev.obj == xdg_surf && ev.op == 0 && new_w == 160 && new_h == 100) {
            size_t ro = 0;
            new_serial = rd_u32(ev.payload, &ro);
        }
    }

    // 6. Frame 3: ack resize and commit a fresh 160x100 unsealed cyan buffer.
    off = wr_u32(p, 0, new_serial);
    wl_send_msg(&conn, xdg_surf, 4, p, off, -1); // ack_configure

    uint32_t *px2 = NULL;
    int fd2 = -1;
    uint32_t buf2 = make_shm_buffer(&conn, shm_id, 160, 100, 0, &px2, &fd2);
    for (int i = 0; i < 160 * 100; i++)
        px2[i] = 0x0000ffffu; // cyan

    off = wr_u32(p, 0, buf2);
    off = wr_i32(p, off, 0);
    off = wr_i32(p, off, 0);
    wl_send_msg(&conn, surf_id, 1, p, off, -1); // attach
    wl_send_msg(&conn, surf_id, 6, NULL, 0, -1); // commit

    // Wait for host to send xdg_toplevel.close.
    for (;;) {
        wl_next_event(&conn, &ev);
        CHECK(!(ev.obj == 1 && ev.op == 0), "unexpected wl_display.error");
        if (ev.obj == toplevel && ev.op == 1) { // xdg_toplevel.close
            break;
        }
    }

    munmap(px1, 120 * 80 * 4);
    close(fd1);
    munmap(px2, 160 * 100 * 4);
    close(fd2);
    close(sock);
    printf("all ok\n");
    return 0;
}
