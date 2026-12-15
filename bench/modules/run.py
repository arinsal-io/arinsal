#!/usr/bin/env python3
"""Library function benchmarks: ERTS vs Arinsal.

Each case runs in a fresh VM per runtime. The VM builds the case's input,
calls the function once (the result is compared between runtimes), runs
warm-up samples, measured samples, then the same loop with an empty body.
See docs/benchmarks/README.md for the method.

  run.py --erts <erl> --arinsal <erl> --calibrate   write iterations.term (ERTS only)
  run.py --erts <erl> --arinsal <erl> --smoke       every case once, K = 100, 5 samples
  run.py --erts <erl> --arinsal <erl>               full run, writes results.md/.json
"""
import argparse
import datetime
import fcntl
import json
import math
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
ITERATIONS = os.path.join(HERE, "iterations.term")
DOCS = os.path.join(REPO, "docs", "benchmarks")
RAW = os.path.join(REPO, "tmp", "bench_modules", "results.json")  # not committed

TARGET_NS = 10_000_000  # one sample takes 10 ms on ERTS
WARMUP = 50
EMPTY_WARMUP = 10
SAMPLES = 100
ROUNDS = 3
SMOKE_K = 100
SMOKE_SAMPLES = 5
FLAGS = ["+S", "1:1"]
CPUS = "4,12"
# The 1-min load allowed from other work. The benchmark's own VM keeps one
# CPU busy and adds OWN_LOAD to the 1-min load while a run is in progress.
LOAD_LIMIT = 1.0
OWN_LOAD = 1.0
TIMEOUT_S = 900

SECTIONS = [
    ("lists", "lists"),
    ("maps", "maps"),
    ("binary", "binary"),
    ("erlang", "erlang"),
    ("string", "string, unicode"),
    ("json", "json, base64, re"),
    ("ets", "ets"),
    ("data", "Data structures"),
    ("other", "Other"),
    ("elixir", "Elixir"),
]

LINUX = sys.platform.startswith("linux")
# One measuring run per machine: two runs at once share CPUs and spoil each other's numbers.
LOCK = os.path.join(tempfile.gettempdir(), "arinsal_bench_modules.lock")


def die(msg):
    sys.exit(f"run.py: {msg}")


def vm_env():
    env = dict(os.environ)
    for k in ("ERL_FLAGS", "ERL_AFLAGS", "ERL_ZFLAGS", "ERL_LIBS"):
        env.pop(k, None)
    return env


def vm_cmd(args, erl, mode_args):
    cmd = []
    if LINUX and shutil.which("taskset") and args.cpus:
        cmd += ["taskset", "-c", args.cpus]
    cmd += [erl] + FLAGS + ["-noshell", "-pa", args.ebin, "-pa", args.elixir_ebin,
                            "-run", "libbench", "main"] + mode_args
    return cmd


def run_vm(args, erl, mode_args):
    """Run one VM; return (ok, stdout lines, error text)."""
    try:
        p = subprocess.run(vm_cmd(args, erl, mode_args), stdout=subprocess.PIPE,
                           stderr=subprocess.PIPE, stdin=subprocess.DEVNULL, text=True,
                           errors="replace", env=vm_env(), timeout=TIMEOUT_S)
    except subprocess.TimeoutExpired:
        return False, [], f"timeout after {TIMEOUT_S} s"
    lines = p.stdout.splitlines()
    err = next((ln[6:] for ln in lines if ln.startswith("ERROR ")), None)
    if p.returncode != 0 or err:
        tail = " ".join((p.stderr.strip().splitlines() or lines or [""])[-2:])
        return False, lines, err or f"exit status {p.returncode}: {tail}"[:300]
    return True, lines, None


def take_machine_lock():
    """Wait for any other run.py measuring on this machine; the lock is held until exit."""
    f = open(LOCK, "a+")
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print(f"waiting for another benchmark run to finish ({LOCK})", flush=True)
        fcntl.flock(f, fcntl.LOCK_EX)
    return f


def compile_bench(args):
    erlc = os.path.join(os.path.dirname(args.erts), "erlc")
    if not os.path.exists(erlc):
        erlc = "erlc"
    os.makedirs(args.ebin, exist_ok=True)
    subprocess.run([erlc, "-o", args.ebin, os.path.join(HERE, "libbench.erl")], check=True)


def list_cases(args):
    ok, lines, err = run_vm(args, args.erts, ["list"])
    if not ok:
        die(f"listing cases failed: {err}")
    cases = []
    for ln in lines:
        if ln.startswith("CASE "):
            cid, section, fun, inp, kind = ln[5:].split("\t")
            cases.append({"id": cid, "section": section, "function": fun, "input": inp,
                          "loop": kind})
    if args.cases:
        want = set(args.cases.split(","))
        cases = [c for c in cases if c["id"] in want]
    return cases


def read_iterations():
    if not os.path.exists(ITERATIONS):
        die(f"{ITERATIONS} missing: run --calibrate first")
    ks = {}
    for m in re.finditer(r"^\{(\w+),\s*(\d+)\}\.", open(ITERATIONS).read(), re.M):
        ks[m.group(1)] = int(m.group(2))
    return ks


def calibrate(args, cases):
    ks = read_iterations() if args.cases and os.path.exists(ITERATIONS) else {}
    for c in cases:
        ok, lines, err = run_vm(args, args.erts, ["calibrate", c["id"], str(TARGET_NS)])
        if not ok:
            die(f"calibrating {c['id']} on ERTS failed: {err}")
        k = int(next(ln.split()[1] for ln in lines if ln.startswith("K ")))
        ks[c["id"]] = k
        print(f"{c['id']:40} K = {k}", flush=True)
    order = [c["id"] for c in list_cases(argparse.Namespace(**{**vars(args), "cases": None}))]
    with open(ITERATIONS, "w") as f:
        f.write("%% Calls per sample (K) for each case, written by run.py --calibrate:\n")
        f.write(f"%% one sample of K calls takes {TARGET_NS // 1_000_000} ms on ERTS. "
                "Both runtimes run the same K.\n")
        for cid in order:
            if cid in ks:
                f.write(f"{{{cid}, {ks[cid]}}}.\n")
    print(f"wrote {os.path.relpath(ITERATIONS, REPO)}")


def loadavg():
    try:
        return float(open("/proc/loadavg").read().split()[0])
    except OSError:
        return None


def percentile(sorted_vals, p):
    """Nearest-rank percentile."""
    n = len(sorted_vals)
    return sorted_vals[max(0, math.ceil(p / 100 * n) - 1)]


def parse_run(lines, k, samples):
    get = {ln.split(" ", 1)[0]: ln.split(" ", 1)[1] if " " in ln else "" for ln in lines}
    work = [int(x) for x in get["WORK"].split()]
    empty = [int(x) for x in get["EMPTY"].split()]
    cpu_work, cpu_empty = get["CPU"].split()
    hwm, rss = get["RSS"].split()
    empty_med = statistics.median(empty)
    per_call = sorted((w - empty_med) / k for w in work)
    r = {
        "result": get.get("RESULT", ""),
        "min": per_call[0], "p50": percentile(per_call, 50), "p90": percentile(per_call, 90),
        "p99": percentile(per_call, 99), "max": per_call[-1],
        "empty_p50": empty_med / k,
        "cpu": None, "rss_hwm_mb": None, "rss_mb": None,
        "work_ns": work, "empty_ns": empty,
    }
    if cpu_work != "na" and cpu_empty != "na":
        r["cpu"] = (int(cpu_work) - int(cpu_empty)) / (samples * k)
    if hwm != "na":
        r["rss_hwm_mb"] = int(hwm) / 1024
        r["rss_mb"] = int(rss) / 1024
    return r


def measure(args, cases, ks, rounds, warmup, samples, smoke):
    runtimes = [("erts", args.erts), ("arinsal", args.arinsal)]
    runs = {c["id"]: {"erts": [], "arinsal": []} for c in cases}
    errors = {c["id"]: {} for c in cases}
    max_load = 0.0
    for rnd in range(1, rounds + 1):
        for i, c in enumerate(cases, 1):
            k = SMOKE_K if smoke else ks.get(c["id"])
            if k is None:
                die(f"no K for {c['id']} in {ITERATIONS}: run --calibrate")
            load = loadavg()
            if load is not None:
                if load > LOAD_LIMIT + OWN_LOAD and max_load <= LOAD_LIMIT + OWN_LOAD:
                    print(f"warning: 1-min load {load:.2f} > {LOAD_LIMIT + OWN_LOAD:.2f}"
                          " (limit plus the benchmark's own VM)", flush=True)
                max_load = max(max_load, load)
            for name, erl in runtimes:
                ok, lines, err = run_vm(args, erl, ["run", c["id"], str(k), str(warmup),
                                                    str(min(warmup, EMPTY_WARMUP)), str(samples),
                                                    str(os.sysconf("SC_CLK_TCK"))])
                if ok:
                    try:
                        runs[c["id"]][name].append(parse_run(lines, k, samples))
                    except (KeyError, ValueError, IndexError) as e:
                        errors[c["id"]][name] = f"bad output: {e!r}"
                else:
                    errors[c["id"]][name] = err
            e = runs[c["id"]]["erts"][-1]["p50"] if runs[c["id"]]["erts"] else None
            a = runs[c["id"]]["arinsal"][-1]["p50"] if runs[c["id"]]["arinsal"] else None
            print(f"[round {rnd}/{rounds} {i}/{len(cases)}] {c['id']:36} "
                  f"erts {fmt(e):>12} arinsal {fmt(a):>12}"
                  + "".join(f"  {n} FAIL: {m}" for n, m in errors[c['id']].items()), flush=True)
    return runs, errors, max_load


def fmt(v, digits=2):
    return "" if v is None else f"{v:,.{digits}f}"


def med(rs, key):
    vals = [r[key] for r in rs if r.get(key) is not None]
    return statistics.median(vals) if vals else None


def summarize(cases, runs, errors):
    out = []
    for c in cases:
        cid = c["id"]
        er, ar = runs[cid]["erts"], runs[cid]["arinsal"]
        status, reason = "ok", None
        if errors[cid]:
            status = "FAIL"
            reason = "; ".join(f"{n}: {m}" for n, m in errors[cid].items())
        else:
            results = {r["result"] for r in er + ar}
            if len(results) != 1:
                status = "FAIL"
                reason = "result differs: ERTS " + short(er[0]["result"]) + \
                    " / Arinsal " + short(ar[0]["result"])
        row = {**c, "status": status, "error": reason}
        for name, rs in (("erts", er), ("arinsal", ar)):
            row[name] = {
                "p50": med(rs, "p50"), "p99": med(rs, "p99"), "cpu": med(rs, "cpu"),
                "rss_hwm_mb": med(rs, "rss_hwm_mb"),
                "rounds": [{k: v for k, v in r.items() if k != "result"} for r in rs],
            }
        e, a = row["erts"]["p50"], row["arinsal"]["p50"]
        row["speedup"] = e / a if e is not None and a is not None and a > 0 else None
        out.append(row)
    return out


def short(s, n=60):
    return s if len(s) <= n else s[:n] + "..."


def first_diff(a, b):
    i = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))
    return i


def smoke_report(cases, runs, errors):
    failed = 0
    for c in cases:
        cid = c["id"]
        er, ar = runs[cid]["erts"], runs[cid]["arinsal"]
        if errors[cid]:
            msg = "; ".join(f"{n}: {m}" for n, m in errors[cid].items())
            print(f"FAIL {cid}: {msg}")
            failed += 1
            continue
        a, b = er[0]["result"], ar[0]["result"]
        if a != b:
            i = first_diff(a, b)
            print(f"FAIL {cid}: result differs at char {i}: ERTS ...{a[max(0, i - 20):i + 40]}"
                  f" / Arinsal ...{b[max(0, i - 20):i + 40]}")
            failed += 1
        else:
            print(f"ok   {cid}")
    print(f"smoke: {len(cases) - failed}/{len(cases)} cases match, {failed} FAIL")
    return failed


# Machine header

def read(path):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return ""


def machine_header(args, max_load, date):
    parts = []
    if LINUX:
        cpuinfo = read("/proc/cpuinfo")
        model = re.search(r"^model name\s*:\s*(.+)$", cpuinfo, re.M)
        cores = {(p, c) for p, c in re.findall(
            r"^physical id\s*:\s*(\d+)$\n(?:.*\n)*?^core id\s*:\s*(\d+)$", cpuinfo, re.M)}
        threads = len(re.findall(r"^processor\s*:", cpuinfo, re.M))
        cpu0 = args.cpus.split(",")[0] if args.cpus else "0"
        maxf = read(f"/sys/devices/system/cpu/cpu{cpu0}/cpufreq/cpuinfo_max_freq").strip()
        gov = read(f"/sys/devices/system/cpu/cpu{cpu0}/cpufreq/scaling_governor").strip()
        mem = re.search(r"^MemTotal:\s*(\d+)", read("/proc/meminfo"), re.M)
        osname = re.search(r'^PRETTY_NAME="?([^"\n]+)', read("/etc/os-release"), re.M)
        parts.append(model.group(1).strip() if model else platform.processor())
        parts.append(f"{len(cores)} cores / {threads} threads")
        if maxf:
            parts.append(f"max {int(maxf) / 1e6:.2f} GHz")
        if gov:
            parts.append(f"governor {gov}")
        if mem:
            parts.append(f"{int(mem.group(1)) / 1024 / 1024:.1f} GiB RAM")
        parts.append(f"{osname.group(1) if osname else 'Linux'}, kernel {platform.release()}")
    else:
        parts.append(f"{platform.system()} {platform.release()} {platform.machine()}")
    parts.append(f"OTP {args.otp_version}")
    parts.append(f"Elixir {args.elixir_version}")
    parts.append(f"schedulers {FLAGS[1]} ({' '.join(FLAGS)})")
    parts.append(f"pinned to CPUs {args.cpus}" if LINUX and args.cpus else "not pinned")
    parts.append(date)
    parts.append(f"max 1-min load {max_load:.2f} (including the benchmark's own VM)")
    return ", ".join(parts)


def otp_version(erl):
    p = subprocess.run([erl, "-noshell", "-eval",
                        'R = erlang:system_info(otp_release), '
                        '{ok, V} = file:read_file(filename:join([code:root_dir(), "releases", R, '
                        '"OTP_VERSION"])), io:format("~s", [string:trim(V)]), halt().'],
                       stdout=subprocess.PIPE, text=True, env=vm_env(), stdin=subprocess.DEVNULL)
    return p.stdout.strip()


def elixir_version(ebin):
    m = re.search(r'\{vsn,\s*"([^"]+)"\}', read(os.path.join(ebin, "elixir.app")))
    return m.group(1) if m else "unknown"


# Output

def strip_samples(v):
    """Per-sample timings stay out of the raw file; it keeps min/p50/p90/p99/max per round."""
    if isinstance(v, dict):
        return {k: strip_samples(x) for k, x in v.items() if k not in ("work_ns", "empty_ns")}
    if isinstance(v, list):
        return [strip_samples(x) for x in v]
    return v


def write_results(args, rows, header, max_load):
    os.makedirs(DOCS, exist_ok=True)
    params = {"target_sample_ns": TARGET_NS, "warmup_samples": WARMUP,
              "empty_warmup_samples": EMPTY_WARMUP, "samples": SAMPLES, "rounds": ROUNDS,
              "flags": FLAGS, "cpus": args.cpus, "walk_inputs": 10000}
    os.makedirs(os.path.dirname(RAW), exist_ok=True)
    with open(RAW, "w") as f:
        json.dump({"header": header, "max_load": max_load, "params": params,
                   "cases": strip_samples(rows)}, f, indent=1)
        f.write("\n")

    render_md(rows, header, max_load)


def pct(e, a):
    """Arinsal relative to ERTS in percent: negative is less time, CPU or memory."""
    if e is None or a is None or e <= 0:
        return ""
    v = (a - e) / e * 100
    return f" ({'+' if v > 0 else '−' if v < 0 else '±'}{abs(v):.1f}%)"


def geo_pct(rows, key):
    pairs = [(r["erts"][key], r["arinsal"][key]) for r in rows
             if r["erts"].get(key) and r["arinsal"].get(key)
             and r["erts"][key] > 0 and r["arinsal"][key] > 0]
    if not pairs:
        return None
    return (math.exp(sum(math.log(a / e) for e, a in pairs) / len(pairs)) - 1) * 100


def signed(v):
    return f"{'+' if v > 0 else '−' if v < 0 else '±'}{abs(v):.1f}%"


def render_md(rows, header, max_load):
    ok = [r for r in rows if r["status"] == "ok" and r["speedup"]]
    faster = sum(1 for r in ok if r["arinsal"]["p50"] <= r["erts"]["p50"])
    md = ["# Library function benchmarks: results", "",
          f"{header}.", ""]
    if max_load > LOAD_LIMIT + OWN_LOAD:
        md += [f"**Warning: the 1-min load reached {max_load:.2f} (limit {LOAD_LIMIT:.2f} plus "
               f"{OWN_LOAD:.2f} for the benchmark's own VM) during this run; the numbers are "
               "not publishable.**", ""]
    md += ["Generated by `bench/modules/run.py`; method in [README.md](README.md).",
           "",
           "ns = wall-clock nanoseconds per call (p50 of 100 samples, loop cost removed, "
           "median of 3 rounds). The percentage after an Arinsal value is its difference from "
           "ERTS: (Arinsal − ERTS) / ERTS; negative means less time, CPU or memory than ERTS.",
           ""]
    if ok:
        md += [f"Arinsal is faster or equal in {faster} of {len(ok)} cases. Geometric mean "
               f"against ERTS: time {signed(geo_pct(ok, 'p50'))}, p99 {signed(geo_pct(ok, 'p99'))}"
               + (f", CPU {signed(geo_pct(ok, 'cpu'))}" if geo_pct(ok, 'cpu') is not None else "")
               + (f", RSS {signed(geo_pct(ok, 'rss_hwm_mb'))}"
                  if geo_pct(ok, 'rss_hwm_mb') is not None else "")
               + f". Failed cases: {len(rows) - len(ok)}.", ""]
    for key, title in SECTIONS:
        sec = [r for r in rows if r["section"] == key]
        if not sec:
            continue
        md += [f"## {title}", "",
               "| function | input | ERTS ns | Arinsal ns | p99 ERTS / Arinsal ns "
               "| CPU ns ERTS / Arinsal | RSS MB ERTS / Arinsal |",
               "|---|---|--:|--:|--:|--:|--:|"]
        for r in sec:
            e, a = r["erts"], r["arinsal"]
            if r["status"] != "ok":
                md.append(f"| `{r['function']}` | {r['input']} | {fmt(e.get('p50'))} | FAIL | | | |")
                continue
            md.append(f"| `{r['function']}` | {r['input']} | {fmt(e['p50'])} "
                      f"| {fmt(a['p50'])}{pct(e['p50'], a['p50'])} "
                      f"| {fmt(e['p99'])} / {fmt(a['p99'])}{pct(e['p99'], a['p99'])} "
                      f"| {fmt(e['cpu'])} / {fmt(a['cpu'])}{pct(e['cpu'], a['cpu'])} "
                      f"| {fmt(e['rss_hwm_mb'], 1)} / {fmt(a['rss_hwm_mb'], 1)}"
                      f"{pct(e['rss_hwm_mb'], a['rss_hwm_mb'])} |")
        fails = [r for r in sec if r["status"] != "ok"]
        if fails:
            md.append("")
            for r in fails:
                md.append(f"- FAIL `{r['function']}` ({r['input']}): {r['error']}")
        md.append("")
    with open(os.path.join(DOCS, "results.md"), "w") as f:
        f.write("\n".join(md))
    print(f"wrote {os.path.relpath(os.path.join(DOCS, 'results.md'), REPO)} "
          f"(raw: {os.path.relpath(RAW, REPO)})")


def cases_markdown(cases, ks):
    lines = ["| section | function | input | loop | K |", "|---|---|---|---|--:|"]
    for c in cases:
        lines.append(f"| {c['section']} | `{c['function']}` | {c['input']} | {c['loop']} "
                     f"| {ks.get(c['id'], '')} |")
    print("\n".join(lines))


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--erts", required=True, help="ERTS erl launcher")
    ap.add_argument("--arinsal", required=True, help="Arinsal erl launcher")
    ap.add_argument("--elixir-ebin", help="Elixir's lib/elixir/ebin (default: ask `elixir`)")
    ap.add_argument("--cpus", default=CPUS if LINUX else "",
                    help=f"taskset CPU list (default {CPUS}; empty: no pinning)")
    ap.add_argument("--cases", help="comma-separated case ids (default: all)")
    ap.add_argument("--ebin", default=os.path.join(REPO, "tmp", "bench_modules_ebin"),
                    help="where libbench.beam is compiled")
    mode = ap.add_mutually_exclusive_group()
    mode.add_argument("--calibrate", action="store_true", help="write iterations.term on ERTS")
    mode.add_argument("--smoke", action="store_true", help=f"K = {SMOKE_K}, {SMOKE_SAMPLES} "
                      "samples, compare results")
    mode.add_argument("--cases-md", action="store_true", help="print the cases table")
    mode.add_argument("--render", action="store_true",
                      help="rewrite results.md from the raw file of the last full run")
    args = ap.parse_args()
    if args.render:
        with open(RAW) as f:
            raw = json.load(f)
        render_md(raw["cases"], raw["header"], raw["max_load"])
        return

    args.erts = os.path.abspath(args.erts)
    args.arinsal = os.path.abspath(args.arinsal)
    if not args.elixir_ebin:
        p = subprocess.run(["elixir", "-e", "IO.puts(:code.lib_dir(:elixir))"],
                           stdout=subprocess.PIPE, text=True, env=vm_env())
        args.elixir_ebin = os.path.join(p.stdout.strip(), "ebin")
    args.elixir_ebin = os.path.realpath(args.elixir_ebin)
    if not os.path.exists(os.path.join(args.elixir_ebin, "Elixir.Enum.beam")):
        die(f"no Elixir ebin at {args.elixir_ebin}: pass --elixir-ebin")

    lock = take_machine_lock() if not args.cases_md else None  # noqa: F841 (held until exit)
    compile_bench(args)
    cases = list_cases(args)
    if args.cases_md:
        cases_markdown(cases, read_iterations())
        return
    if args.calibrate:
        calibrate(args, cases)
        return
    if args.smoke:
        runs, errors, _ = measure(args, cases, {}, 1, SMOKE_SAMPLES, SMOKE_SAMPLES, True)
        sys.exit(1 if smoke_report(cases, runs, errors) else 0)

    args.otp_version = otp_version(args.erts)
    args.elixir_version = elixir_version(args.elixir_ebin)
    date = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
    ks = read_iterations()
    runs, errors, max_load = measure(args, cases, ks, ROUNDS, WARMUP, SAMPLES, False)
    if max_load > LOAD_LIMIT + OWN_LOAD:
        print(f"warning: max 1-min load {max_load:.2f} > {LOAD_LIMIT + OWN_LOAD:.2f}: "
              "not publishable")
    rows = summarize(cases, runs, errors)
    write_results(args, rows, machine_header(args, max_load, date), max_load)


if __name__ == "__main__":
    main()
