use similar_asserts::assert_eq;

#[cfg(unix)]
#[test]
fn root_discovery_ignores_a_current_executable_named_erl() {
    use std::collections::HashMap;
    use std::os::unix::fs::symlink;

    let current = std::env::current_exe().unwrap();
    let directory = std::env::temp_dir().join(format!("erl-self-shim-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let shim = directory.join("erl");
    drop(std::fs::remove_file(&shim));
    symlink(current, &shim).unwrap();

    let env = HashMap::from([("PATH".to_owned(), directory.to_string_lossy().into_owned())]);
    assert_eq!(arinsal_args::discover_otp_root(&env), None);

    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn installed_root_is_two_levels_above_the_bin_directory_of_erts() {
    use std::path::{Path, PathBuf};

    let erts = concat!("erts-", env!("ARINSAL_ERTS_VERSION"));
    let root = |program: String| arinsal_args::installed_otp_root(Path::new(&program));
    assert_eq!(
        root(format!("/opt/otp/{erts}/bin/arinsal")),
        Some(PathBuf::from("/opt/otp"))
    );
    assert_eq!(root("/repo/target/release/arinsal".into()), None);
    assert_eq!(root("/usr/bin/arinsal".into()), None);
    assert_eq!(root(format!("/opt/otp/{erts}/arinsal")), None);
}
