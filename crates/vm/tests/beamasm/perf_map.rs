//! Integration tests for `+JPperf map` (`$global::` perf map entries) and `+JMsingle` / `+JPperf`
//! single-mapped JIT memory.
//! Port of erts/emulator/beam/jit/beam_jit_main.cpp (`pick_allocator`, `erts_jit_single_map`)
//! and erts/emulator/beam/jit/x86/beam_asm_global.cpp (`beamasm_metadata_insert("global", ...)`),
//! OTP-29.1.1.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("arinsal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn boot_with_flags(extra: &[&str]) -> arinsal_vm::Vm {
    let root = arinsal_difftest::reference::otp_root().expect("OTP root (erl on PATH)");
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.insert("ERL_ROOTDIR".into(), root.display().to_string());
    let mut argv: Vec<String> = vec!["arinsal".into()];
    argv.extend(extra.iter().map(|flag| (*flag).to_owned()));
    argv.extend(["-noshell".into(), "-noinput".into()]);
    let pre = arinsal_vm::boot::erts_pre_early_init_cpu_topology();
    let launch = arinsal_args::parse(&argv, &env, &pre.cpus)
        .unwrap_or_else(|error| panic!("parse flags {extra:?}: {error:?}"));
    let initial_env = [
        ("ROOTDIR".into(), launch.root_dir.clone()),
        ("BINDIR".into(), launch.bin_dir.clone()),
        ("EMU".into(), "beam".into()),
        ("PROGNAME".into(), "erl".into()),
        ("PATH".into(), launch.path.clone()),
    ];
    arinsal_args::configure_emulator_flags(launch.emulator.clone());
    let workers = arinsal_vm::boot::workers_from_emulator_flags(&launch.emulator, &pre.cpus);
    arinsal_vm::boot::erl_start(
        pre,
        Path::new(&launch.root_dir),
        &launch.boot_args,
        workers,
        false,
        true,
        None,
        &initial_env,
    )
    .expect("start VM with flags")
}

#[cfg(target_os = "linux")]
fn find_vma(addr: usize) -> Option<(String, String)> {
    let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
    for line in maps.lines() {
        let mut parts = line.split_whitespace();
        let range = parts.next()?;
        let perms = parts.next()?;
        let (start, end) = range.split_once('-')?;
        let start = usize::from_str_radix(start, 16).ok()?;
        let end = usize::from_str_radix(end, 16).ok()?;
        if (start..end).contains(&addr) {
            let pathname = parts.nth(3).unwrap_or("").to_owned();
            return Some((perms.to_owned(), pathname));
        }
    }
    None
}

#[test]
fn perf_map_global_ranges_and_single_map() {
    let dir = TempDir::new("perfmap");
    let dir_str = dir.path().display().to_string();
    let _vm = boot_with_flags(&["+JPperf", "map", "+JPperfdirectory", &dir_str]);

    let map_path = dir.path().join(format!("perf-{}.map", std::process::id()));
    let content = std::fs::read_to_string(&map_path)
        .unwrap_or_else(|error| panic!("expected perf map at {}: {error}", map_path.display()));

    let mut globals: Vec<(usize, usize, String)> = Vec::new();
    for line in content.lines() {
        let mut fields = line.split_whitespace();
        let addr_str = fields.next().expect("perf map start address");
        let size_str = fields.next().expect("perf map size");
        let symbol = fields.next().expect("perf map symbol");
        assert!(
            addr_str.starts_with("0x"),
            "perf map address must be 0x-prefixed like erts %p: {line}"
        );
        let addr = usize::from_str_radix(&addr_str[2..], 16)
            .unwrap_or_else(|e| panic!("invalid hex address in {line:?}: {e}"));
        let size = usize::from_str_radix(size_str, 16)
            .unwrap_or_else(|e| panic!("invalid hex size in {line:?}: {e}"));
        assert!(size > 0, "zero-sized perf map range: {line}");
        if let Some(frag) = symbol.strip_prefix("$global::") {
            globals.push((addr, size, frag.to_owned()));
        }
    }

    assert!(
        !globals.is_empty(),
        "perf map must contain $global:: entries"
    );
    for expected in [
        "process_main",
        "garbage_collect",
        "apply_fun_shared",
        "export_trampoline",
        "dispatch_return",
    ] {
        assert!(
            globals.iter().any(|(_, _, name)| name == expected),
            "missing $global::{expected} in perf map"
        );
    }
    for pair in globals.windows(2) {
        let (addr0, size0, ref name0) = pair[0];
        let (addr1, _, ref name1) = pair[1];
        assert!(
            addr0 + size0 <= addr1,
            "overlapping $global:: ranges: {name0} ({addr0:#x}+{size0:#x}) and {name1} ({addr1:#x})"
        );
    }

    #[cfg(target_os = "linux")]
    {
        let pm_addr = globals
            .iter()
            .find(|(_, _, name)| name == "process_main")
            .unwrap()
            .0;
        let (perms, pathname) = find_vma(pm_addr).expect("VMA containing $global::process_main");
        assert_eq!(
            perms, "rwxp",
            "+JPperf map must force single-mapped RWX JIT memory (got {perms} {pathname})"
        );
        assert!(
            !pathname.contains("memfd"),
            "+JPperf map must not dual-map a memfd (got {pathname})"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn jmsingle_forces_single_mapped_jit_memory() {
    let _vm = boot_with_flags(&["+JMsingle", "true"]);
    let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
    let has_rwx = maps.lines().any(|line| {
        let mut parts = line.split_whitespace();
        let Some(range) = parts.next() else {
            return false;
        };
        let Some(perms) = parts.next() else {
            return false;
        };
        if perms != "rwxp" {
            return false;
        }
        let Some((s, e)) = range.split_once('-') else {
            return false;
        };
        let Ok(start) = usize::from_str_radix(s, 16) else {
            return false;
        };
        let Ok(end) = usize::from_str_radix(e, 16) else {
            return false;
        };
        end - start >= 32 * 1024 * 1024
    });
    assert!(
        has_rwx,
        "+JMsingle true must allocate a single-mapped 32 MiB rwxp JIT region"
    );
    assert!(
        !maps.contains("/memfd:vmem"),
        "+JMsingle true must not dual-map a memfd"
    );
}
