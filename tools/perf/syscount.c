/*
 * F-414: LD_PRELOAD counter used by `proxy_ab.py --count`.
 *
 * Counts, per process, the calls of read, readv, recv, recvmsg, write, writev, send, sendmsg, epoll_wait and
 * epoll_ctl (calls, successful calls, EAGAIN), and for io_uring_enter (seen through syscall()) the calls, the calls
 * that wait for completions, the errors and the submitted SQEs.
 *
 * Only calls that go through these libc symbols are seen: inline system calls are not, and syscall() reveals the
 * type only for io_uring_enter. The counting itself slows the program down, so throughput must not be read from a
 * run with this library.
 *
 * The counters live in the file named by $VEIL_SYSCOUNT_FILE (mapped shared): ROWS rows of COLS uint64_t. Row 0
 * holds the number of rows handed out; every thread takes its own row, and threads beyond the last one share it.
 * proxy_ab.py has the same layout.
 *
 *     cc -O2 -shared -fPIC -Wall -Wextra -o syscount.so syscount.c -ldl
 */
#define _GNU_SOURCE
#undef _FORTIFY_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <unistd.h>

#define ROWS 256
#define COLS 64

/* columns: 0..3 io_uring_enter (calls, waiting, errors, SQEs), then 3 per kind (calls, ok, EAGAIN) */
enum { URING_CALLS, URING_WAIT, URING_ERRORS, URING_SQES, KINDS_AT };
enum { K_READ, K_READV, K_RECV, K_RECVMSG, K_WRITE, K_WRITEV, K_SEND, K_SENDMSG, K_EPOLL_WAIT, K_EPOLL_CTL };

static uint64_t *table;
static __thread uint64_t *my_row;
static uint64_t unused_row[COLS];

static uint64_t *row(void)
{
    if (my_row)
        return my_row;
    if (!table)
        return unused_row;
    uint64_t i = __atomic_add_fetch(&table[0], 1, __ATOMIC_RELAXED);
    my_row = table + (i < ROWS ? i : ROWS - 1) * COLS;
    return my_row;
}

static void add(uint64_t *cell, uint64_t value)
{
    __atomic_fetch_add(cell, value, __ATOMIC_RELAXED);
}

__attribute__((constructor)) static void init(void)
{
    const char *path = getenv("VEIL_SYSCOUNT_FILE");
    if (!path)
        return;
    int fd = open(path, O_RDWR | O_CREAT, 0600);
    if (fd < 0)
        return;
    if (ftruncate(fd, ROWS * COLS * sizeof(uint64_t)) == 0) {
        void *p = mmap(NULL, ROWS * COLS * sizeof(uint64_t), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (p != MAP_FAILED)
            table = p;
    }
    close(fd);
}

static void count(int kind, ssize_t result)
{
    int saved = errno;
    uint64_t *c = row() + KINDS_AT + kind * 3;
    add(&c[0], 1);
    if (result >= 0)
        add(&c[1], 1);
    else if (saved == EAGAIN)
        add(&c[2], 1);
    errno = saved;
}

#define REAL(name)                                          \
    static __typeof__(&name) real;                          \
    if (!real)                                              \
    real = (__typeof__(&name))dlsym(RTLD_NEXT, #name)

#define WRAP(type, kind, name, params, args) \
    type name params                         \
    {                                        \
        REAL(name);                          \
        type result = real args;             \
        count(kind, result);                 \
        return result;                       \
    }

WRAP(ssize_t, K_READ, read, (int fd, void *buf, size_t n), (fd, buf, n))
WRAP(ssize_t, K_READV, readv, (int fd, const struct iovec *iov, int n), (fd, iov, n))
WRAP(ssize_t, K_RECV, recv, (int fd, void *buf, size_t n, int flags), (fd, buf, n, flags))
WRAP(ssize_t, K_RECVMSG, recvmsg, (int fd, struct msghdr *msg, int flags), (fd, msg, flags))
WRAP(ssize_t, K_WRITE, write, (int fd, const void *buf, size_t n), (fd, buf, n))
WRAP(ssize_t, K_WRITEV, writev, (int fd, const struct iovec *iov, int n), (fd, iov, n))
WRAP(ssize_t, K_SEND, send, (int fd, const void *buf, size_t n, int flags), (fd, buf, n, flags))
WRAP(ssize_t, K_SENDMSG, sendmsg, (int fd, const struct msghdr *msg, int flags), (fd, msg, flags))
WRAP(int, K_EPOLL_WAIT, epoll_wait, (int fd, struct epoll_event *ev, int n, int timeout), (fd, ev, n, timeout))
WRAP(int, K_EPOLL_CTL, epoll_ctl, (int fd, int op, int target, struct epoll_event *ev), (fd, op, target, ev))

long syscall(long number, ...)
{
    REAL(syscall);
    va_list ap;
    long a[6];
    va_start(ap, number);
    for (int i = 0; i < 6; i++)
        a[i] = va_arg(ap, long);
    va_end(ap);
    long result = real(number, a[0], a[1], a[2], a[3], a[4], a[5]);
    int saved = errno;
    if (number == SYS_io_uring_enter) {
        /* arguments: fd, to_submit, min_complete, flags, ...; the result is the number of SQEs consumed */
        uint64_t *c = row();
        add(&c[URING_CALLS], 1);
        if (a[2] > 0)
            add(&c[URING_WAIT], 1);
        if (result < 0)
            add(&c[URING_ERRORS], 1);
        else
            add(&c[URING_SQES], (uint64_t)result);
    }
    errno = saved;
    return result;
}
