#!/usr/bin/env python3
"""Run one vendored OTP suite against OTP and Arinsal and update the results table (tmp/otp_suites/RESULTS.md, not tracked)."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
TOOLS = ROOT / "tools/otp_suites"
OTP = ROOT / "third_party/otp"
HELPERS = OTP / "lib/common_test/test_server"
RESULTS_DIR = ROOT / "tmp/otp_suites"
RESULTS = RESULTS_DIR / "RESULTS.md"
RESULTS_BEAMASM = RESULTS_DIR / "RESULTS_BEAMASM.md"
PILOT = "big tuple map binary bs_match_bin bs_match_int bs_match_misc bs_match_tail bs_construct bs_utf fun exception guard receive ref num_bif list_bif float op small hash persistent_term atomics counters unique".split()


# Exit status of a command killed at its time limit, as coreutils `timeout` reports it.
TIMED_OUT = 124
# How long a case may outlive its arinsal_case_timeout_cth limit before the node is killed.
CASE_GRACE = 60.0
CASE_START = re.compile(r"^ARINSAL_CASE_START (\S+) (\d+)$")
CASE_END = re.compile(r"^ARINSAL_CASE_END (\S+)$")

# A port closes only when its output is written. Two ends of one connection in one node, both with
# full queues and nobody left to read (gen_tcp_misc:bidirectional_traffic), never get there, not in
# erl either, and halt/0 waits for them without a limit. After this one, in milliseconds, the node
# exits with 255; the results are read from the logs, which are complete by then.
HALT = "halt(0, [{flush_timeout, 20000}])."


def run(cmd: list[str], timeout: int, **kwargs: object) -> subprocess.CompletedProcess[str]:
    """Run cmd in its own process group and kill the whole group at the time limit.

    A node that reports a case through arinsal_case_timeout_cth is also killed when that
    case outlives its limit by CASE_GRACE, and the output then ends with
    `ARINSAL_CASE_HANG <case>`.
    """
    proc = subprocess.Popen(
        cmd,
        text=True,
        errors="replace",
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        stdin=subprocess.DEVNULL,
        start_new_session=True,
        **kwargs,
    )
    lines: list[str] = []
    running: dict[str, float] = {}
    lock = threading.Lock()

    def read() -> None:
        assert proc.stdout is not None
        for line in proc.stdout:
            with lock:
                lines.append(line)
                if started := CASE_START.match(line.strip()):
                    running[started.group(1)] = time.monotonic() + int(started.group(2)) / 1000 + CASE_GRACE
                elif ended := CASE_END.match(line.strip()):
                    running.pop(ended.group(1), None)

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    deadline = time.monotonic() + timeout
    note = ""
    while True:
        try:
            code = proc.wait(timeout=1)
            break
        except subprocess.TimeoutExpired:
            pass
        now = time.monotonic()
        with lock:
            late = sorted(case for case, until in running.items() if now > until)
        if late or now > deadline:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()
            if late:
                code = 1
                note = f"\nARINSAL_CASE_HANG {late[0]}\n"
            else:
                code = TIMED_OUT
                note = f"\nkilled after {timeout} s\n"
            break
    reader.join(timeout=10)
    with lock:
        out = "".join(lines)
    return subprocess.CompletedProcess(cmd, code, out + note)


def compile_helpers(build: pathlib.Path) -> None:
    if not (OTP / "erts/emulator/test").is_dir() or not HELPERS.is_dir():
        raise RuntimeError(
            f"OTP test suites missing under {OTP}; run ./tools/otp_sources.sh dev"
        )
    srcs = sorted(HELPERS.glob("*.erl")) + [TOOLS / "arinsal_case_timeout_cth.erl"]
    cp = run(["erlc", "-W0", "-I", str(HELPERS), "-o", str(build), *map(str, srcs)], 120)
    if cp.returncode:
        raise RuntimeError(f"helper compile failed ({cp.returncode}):\n{cp.stdout[-4000:]}")


def otp_root() -> pathlib.Path:
    configured = os.environ.get("ARINSAL_OTP_ROOT")
    if configured:
        root = pathlib.Path(configured)
        if root.is_dir():
            return root
        raise RuntimeError(f"ARINSAL_OTP_ROOT is not a directory: {root}")

    erl = shutil.which("erl")
    if erl is None:
        raise RuntimeError("cannot locate OTP root: set ARINSAL_OTP_ROOT or put erl on PATH")
    proc = run([erl, "-noshell", "-eval", "io:format(\"~s\",[code:root_dir()]),halt()."], 30)
    if proc.returncode:
        raise RuntimeError(f"cannot locate OTP root using {erl}: {proc.stdout}")
    root = pathlib.Path(proc.stdout.strip())
    if not root.is_dir():
        raise RuntimeError(f"erl reported a missing OTP root: {root}")
    return root


def shadow_root(arinsal: pathlib.Path, directory: pathlib.Path) -> pathlib.Path:
    """An OTP root whose `erl` is Arinsal.

    Peer nodes started by a suite run `os:find_executable("erl")`, and the runtime puts
    `$ROOTDIR/erts-*/bin` first in PATH, so in the plain OTP root every peer would be OTP.
    """
    root = otp_root()
    shadow = directory / "otp"
    for entry in root.iterdir():
        if entry.name != "bin" and not entry.name.startswith("erts-"):
            (shadow / entry.name).parent.mkdir(parents=True, exist_ok=True)
            (shadow / entry.name).symlink_to(entry)
    bins = [pathlib.Path("bin")]
    for erts in root.glob("erts-*"):
        (shadow / erts.name).mkdir(parents=True)
        for entry in erts.iterdir():
            if entry.name != "bin":
                (shadow / erts.name / entry.name).symlink_to(entry)
        bins.append(pathlib.Path(erts.name) / "bin")
    for relative in bins:
        (shadow / relative).mkdir(parents=True, exist_ok=True)
        for entry in (root / relative).iterdir():
            (shadow / relative / entry.name).symlink_to(entry)
        (shadow / relative / "erl").unlink()
        (shadow / relative / "erl").symlink_to(arinsal)
        child_setup = arinsal.parent / "erl_child_setup"
        if child_setup.is_file() and (shadow / relative / "erl_child_setup").is_symlink():
            (shadow / relative / "erl_child_setup").unlink()
            (shadow / relative / "erl_child_setup").symlink_to(child_setup)
    return shadow


def build_native(name: str, source_dir: pathlib.Path) -> None:
    data = source_dir / f"{name}_SUITE_data"
    source = data / "Makefile.src"
    if not source.is_file():
        return
    root = otp_root()
    ei = next((root / "lib").glob("erl_interface-*/include"), None)
    ei_lib = next((root / "lib").glob("erl_interface-*/lib"), None)
    # macOS already declares sys_nerr/sys_errlist with const-qualified types;
    # use the system strerror() instead of port_test.c's legacy fallback.
    defs = "-DHAVE_ISFINITE -DHAVE_UNISTD_H -DHAVE_STRERROR" if name in {"port", "port_bif"} else "-DHAVE_ISFINITE -DHAVE_UNISTD_H"
    erts_internal = next(root.glob("erts-*/include/internal"), root / "usr/include/internal")
    # macOS needs -bundle/-undefined dynamic_lookup; GNU ld builds a plain shared object.
    darwin = sys.platform == "darwin"
    cc = "clang" if darwin else "cc"
    shlib_ldflags = "-bundle -undefined dynamic_lookup" if darwin else "-shared"
    values = {
        "CC": cc, "LD": cc, "SHLIB_LD": cc,
        "CFLAGS": "-O2 -fPIC", "SHLIB_CFLAGS": "-O2 -fPIC",
        "CROSSLDFLAGS": "", "SHLIB_LDFLAGS": shlib_ldflags,
        "SHLIB_LDLIBS": "", "SHLIB_EXTRA_LDFLAGS": "", "SHLIB_EXTRA_LDLIBS": "",
        "DEFS": defs, "LIBS": "", "EI_CFLAGS": f"-I{ei}" if ei else "",
        "EI_LDFLAGS": f"-L{ei_lib}" if ei_lib else "",
        "erl_include": str(root / "usr/include"),
        "erl_interface_include": str(ei) if ei else "",
        "erl_interface_eilib": str(ei_lib / "libei.a") if ei_lib and (ei_lib / "libei.a").is_file() else ("-lei" if ei else ""),
        "erl_interface_sock_libs": "", "erl_interface_threadlib": "-lpthread", "erl_interface_mk_include": str(ei_lib.parent / "src/eidefs.mk") if ei_lib else "",
        "erts_lib_make_ethread": str(erts_internal / "ethread.mk"),
        "erts_lib_make_internal": str(erts_internal / "erts_internal.mk"),
        "erts_lib_include_internal": str(erts_internal),
        "erts_lib_include_internal_generated": str(erts_internal),
        "WSL": "",
        "dll": ".so", "obj": ".o", "exe": "", "EMULATOR": "beam",
        "erl_name": "erl",
        "SHLIB_RULES": ".SUFFIXES: .so .o .c\n.c.so:\n\t" + cc + " " + shlib_ldflags + " -fPIC " + defs + " $(SHLIB_EXTRA_CFLAGS) -DUSE_THREADS -D_THREAD_SAFE -D_REENTRANT -DPOSIX_THREADS -I" + str(erts_internal) + " -I" + str(root / "usr/include") + (" -I" + str(ei) if ei else "") + (" -L" + str(ei_lib) + " -lei" if ei_lib and name == "binary" else "") + " -o $@ $<",
    }
    makefile = source.read_text(encoding="utf-8")
    for key, value in values.items():
        makefile = makefile.replace(f"@{key}@", value)
    makefile = re.sub(r"^\s*include\s*$", "", makefile, flags=re.MULTILINE)
    generated = data / "Makefile"
    generated.write_text(makefile, encoding="utf-8")
    proc = run(["make", "-f", "Makefile"], 120, cwd=data)
    if proc.returncode:
        raise RuntimeError(f"native build failed for {name}_SUITE ({proc.returncode}):\n{proc.stdout[-4000:]}")


# Test directory searched first; set by the `app:suite` form of the suite argument.
PREFERRED_BASE: pathlib.Path | None = None
APP_BASES = {"erts": "erts/emulator/test", "kernel": "lib/kernel/test", "stdlib": "lib/stdlib/test"}


def suite_dir(name: str) -> pathlib.Path:
    bases = [OTP / "erts/emulator/test", OTP / "lib/kernel/test", OTP / "lib/stdlib/test"]
    if PREFERRED_BASE is not None:
        bases.insert(0, PREFERRED_BASE)
    for base in bases:
        if (base / f"{name}_SUITE.erl").is_file():
            return base
    raise ValueError(f"suite not found: {name}_SUITE.erl")


def referenced_suite_sources(name: str) -> list[pathlib.Path]:
    """Find suite modules called by this suite and recursively by its helpers."""
    sources: dict[str, pathlib.Path] = {}
    root_module = f"{name}_SUITE"
    pending = [root_module]
    while pending:
        module = pending.pop()
        if module in sources:
            continue
        source = suite_dir(module.removesuffix("_SUITE")) / f"{module}.erl"
        sources[module] = source
        text = source.read_text(encoding="utf-8", errors="replace")
        for referenced in re.findall(r"\b([a-z][A-Za-z0-9_]*_SUITE):[A-Za-z0-9_']+", text):
            if referenced not in sources:
                try:
                    suite_dir(referenced.removesuffix("_SUITE"))
                except ValueError:
                    continue
                pending.append(referenced)
    return [source for module, source in sorted(sources.items()) if module != root_module]


def run_one(exe: str, name: str, logdir: pathlib.Path, build: pathlib.Path, limit: int, beamasm: bool = False, extra: str = "", skip: tuple[str, ...] = ()) -> tuple[int, str]:
    logdir.mkdir(parents=True, exist_ok=True)
    original = suite_dir(name)
    with tempfile.TemporaryDirectory(prefix=f"otp-{name}-source-") as source_temp:
        directory = pathlib.Path(source_temp) / "test"
        shutil.copytree(original, directory)
        build_native(name, directory)
        # Precompile with erlc so both runtimes load the same .beam files; otherwise ct
        # compiles the suite inside the runtime under test (minutes in the interpreter).
        helper_suites = referenced_suite_sources(name)
        sources = sorted(str(p) for p in directory.glob("*.erl") if p.name == f"{name}_SUITE.erl" or not p.name.endswith("_SUITE.erl"))
        sources.extend(map(str, helper_suites))
        if sources:
            include_dirs = {directory, HELPERS, *(pathlib.Path(source).parent for source in helper_suites)}
            include_args = [arg for include in sorted(include_dirs) for arg in ("-I", str(include))]
            required = {str(directory / f"{name}_SUITE.erl"), *(str(path) for path in helper_suites)}
            for source in sources:
                cp = run(
                    ["erlc", "-W0", "+debug_info", *include_args, "-pa", str(build), "-o", str(directory), source],
                    600,
                )
                if cp.returncode:
                    if source in required:
                        raise RuntimeError(f"suite/helper compile failed ({cp.returncode}) for {source}:\n{cp.stdout[-4000:]}")
                    print(f"erlc warning for {name} ({pathlib.Path(source).name}): {cp.stdout[-800:]}", file=sys.stderr, flush=True)
            for helper in helper_suites:
                if not (directory / f"{helper.stem}.beam").is_file():
                    raise RuntimeError(f"helper suite did not compile: {helper.name}")
            # A source whose module does not match its file name (code_a_test.erl defines
            # code_b_test) never compiles to <stem>.beam; drop it so ct's make step does not
            # fail the whole suite, as OTP's own test makefiles only build listed modules.
            suite_text = (directory / f"{name}_SUITE.erl").read_text(encoding="utf-8", errors="replace")
            for src in directory.glob("*.erl"):
                if not (directory / f"{src.stem}.beam").is_file():
                    if src.stem in suite_text:
                        # The suite reads this source itself (code_SUITE compiles code_a_test
                        # to a binary in init_per_suite), so keep it, and keep ct's own make
                        # step away: it would fail the run on the module name mismatch.
                        if "auto_compile" not in extra:
                            extra += ",{auto_compile,false}"
                    else:
                        src.unlink()
        if skip:
            # Only a test specification can skip cases; ct_hooks and auto_compile are spec terms too.
            cases = ",".join(f"'{case}'" for case in skip)
            expr = (
                "R=ct:run_testspec([{suites,\"" + str(directory) + "\"," + name + "_SUITE},"
                + "{skip_cases,\"" + str(directory) + "\"," + name + "_SUITE,[" + cases + "],\"hangs on Arinsal\"},"
                + "{logdir,\"" + str(logdir) + "\"}" + extra + "]), io:format(\"OTP_SUITE_RESULT=~p~n\",[R]), " + HALT
            )
        else:
            expr = (
                "R=ct:run_test([{dir,\"" + str(directory) + "\"},{suite," + name
                + "_SUITE},{logdir,\"" + str(logdir) + "\"}" + extra + "]), io:format(\"OTP_SUITE_RESULT=~p~n\",[R]), " + HALT
            )
        # `-noinput` must follow `-noshell`: user_sup applies repeated user
        # configuration flags in order, and a later `-noshell` restores cooked input.
        # Peers started with ?CT_PEER connect through distribution, so the test node is alive.
        node_name = f"otp_suite_{name}_{os.getpid()}_{'erl' if exe == 'erl' else 'arinsal'}"
        cmd = [exe, "-noshell", "-noinput", "-sname", node_name, "-pa", str(build), "-pa", str(directory), "-eval", expr]
        env = os.environ.copy()
        if exe != "erl":
            env["ARINSAL_OTP_ROOT"] = str(shadow_root(pathlib.Path(exe).resolve(), pathlib.Path(source_temp)))
        result = run(cmd, limit, env=env)
        (logdir / "runner-output.log").write_text(result.stdout, encoding="utf-8", errors="replace")
        keep = os.environ.get("ARINSAL_RUNNER_LOG")
        if keep and exe != "erl":
            pathlib.Path(keep).write_text(result.stdout, encoding="utf-8", errors="replace")
        return result.returncode, result.stdout


def parse_results(logdir: pathlib.Path, suite: str) -> tuple[dict[str, tuple[str, str]], str]:
    logs = list(logdir.glob("ct_run*/**/suite.log"))
    if not logs:
        return {}, "no Common Test suite.log; " + (logdir / "runner-output.log").read_text(errors="replace")[-800:].replace("\n", " ")
    content = logs[0].read_text(encoding="utf-8", errors="replace")
    cases: dict[str, tuple[str, str]] = {}
    current: str | None = None
    current_module: str | None = None
    pending: str | None = None

    def save() -> None:
        nonlocal pending, current, current_module
        lifecycle = current in {"init_per_suite", "end_per_suite", "init_per_testcase", "end_per_testcase"} or bool(current and re.match(r"(?:init|end)_per_group", current))
        if current and current_module == suite + "_SUITE" and not lifecycle and pending is not None:
            m = re.match(r"(ok|passed|failed|skipped|auto_skipped):?\s*(.*)", pending)
            if m:
                status, reason = m.groups()
                # A case run in several groups (gen_tcp_misc's inet and socket backends) keeps
                # the result of a group that ran it over a group that skipped it.
                skip = status in ("skipped", "auto_skipped")
                if not (skip and current in cases):
                    cases[current] = ("ok" if status in ("ok", "passed") else status, reason.strip())
        pending = None
        current = None
        current_module = None

    for line in content.splitlines():
        if line.startswith("=case          "):
            save()
            case_ref = line.split(None, 1)[1].strip()
            current_module, _, current = case_ref.partition(":")
            current = current.strip("'")
        elif line.startswith("=result        "):
            pending = line.split(None, 1)[1].strip()
        elif pending is not None and line.startswith("="):
            save()
        elif pending is not None and line[:1].isspace():
            pending += " " + line.strip()
    save()
    return cases, ""


def parse_elapsed(logdir: pathlib.Path, suite: str) -> dict[str, float]:
    """Per-case wall time (seconds) from the Common Test suite.log."""
    out: dict[str, float] = {}
    current = None
    for log in logdir.glob("ct_run*/**/suite.log"):
        for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("=case          "):
                module, _, case = line.split(None, 1)[1].strip().partition(":")
                current = case.strip("'") if module == suite + "_SUITE" else None
            elif line.startswith("=elapsed       ") and current:
                try:
                    out[current] = float(line.split(None, 1)[1].rstrip("s"))
                except ValueError:
                    pass
                current = None
    return out


# The erl reference result only changes with the vendored suite sources, so it is cached
# outside the repo and keyed by a hash of those sources.
ERL_CACHE = pathlib.Path(os.environ.get("ARINSAL_ERL_CACHE", pathlib.Path(tempfile.gettempdir()) / "arinsal/otp-suites"))


def erl_cache_key(name: str) -> str:
    h = hashlib.sha256()
    h.update(pathlib.Path(__file__).read_bytes())
    base = suite_dir(name)
    files = [base / f"{name}_SUITE.erl", *sorted(HELPERS.glob("*.erl"))]
    data = base / f"{name}_SUITE_data"
    if data.is_dir():
        files += sorted(p for p in data.rglob("*") if p.is_file() and p.name != "Makefile" and p.suffix not in (".o", ".so", ".beam"))
    for f in files:
        h.update(str(f.relative_to(OTP)).encode())
        h.update(f.read_bytes())
    return h.hexdigest()[:16]


def erl_reference(
    name: str,
    build: pathlib.Path,
    limit: int,
    use_cache: bool,
    partial_filter: str = "",
) -> tuple[int, dict[str, tuple[str, str]], str, dict[str, float]]:
    path = ERL_CACHE / f"{name}-{erl_cache_key(name)}.json"
    if use_cache and path.is_file():
        d = json.loads(path.read_text())
        cases = {k.strip("'"): tuple(v) for k, v in d["cases"].items()}
        elapsed = {k.strip("'"): value for k, value in d["elapsed"].items()}
        return d["rc"], cases, d["meta"], elapsed
    with tempfile.TemporaryDirectory(prefix=f"otp-{name}-erl-") as ed:
        erl_dir = pathlib.Path(ed)
        erc, eout = run_one("erl", name, erl_dir, build, limit, extra=partial_filter)
        ecases, emeta = parse_results(erl_dir, name)
        if not ecases:
            emeta = emeta or eout[-600:].replace("\n", " ")
        elapsed = parse_elapsed(erl_dir, name)
    if ecases and erc == 0 and not partial_filter:
        ERL_CACHE.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps({"rc": erc, "cases": ecases, "meta": emeta, "elapsed": elapsed}))
    return erc, ecases, emeta, elapsed


def hung_case(output: str) -> str | None:
    """The case arinsal_case_timeout_cth halted the node on, if any."""
    match = re.search(r"^ARINSAL_CASE_HANG (\S+)$", output, re.MULTILINE)
    return match.group(1).strip("'") if match else None


def timeout_hook(elapsed: dict[str, float], floor: float, factor: float) -> str:
    limits = ",".join(f"'{c}'=>{int(max(floor, factor * t) * 1000)}" for c, t in sorted(elapsed.items()))
    return ",{ct_hooks,[{arinsal_case_timeout_cth,[{limits,#{" + limits + "}},{default," + str(int(floor * 1000)) + "}]}]}"


def first_failure(logdir: pathlib.Path) -> str:
    files = list(logdir.glob("ct_run*/**/suite.log"))
    if not files:
        out = (logdir / "runner-output.log").read_text(encoding="utf-8", errors="replace")
        return next((x.strip() for x in out.splitlines() if "Error" in x or "failed" in x.lower()), "run did not produce a suite log")
    for line in files[0].read_text(encoding="utf-8", errors="replace").splitlines():
        if line.startswith("=result        ") and not re.search(r"=result\s+(?:ok|passed)", line):
            return line.split(None, 1)[1].strip()
    return ""


def update_table(name: str, erl: dict[str, tuple[str, str]], arin: dict[str, tuple[str, str]], erl_meta: str, arin_meta: str, erl_rc: int, arin_rc: int, erl_dir: pathlib.Path, arin_dir: pathlib.Path, results_path: pathlib.Path = RESULTS) -> None:
    entries = []
    cases = sorted(set(erl) | set(arin))
    if not cases:
        entries.append(f"| `{name}_SUITE` | 0 | 0 | 0 | 0 | {arin_rc} | {erl_meta or 'no cases'}; {arin_meta or 'no Arinsal testcase results'} |")
    else:
        eok = sum(s == "ok" for s, _ in erl.values())
        aok = sum(s == "ok" for s, _ in arin.values())
        mismatch = [c for c in cases if erl.get(c, ("",))[0] == "ok" and arin.get(c, ("missing",))[0] != "ok"]
        def first_line(value: tuple[str, str]) -> str:
            status, reason = value
            summary = re.split(r", \[\{", reason, maxsplit=1)[0].strip()
            summary = summary[:180] + ("…" if len(summary) > 180 else "")
            return f"{status} {summary}".strip()

        detail = "; ".join(f"{c}: {first_line(arin.get(c, ('missing', '')))}" for c in mismatch)
        if not detail:
            detail = f"first failure: {first_failure(arin_dir)}" if arin_rc else "none"
        if not arin and cases and not arin_rc:
            suite_failure = first_failure(arin_dir)
            if suite_failure:
                detail = f"{detail}; suite-level: {suite_failure}"
        entries.append(f"| `{name}_SUITE` | {len(cases)} | {eok}/{len(cases)} | {aok}/{len(cases)} | {len(mismatch)} | {arin_rc} | {detail.replace('|', '&#124;')} |")
    import fcntl
    results_path.parent.mkdir(parents=True, exist_ok=True)
    # Parallel suite runs update the same table; serialise the read-modify-write.
    lock = open(str(results_path) + ".lock", "w")
    fcntl.flock(lock, fcntl.LOCK_EX)
    old = results_path.read_text(encoding="utf-8") if results_path.exists() else "# OTP 29.1.1 suite pilot results\n\n| Suite | Cases | erl pass | Arinsal pass | erl-pass/Arinsal-not | Arinsal exit | First failure line / notes |\n|---|---:|---:|---:|---:|---:|---|\n"
    lines = [line for line in old.splitlines() if not line.startswith(f"| `{name}_SUITE` |")]
    lines.extend(" ".join(entry.split()) for entry in entries)
    header = lines[:3]
    rows = sorted((line for line in lines[3:] if line.count("|") >= 2), key=lambda line: line.split("|", 2)[1].strip())
    results_path.write_text("\n".join(header + rows) + "\n", encoding="utf-8")
    lock.close()


def _acquire_global_slot() -> None:
    # Machine-wide limit on concurrent suite runs (each run keeps erl and Arinsal busy).
    import fcntl, os, time
    d = "/tmp/arinsal-suite-slots"
    os.makedirs(d, exist_ok=True)
    slots = int(os.environ.get("ARINSAL_SUITE_SLOTS", "2"))
    while True:
        for i in range(slots):
            fd = os.open(f"{d}/slot{i}.lock", os.O_CREAT | os.O_RDWR, 0o666)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                globals()["_SUITE_SLOT_FD"] = fd
                return
            except BlockingIOError:
                os.close(fd)
        time.sleep(3)


GATE = TOOLS / "gate.txt"
UNSTABLE = TOOLS / "unstable.txt"
BASELINE_DIR = TOOLS / "baseline"


def unstable_cases(entry: str) -> dict[str, str]:
    """Cases of one suite listed in unstable.txt, with the reason."""
    cases = {}
    for line in UNSTABLE.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        name, _, reason = line.strip().partition(" ")
        suite, _, case = name.rpartition(":")
        if suite == entry:
            cases[case] = reason.strip()
    return cases


def gate_suites() -> list[tuple[str, float]]:
    """The `app:suite` entries of gate.txt with the seconds each takes on CI."""
    entries = []
    for line in GATE.read_text(encoding="utf-8").splitlines():
        fields = line.split("#", 1)[0].split()
        if fields:
            entries.append((fields[0], float(fields[1]) if len(fields) > 1 else 60.0))
    return entries


def shard(entries: list[tuple[str, float]], index: int, count: int) -> list[str]:
    """The index-th of count shards: each suite, longest first, joins the least loaded shard."""
    loads = [0.0] * count
    shards: list[list[str]] = [[] for _ in range(count)]
    for entry, seconds in sorted(entries, key=lambda item: -item[1]):
        least = min(range(count), key=lambda k: (loads[k], k))
        shards[least].append(entry)
        loads[least] += seconds
    return shards[index - 1]


def baseline_path(entry: str) -> pathlib.Path:
    app, _, name = entry.rpartition(":")
    return BASELINE_DIR / f"{app or 'erts'}_{name}.tsv"


def write_baseline(entry: str, erl: dict[str, tuple[str, str]], arin: dict[str, tuple[str, str]], elapsed: dict[str, float]) -> None:
    path = baseline_path(entry)
    path.parent.mkdir(parents=True, exist_ok=True)
    rows = ["# case\terl\tarinsal\terl_seconds"]
    for case in sorted(set(erl) | set(arin)):
        erl_status = erl.get(case, ("missing", ""))[0]
        arinsal_status = arin.get(case, ("missing", ""))[0]
        rows.append(f"{case}\t{erl_status}\t{arinsal_status}\t{elapsed.get(case, 0.0):.3f}")
    path.write_text("\n".join(rows) + "\n", encoding="utf-8")


def read_baseline(entry: str) -> tuple[dict[str, tuple[str, str]], dict[str, str], dict[str, float]]:
    """Erl statuses, Arinsal statuses and erl case times recorded for one suite."""
    path = baseline_path(entry)
    if not path.is_file():
        raise RuntimeError(f"no baseline {path.relative_to(ROOT)}; record one with --baseline")
    erl: dict[str, tuple[str, str]] = {}
    arin: dict[str, str] = {}
    elapsed: dict[str, float] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line or line.startswith("#"):
            continue
        case, erl_status, arinsal_status, seconds = line.split("\t")
        erl[case] = (erl_status, "")
        arin[case] = arinsal_status
        elapsed[case] = float(seconds)
    return erl, arin, elapsed


def select_base(entry: str) -> str:
    """Point suite lookup at the entry's application and return the suite name."""
    global PREFERRED_BASE
    app, _, name = entry.rpartition(":")
    # `kernel:code` picks lib/kernel/test/code_SUITE over the erts suite of the same name.
    PREFERRED_BASE = OTP / APP_BASES[app] if app else None
    return name.removesuffix("_SUITE")


def main() -> int:
    _acquire_global_slot()
    parser = argparse.ArgumentParser()
    parser.add_argument("suite", help="suite basename without _SUITE, `app:suite`, all-pilot, or gate (every suite in gate.txt)")
    parser.add_argument("--timeout", type=int, default=1800)
    parser.add_argument("--arinsal", default=None, help="Arinsal binary (default target/release/arinsal, or target/fastrel/arinsal with --fast)")
    parser.add_argument("--fast", action="store_true", help="build and use the fastrel profile (quick incremental builds for iteration; gates use release)")
    parser.add_argument("--beamasm", action="store_true", help="write RESULTS_BEAMASM.md instead of RESULTS.md")
    parser.add_argument("--case", default="", help="comma-separated test cases: compare these cases, using cached erl results when available; do not touch RESULTS.md")
    parser.add_argument("--group", default="", help="compare only this group, using cached erl results when available")
    parser.add_argument("--no-erl-cache", action="store_true", help="rerun the erl reference instead of using the cache")
    parser.add_argument("--case-floor", type=float, default=20.0, help="minimum per-case limit in seconds")
    parser.add_argument("--case-factor", type=float, default=10.0, help="per-case limit = max(floor, factor * erl case time)")
    parser.add_argument("--baseline", action="store_true", help="after the run, record each suite's case results in tools/otp_suites/baseline")
    parser.add_argument("--check", action="store_true", help="run Arinsal only and fail when a case the baseline passes does not pass")
    parser.add_argument("--shard", default="", help="K/N: run the K-th of N shards of about equal time")
    parser.add_argument("--keep-logs", default="", help="with --check: copy the Common Test logs of runs with failing cases into this directory")
    args = parser.parse_args()
    if args.check and (args.baseline or args.case or args.group):
        parser.error("--check runs whole suites against the baseline; drop --baseline, --case and --group")
    results_path = RESULTS_BEAMASM if args.beamasm else RESULTS
    if args.suite == "all-pilot":
        timed = [(entry, 60.0) for entry in PILOT]
    elif args.suite == "gate":
        timed = gate_suites()
    else:
        timed = [(args.suite, 60.0)]
    entries = [entry for entry, _ in timed]
    if args.shard:
        index, count = (int(part) for part in args.shard.split("/"))
        entries = shard(timed, index, count)
    partial = bool(args.case or args.group)
    if args.baseline and partial:
        parser.error("--baseline records whole suites; drop --case and --group")
    # CARGO_TARGET_DIR lets a container keep its Linux build output outside the bind-mounted tree.
    target_dir = pathlib.Path(os.environ["CARGO_TARGET_DIR"]) if os.environ.get("CARGO_TARGET_DIR") else ROOT / "target"
    arinsal = args.arinsal or str(target_dir / ("fastrel/arinsal" if args.fast else "release/arinsal"))
    build_args = ["-p", "arinsal_erl_main", "-p", "arinsal_vm", "--bin", "arinsal", "--bin", "erl_child_setup"]
    if args.fast:
        result = run(["cargo", "build", "--profile", "fastrel", *build_args], 1800, cwd=ROOT)
        if result.returncode:
            print(result.stdout[-4000:], file=sys.stderr)
            return result.returncode
    elif args.arinsal is None:
        # Always rebuild (a no-op when current) so a run never tests a stale binary.
        result = run(["cargo", "build", "--release", *build_args], 1800, cwd=ROOT)
        if result.returncode:
            print(result.stdout[-4000:], file=sys.stderr)
            return result.returncode
    regressions: list[str] = []
    with tempfile.TemporaryDirectory(prefix="otp-suites-build-") as temp:
        build = pathlib.Path(temp)
        compile_helpers(build)
        for entry in entries:
            name = select_base(entry)
            suite_started = time.time()
            try:
                if args.check:
                    regressions += check_suite(entry, name, arinsal, build, args)
                    continue
                partial_filter = ""
                if args.case:
                    partial_filter += ",{testcase,[" + ",".join(
                        f"'{case.strip()}'" for case in args.case.split(",") if case.strip()
                    ) + "]}"
                if args.group:
                    partial_filter += ",{group,'" + args.group + "'}"
                erc, ecases, emeta, elapsed = erl_reference(
                    name,
                    build,
                    args.timeout,
                    not args.no_erl_cache,
                    partial_filter,
                )
                # Cases erl does not pass need no generous limit (e.g. erl itself hits a 9-minute timetrap).
                passing = {c: t for c, t in elapsed.items() if ecases.get(c, ("",))[0] == "ok"}
                extra = timeout_hook(passing, args.case_floor, args.case_factor)
                extra += partial_filter
                with tempfile.TemporaryDirectory(prefix=f"otp-{name}-arinsal-") as ad:
                    hangs: list[str] = []
                    while True:
                        arin_dir = pathlib.Path(ad) / f"run{len(hangs)}"
                        started = time.time()
                        arc, aout = run_one(arinsal, name, arin_dir, build, args.timeout, args.beamasm, extra, tuple(hangs))
                        if arc < 0:
                            report_crash(name, arc, extra, started)
                        acases, ameta = parse_results(arin_dir, name)
                        hang = hung_case(aout)
                        # A baseline run goes on without a case that hangs, so the cases after it count.
                        if not (args.baseline and hang and hang not in hangs and len(hangs) < 5):
                            break
                        print(f"{name}_SUITE: {hang} hangs on Arinsal; running the suite without it", flush=True)
                        hangs.append(hang)
                    acases.update({case: ("hang", "") for case in hangs})
                    if partial:
                        for c in sorted(acases):
                            e, a = ecases.get(c, ("missing", "")), acases[c]
                            mark = "OK " if a[0] == "ok" or e[0] != "ok" else "BAD"
                            print(f"{mark} {c}: erl={e[0]} arinsal={a[0]} {a[1][:300]}", flush=True)
                        apass = sum(s == "ok" for s, _ in acases.values())
                        print(f"{name}_SUITE partial: arinsal={apass}/{len(acases)} rc={arc}", flush=True)
                        if not acases:
                            print("  arinsal:", (ameta or aout[-600:].replace("\n", " "))[:600], flush=True)
                        continue
                    if not args.fast:  # fastrel runs are for iteration; only release runs update the table
                        with tempfile.TemporaryDirectory(prefix=f"otp-{name}-erl-") as ed:
                            update_table(name, ecases, acases, emeta, ameta, erc, arc, pathlib.Path(ed), arin_dir, results_path)
                    if args.baseline:
                        if not ecases:
                            raise RuntimeError(f"erl produced no case results for {name}_SUITE: {emeta[:600]}")
                        write_baseline(entry, ecases, acases, elapsed)
                    write_cases(name, ecases, acases)
                    epass = sum(s == "ok" for s, _ in ecases.values())
                    apass = sum(s == "ok" for s, _ in acases.values())
                    print(f"{name}_SUITE: erl={epass}/{len(ecases)} rc={erc}; arinsal={apass}/{len(acases)} rc={arc}", flush=True)
                    if not ecases:
                        print("  erl:", emeta[:600], flush=True)
                    if not acases:
                        print("  arinsal:", (ameta or aout[-600:].replace("\n", " "))[:600], flush=True)
            except Exception as exc:
                print(f"{name}_SUITE: harness error: {exc}", file=sys.stderr, flush=True)
                if args.check:
                    regressions.append(f"{entry}: harness error: {exc}")
                    continue
                if partial:
                    continue
                with tempfile.TemporaryDirectory(prefix=f"otp-{name}-error-") as error_dir:
                    error_path = pathlib.Path(error_dir)
                    update_table(name, {}, {}, str(exc), str(exc), 1, 1, error_path, error_path, results_path)
            finally:
                print(f"{entry}: {time.time() - suite_started:.0f} s", flush=True)
    if args.check:
        report_check(regressions)
        return 1 if regressions else 0
    return 0


def report_crash(name: str, code: int, extra: str, started: float) -> None:
    # A crash must never go unnoticed: name the crash reports this run produced.
    reports = sorted(
        p for p in (pathlib.Path.home() / "Library/Logs/DiagnosticReports").glob("arinsal*.ips")
        if p.stat().st_mtime >= started
    )
    print(f"CRASH {name}_SUITE rc={code} reports={[str(p) for p in reports] or 'none'}", flush=True)
    crash_dir = ROOT / "tmp/otp_cases"
    crash_dir.mkdir(parents=True, exist_ok=True)
    with open(crash_dir / f"{name}.crash.txt", "a", encoding="utf-8") as out:
        out.write(f"{time.strftime('%F %T')} rc={code} filter={extra[-200:]!r} reports={[str(p) for p in reports]}\n")


def write_cases(name: str, erl: dict[str, tuple[str, str]], arin: dict[str, tuple[str, str]]) -> None:
    # Per-case results, so failing case names survive the temporary log dirs.
    cases_dir = ROOT / "tmp/otp_cases"
    cases_dir.mkdir(parents=True, exist_ok=True)
    with open(cases_dir / f"{name}.tsv", "w", encoding="utf-8") as out:
        for c in sorted(set(erl) | set(arin)):
            e, a = erl.get(c, ("missing", "")), arin.get(c, ("missing", ""))
            reason = a[1][:300].replace("\t", " ").replace("\n", " ")
            out.write(f"{c}\t{e[0]}\t{a[0]}\t{reason}\n")


def case_placement(logdir: pathlib.Path, suite: str) -> tuple[set[str], set[str]]:
    """Cases a run reached at the top level and inside groups, from its suite.log."""
    top: set[str] = set()
    grouped: set[str] = set()
    depth = 0
    for log in logdir.glob("ct_run*/**/suite.log"):
        for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
            if not line.startswith("=case          "):
                continue
            module, _, case = line.split(None, 1)[1].strip().partition(":")
            case = case.strip("'")
            if module != suite + "_SUITE":
                continue
            if case == "init_per_group":
                depth += 1
            elif case == "end_per_group":
                depth = max(depth - 1, 0)
            elif not re.match(r"(init|end)_per_(suite|testcase)$", case):
                (grouped if depth else top).add(case)
    return top, grouped


def rerun_filters(name: str, cases: set[str], top: set[str], grouped: set[str]) -> list[str]:
    """Common Test options that run these cases again where the first run had them.

    `{group, all}` with `{testcase, ...}` runs a case in every group that has it, but skips
    top-level cases, and a suite without groups/0 rejects it; those go in a plain run.
    """
    if any(case not in top and case not in grouped for case in cases):
        # The first run never reached the case, so where it lives is unknown: run it all.
        return [""]
    source = (suite_dir(name) / f"{name}_SUITE.erl").read_text(encoding="utf-8", errors="replace")
    has_groups = re.search(r"^groups\(\)\s*->", source, re.MULTILINE) is not None
    in_groups = sorted(case for case in cases if case in grouped) if has_groups else []
    plain = sorted(case for case in cases if case not in grouped or case in top or not has_groups)
    listed = lambda chosen: ",{testcase,[" + ",".join(f"'{case}'" for case in chosen) + "]}"
    return ([",{group,all}" + listed(in_groups)] if in_groups else []) + ([listed(plain)] if plain else [])


def check_suite(entry: str, name: str, arinsal: str, build: pathlib.Path, args: argparse.Namespace) -> list[str]:
    """Run one suite on Arinsal and list the baseline-passing cases that no longer pass.

    Those cases run once more, where the first run had them, and only cases that fail
    both runs count, as nextest's gate profile retries a failed test once.
    """
    erl, expected, elapsed = read_baseline(entry)
    unstable = unstable_cases(entry)
    hangs = tuple(case for case, status in sorted(expected.items()) if status == "hang")
    passing = {case: seconds for case, seconds in elapsed.items() if erl[case][0] == "ok"}
    extra = timeout_hook(passing, args.case_floor, args.case_factor)

    def attempt(number: int, label: str, run_extra: str, skip: tuple[str, ...]) -> dict[str, tuple[str, str]]:
        with tempfile.TemporaryDirectory(prefix=f"otp-{name}-arinsal-") as ad:
            arin_dir = pathlib.Path(ad)
            started = time.time()
            code, output = run_one(arinsal, name, arin_dir, build, args.timeout, args.beamasm, run_extra, skip)
            if code < 0:
                report_crash(name, code, run_extra, started)
            actual, meta = parse_results(arin_dir, name)
            hang = hung_case(output)
            if hang:
                print(f"  {hang} outlived its limit; the node was killed", flush=True)
                actual[hang] = ("hang", "the node was killed after the case outlived its limit")
            if number == 1:
                placement.update(zip(("top", "grouped"), case_placement(arin_dir, name)))
            failed = [case for case, (status, _) in actual.items() if status != "ok"]
            unchecked = [case for case in unstable if actual.get(case, ("missing", ""))[0] != "ok"]
            if args.keep_logs and (failed if number > 1 else (required_failures(actual) or unchecked)):
                keep_logs(arin_dir, pathlib.Path(args.keep_logs) / name / label)
        passed = sum(status == "ok" for status, _ in actual.values())
        print(f"{entry}: arinsal={passed}/{len(actual)} baseline={sum(s == 'ok' for s in expected.values())} rc={code} ({label})", flush=True)
        if not actual:
            print("  arinsal:", (meta or output[-600:].replace("\n", " "))[:600], flush=True)
        return actual

    def required_failures(actual: dict[str, tuple[str, str]]) -> dict[str, tuple[str, str]]:
        return {
            case: actual.get(case, ("missing", ""))
            for case, status in expected.items()
            if status == "ok" and case not in unstable and actual.get(case, ("missing", ""))[0] != "ok"
        }

    placement: dict[str, set[str]] = {}
    results = attempt(1, "run1", extra, hangs)
    failing = required_failures(results)
    if failing:
        rerun: dict[str, tuple[str, str]] = {}
        filters = rerun_filters(name, set(failing), placement.get("top", set()), placement.get("grouped", set()))
        for number, case_filter in enumerate(filters, start=2):
            # A whole-suite rerun skips the recorded hangs again.
            skip = hangs if not case_filter else ()
            for case, result in attempt(number, f"run{number}", extra + case_filter, skip).items():
                # A case run in several groups fails if any of them fails.
                if case not in rerun or rerun[case][0] == "ok":
                    rerun[case] = result
        failing = {case: rerun.get(case, ("missing", "")) for case in failing if rerun.get(case, ("missing", ""))[0] != "ok"}
        results.update(rerun)
    write_cases(name, erl, results)
    for case, reason in sorted(unstable.items()):
        print(f"  unstable, not checked: {case} {results.get(case, ('missing', ''))[0]} ({reason})", flush=True)
    fixed = [case for case, status in sorted(expected.items()) if status != "ok" and results.get(case, ("",))[0] == "ok"]
    if fixed:
        print(f"  now passing, not in the baseline: {', '.join(fixed)}", flush=True)
    regressions = []
    for case, (status, reason) in sorted(failing.items()):
        summary = re.split(r", \[\{", reason, maxsplit=1)[0].strip()[:300]
        regressions.append(f"{entry}:{case}: {status} {summary}".rstrip())
    return regressions


KEPT_FILE_LIMIT = 10 * 1024 * 1024


def keep_logs(source: pathlib.Path, destination: pathlib.Path) -> None:
    """Copy one run's Common Test logs and runner output, leaving out files over 10 MB."""

    def large(directory: str, names: list[str]) -> list[str]:
        paths = ((name, pathlib.Path(directory) / name) for name in names)
        return [name for name, path in paths if path.is_file() and not path.is_symlink() and path.stat().st_size > KEPT_FILE_LIMIT]

    shutil.copytree(source, destination, ignore=large, symlinks=True, dirs_exist_ok=True)
    print(f"  kept the logs in {destination}", flush=True)


def report_check(regressions: list[str]) -> None:
    text = "\n".join(f"- {line}" for line in regressions) if regressions else "No regressions against the baseline."
    print("\n" + ("Regressions:\n" + text if regressions else text), flush=True)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as out:
            out.write("### OTP suites\n\n" + text + "\n")


if __name__ == "__main__":
    raise SystemExit(main())
