//! Prepares the shipped sources for the tests of this package: each file is read from the crate
//! it ships in, and the names of what a thread can observe or wait on (atomics, thread-locals,
//! futex calls, yields) are replaced by those of `src/model.rs`. Nothing else changes, so there is
//! no copy that could fall behind; copies.rs has the few places where there is one. An atomic that
//! is left out, or a planted fault that no longer finds its text, fails the build of the tests.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::{env, fs};

mod copies;
mod faults;
use copies::COPIES;
use faults::FAULTS;

/// A shipped file (path under `crates/`) and the module of this crate that its `crate::` names.
struct Source {
    file: &'static str,
    krate: &'static str,
}

const SOURCES: &[Source] = &[
    Source {
        file: "thr_progress/src/lib.rs",
        krate: "thr_progress",
    },
    Source {
        file: "thr_progress/src/cache_line.rs",
        krate: "thr_progress",
    },
    Source {
        file: "thr_progress/src/erl_alloc_types.rs",
        krate: "thr_progress",
    },
    Source {
        file: "thr_progress/src/erl_init.rs",
        krate: "thr_progress",
    },
    Source {
        file: "thr_progress/src/raw.rs",
        krate: "thr_progress",
    },
    Source {
        file: "thr_progress/src/ethread.rs",
        krate: "thr_progress",
    },
    Source {
        file: "thr_progress/src/ethread/raw.rs",
        krate: "thr_progress",
    },
    Source {
        file: "thr_progress/src/ethread/futex_mutex.rs",
        krate: "thr_progress",
    },
    Source {
        file: "thr_progress/src/ethread/rwmutex.rs",
        krate: "thr_progress",
    },
    Source {
        file: "thr_progress/src/ethread/rwmutex/raw.rs",
        krate: "thr_progress",
    },
    Source {
        file: "term/src/erl_process_lock.rs",
        krate: "term",
    },
    Source {
        file: "erts_process/src/ssi.rs",
        krate: "erts_process",
    },
    Source {
        file: "erts_process/src/ssi/raw.rs",
        krate: "erts_process",
    },
    Source {
        file: "drv/src/thr_queue.rs",
        krate: "drv",
    },
    Source {
        file: "drv/src/thr_queue/raw.rs",
        krate: "drv",
    },
    Source {
        file: "drv/src/misc_aux_work.rs",
        krate: "drv",
    },
    Source {
        file: "drv/src/misc_aux_work/raw.rs",
        krate: "drv",
    },
    Source {
        file: "vm/src/erl_process/poll_spin.rs",
        krate: "vm",
    },
];

/// Items of a shipped file that is too much of the runtime to be walked as a whole. Each is named by
/// the start of its first line and ends with the first line that closes it at the same depth.
struct Lift {
    file: &'static str,
    /// The module of this crate that its `crate::` names.
    krate: &'static str,
    /// The module of this crate that has them, after the names they need from others.
    module: &'static str,
    items: &'static [&'static str],
}

const LIFTS: &[Lift] = &[
    Lift {
        file: "nif/src/resources.rs",
        krate: "nif",
        module: "nif_resources",
        items: &[
            "struct InEffect {",
            "impl Drop for InEffect {",
            "pub(crate) struct TypeOwner {",
            "impl TypeOwner {",
            "impl Drop for TypeOwner {",
            "pub(crate) struct ResourceType {",
            "impl Drop for ResourceType {",
            "pub(crate) struct OpenedType {",
            "fn have_callbacks(",
            "impl ResourceType {",
            "fn opened_again(",
            "pub(crate) fn prepare_opened_rt(",
            "pub(crate) fn commit_opened_rt(",
            "pub struct RetiredOwners(",
            "impl RetiredOwners {",
        ],
    },
    Lift {
        file: "nif/src/raw.rs",
        krate: "nif",
        module: "nif_raw",
        items: &[
            "pub(crate) fn steal_resource_type(",
            "pub(crate) fn free_type_owner(",
            "pub(crate) fn free_type_owner_later(",
        ],
    },
    Lift {
        file: "nif/src/raw.rs",
        krate: "nif",
        module: "nif_module",
        items: &[
            "    pub unsafe fn deref_nifmod(",
            "    pub unsafe fn deref_dynlib(",
        ],
    },
    Lift {
        file: "nif/src/lib.rs",
        krate: "nif",
        module: "nif_module",
        items: &["    pub fn ref_nifmod(", "    pub fn ref_dynlib("],
    },
    Lift {
        file: "vm/src/erl_process/scheduler.rs",
        krate: "vm",
        module: "scheduler_wait",
        items: &[
            "struct SysSchedule {",
            "erts_cache_aligned! {\n    static SYS_SCHEDULE",
            "fn prepare_for_sys_schedule(",
            "fn clear_sys_scheduling(",
            "fn scheduler_wait(",
        ],
    },
    Lift {
        file: "vm/src/erl_process/run_queue.rs",
        krate: "vm",
        module: "run_queue",
        items: &["    pub(crate) fn wake_scheduler("],
    },
    Lift {
        file: "vm/src/erl_process/aux_work.rs",
        krate: "vm",
        module: "scheduler_data",
        items: &[
            "    pub(crate) fn schedule_aux_work_wakeup(",
            "    fn handle_delayed_aux_work_wakeup(",
        ],
    },
    Lift {
        file: "erts_process/src/aux_work.rs",
        krate: "erts_process",
        module: "aux_work",
        items: &[
            "pub const ERTS_SSI_AUX_WORK_DELAYED_AW_WAKEUP:",
            "pub const ERTS_DELAYED_WAKEUP_INFINITY:",
            "pub const ERTS_DELAYED_WAKEUP_REDUCTIONS:",
            "#[derive(Clone, Copy)]\npub struct DelayedAuxWorkWakeupJob {",
            "pub struct DelayedAuxWorkWakeup {",
        ],
    },
    Lift {
        file: "erts_process/src/erl_poll.rs",
        krate: "poll",
        module: "poll",
        items: &[
            "pub const ERTS_POLL_NO_TIMEOUT:",
            "const ERTS_POLL_NOT_WOKEN:",
            "const ERTS_POLL_WOKEN:",
            "const ERTS_POLL_WOKEN_INTR:",
            "fn wake_poller(",
            "fn woke_up(",
            "fn erts_poll_wait(",
            "fn erts_poll_interrupt(",
            "fn write_wakeup(",
            "fn cleanup_wakeup_pipe(",
        ],
    },
    Lift {
        file: "erts_process/src/erl_poll.rs",
        krate: "poll",
        module: "poll_control",
        items: &["    fn wake_poller("],
    },
];

/// The type whose methods a module of lifted items has.
const METHODS: &[(&str, &str)] = &[
    ("nif_module", "ErtsModuleNif"),
    ("run_queue", "ErtsRunQueue"),
    ("scheduler_data", "ErtsSchedulerData"),
    ("poll_control", "PollControl"),
];

fn lift(lift: &Lift, text: &str) -> String {
    let mut lifted = String::new();
    for item in lift.items {
        let start = format!("\n{item}");
        assert_eq!(
            text.matches(&start).count(),
            1,
            "{} no longer has exactly one {item:?}",
            lift.file
        );
        let depth = &item[..item.len() - item.trim_start().len()];
        let end = format!("{depth}}}");
        for line in text[text.find(&start).unwrap() + 1..].lines() {
            lifted.push_str(line);
            lifted.push('\n');
            if line == end || (line.starts_with(item) && line.ends_with(';')) {
                break;
            }
        }
    }
    lifted
}

/// Configuration: the Linux futex paths and the AArch64 orderings on every host. The latter are
/// the weaker ones: x86-64 has a full barrier wherever they have a fence.
const CONFIGURATION: &[(&str, &str)] = &[
    ("cfg(test)", "cfg(not(walked))"),
    ("cfg(all(test,", "cfg(all(not(walked),"),
    ("cfg(not(target_os = \"macos\"))", "cfg(walked)"),
    ("cfg(target_os = \"macos\")", "cfg(not(walked))"),
    ("cfg(not(target_arch = \"aarch64\"))", "cfg(not(walked))"),
    ("cfg(target_arch = \"aarch64\")", "cfg(walked)"),
    ("cfg(target_arch = \"x86_64\")", "cfg(not(walked))"),
    (
        "cfg(any(target_arch = \"x86\", target_arch = \"x86_64\"))",
        "cfg(not(walked))",
    ),
    (
        "cfg(not(any(target_arch = \"x86\", target_arch = \"x86_64\")))",
        "cfg(walked)",
    ),
    ("asm!(\"isb sy\"", "asm!(\"\""),
];

/// What a thread observes or waits on.
const MODEL: &[(&str, &str)] = &[
    ("std::sync::atomic", "crate::model::atomic"),
    ("std::thread::yield_now", "crate::model::yield_now"),
    ("std::hint::spin_loop", "crate::model::yield_now"),
    ("rustix::thread::futex", "crate::model::futex"),
    ("rustix::io::Errno", "crate::model::futex::Errno"),
    ("libc::malloc", "crate::model::malloc"),
    (
        "libc::pthread_setspecific",
        "crate::model::pthread_setspecific",
    ),
    ("thread_local! {", "crate::model_thread_local! {"),
];

fn prepare(file: &str, krate: &str, shipped: &str) -> String {
    let mut text = shipped.to_owned();
    for (nr, fault) in FAULTS.iter().enumerate() {
        if fault.file != file {
            continue;
        }
        assert_eq!(
            text.matches(fault.shipped).count(),
            1,
            "planted fault {:?}: {file} no longer has exactly one\n{}",
            fault.name,
            fault.shipped
        );
        // The marker keeps later replacements of `crate::` away from this path.
        let planted = fault
            .planted
            .replace("PLANTED", &format!("@model::planted({nr})"));
        text = text.replace(fault.shipped, &planted);
    }
    text = text.replace("crate::", &format!("crate::{krate}::"));
    text = text.replace("@model::", "crate::model::");
    text = text.replace("arinsal_thr_progress::", "crate::thr_progress::");
    text = text.replace("arinsal_erts_process::", "crate::erts_process::");
    text = text.replace(
        "arinsal_alloc::",
        &format!("crate::{krate}::arinsal_alloc::"),
    );
    for (from, to) in CONFIGURATION.iter().chain(MODEL) {
        text = text.replace(from, to);
    }
    // The macro of a crate root is found by path; here the root is a module.
    if file == "thr_progress/src/cache_line.rs" {
        text = text.replace("#[macro_export]", "");
        text.push_str("\npub(crate) use erts_cache_aligned;\n");
    } else if file == "thr_progress/src/lib.rs" {
        text.push_str("\npub(crate) use cache_line::erts_cache_aligned;\n");
    }
    text
}

/// A name that came in by another path would stay a real atomic, which no walk sees.
fn assert_walked(file: &str, text: &str) {
    let shipped = text.split("#[cfg(not(walked))]\nmod tests").next().unwrap();
    let mut code = String::new();
    for line in shipped.lines() {
        code.push_str(line.split("//").next().unwrap());
        code.push('\n');
    }
    let code = code
        .replace("crate::model::atomic", "")
        .replace("asm!(\"\"", "");
    for name in [
        "core::sync",
        "sync::atomic",
        "sync::{",
        "sync::Mutex",
        "sync::RwLock",
        "sync::Condvar",
        "spin_loop",
        "thread::yield",
        "thread::park",
        "SYS_futex",
        "cfg(target_",
        "cfg!(target_",
        "asm!(\"",
    ] {
        assert!(!code.contains(name), "{file}: {name} is not replaced");
    }
}

/// Text that has changed is an error of the tests, not of `cargo build` in the workspace: that
/// builds this package, too, but without its tests.
fn main() {
    let shipped = Path::new(&env::var("OUT_DIR").unwrap()).join("shipped.rs");
    if let Err(changed) = std::panic::catch_unwind(prepare_all) {
        let text = changed
            .downcast_ref::<String>()
            .map_or("build.rs failed", String::as_str);
        fs::write(shipped, format!("compile_error!({text:?});\n")).unwrap();
    }
}

fn prepare_all() {
    let crates = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    println!("cargo::rustc-check-cfg=cfg(walked)");
    println!("cargo::rustc-cfg=walked");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=copies.rs");
    println!("cargo::rerun-if-changed=faults.rs");
    let mut files = BTreeSet::new();
    let read = |file: &str| {
        let path = crates.join(file);
        println!("cargo::rerun-if-changed={}", path.display());
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"))
    };
    for source in SOURCES {
        let target = out.join(source.file);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let text = prepare(source.file, source.krate, &read(source.file));
        assert_walked(source.file, &text);
        fs::write(target, text).unwrap();
        files.insert(source.file);
    }
    let mut modules = BTreeMap::<_, String>::new();
    for from in LIFTS {
        let items = lift(from, &prepare(from.file, from.krate, &read(from.file)));
        assert_walked(from.file, &items);
        modules.entry(from.module).or_default().push_str(&items);
        files.insert(from.file);
    }
    for (module, mut items) in modules {
        if let Some((_, methods_of)) = METHODS.iter().find(|(name, _)| *name == module) {
            items = format!("impl {methods_of} {{\n{items}}}\n");
        }
        fs::write(out.join(module).with_extension("rs"), items).unwrap();
    }
    for fault in FAULTS {
        assert!(
            files.contains(fault.file),
            "planted fault {:?}: no such file",
            fault.name
        );
    }
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    for copy in COPIES {
        assert_eq!(
            words(&read(copy.file))
                .matches(&words(copy.shipped))
                .count(),
            1,
            "{} no longer has exactly one\n{}\nwhich src/{} does in its place",
            copy.file,
            copy.shipped,
            copy.copy
        );
    }
    // The rest of this crate is pollsets, whose system calls are in src/poll.rs, and aux work.
    fs::write(
        out.join("erts_process/src/lib.rs"),
        "pub mod ssi;\npub(crate) use crate::poll as erl_poll;\n\
         pub(crate) use crate::scheduler::{ErtsAuxWorkData, erts_get_scheduler_id};\n\
         const CONTEXT_REDS_SYS: u32 = 4000;\nuse std::cell::Cell;\n\
         include!(concat!(env!(\"OUT_DIR\"), \"/aux_work.rs\"));\n",
    )
    .unwrap();
    // The queue of miscellaneous auxiliary work.
    fs::write(
        out.join("drv/src/lib.rs"),
        "pub mod misc_aux_work;\npub mod thr_queue;\n\
         pub(crate) use crate::{alloc as arinsal_alloc, erts_process::ssi, thr_progress};\n",
    )
    .unwrap();
    // What a scheduler has beside its sleep is in src/scheduler.rs.
    fs::write(
        out.join("vm/src/lib.rs"),
        "use crate::scheduler::*;\n#[path = \"erl_process/poll_spin.rs\"]\npub mod poll_spin;\n\
         include!(concat!(env!(\"OUT_DIR\"), \"/scheduler_wait.rs\"));\n\
         pub fn wait(esdp: &ErtsSchedulerData, rq: &mut run_queue::RqHold<'_>) {\n\
         scheduler_wait(esdp, &mut 0, rq);\n}\n\
         /// A wait in the pollset that a process ended at once.\n\
         pub fn short_wait(esdp: &ErtsSchedulerData) {\n\
         poll_spin::poll_ended(esdp, false, 0, 0);\n}\n",
    )
    .unwrap();
    // The process, of which the locks see the lock word and the pid, is in src/process_lock.rs.
    fs::write(
        out.join("term/src/lib.rs"),
        "pub mod erl_process_lock;\npub(crate) use crate::process_lock::{NativeAbi, arinsal_alloc};\n",
    )
    .unwrap();
    // `#[path]` takes a literal only.
    let modules: String = ["thr_progress", "erts_process", "term", "drv", "vm"]
        .map(|krate| {
            format!(
                "#[path = {:?}]\npub mod {krate};\n",
                out.join(krate).join("src/lib.rs")
            )
        })
        .concat();
    fs::write(out.join("shipped.rs"), modules).unwrap();
}
