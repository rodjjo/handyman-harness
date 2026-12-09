/*
 * The display guard: one `connect(2)` interposition, so a sandboxed command can only ever reach the
 * session's own X server.
 *
 * Why this exists, in one paragraph. An X server listens on two sockets: a pathname one
 * (`/tmp/.X11-unix/X<n>`, a file, which the harness binds to the session's own directory) and an
 * *abstract* one (`@/tmp/.X11-unix/X<n>`, a name in the network namespace). libxcb and libX11 try
 * the abstract one **first**. A command's own network namespace already takes the *host's* abstract
 * socket out of reach, and the session's X server has a namespace of its own as well — so what the
 * command needs is the **pathname** socket of the session's server, a filesystem object that is
 * visible across those namespaces. Measured on a real deployment before the namespaces existed: a
 * sandboxed `env DISPLAY=:1 gnome-calculator` opened a window on the operator's desktop, which is
 * what the rewrite below exists to prevent.
 *
 * So the guard rewrites the address instead of the namespace:
 *
 *   * an **abstract** X socket (`\0/tmp/.X11-unix/X<n>`) becomes the **pathname** socket of the same
 *     display number. Inside the sandbox, `/tmp/.X11-unix/X0` is the session's server and `X1`…`X63`
 *     are links to it, so *every* display number lands on the session's screen; a number whose path
 *     does not exist is a display that does not exist, and the connect fails there rather than
 *     reaching the host's.
 *   * a **pathname** X socket outside the sandbox's own `/tmp` is left alone: inside the sandbox the
 *     only `/tmp` is the session's.
 *   * **X over TCP on loopback** (port 6000 + display) is refused: the operator's desktop can also be
 *     reached that way on a host whose X server listens on TCP.
 *
 * Everything else passes through untouched: DNS, `git`, dbus, the session's own X socket, and any
 * other unix socket.
 *
 * Scope, honestly: this interposes the C library's `connect`, which is what every dynamically linked
 * program uses — but a statically linked program, or one that issues the syscall directly, is not
 * covered. It is the containment the display path has for a program that reaches the display through
 * libc.
 */

#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <netinet/in.h>
#include <stddef.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>

static int (*real_connect)(int, const struct sockaddr *, socklen_t) = 0;

/* The X socket directory, and how many display numbers the wrapper links. */
static const char X11_UNIX_DIR[] = "/tmp/.X11-unix/X";

/* Whether this unix address names an X display socket, abstract or not. */
static int is_x11_unix(const struct sockaddr_un *address, socklen_t length) {
    size_t offset = offsetof(struct sockaddr_un, sun_path);
    if (length <= offset) {
        return 0;
    }
    size_t available = (size_t)length - offset;
    const char *name = address->sun_path;
    if (name[0] == '\0') {
        /* Abstract: the name follows the leading NUL and is NUL-padded, so a bounded scan. */
        available -= 1;
        name += 1;
    }
    size_t prefix = sizeof(X11_UNIX_DIR) - 1;
    if (available < prefix + 1) {
        return 0;
    }
    return strncmp(name, X11_UNIX_DIR, prefix) == 0;
}

/* The abstract name of an X socket, as the pathname the sandbox actually has. */
static int rewrite_to_pathname(int fd, const struct sockaddr_un *address, socklen_t length) {
    size_t offset = offsetof(struct sockaddr_un, sun_path);
    size_t available = (size_t)length - offset;
    const char *name = address->sun_path;
    if (name[0] == '\0') {
        name += 1;
        available -= 1;
    } else {
        /* Already a pathname: the sandbox's own /tmp is the only one it can see, so there is nothing
         * to rewrite — but a pathname that is *not* under the sandbox's /tmp cannot be the session's
         * either, and the session is the only X server a command may reach. */
        return real_connect(fd, (const struct sockaddr *)address, length);
    }
    size_t length_of_name = strnlen(name, available);
    struct sockaddr_un rewritten;
    memset(&rewritten, 0, sizeof(rewritten));
    rewritten.sun_family = AF_UNIX;
    if (length_of_name >= sizeof(rewritten.sun_path)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    memcpy(rewritten.sun_path, name, length_of_name);
    return real_connect(fd, (const struct sockaddr *)&rewritten, (socklen_t)(offset + length_of_name + 1));
}

/* Whether this inet address is the operator's X server on loopback (port 6000 + display). */
static int is_loopback_x11(const struct sockaddr *address) {
    unsigned port = 0;
    int loopback = 0;
    if (address->sa_family == AF_INET) {
        const struct sockaddr_in *in = (const struct sockaddr_in *)address;
        port = ntohs(in->sin_port);
        loopback = (ntohl(in->sin_addr.s_addr) >> 24) == 127;
    } else if (address->sa_family == AF_INET6) {
        const struct sockaddr_in6 *in6 = (const struct sockaddr_in6 *)address;
        port = ntohs(in6->sin6_port);
        loopback = IN6_IS_ADDR_LOOPBACK(&in6->sin6_addr);
    } else {
        return 0;
    }
    return loopback && port >= 6000 && port <= 6063;
}

int connect(int fd, const struct sockaddr *address, socklen_t length) {
    if (real_connect == 0) {
        real_connect = (int (*)(int, const struct sockaddr *, socklen_t))dlsym(RTLD_NEXT, "connect");
        if (real_connect == 0) {
            errno = ENOSYS;
            return -1;
        }
    }
    if (address == 0) {
        return real_connect(fd, address, length);
    }
    if (address->sa_family == AF_UNIX) {
        const struct sockaddr_un *unix_address = (const struct sockaddr_un *)address;
        if (is_x11_unix(unix_address, length)) {
            return rewrite_to_pathname(fd, unix_address, length);
        }
        return real_connect(fd, address, length);
    }
    if (is_loopback_x11(address)) {
        errno = ECONNREFUSED;
        return -1;
    }
    return real_connect(fd, address, length);
}
