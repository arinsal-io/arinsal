//! Test-owned filesystem scratch space.
//!
//! nextest runs every test in its own OS process, so anything keyed by the pid and never
//! removed accumulates once per test run (`/tmp/arinsal-bindir-<pid>` once exhausted the
//! inodes of `/tmp`). Per-test directories are therefore owned by a [`ScratchDir`] guard;
//! the per-build `$BINDIR` lives next to the helper it links ([`test_bindir`]).

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A fresh directory under the system temp dir, removed with its contents on drop
/// (including when the owning test panics and unwinds).
#[derive(Debug)]
pub struct ScratchDir(PathBuf);

impl ScratchDir {
    /// Create `<temp>/<prefix>-<pid>-<n>`; `n` makes several guards of one process distinct.
    pub fn new(prefix: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // A recycled pid may find a leftover of a killed process: start from an empty directory.
        if let Err(error) = std::fs::remove_dir_all(&dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            panic!("clear {}: {error}", dir.display());
        }
        std::fs::create_dir_all(&dir)
            .unwrap_or_else(|error| panic!("create {}: {error}", dir.display()));
        Self(dir)
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for ScratchDir {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// The `$BINDIR` (forker_start's helper directory) for tests that boot without erlexec:
/// one directory per build, `<dir of erl_child_setup>/arinsal-test-bindir`, holding links to
/// `helper` and to OTP's `inet_gethost`. Created idempotently; concurrent test processes
/// replace each link atomically (link under a unique name, then rename over the old one).
pub fn test_bindir(helper: &Path) -> PathBuf {
    assert!(
        helper.is_file(),
        "erl_child_setup missing: {}",
        helper.display()
    );
    let helper = helper
        .canonicalize()
        .unwrap_or_else(|error| panic!("resolve {}: {error}", helper.display()));
    let dir = helper
        .parent()
        .expect("erl_child_setup has a parent directory")
        .join("arinsal-test-bindir");
    std::fs::create_dir_all(&dir)
        .unwrap_or_else(|error| panic!("create test BINDIR {}: {error}", dir.display()));
    link_into(&helper, &dir, "erl_child_setup");
    if let Some(root) = crate::reference::otp_root() {
        let src = root.join(concat!(
            "erts-",
            env!("ARINSAL_ERTS_VERSION"),
            "/bin/inet_gethost"
        ));
        if src.is_file() {
            link_into(&src, &dir, "inet_gethost");
        }
    }
    dir
}

/// Make `dir/name` a symlink to `src`, atomically and without leftovers on success.
fn link_into(src: &Path, dir: &Path, name: &str) {
    let dest = dir.join(name);
    if std::fs::read_link(&dest).is_ok_and(|current| current == src) {
        return;
    }
    let staged = dir.join(format!(".{name}.{}", std::process::id()));
    if let Err(error) = std::fs::remove_file(&staged)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        panic!("clear {}: {error}", staged.display());
    }
    std::os::unix::fs::symlink(src, &staged)
        .unwrap_or_else(|error| panic!("link {} -> {}: {error}", staged.display(), src.display()));
    std::fs::rename(&staged, &dest).unwrap_or_else(|error| {
        drop(std::fs::remove_file(&staged));
        panic!("install {}: {error}", dest.display())
    });
}
