/* Linux 6.12 TIOCSTI permissions and byte routing, with both values of legacy_tiocsti. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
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

static void ok(const char *name)
{
    printf("ok %s\n", name);
    fflush(stdout);
}

/* TIOCSTI of each byte of `s`: 0, or the errno of the first failure */
static int sti(int fd, const char *s)
{
    for (; *s; s++)
        if (ioctl(fd, TIOCSTI, s) != 0)
            return errno;
    return 0;
}

/* Everything readable from `fd` now (nonblocking), as a string */
static const char *drain(int fd)
{
    static char buf[256];
    size_t n = 0;
    fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK);
    for (ssize_t r; n < sizeof buf - 1 && (r = read(fd, buf + n, sizeof buf - 1 - n)) > 0;)
        n += r;
    buf[n] = 0;
    return buf;
}

static const char sysctl[] = "/proc/sys/dev/tty/legacy_tiocsti";

static void check_value(char expected)
{
    int fd = open(sysctl, O_RDONLY);
    char buf[3];
    CHECK(fd >= 0 && read(fd, buf, sizeof buf) == 2 && buf[0] == expected && buf[1] == '\n',
          "legacy_tiocsti readback, expected %c", expected);
    close(fd);
}

static void set_value(const char *value, int error)
{
    int fd = open(sysctl, O_WRONLY);
    CHECK(fd >= 0, "open legacy_tiocsti for writing");
    ssize_t n = write(fd, value, strlen(value));
    CHECK(error ? n == -1 && errno == error : n == (ssize_t)strlen(value),
          "write legacy_tiocsti");
    close(fd);
}

static void check_terminals(int legacy)
{
    int m = posix_openpt(O_RDWR | O_NOCTTY);
    CHECK(m >= 0 && grantpt(m) == 0 && unlockpt(m) == 0, "posix_openpt");
    int s = open(ptsname(m), O_RDWR | O_NOCTTY);
    CHECK(s >= 0, "open the slave");
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (pid == 0) {
        CHECK(setgid(65534) == 0 && setuid(65534) == 0, "drop privileges");
        int denied = legacy ? EPERM : EIO;
        CHECK(sti(s, "x") == denied, "another terminal");
        CHECK(sti(m, "x") == denied, "a master");
        CHECK(setsid() > 0 && ioctl(s, TIOCSCTTY, 0) == 0, "take the controlling terminal");
        CHECK(sti(m, "x") == denied, "master of the controlling terminal");
        CHECK(sti(s, "a\n") == (legacy ? 0 : EIO), "the controlling terminal");
        _exit(0);
    }
    int st;
    CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "the child");
    CHECK(sti(s, "r\n") == 0 && sti(m, "z") == 0, "CAP_SYS_ADMIN on slave and master");
    CHECK(strcmp(drain(s), legacy ? "a\nr\n" : "r\n") == 0, "slave input");
    CHECK(strcmp(drain(m), legacy ? "a\r\nr\r\nz" : "r\r\nz") == 0, "master echoes and input");
    close(s);
    close(m);
}

int main(void)
{
    check_value('0');
    check_terminals(0);
    ok("TIOCSTI with legacy_tiocsti disabled");
    set_value("abc\n", EINVAL);
    check_value('0');
    set_value("2\n", 0);
    check_value('1');
    set_value("1\n", 0);
    check_value('1');
    check_terminals(1);
    ok("TIOCSTI with legacy_tiocsti enabled");
    set_value("0\n", 0);
    check_value('0');
    puts("all ok");
    return 0;
}
