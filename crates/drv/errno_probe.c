/* Errno names known to erts/emulator/beam/erl_errno_str.c (errno_name and
 * errno_name_fallback), OTP-29.1.1, in source order. The first name compiled
 * for a value wins, as the collision guards in errno_name arrange; the dedup is done by the
 * build script, which reads the records from the object file. */
#include <errno.h>
#include "c_probe.h"

#define E(NAME) PROBE_VALUE(#NAME, NAME),

PROBE_TABLE(
#ifdef __GLIBC_PREREQ
#if __GLIBC_PREREQ(2, 32)
    PROBE_VALUE("HAVE_STRERRORNAME_NP", 1),
#endif
#endif
#ifdef ENO
    E(ENO)
#endif
#ifdef E2BIG
    E(E2BIG)
#endif
#ifdef EACCES
    E(EACCES)
#endif
#ifdef EADDRINUSE
    E(EADDRINUSE)
#endif
#ifdef EADDRNOTAVAIL
    E(EADDRNOTAVAIL)
#endif
#ifdef EAFNOSUPPORT
    E(EAFNOSUPPORT)
#endif
#ifdef EAGAIN
    E(EAGAIN)
#endif
#ifdef EALREADY
    E(EALREADY)
#endif
#ifdef EBADF
    E(EBADF)
#endif
#ifdef EBADMSG
    E(EBADMSG)
#endif
#ifdef EBUSY
    E(EBUSY)
#endif
#ifdef ECANCELED
    E(ECANCELED)
#endif
#ifdef ECHILD
    E(ECHILD)
#endif
#ifdef ECONNABORTED
    E(ECONNABORTED)
#endif
#ifdef ECONNREFUSED
    E(ECONNREFUSED)
#endif
#ifdef ECONNRESET
    E(ECONNRESET)
#endif
#ifdef EDEADLK
    E(EDEADLK)
#endif
#ifdef EDESTADDRREQ
    E(EDESTADDRREQ)
#endif
#ifdef EDOM
    E(EDOM)
#endif
#ifdef EDQUOT
    E(EDQUOT)
#endif
#ifdef EEXIST
    E(EEXIST)
#endif
#ifdef EFAULT
    E(EFAULT)
#endif
#ifdef EFBIG
    E(EFBIG)
#endif
#ifdef EHOSTUNREACH
    E(EHOSTUNREACH)
#endif
#ifdef EIDRM
    E(EIDRM)
#endif
#ifdef EILSEQ
    E(EILSEQ)
#endif
#ifdef EINPROGRESS
    E(EINPROGRESS)
#endif
#ifdef EINTR
    E(EINTR)
#endif
#ifdef EINVAL
    E(EINVAL)
#endif
#ifdef EIO
    E(EIO)
#endif
#ifdef EISCONN
    E(EISCONN)
#endif
#ifdef EISDIR
    E(EISDIR)
#endif
#ifdef ELOOP
    E(ELOOP)
#endif
#ifdef EMFILE
    E(EMFILE)
#endif
#ifdef EMLINK
    E(EMLINK)
#endif
#ifdef EMSGSIZE
    E(EMSGSIZE)
#endif
#ifdef EMULTIHOP
    E(EMULTIHOP)
#endif
#ifdef ENAMETOOLONG
    E(ENAMETOOLONG)
#endif
#ifdef ENETDOWN
    E(ENETDOWN)
#endif
#ifdef ENETRESET
    E(ENETRESET)
#endif
#ifdef ENETUNREACH
    E(ENETUNREACH)
#endif
#ifdef ENFILE
    E(ENFILE)
#endif
#ifdef ENOBUFS
    E(ENOBUFS)
#endif
#ifdef ENODATA
    E(ENODATA)
#endif
#ifdef ENODEV
    E(ENODEV)
#endif
#ifdef ENOENT
    E(ENOENT)
#endif
#ifdef ENOEXEC
    E(ENOEXEC)
#endif
#ifdef ENOLCK
    E(ENOLCK)
#endif
#ifdef ENOLINK
    E(ENOLINK)
#endif
#ifdef ENOMEM
    E(ENOMEM)
#endif
#ifdef ENOMSG
    E(ENOMSG)
#endif
#ifdef ENOPROTOOPT
    E(ENOPROTOOPT)
#endif
#ifdef ENOSPC
    E(ENOSPC)
#endif
#ifdef ENOSR
    E(ENOSR)
#endif
#ifdef ENOSTR
    E(ENOSTR)
#endif
#ifdef ENOSYS
    E(ENOSYS)
#endif
#ifdef ENOTCONN
    E(ENOTCONN)
#endif
#ifdef ENOTDIR
    E(ENOTDIR)
#endif
#ifdef ENOTEMPTY
    E(ENOTEMPTY)
#endif
#ifdef ENOTRECOVERABLE
    E(ENOTRECOVERABLE)
#endif
#ifdef ENOTSOCK
    E(ENOTSOCK)
#endif
#ifdef ENOTSUP
    E(ENOTSUP)
#endif
#ifdef ENOTTY
    E(ENOTTY)
#endif
#ifdef ENXIO
    E(ENXIO)
#endif
#ifdef EOPNOTSUPP
    E(EOPNOTSUPP)
#endif
#ifdef EOVERFLOW
    E(EOVERFLOW)
#endif
#ifdef EOWNERDEAD
    E(EOWNERDEAD)
#endif
#ifdef EPERM
    E(EPERM)
#endif
#ifdef EPIPE
    E(EPIPE)
#endif
#ifdef EPROTO
    E(EPROTO)
#endif
#ifdef EPROTONOSUPPORT
    E(EPROTONOSUPPORT)
#endif
#ifdef EPROTOTYPE
    E(EPROTOTYPE)
#endif
#ifdef ERANGE
    E(ERANGE)
#endif
#ifdef EROFS
    E(EROFS)
#endif
#ifdef ESPIPE
    E(ESPIPE)
#endif
#ifdef ESRCH
    E(ESRCH)
#endif
#ifdef ESTALE
    E(ESTALE)
#endif
#ifdef ETIME
    E(ETIME)
#endif
#ifdef ETIMEDOUT
    E(ETIMEDOUT)
#endif
#ifdef ETXTBSY
    E(ETXTBSY)
#endif
#ifdef EWOULDBLOCK
    E(EWOULDBLOCK)
#endif
#ifdef EXDEV
    E(EXDEV)
#endif
#ifdef ENOTBLK
    E(ENOTBLK)
#endif
#ifdef ESOCKTNOSUPPORT
    E(ESOCKTNOSUPPORT)
#endif
#ifdef EPFNOSUPPORT
    E(EPFNOSUPPORT)
#endif
#ifdef ESHUTDOWN
    E(ESHUTDOWN)
#endif
#ifdef ETOOMANYREFS
    E(ETOOMANYREFS)
#endif
#ifdef EHOSTDOWN
    E(EHOSTDOWN)
#endif
#ifdef EPROCLIM
    E(EPROCLIM)
#endif
#ifdef EUSERS
    E(EUSERS)
#endif
#ifdef EREMOTE
    E(EREMOTE)
#endif
#ifdef EBADRPC
    E(EBADRPC)
#endif
#ifdef ERPCMISMATCH
    E(ERPCMISMATCH)
#endif
#ifdef EPROGUNAVAIL
    E(EPROGUNAVAIL)
#endif
#ifdef EPROGMISMATCH
    E(EPROGMISMATCH)
#endif
#ifdef EPROCUNAVAIL
    E(EPROCUNAVAIL)
#endif
#ifdef EFTYPE
    E(EFTYPE)
#endif
#ifdef EAUTH
    E(EAUTH)
#endif
#ifdef ENEEDAUTH
    E(ENEEDAUTH)
#endif
#ifdef ENOATTR
    E(ENOATTR)
#endif
#ifdef EDOOFUS
    E(EDOOFUS)
#endif
#ifdef ENOTCAPABLE
    E(ENOTCAPABLE)
#endif
#ifdef ECAPMODE
    E(ECAPMODE)
#endif
#ifdef EINTEGRITY
    E(EINTEGRITY)
#endif
#ifdef EIPSEC
    E(EIPSEC)
#endif
#ifdef ENOMEDIUM
    E(ENOMEDIUM)
#endif
#ifdef EMEDIUMTYPE
    E(EMEDIUMTYPE)
#endif
#ifdef EPWROFF
    E(EPWROFF)
#endif
#ifdef EDEVERR
    E(EDEVERR)
#endif
#ifdef EBADEXEC
    E(EBADEXEC)
#endif
#ifdef EBADARCH
    E(EBADARCH)
#endif
#ifdef ESHLIBVERS
    E(ESHLIBVERS)
#endif
#ifdef EBADMACHO
    E(EBADMACHO)
#endif
#ifdef ENOPOLICY
    E(ENOPOLICY)
#endif
#ifdef EQFULL
    E(EQFULL)
#endif
#ifdef ECHRNG
    E(ECHRNG)
#endif
#ifdef EL2NSYNC
    E(EL2NSYNC)
#endif
#ifdef EL3HLT
    E(EL3HLT)
#endif
#ifdef EL3RST
    E(EL3RST)
#endif
#ifdef ELNRNG
    E(ELNRNG)
#endif
#ifdef EUNATCH
    E(EUNATCH)
#endif
#ifdef ENOCSI
    E(ENOCSI)
#endif
#ifdef EL2HLT
    E(EL2HLT)
#endif
#ifdef EBADE
    E(EBADE)
#endif
#ifdef EBADR
    E(EBADR)
#endif
#ifdef EXFULL
    E(EXFULL)
#endif
#ifdef ENOANO
    E(ENOANO)
#endif
#ifdef EBADRQC
    E(EBADRQC)
#endif
#ifdef EBADSLT
    E(EBADSLT)
#endif
#ifdef EDEADLOCK
    E(EDEADLOCK)
#endif
#ifdef EBFONT
    E(EBFONT)
#endif
#ifdef ENONET
    E(ENONET)
#endif
#ifdef ENOPKG
    E(ENOPKG)
#endif
#ifdef EADV
    E(EADV)
#endif
#ifdef ESRMNT
    E(ESRMNT)
#endif
#ifdef ECOMM
    E(ECOMM)
#endif
#ifdef ELOCKUNMAPPED
    E(ELOCKUNMAPPED)
#endif
#ifdef ENOTACTIVE
    E(ENOTACTIVE)
#endif
#ifdef ENOTUNIQ
    E(ENOTUNIQ)
#endif
#ifdef EBADFD
    E(EBADFD)
#endif
#ifdef EREMCHG
    E(EREMCHG)
#endif
#ifdef ELIBACC
    E(ELIBACC)
#endif
#ifdef ELIBBAD
    E(ELIBBAD)
#endif
#ifdef ELIBSCN
    E(ELIBSCN)
#endif
#ifdef ELIBMAX
    E(ELIBMAX)
#endif
#ifdef ELIBEXEC
    E(ELIBEXEC)
#endif
#ifdef ERESTART
    E(ERESTART)
#endif
#ifdef ESTRPIPE
    E(ESTRPIPE)
#endif
#ifdef EDOTDOT
    E(EDOTDOT)
#endif
#ifdef EUCLEAN
    E(EUCLEAN)
#endif
#ifdef ENOTNAM
    E(ENOTNAM)
#endif
#ifdef ENAVAIL
    E(ENAVAIL)
#endif
#ifdef EISNAM
    E(EISNAM)
#endif
#ifdef EREMOTEIO
    E(EREMOTEIO)
#endif
#ifdef ENOKEY
    E(ENOKEY)
#endif
#ifdef EKEYEXPIRED
    E(EKEYEXPIRED)
#endif
#ifdef EKEYREVOKED
    E(EKEYREVOKED)
#endif
#ifdef EKEYREJECTED
    E(EKEYREJECTED)
#endif
#ifdef ERFKILL
    E(ERFKILL)
#endif
#ifdef EHWPOISON
    E(EHWPOISON)
#endif
);
