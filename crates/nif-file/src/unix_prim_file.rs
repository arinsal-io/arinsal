//! The Unix `efile_*` layer of the `prim_file` NIF library over libc.
// Port of erts/emulator/nifs/unix/unix_prim_file.c, OTP-29.1.1.

use std::ffi::{c_int, c_void};
use std::io::{IoSlice, IoSliceMut};
use std::sync::atomic::Ordering;

use arinsal_nif::{ErlNifBinary, ErlNifEnv};
use arinsal_term::Term;

use crate::prim_file_nif::{
    EFILE_ACCESS_NONE, EFILE_ACCESS_READ, EFILE_ACCESS_WRITE, EFILE_FILETYPE_DEVICE,
    EFILE_FILETYPE_DIRECTORY, EFILE_FILETYPE_OTHER, EFILE_FILETYPE_REGULAR, EFILE_FILETYPE_SYMLINK,
    EFILE_MODE_APPEND, EFILE_MODE_DIRECTORY, EFILE_MODE_EXCLUSIVE, EFILE_MODE_FROM_ALREADY_OPEN_FD,
    EFILE_MODE_READ, EFILE_MODE_READ_WRITE, EFILE_MODE_SKIP_TYPE_CHECK, EFILE_MODE_SYNC,
    EFILE_MODE_WRITE, EfileAdvise, EfileFileinfo, EfileSeek, PosixErrno,
};
use crate::raw::{self, Efile, EfilePath};

/// unix_prim_file.c:48.
const FALLBACK_RW_LENGTH: usize = (1 << 31) - 1;

/// unix_prim_file.c:51-57: `FILE_MODE` and `DIR_MODE` without `NO_UMASK`.
const FILE_MODE: c_int = 0o666;
const DIR_MODE: c_int = 0o777;

/// `u->common.posix_errno = errno`.
fn set_posix_errno(d: Efile, errno: c_int) {
    d.common.posix_errno.store(errno, Ordering::Relaxed);
}

fn fd(d: Efile) -> c_int {
    d.fd.load(Ordering::Relaxed)
}

/// `efile_marshal_path`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:91-101 (efile_marshal_path), OTP-29.1.1.
pub(crate) fn efile_marshal_path(env: *mut ErlNifEnv, path: Term) -> Result<EfilePath, PosixErrno> {
    let mut result = ErlNifBinary::default();
    if arinsal_nif::enif_inspect_binary(env, path, &mut result) == 0 {
        return Err(libc::EINVAL);
    }
    EfilePath::new(result).ok_or(libc::EINVAL)
}

/// `efile_get_handle`: the descriptor as a native-endian binary.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:103-114 (efile_get_handle), OTP-29.1.1.
pub(crate) fn efile_get_handle(env: *mut ErlNifEnv, d: Efile) -> Term {
    raw::make_new_binary(env, &fd(d).to_ne_bytes())
}

/// `efile_dup_handle`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:116-125 (efile_dup_handle), OTP-29.1.1.
pub(crate) fn efile_dup_handle(_env: *mut ErlNifEnv, d: Efile, handle: &mut c_int) -> PosixErrno {
    let fd = raw::dup(fd(d));
    if fd < 0 {
        return raw::errno();
    }
    *handle = fd;
    0
}

/// `open_file_is_dir` (HAVE_FSTAT).
// Port of erts/emulator/nifs/unix/unix_prim_file.c:127-142 (open_file_is_dir), OTP-29.1.1.
fn open_file_is_dir(fd: c_int) -> bool {
    let mut file_info = raw::stat_buf();
    let error = raw::fstat(fd, &mut file_info);
    // Assume not a directory on error.
    error == 0 && file_info.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// `get_flags`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:144-178 (get_flags), OTP-29.1.1.
fn get_flags(modes: u32) -> c_int {
    let mut flags;
    if modes & EFILE_MODE_READ != 0 && modes & EFILE_MODE_WRITE == 0 {
        flags = libc::O_RDONLY;
    } else if modes & EFILE_MODE_WRITE != 0 && modes & EFILE_MODE_READ == 0 {
        flags = libc::O_TRUNC | libc::O_WRONLY | libc::O_CREAT;
    } else if modes & EFILE_MODE_READ_WRITE != 0 {
        flags = libc::O_RDWR | libc::O_CREAT;
    } else {
        return libc::EINVAL;
    }
    if modes & EFILE_MODE_APPEND != 0 {
        flags &= !libc::O_TRUNC;
        flags |= libc::O_APPEND;
    }
    if modes & EFILE_MODE_EXCLUSIVE != 0 {
        flags |= libc::O_EXCL;
    }
    if modes & EFILE_MODE_SYNC != 0 {
        flags |= libc::O_SYNC;
    }
    flags
}

/// `efile_open`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:180-225 (efile_open), OTP-29.1.1.
pub(crate) fn efile_open(
    path: &EfilePath,
    modes: u32,
    nif_type: *mut c_void,
) -> Result<Efile, PosixErrno> {
    let mut flags = get_flags(modes);
    let mode;
    if modes & EFILE_MODE_DIRECTORY != 0 {
        mode = DIR_MODE;
        flags |= libc::O_DIRECTORY;
    } else {
        mode = FILE_MODE;
    }
    let fd = loop {
        let fd = raw::open(path, flags, mode);
        if !(fd == -1 && raw::errno() == libc::EINTR) {
            break fd;
        }
    };
    if fd != -1 {
        // open() works on directories without the O_DIRECTORY flag but for consistency
        // across platforms we require that the user has requested directory mode.
        if modes & EFILE_MODE_SKIP_TYPE_CHECK == 0
            && modes & EFILE_MODE_DIRECTORY == 0
            && open_file_is_dir(fd)
        {
            raw::close(fd);
            return Err(libc::EISDIR);
        }
        return Ok(raw::alloc_efile(nif_type, fd, modes));
    }
    Err(raw::errno())
}

/// `efile_from_fd`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:227-243 (efile_from_fd), OTP-29.1.1.
pub(crate) fn efile_from_fd(fd: c_int, nif_type: *mut c_void) -> Result<Efile, PosixErrno> {
    if raw::fcntl_getfl(fd) != -1 || raw::errno() != libc::EBADF {
        return Ok(raw::alloc_efile(
            nif_type,
            fd,
            EFILE_MODE_FROM_ALREADY_OPEN_FD,
        ));
    }
    Err(raw::errno())
}

/// `efile_close`: drops the reference `efile_open` took, then closes the descriptor. `d`
/// must not be used afterwards unless the caller holds another reference.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:245-267 (efile_close), OTP-29.1.1.
pub(crate) fn efile_close(d: Efile, error: &mut PosixErrno) -> bool {
    debug_assert_eq!(
        d.common.state.load(Ordering::Relaxed),
        crate::prim_file_nif::EFILE_STATE_CLOSED
    );
    let fd = d.fd.swap(-1, Ordering::Relaxed);
    debug_assert_ne!(fd, -1);
    raw::release_resource(d);
    // close(2) either always closes (*BSD, Linux) or leaves the fd in an undefined state
    // (POSIX 2008, Solaris), so we must not retry on EINTR.
    if raw::close(fd) < 0 {
        *error = raw::errno();
        return false;
    }
    true
}

/// `efile_readv`; `shift_iov` is `IoSliceMut::advance_slices`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:269-339 (shift_iov, efile_readv),
// OTP-29.1.1.
pub(crate) fn efile_readv(d: Efile, mut iov: &mut [IoSliceMut<'_>]) -> i64 {
    let fd = fd(d);
    let mut bytes_read: i64 = 0;
    let mut result: isize;
    loop {
        if iov.is_empty() {
            result = 0;
            break;
        }
        result = raw::readv(fd, iov);
        // Fall back to using read(2) if readv(2) reports that the combined size of iov is
        // greater than SSIZE_T_MAX.
        if result < 0 && raw::errno() == libc::EINVAL {
            result = raw::read(fd, &mut iov[0]);
            // Some OSs (e.g. macOS) do not allow reads greater than 2 GB, so if we get EINVAL
            // in the fallback, we try with a smaller length.
            if result < 0 && raw::errno() == libc::EINVAL && iov[0].len() > FALLBACK_RW_LENGTH {
                result = raw::read(fd, &mut iov[0][..FALLBACK_RW_LENGTH]);
            }
        }
        if result > 0 {
            IoSliceMut::advance_slices(&mut iov, result as usize);
            bytes_read += result as i64;
        }
        if !(result > 0 || (result < 0 && raw::errno() == libc::EINTR)) {
            break;
        }
    }
    set_posix_errno(d, raw::errno());
    if result == 0 && bytes_read > 0 {
        return bytes_read;
    }
    result as i64
}

/// `efile_writev`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:341-391 (efile_writev), OTP-29.1.1.
pub(crate) fn efile_writev(d: Efile, mut iov: &mut [IoSlice<'_>]) -> i64 {
    let fd = fd(d);
    let mut bytes_written: i64 = 0;
    let mut result: isize;
    loop {
        if iov.is_empty() {
            result = 0;
            break;
        }
        result = raw::writev(fd, iov);
        // Fall back to using write(2) if writev(2) reports that the combined size of iov is
        // greater than SSIZE_T_MAX.
        if result < 0 && raw::errno() == libc::EINVAL {
            result = raw::write(fd, &iov[0]);
            // Some OSs (e.g. macOS) do not allow writes greater than 2 GB, so if we get
            // EINVAL in the fallback, we try with a smaller length.
            if result < 0 && raw::errno() == libc::EINVAL && iov[0].len() > FALLBACK_RW_LENGTH {
                result = raw::write(fd, &iov[0][..FALLBACK_RW_LENGTH]);
            }
        }
        if result > 0 {
            IoSlice::advance_slices(&mut iov, result as usize);
            bytes_written += result as i64;
        }
        if !(result > 0 || (result < 0 && raw::errno() == libc::EINTR)) {
            break;
        }
    }
    set_posix_errno(d, raw::errno());
    if result == 0 && bytes_written > 0 {
        return bytes_written;
    }
    result as i64
}

/// `efile_preadv` (HAVE_PREADV).
// Port of erts/emulator/nifs/unix/unix_prim_file.c:393-450 (efile_preadv), OTP-29.1.1.
pub(crate) fn efile_preadv(d: Efile, mut offset: i64, mut iov: &mut [IoSliceMut<'_>]) -> i64 {
    let fd = fd(d);
    let mut bytes_read: i64 = 0;
    let mut result: isize;
    loop {
        if iov.is_empty() {
            result = 0;
            break;
        }
        result = raw::preadv(fd, iov, offset);
        if result > 0 {
            IoSliceMut::advance_slices(&mut iov, result as usize);
            bytes_read += result as i64;
            offset += result as i64;
        }
        if !(result > 0 || (result < 0 && raw::errno() == libc::EINTR)) {
            break;
        }
    }
    set_posix_errno(d, raw::errno());
    if result == 0 && bytes_read > 0 {
        return bytes_read;
    }
    result as i64
}

/// `efile_pwritev` (HAVE_PWRITEV).
// Port of erts/emulator/nifs/unix/unix_prim_file.c:452-506 (efile_pwritev), OTP-29.1.1.
pub(crate) fn efile_pwritev(d: Efile, mut offset: i64, mut iov: &mut [IoSlice<'_>]) -> i64 {
    let fd = fd(d);
    let mut bytes_written: i64 = 0;
    let mut result: isize;
    loop {
        if iov.is_empty() {
            result = 0;
            break;
        }
        result = raw::pwritev(fd, iov, offset);
        if result > 0 {
            IoSlice::advance_slices(&mut iov, result as usize);
            bytes_written += result as i64;
            offset += result as i64;
        }
        if !(result > 0 || (result < 0 && raw::errno() == libc::EINTR)) {
            break;
        }
    }
    set_posix_errno(d, raw::errno());
    if result == 0 && bytes_written > 0 {
        return bytes_written;
    }
    result as i64
}

/// `efile_seek`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:508-537 (efile_seek), OTP-29.1.1.
pub(crate) fn efile_seek(d: Efile, seek: EfileSeek, offset: i64, new_position: &mut i64) -> bool {
    let whence = match seek {
        EfileSeek::Bof => libc::SEEK_SET,
        EfileSeek::Cur => libc::SEEK_CUR,
        EfileSeek::Eof => libc::SEEK_END,
    };
    let result = raw::lseek(fd(d), offset, whence);
    if result < 0 {
        // "if fildes is a remote file descriptor and offset is negative, lseek() returns
        // the file pointer even if it is negative."
        let errno = match raw::errno() {
            0 => libc::EINVAL,
            errno => errno,
        };
        set_posix_errno(d, errno);
        return false;
    }
    *new_position = result;
    true
}

/// `efile_sync`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:539-563 (efile_sync), OTP-29.1.1.
pub(crate) fn efile_sync(d: Efile, data_only: c_int) -> bool {
    #[cfg(not(target_vendor = "apple"))]
    if data_only != 0 {
        if raw::fdatasync(fd(d)) < 0 {
            set_posix_errno(d, raw::errno());
            return false;
        }
        return true;
    }
    #[cfg(target_vendor = "apple")]
    let _ = data_only;
    #[cfg(target_vendor = "apple")]
    let result = raw::fcntl_barrierfsync(fd(d));
    #[cfg(not(target_vendor = "apple"))]
    let result = raw::fsync(fd(d));
    if result < 0 {
        set_posix_errno(d, raw::errno());
        return false;
    }
    true
}

/// `efile_advise`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:565-591 (efile_advise), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(crate) fn efile_advise(d: Efile, offset: i64, length: i64, advise: EfileAdvise) -> bool {
    let p_advise = match advise {
        EfileAdvise::Normal => libc::POSIX_FADV_NORMAL,
        EfileAdvise::Random => libc::POSIX_FADV_RANDOM,
        EfileAdvise::Sequential => libc::POSIX_FADV_SEQUENTIAL,
        EfileAdvise::WillNeed => libc::POSIX_FADV_WILLNEED,
        EfileAdvise::DontNeed => libc::POSIX_FADV_DONTNEED,
        EfileAdvise::NoReuse => libc::POSIX_FADV_NOREUSE,
    };
    // posix_fadvise returns the error number instead of setting errno, so erts' `< 0`
    // check never fails the call.
    if raw::posix_fadvise(fd(d), offset, length, p_advise) < 0 {
        set_posix_errno(d, raw::errno());
        return false;
    }
    true
}

/// `efile_advise` without HAVE_POSIX_FADVISE: we pretend to support it as it's only a
/// recommendation even on systems that do support it.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:585-590 (efile_advise), OTP-29.1.1.
#[cfg(not(target_os = "linux"))]
pub(crate) fn efile_advise(_d: Efile, _offset: i64, _length: i64, _advise: EfileAdvise) -> bool {
    true
}

/// `efile_allocate`: fallocate(2) (HAVE_FALLOCATE), then posix_fallocate(3)
/// (HAVE_POSIX_FALLOCATE) on failure.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:593-693 (efile_allocate), OTP-29.1.1.
#[cfg(target_os = "linux")]
pub(crate) fn efile_allocate(d: Efile, offset: i64, length: i64) -> bool {
    let fd = fd(d);
    let mut ret;
    let mut errno;
    loop {
        ret = raw::fallocate(fd, offset, length);
        errno = raw::errno();
        if !(ret < 0 && errno == libc::EINTR) {
            break;
        }
    }
    if ret < 0 {
        loop {
            ret = raw::posix_fallocate(fd, offset, length);
            // On Linux posix_fallocate() returns a positive error number on error and does
            // not set errno.
            if ret > 0 {
                errno = ret;
                ret = -1;
            } else if ret < 0 {
                errno = raw::errno();
            }
            if !(ret < 0 && errno == libc::EINTR) {
                break;
            }
        }
    }
    if ret < 0 {
        set_posix_errno(d, errno);
        return false;
    }
    true
}

/// `efile_allocate` with F_PREALLOCATE (macOS).
// Port of erts/emulator/nifs/unix/unix_prim_file.c:593-693 (efile_allocate), OTP-29.1.1.
#[cfg(target_vendor = "apple")]
pub(crate) fn efile_allocate(d: Efile, offset: i64, length: i64) -> bool {
    let fd = fd(d);
    if offset < 0 || length < 0 || offset > i64::MAX - length {
        set_posix_errno(d, libc::EINVAL);
        return false;
    }
    let original_position = raw::lseek(fd, 0, libc::SEEK_CUR);
    if original_position < 0 {
        set_posix_errno(d, raw::errno());
        return false;
    }
    let eof_offset = raw::lseek(fd, 0, libc::SEEK_END);
    if eof_offset < 0 || raw::lseek(fd, original_position, libc::SEEK_SET) < 0 {
        set_posix_errno(d, raw::errno());
        return false;
    }
    if offset + length <= eof_offset {
        // File is already large enough.
        return true;
    }
    let mut fs = libc::fstore_t {
        fst_flags: libc::F_ALLOCATECONTIG,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: (offset + length) - eof_offset,
        fst_bytesalloc: 0,
    };
    let mut ret = raw::fcntl_preallocate(fd, &mut fs);
    if ret < 0 {
        fs.fst_flags = libc::F_ALLOCATEALL;
        ret = raw::fcntl_preallocate(fd, &mut fs);
    }
    if ret >= 0 {
        // We MUST truncate since F_PREALLOCATE works relative to end-of-file, otherwise we
        // will expand the file on repeated calls to file:allocate/3 with the same arguments.
        ret = raw::ftruncate(fd, offset + length);
        if ret < 0 {
            set_posix_errno(d, raw::errno());
            return false;
        }
    }
    if ret < 0 {
        set_posix_errno(d, raw::errno());
        return false;
    }
    true
}

/// `efile_truncate`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:695-712 (efile_truncate), OTP-29.1.1.
pub(crate) fn efile_truncate(d: Efile) -> bool {
    let offset = raw::lseek(fd(d), 0, libc::SEEK_CUR);
    if offset < 0 {
        set_posix_errno(d, raw::errno());
        return false;
    }
    if raw::ftruncate(fd(d), offset) < 0 {
        set_posix_errno(d, raw::errno());
        return false;
    }
    true
}

fn is_type(mode: libc::mode_t, kind: libc::mode_t) -> bool {
    mode & libc::S_IFMT == kind
}

/// `build_file_info` of unix_prim_file.c: `struct stat` to `efile_fileinfo_t`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:714-742 (build_file_info), OTP-29.1.1.
// mode_t is u16 on macOS and u32 on Linux, hence the conversions.
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
fn build_file_info(data: &libc::stat, result: &mut EfileFileinfo) {
    let mode = data.st_mode;
    result.r#type = if is_type(mode, libc::S_IFCHR) || is_type(mode, libc::S_IFBLK) {
        EFILE_FILETYPE_DEVICE
    } else if is_type(mode, libc::S_IFDIR) {
        EFILE_FILETYPE_DIRECTORY
    } else if is_type(mode, libc::S_IFREG) {
        EFILE_FILETYPE_REGULAR
    } else if is_type(mode, libc::S_IFLNK) {
        EFILE_FILETYPE_SYMLINK
    } else {
        EFILE_FILETYPE_OTHER
    };
    result.a_time = data.st_atime as i64;
    result.m_time = data.st_mtime as i64;
    result.c_time = data.st_ctime as i64;
    result.size = data.st_size as i64;
    result.major_device = data.st_dev as u32;
    result.minor_device = data.st_rdev as u32;
    result.links = data.st_nlink as u32;
    result.inode = data.st_ino as u32;
    result.mode = u32::from(data.st_mode);
    result.uid = data.st_uid;
    result.gid = data.st_gid;
}

/// `efile_read_info`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:744-775 (efile_read_info), OTP-29.1.1.
pub(crate) fn efile_read_info(
    path: &EfilePath,
    follow_links: bool,
    result: &mut EfileFileinfo,
) -> PosixErrno {
    let mut data = raw::stat_buf();
    if follow_links {
        if raw::stat(path, &mut data) < 0 {
            return raw::errno();
        }
    } else if raw::lstat(path, &mut data) < 0 {
        return raw::errno();
    }
    build_file_info(&data, result);
    result.access = EFILE_ACCESS_NONE;
    if raw::access(path, libc::R_OK) == 0 {
        result.access |= EFILE_ACCESS_READ;
    }
    if raw::access(path, libc::W_OK) == 0 {
        result.access |= EFILE_ACCESS_WRITE;
    }
    0
}

/// `check_access`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:777-816 (check_access), OTP-29.1.1.
fn check_access(st: &libc::stat) -> u32 {
    let mut ret = EFILE_ACCESS_NONE;
    let mode = st.st_mode;
    if st.st_uid == raw::geteuid() {
        if mode & libc::S_IRUSR != 0 {
            ret |= EFILE_ACCESS_READ;
        }
        if mode & libc::S_IWUSR != 0 {
            ret |= EFILE_ACCESS_WRITE;
        }
        return ret;
    }
    if st.st_gid == raw::getegid() {
        if mode & libc::S_IRGRP != 0 {
            ret |= EFILE_ACCESS_READ;
        }
        if mode & libc::S_IWGRP != 0 {
            ret |= EFILE_ACCESS_WRITE;
        }
        return ret;
    }
    if mode & libc::S_IROTH != 0 {
        ret |= EFILE_ACCESS_READ;
    }
    if mode & libc::S_IWOTH != 0 {
        ret |= EFILE_ACCESS_WRITE;
    }
    ret
}

/// `efile_read_handle_info` (HAVE_FSTAT).
// Port of erts/emulator/nifs/unix/unix_prim_file.c:818-834 (efile_read_handle_info),
// OTP-29.1.1.
pub(crate) fn efile_read_handle_info(d: Efile, result: &mut EfileFileinfo) -> PosixErrno {
    let mut data = raw::stat_buf();
    if raw::fstat(fd(d), &mut data) < 0 {
        return raw::errno();
    }
    build_file_info(&data, result);
    result.access = check_access(&data);
    0
}

/// `efile_set_permissions`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:836-850 (efile_set_permissions),
// OTP-29.1.1.
#[allow(clippy::unnecessary_cast)]
pub(crate) fn efile_set_permissions(path: &EfilePath, permissions: u32) -> PosixErrno {
    let mutable_modes: libc::mode_t =
        libc::S_ISUID | libc::S_ISGID | libc::S_IRWXU | libc::S_IRWXG | libc::S_IRWXO;
    let mut new_modes = permissions as libc::mode_t & mutable_modes;
    if raw::chmod(path, new_modes) < 0 {
        new_modes &= !(libc::S_ISUID | libc::S_ISGID);
        if raw::chmod(path, new_modes) < 0 {
            return raw::errno();
        }
    }
    0
}

/// `efile_set_owner`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:852-858 (efile_set_owner), OTP-29.1.1.
pub(crate) fn efile_set_owner(path: &EfilePath, owner: i32, group: i32) -> PosixErrno {
    if raw::chown(path, owner as libc::uid_t, group as libc::gid_t) < 0 {
        return raw::errno();
    }
    0
}

/// `efile_set_time`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:860-874 (efile_set_time), OTP-29.1.1.
pub(crate) fn efile_set_time(
    path: &EfilePath,
    a_time: i64,
    m_time: i64,
    _c_time: i64,
) -> PosixErrno {
    let tval = libc::utimbuf {
        actime: a_time as libc::time_t,
        modtime: m_time as libc::time_t,
    };
    if raw::utime(path, &tval) < 0 {
        return raw::errno();
    }
    0
}

/// `efile_read_link`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:876-908 (efile_read_link), OTP-29.1.1.
pub(crate) fn efile_read_link(env: *mut ErlNifEnv, path: &EfilePath) -> Result<Term, PosixErrno> {
    let mut result_bin = ErlNifBinary::default();
    if arinsal_nif::enif_alloc_binary(256, &mut result_bin) == 0 {
        return Err(libc::ENOMEM);
    }
    loop {
        let bytes_copied = raw::readlink(path, raw::binary_bytes_mut(&mut result_bin));
        if bytes_copied <= 0 {
            let saved_errno = raw::errno();
            arinsal_nif::enif_release_binary(&mut result_bin);
            return Err(saved_errno);
        } else if (bytes_copied as usize) < result_bin.size {
            if arinsal_nif::enif_realloc_binary(&mut result_bin, bytes_copied as usize) == 0 {
                arinsal_nif::enif_release_binary(&mut result_bin);
                return Err(libc::ENOMEM);
            }
            return Ok(arinsal_nif::enif_make_binary(env, &mut result_bin));
        }
        // The result didn't fit into the buffer, so we'll try again with a larger one.
        if arinsal_nif::enif_realloc_binary(&mut result_bin, result_bin.size * 2) == 0 {
            arinsal_nif::enif_release_binary(&mut result_bin);
            return Err(libc::ENOMEM);
        }
    }
}

/// `is_ignored_name`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:910-918 (is_ignored_name), OTP-29.1.1.
fn is_ignored_name(name: &[u8]) -> bool {
    name == b"." || name == b".."
}

/// `efile_list_dir`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:920-956 (efile_list_dir), OTP-29.1.1.
pub(crate) fn efile_list_dir(env: *mut ErlNifEnv, path: &EfilePath) -> Result<Term, PosixErrno> {
    let Some(mut dir_stream) = raw::opendir(path) else {
        return Err(raw::errno());
    };
    let mut list_head = Term::NIL;
    while let Some(name) = raw::readdir(&mut dir_stream) {
        let name = name.to_bytes();
        if !is_ignored_name(name) {
            let name_term = raw::make_new_binary(env, name);
            list_head = arinsal_nif::enif_make_list_cell(env, name_term, list_head);
        }
    }
    raw::closedir(dir_stream);
    Ok(list_head)
}

/// `efile_rename`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:958-973 (efile_rename), OTP-29.1.1.
pub(crate) fn efile_rename(old_path: &EfilePath, new_path: &EfilePath) -> PosixErrno {
    if raw::rename(old_path, new_path) < 0 {
        let errno = raw::errno();
        if errno == libc::ENOTEMPTY {
            return libc::EEXIST;
        }
        if old_path.to_c_str() == c"/" {
            // Alpha reports renaming / as EBUSY and Linux reports it as EACCES instead of
            // EINVAL.
            return libc::EINVAL;
        }
        return errno;
    }
    0
}

/// `efile_make_hard_link`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:975-981 (efile_make_hard_link),
// OTP-29.1.1.
pub(crate) fn efile_make_hard_link(existing_path: &EfilePath, new_path: &EfilePath) -> PosixErrno {
    if raw::link(existing_path, new_path) < 0 {
        return raw::errno();
    }
    0
}

/// `efile_make_soft_link`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:983-989 (efile_make_soft_link),
// OTP-29.1.1.
pub(crate) fn efile_make_soft_link(existing_path: &EfilePath, new_path: &EfilePath) -> PosixErrno {
    if raw::symlink(existing_path, new_path) < 0 {
        return raw::errno();
    }
    0
}

/// `efile_make_dir`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:991-1001 (efile_make_dir), OTP-29.1.1.
pub(crate) fn efile_make_dir(path: &EfilePath) -> PosixErrno {
    if raw::mkdir(path, DIR_MODE as libc::mode_t) < 0 {
        return raw::errno();
    }
    0
}

/// `efile_del_file`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:1003-1013 (efile_del_file), OTP-29.1.1.
pub(crate) fn efile_del_file(path: &EfilePath) -> PosixErrno {
    if raw::unlink(path) < 0 {
        let errno = raw::errno();
        // Linux sets the wrong error code.
        if errno == libc::EISDIR {
            return libc::EPERM;
        }
        return errno;
    }
    0
}

/// `efile_del_dir`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:1015-1043 (efile_del_dir), OTP-29.1.1.
pub(crate) fn efile_del_dir(path: &EfilePath) -> PosixErrno {
    if raw::rmdir(path) < 0 {
        let mut saved_errno = raw::errno();
        if saved_errno == libc::ENOTEMPTY {
            saved_errno = libc::EEXIST;
        }
        // The error code might be wrong if we're trying to delete the current directory.
        if saved_errno == libc::EEXIST {
            let mut path_stat = raw::stat_buf();
            let mut cwd_stat = raw::stat_buf();
            let has_stat = raw::stat(path, &mut path_stat) == 0;
            let has_stat = has_stat & (raw::stat_cwd(&mut cwd_stat) == 0);
            if has_stat
                && path_stat.st_ino == cwd_stat.st_ino
                && path_stat.st_dev == cwd_stat.st_dev
            {
                return libc::EINVAL;
            }
        }
        return saved_errno;
    }
    0
}

/// `efile_set_cwd`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:1045-1051 (efile_set_cwd), OTP-29.1.1.
pub(crate) fn efile_set_cwd(path: &EfilePath) -> PosixErrno {
    if raw::chdir(path) < 0 {
        return raw::errno();
    }
    0
}

/// `efile_get_device_cwd`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:1053-1059 (efile_get_device_cwd),
// OTP-29.1.1.
pub(crate) fn efile_get_device_cwd(
    _env: *mut ErlNifEnv,
    _device_index: c_int,
) -> Result<Term, PosixErrno> {
    Err(libc::ENOTSUP)
}

/// `efile_get_cwd`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:1061-1086 (efile_get_cwd), OTP-29.1.1.
pub(crate) fn efile_get_cwd(env: *mut ErlNifEnv) -> Result<Term, PosixErrno> {
    let mut result_bin = ErlNifBinary::default();
    if arinsal_nif::enif_alloc_binary(256, &mut result_bin) == 0 {
        return Err(libc::ENOMEM);
    }
    while !raw::getcwd(raw::binary_bytes_mut(&mut result_bin)) {
        let saved_errno = raw::errno();
        if saved_errno != libc::ERANGE {
            arinsal_nif::enif_release_binary(&mut result_bin);
            return Err(saved_errno);
        } else if arinsal_nif::enif_realloc_binary(&mut result_bin, result_bin.size * 2) == 0 {
            arinsal_nif::enif_release_binary(&mut result_bin);
            return Err(libc::ENOMEM);
        }
    }
    // getcwd(2) guarantees null-termination.
    let bytes_copied = raw::binary_bytes(&result_bin)
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(result_bin.size);
    if arinsal_nif::enif_realloc_binary(&mut result_bin, bytes_copied) == 0 {
        arinsal_nif::enif_release_binary(&mut result_bin);
        return Err(libc::ENOMEM);
    }
    Ok(arinsal_nif::enif_make_binary(env, &mut result_bin))
}

/// `efile_altname`.
// Port of erts/emulator/nifs/unix/unix_prim_file.c:1088-1093 (efile_altname), OTP-29.1.1.
pub(crate) fn efile_altname(_env: *mut ErlNifEnv, _path: &EfilePath) -> Result<Term, PosixErrno> {
    Err(libc::ENOTSUP)
}
