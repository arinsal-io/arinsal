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
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
TOOLS = ROOT / "tools/otp_suites"
OTP = ROOT / "third_party/otp"
HELPERS = OTP / "lib/common_test/test_server"
RESULTS_DIR = ROOT / "tmp/otp_suites"
RESULTS = RESULTS_DIR / "RESULTS.md"
RESULTS_BEAMASM = RESULTS_DIR / "RESULTS_BEAMASM.md"
PILOT = "big tuple map binary bs_match_bin bs_match_int bs_match_misc bs_match_tail bs_construct bs_utf fun exception guard receive ref num_bif list_bif float op small hash persistent_term atomics counters unique".split()


def run(cmd: list[str], timeout: int, **kwargs: object) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["timeout", "--signal=KILL", str(timeout), *cmd],
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        stdin=subprocess.DEVNULL,
        check=False,
        **kwargs,
    )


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
        "SHLIB_RULES": ".SUFFIXES: .so .o .c\n.c.so:\n\t" + cc + " " + shlib_ldflags + " -fPIC " + defs + " -DUSE_THREADS -D_THREAD_SAFE -D_REENTRANT -DPOSIX_THREADS -I" + str(erts_internal) + " -I" + str(root / "usr/include") + (" -I" + str(ei) if ei else "") + (" -L" + str(ei_lib) + " -lei" if ei_lib and name == "binary" else "") + " -o $@ $<",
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


def run_one(exe: str, name: str, logdir: pathlib.Path, build: pathlib.Path, limit: int, beamasm: bool = False, extra: str = "") -> tuple[int, str]:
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
        expr = (
            "R=ct:run_test([{dir,\"" + str(directory) + "\"},{suite," + name
            + "_SUITE},{logdir,\"" + str(logdir) + "\"}" + extra + "]), io:format(\"OTP_SUITE_RESULT=~p~n\",[R]), halt()."
        )
        # `-noinput` must follow `-noshell`: user_sup applies repeated user
        # configuration flags in order, and a later `-noshell` restores cooked input.
        cmd = [exe, "-noshell", "-noinput", "-pa", str(build), "-pa", str(directory), "-eval", expr]
        env = os.environ.copy()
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


def main() -> int:
    _acquire_global_slot()
    parser = argparse.ArgumentParser()
    parser.add_argument("suite", help="suite basename without _SUITE, or all-pilot")
    parser.add_argument("--timeout", type=int, default=1800)
    parser.add_argument("--arinsal", default=None, help="Arinsal binary (default target/release/arinsal, or target/fastrel/arinsal with --fast)")
    parser.add_argument("--fast", action="store_true", help="build and use the fastrel profile (quick incremental builds for iteration; gates use release)")
    parser.add_argument("--beamasm", action="store_true", help="write RESULTS_BEAMASM.md instead of RESULTS.md")
    parser.add_argument("--case", default="", help="comma-separated test cases: compare these cases, using cached erl results when available; do not touch RESULTS.md")
    parser.add_argument("--group", default="", help="compare only this group, using cached erl results when available")
    parser.add_argument("--no-erl-cache", action="store_true", help="rerun the erl reference instead of using the cache")
    parser.add_argument("--case-floor", type=float, default=20.0, help="minimum per-case limit in seconds")
    parser.add_argument("--case-factor", type=float, default=10.0, help="per-case limit = max(floor, factor * erl case time)")
    args = parser.parse_args()
    results_path = RESULTS_BEAMASM if args.beamasm else RESULTS
    global PREFERRED_BASE
    if ":" in args.suite:
        # `kernel:code` picks lib/kernel/test/code_SUITE over the erts suite of the same name.
        app, args.suite = args.suite.split(":", 1)
        PREFERRED_BASE = OTP / APP_BASES[app]
    suites = PILOT if args.suite == "all-pilot" else [args.suite.removesuffix("_SUITE")]
    partial = bool(args.case or args.group)
    # CARGO_TARGET_DIR lets a container keep its Linux build output outside the bind-mounted tree.
    target_dir = pathlib.Path(os.environ["CARGO_TARGET_DIR"]) if os.environ.get("CARGO_TARGET_DIR") else ROOT / "target"
    arinsal = args.arinsal or str(target_dir / ("fastrel/arinsal" if args.fast else "release/arinsal"))
    if args.fast:
        result = run(["cargo", "build", "--profile", "fastrel", "-p", "arinsal-cli"], 1800, cwd=ROOT)
        if result.returncode:
            print(result.stdout[-4000:], file=sys.stderr)
            return result.returncode
    elif args.arinsal is None:
        # Always rebuild (a no-op when current) so a run never tests a stale binary.
        result = run(["cargo", "build", "--release", "-p", "arinsal-cli"], 1800, cwd=ROOT)
        if result.returncode:
            print(result.stdout[-4000:], file=sys.stderr)
            return result.returncode
    with tempfile.TemporaryDirectory(prefix="otp-suites-build-") as temp:
        build = pathlib.Path(temp)
        compile_helpers(build)
        for name in suites:
            try:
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
                    arin_dir = pathlib.Path(ad)
                    started = time.time()
                    arc, aout = run_one(arinsal, name, arin_dir, build, args.timeout, args.beamasm, extra)
                    if arc < 0:
                        # A crash must never go unnoticed: name the crash reports this run produced.
                        reports = sorted(
                            p for p in (pathlib.Path.home() / "Library/Logs/DiagnosticReports").glob("arinsal*.ips")
                            if p.stat().st_mtime >= started
                        )
                        print(f"CRASH {name}_SUITE rc={arc} reports={[str(p) for p in reports] or 'none'}", flush=True)
                        crash_dir = ROOT / "tmp/otp_cases"
                        crash_dir.mkdir(parents=True, exist_ok=True)
                        with open(crash_dir / f"{name}.crash.txt", "a", encoding="utf-8") as out:
                            out.write(f"{time.strftime('%F %T')} rc={arc} filter={extra[-200:]!r} reports={[str(p) for p in reports]}\n")
                    acases, ameta = parse_results(arin_dir, name)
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
                    # Per-case results, so failing case names survive the temporary log dirs.
                    cases_dir = ROOT / "tmp/otp_cases"
                    cases_dir.mkdir(parents=True, exist_ok=True)
                    with open(cases_dir / f"{name}.tsv", "w", encoding="utf-8") as out:
                        for c in sorted(set(ecases) | set(acases)):
                            e, a = ecases.get(c, ("missing", "")), acases.get(c, ("missing", ""))
                            reason = a[1][:300].replace("\t", " ").replace("\n", " ")
                            out.write(f"{c}\t{e[0]}\t{a[0]}\t{reason}\n")
                    epass = sum(s == "ok" for s, _ in ecases.values())
                    apass = sum(s == "ok" for s, _ in acases.values())
                    print(f"{name}_SUITE: erl={epass}/{len(ecases)} rc={erc}; arinsal={apass}/{len(acases)} rc={arc}", flush=True)
                    if not ecases:
                        print("  erl:", emeta[:600], flush=True)
                    if not acases:
                        print("  arinsal:", (ameta or aout[-600:].replace("\n", " "))[:600], flush=True)
            except Exception as exc:
                print(f"{name}_SUITE: harness error: {exc}", file=sys.stderr, flush=True)
                if partial:
                    continue
                with tempfile.TemporaryDirectory(prefix=f"otp-{name}-error-") as error_dir:
                    error_path = pathlib.Path(error_dir)
                    update_table(name, {}, {}, str(exc), str(exc), 1, 1, error_path, error_path, results_path)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
