#include <dlfcn.h>
#include <errno.h>
#include <netinet/in.h>
#include <stddef.h>
#include <sys/socket.h>
#include <string.h>
#include <unistd.h>

/* A preloaded macOS library replaces libSystem functions only through the
 * __DATA,__interpose section, and its own calls still reach the originals. */
#ifdef __APPLE__
#define SHIM(name) loopback_##name
#else
#define SHIM(name) name
#endif

typedef int (*bind_fn)(int, const struct sockaddr *, socklen_t);

int SHIM(gethostname)(char *name, size_t length) {
    static const char hostname[] = "localhost";
    if (length < sizeof(hostname)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    memcpy(name, hostname, sizeof(hostname));
    return 0;
}

int SHIM(bind)(int socket, const struct sockaddr *address, socklen_t length) {
#ifdef __APPLE__
    bind_fn next_bind = bind;
#else
    bind_fn next_bind = (bind_fn)dlsym(RTLD_NEXT, "bind");
#endif
    struct sockaddr_in ipv4;
    struct sockaddr_in6 ipv6;

    if (address->sa_family == AF_INET && length >= sizeof(ipv4)) {
        memcpy(&ipv4, address, sizeof(ipv4));
        if (ipv4.sin_addr.s_addr == htonl(INADDR_ANY)) {
            ipv4.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
            address = (const struct sockaddr *)&ipv4;
        }
    } else if (address->sa_family == AF_INET6 && length >= sizeof(ipv6)) {
        memcpy(&ipv6, address, sizeof(ipv6));
        if (IN6_IS_ADDR_UNSPECIFIED(&ipv6.sin6_addr)) {
            ipv6.sin6_addr = in6addr_loopback;
            address = (const struct sockaddr *)&ipv6;
        }
    }

    if (next_bind == NULL) {
        errno = ENOSYS;
        return -1;
    }
    return next_bind(socket, address, length);
}

#ifdef __APPLE__
__attribute__((used, section("__DATA,__interpose"))) static const struct {
    const void *replacement;
    const void *replacee;
} interposers[] = {
    {(const void *)loopback_gethostname, (const void *)gethostname},
    {(const void *)loopback_bind, (const void *)bind},
};
#endif
