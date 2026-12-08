// Port of erts/emulator/sys/common/erl_osenv.c, OTP-29.1.1.
//! The process-wide OS environment and the per-port merged environment.

use std::ffi::OsString;

mod raw;
pub(crate) use raw::ErlOsEnv;
use raw::{GlobalOsEnvRead, GlobalOsEnvWrite};

/// Port of `erts_sys_env_init` and Unix `import_initial_env`: import `environ` during boot.
// Port of erts/emulator/sys/unix/sys_env.c:40-45,134-153 (`erts_sys_env_init`,
// `import_initial_env`), OTP-29.1.1.
pub(crate) fn erts_sys_env_init(initial_env: &[(String, String)]) {
    use std::os::unix::ffi::OsStrExt;
    raw::init_sysenv_rwmtx();
    let mut env = write();
    for (key, value) in std::env::vars_os() {
        env.put(key.as_os_str().as_bytes(), value.as_os_str().as_bytes());
    }
    for (key, value) in initial_env {
        env.put(key.as_bytes(), value.as_bytes());
    }
}

/// Port of `erts_sys_rlock_global_osenv`.
// Port of erts/emulator/sys/unix/sys_env.c:48-51 (`erts_sys_rlock_global_osenv`), OTP-29.1.1.
pub(crate) fn read() -> GlobalOsEnvRead {
    raw::erts_sys_rlock_global_osenv()
}

/// Port of `erts_sys_rwlock_global_osenv`.
// Port of erts/emulator/sys/unix/sys_env.c:53-56 (`erts_sys_rwlock_global_osenv`), OTP-29.1.1.
pub(crate) fn write() -> GlobalOsEnvWrite {
    raw::erts_sys_rwlock_global_osenv()
}

/// `convert_value_to_native`, and with `key` `convert_key_to_native`: an environment name or value
/// in the runtime's native file name encoding. `None` for an atom, a binary, a 0 or a code point
/// the encoding cannot hold, and for a key holding `=`.
// Port of erts/emulator/sys/common/erl_osenv.c:103-162 (convert_value_to_native,
// convert_key_to_native), OTP-29.1.1.
pub(crate) fn convert_to_native(term: arinsal_term::Term, key: bool) -> Option<Vec<u8>> {
    if term.as_atom().is_some() {
        return None;
    }
    let native = crate::natives::erl_unicode::native_filename_bytes(term)?;
    // erts_raw_env_char_is_7bit_ascii_char: `=` is the same byte in latin1 and UTF-8.
    if key && native.contains(&b'=') {
        return None;
    }
    Some(native)
}

/// Port of `erts_sys_explicit_8bit_getenv`, used by driver-facing VM code.
// Port of erts/emulator/sys/unix/sys_env.c:81-105 (`erts_sys_explicit_8bit_getenv`), OTP-29.1.1.
pub(crate) fn get(key: &[u8]) -> Option<Vec<u8>> {
    read().get(key).map(<[u8]>::to_vec)
}

/// Port of `erts_sys_explicit_8bit_putenv`, used by driver-facing VM code.
// Port of erts/emulator/sys/unix/sys_env.c:68-78 (`erts_sys_explicit_8bit_putenv`), OTP-29.1.1.
pub(crate) fn put(key: &[u8], value: &[u8]) {
    write().put(key, value);
}

/// Merge the global environment with port options using `erts_osenv_merge` tree order.
// Port of erts/emulator/sys/common/erl_osenv.c:200-207 (`erts_osenv_merge`), OTP-29.1.1.
pub(crate) fn port_env(overrides: &[(Vec<u8>, Option<Vec<u8>>)]) -> ErlOsEnv {
    let global = read();
    let mut result = ErlOsEnv::new();
    result.merge(&global, false);
    drop(global);
    for (key, value) in overrides {
        match value {
            Some(value) => result.put(key, value),
            None => {
                result.unset(key);
            }
        }
    }
    result
}

/// Preserve native environment bytes as `OsString` for Rust process APIs.
pub(crate) fn os_string(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::{erts_sys_env_init, get};

    #[test]
    fn osenv_inherited_duplicate_keys_match_otp() {
        const KEY: &str = "ARINSAL_OSENV_DUP";
        const CHILD: &str = "ARINSAL_OSENV_DUP_CHILD";
        if std::env::var_os(CHILD).is_some() {
            // erl_init.c (early_init): erts_thr_init and erts_thr_late_init precede
            // erl_sys_args.
            let pre = crate::natives::erl_cpu_topology::erts_pre_early_init_cpu_topology();
            crate::boot::early_init(1, 1).expect("early_init");
            crate::boot::early_init_thread_topology(1, pre);
            erts_sys_env_init(&[]);
            let value = get(KEY.as_bytes()).expect("startup imported the duplicate key");
            println!("OSENV_VALUE={}", String::from_utf8(value).unwrap());
            return;
        }

        let path = format!("PATH={}", std::env::var("PATH").expect("PATH"));
        // The release's own `erl`: a version manager's `erl` shim needs the cleared $HOME.
        let erl = arinsal_difftest::reference::otp_root()
            .expect("reference OTP root")
            .join("bin/erl");
        let expected = arinsal_difftest::child::timeout()
            .args([
                "60",
                "env",
                "-i",
                "ARINSAL_OSENV_DUP=first",
                "ARINSAL_OSENV_DUP=last",
            ])
            .arg(&path)
            .arg(&erl)
            .args([
                "-noshell",
                "-eval",
                "io:format(\"OSENV_VALUE=~s~n\", [os:getenv(\"ARINSAL_OSENV_DUP\")]), halt().",
            ])
            .output()
            .expect("run one-shot OTP environment probe");
        assert!(
            expected.status.success(),
            "OTP probe failed: {}",
            String::from_utf8_lossy(&expected.stderr)
        );

        let test_binary = std::env::current_exe().expect("test binary path");
        let actual = arinsal_difftest::child::timeout()
            .args([
                "60",
                "env",
                "-i",
                "ARINSAL_OSENV_DUP=first",
                "ARINSAL_OSENV_DUP=last",
                "ARINSAL_OSENV_DUP_CHILD=1",
            ])
            .arg(path)
            .arg(test_binary)
            .args([
                "--exact",
                "erl_osenv::tests::osenv_inherited_duplicate_keys_match_otp",
                "--nocapture",
            ])
            .output()
            .expect("run Arinsal environment import probe");
        assert!(
            actual.status.success(),
            "Arinsal probe failed: {}",
            String::from_utf8_lossy(&actual.stdout)
        );

        let value = |output: &[u8]| {
            String::from_utf8_lossy(output)
                .lines()
                .find_map(|line| line.strip_prefix("OSENV_VALUE="))
                .expect("environment probe value")
                .to_owned()
        };
        similar_asserts::assert_eq!(value(&expected.stdout), value(&actual.stdout));
    }
}
