#!/usr/bin/env python3
"""Library function benchmarks: ERTS vs Arinsal.

Each case runs in a fresh VM per runtime. The VM builds the case's input,
calls the function once (the result is compared between runtimes), runs
warm-up samples, then measured samples.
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
import queue
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
ITERATIONS = os.path.join(HERE, "iterations.term")
DOCS = os.path.join(REPO, "docs", "benchmarks")
RAW = os.path.join(REPO, "tmp", "bench_modules", "results.json")  # not committed

TARGET_NS = 10_000_000  # one sample takes 10 ms on ERTS
WARMUP = 50
# The time of a case moves between VM starts far more than between samples of
# one start (memory placement differs per start), so a case runs in many
# fresh VMs with few samples each.
SAMPLES = 30
STARTS = 10
# A difference counts when the Mann-Whitney U test over the per-start p50s
# rejects "same distribution" at this false discovery rate (Benjamini-Hochberg
# over all cases of the run).
FDR = 0.05
SMOKE_K = 100
SMOKE_SAMPLES = 5
FLAGS = ["+S", "1:1"]
CPUS = "4,12"
# The 1-min load allowed from other work. Each VM of the benchmark keeps one
# CPU busy and adds OWN_LOAD to the 1-min load while a run is in progress.
LOAD_LIMIT = 1.0
OWN_LOAD = 1.0
# The part of the pinned CPUs that other work may use, in percent of the run.
OTHER_LIMIT = 2.0
# Cases whose data does not fit in the L2 cache of a core use the shared L3
# cache and memory, so with several lanes they run alone, after the others.
SHARED_CACHE_BYTES = 512 * 1024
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


def vm_cmd(args, erl, mode_args, module="libbench"):
    cmd = []
    if LINUX and shutil.which("taskset") and args.cpus:
        cmd += ["taskset", "-c", args.cpus]
    cmd += [erl] + FLAGS + ["-noshell", "-pa", args.ebin, "-pa", args.elixir_ebin,
                            "-run", module, "main"] + mode_args
    return cmd


def run_vm(args, erl, mode_args, module="libbench"):
    """Run one VM; return (ok, stdout lines, error text)."""
    try:
        p = subprocess.run(vm_cmd(args, erl, mode_args, module), stdout=subprocess.PIPE,
                           stderr=subprocess.PIPE, stdin=subprocess.DEVNULL, text=True,
                           errors="replace", env=vm_env(), timeout=TIMEOUT_S)
    except subprocess.TimeoutExpired:
        return False, [], f"timeout after {TIMEOUT_S} s"
    return vm_outcome(p.returncode, p.stdout.splitlines(), p.stderr)


def vm_outcome(status, lines, stderr):
    err = next((ln[6:] for ln in lines if ln.startswith("ERROR ")), None)
    if status != 0 or err:
        tail = " ".join((stderr.strip().splitlines() or lines or [""])[-2:])
        return False, lines, err or f"exit status {status}: {tail}"[:300]
    return True, lines, None


def run_measured(args, erl, mode_args, counters=None):
    """Run one VM in `run` mode; return (ok, stdout lines, error text, counters or None).

    The VM prints READY after the warm-up and waits for "go", then prints DONE
    after the measured samples and waits for "stop". With `counters` (a file
    path) the VM runs under `perf stat` with the counters disabled, and they are
    enabled only between READY and DONE: they count the measured samples alone.
    """
    cmd = vm_cmd(args, erl, mode_args)
    ctl = ack = None
    if counters:
        ctl_r, ctl_w = os.pipe()
        ack_r, ack_w = os.pipe()
        ctl, ack = ctl_w, ack_r
        cmd = ["perf", "stat", "-D", "-1", f"--control=fd:{ctl_r},{ack_w}", "-x", ",",
               "-e", "instructions:u,cycles:u", "-o", counters, "--"] + cmd
    err_f = tempfile.TemporaryFile(mode="w+", errors="replace")
    p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err_f,
                         text=True, errors="replace", env=vm_env(), start_new_session=True,
                         pass_fds=(ctl_r, ack_w) if counters else ())
    if counters:
        os.close(ctl_r)
        os.close(ack_w)
    lines = queue.Queue()

    def reader():
        for ln in p.stdout:
            lines.put(ln.rstrip("\n"))
        lines.put(None)

    threading.Thread(target=reader, daemon=True).start()

    def perf_ctl(word):
        if ctl is not None:
            os.write(ctl, word + b"\n")
            os.read(ack, 64)

    out, deadline, timed_out = [], time.monotonic() + TIMEOUT_S, False
    try:
        while True:
            try:
                ln = lines.get(timeout=max(0.0, deadline - time.monotonic()))
            except queue.Empty:
                timed_out = True
                break
            if ln is None:
                break
            if ln == "READY":
                perf_ctl(b"enable")
                p.stdin.write("go\n")
                p.stdin.flush()
            elif ln == "DONE":
                perf_ctl(b"disable")
                p.stdin.write("stop\n")
                p.stdin.flush()
            else:
                out.append(ln)
        if timed_out:
            os.killpg(p.pid, signal.SIGKILL)
        p.wait()
    finally:
        for fd in (ctl, ack):
            if fd is not None:
                os.close(fd)
        if p.poll() is None:
            os.killpg(p.pid, signal.SIGKILL)
            p.wait()
    err_f.seek(0)
    stderr = err_f.read()
    err_f.close()
    if timed_out:
        return False, out, f"timeout after {TIMEOUT_S} s", None
    ok, out, err = vm_outcome(p.returncode, out, stderr)
    return ok, out, err, read_counters(counters) if ok and counters else None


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
    subprocess.run([erlc, "-o", args.ebin, os.path.join(HERE, "libbench.erl"),
                    os.path.join(HERE, "libbench_size.erl")], check=True)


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


def data_bytes(args, cases):
    """The memory of the terms and tables each case works on."""
    ok, lines, err = run_vm(args, args.erts, [c["id"] for c in cases], "libbench_size")
    if not ok:
        die(f"sizes of the cases failed: {err}")
    return {cid: int(n) for cid, n in (ln[5:].split("\t") for ln in lines
                                       if ln.startswith("SIZE "))}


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


def perf_works():
    """User-space instruction counting with `perf stat` (Linux only)."""
    if not LINUX or not shutil.which("perf"):
        return False
    p = subprocess.run(["perf", "stat", "-x", ",", "-e", "instructions:u", "true"],
                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    return p.returncode == 0 and re.match(r"\d+,", p.stderr.strip() or "x") is not None


def read_counters(path):
    """instructions:u and cycles:u from a `perf stat -x ,` file, or None."""
    vals = {}
    for ln in read(path).splitlines():
        f = ln.split(",")
        if len(f) > 2 and f[0].isdigit():
            vals[f[2].split(":")[0]] = int(f[0])
    return vals if {"instructions", "cycles"} <= vals.keys() else None


def cpu_seconds(args):
    """Seconds the pinned CPUs have been busy since boot, or None."""
    if not LINUX or not args.cpus:
        return None
    want = {f"cpu{n}" for n in re.split("[,;]", args.cpus)}
    ticks = 0
    for ln in read("/proc/stat").splitlines():
        f = ln.split()
        if f and f[0] in want:
            user, nice, system, _idle, _iowait, irq, softirq, steal = map(int, f[1:9])
            ticks += user + nice + system + irq + softirq + steal
    return ticks / os.sysconf("SC_CLK_TCK")


def own_seconds():
    """CPU seconds of the VMs that have ended."""
    t = os.times()
    return t.children_user + t.children_system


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
    cpu_work = get["CPU"].strip()
    hwm, rss = get["RSS"].split()
    per_call = sorted(w / k for w in work)
    r = {
        "result": get.get("RESULT", ""),
        "min": per_call[0], "p50": percentile(per_call, 50), "p90": percentile(per_call, 90),
        "p99": percentile(per_call, 99), "max": per_call[-1],
        "cpu": None, "rss_hwm_mb": None, "rss_mb": None,
        "work_ns": work, "per_call": per_call,
    }
    if cpu_work != "na":
        r["cpu"] = int(cpu_work) / (samples * k)
    if hwm != "na":
        r["rss_hwm_mb"] = int(hwm) / 1024
        r["rss_mb"] = int(rss) / 1024
    return r


def lanes(args):
    """The CPU lists that run cases at the same time, one VM on each: `--cpus 0,8;1,9`."""
    return args.cpus.split(";")


def own_load(args):
    return OWN_LOAD * len(lanes(args))


def measure(args, cases, ks, starts, warmup, samples, smoke):
    """Run every case `starts` times per runtime, each in a fresh VM; the runtimes alternate.

    With several lanes, each takes the next case of the round and runs both runtimes of it on
    its CPUs, one after the other, so that a neighbour disturbs both alike. With `perf` the
    instructions and cycles are counted only while the measured samples run (see run_measured).
    """
    runtimes = [("erts", args.erts), ("arinsal", args.arinsal)]
    runs = {c["id"]: {"erts": [], "arinsal": []} for c in cases}
    errors = {c["id"]: {} for c in cases}
    max_load = 0.0
    counting = not smoke and perf_works()
    clk = str(os.sysconf("SC_CLK_TCK"))
    talk = threading.Lock()

    def run_case(lane, counters, rnd, i, c):
        nonlocal max_load
        k = SMOKE_K if smoke else ks[c["id"]]
        load = loadavg()
        with talk:
            if load is not None:
                max_load = max(max_load, load)
        for name, erl in runtimes:
            ok, lines, err, n = run_measured(lane, erl, ["run", c["id"], str(k), str(warmup),
                                                         str(samples), clk], counters)
            if ok:
                try:
                    r = parse_run(lines, k, samples)
                except (KeyError, ValueError, IndexError) as e:
                    errors[c["id"]][name] = f"bad output: {e!r}"
                    continue
                if n:
                    r["instructions"] = n["instructions"] / (samples * k)
                    r["cycles"] = n["cycles"] / (samples * k)
                runs[c["id"]][name].append(r)
            else:
                errors[c["id"]][name] = err
        e = runs[c["id"]]["erts"][-1]["p50"] if runs[c["id"]]["erts"] else None
        a = runs[c["id"]]["arinsal"][-1]["p50"] if runs[c["id"]]["arinsal"] else None
        with talk:
            print(f"[start {rnd}/{starts} {i}/{len(cases)}] {c['id']:36} "
                  f"erts {fmt(e):>12} arinsal {fmt(a):>12}"
                  + "".join(f"  {n} FAIL: {m}" for n, m in errors[c["id"]].items()), flush=True)

    def work(cpus, rnd, todo, failed):
        lane = argparse.Namespace(**{**vars(args), "cpus": cpus})
        counters = None
        if counting:
            fd, counters = tempfile.mkstemp(prefix="libbench_perf_")
            os.close(fd)
        try:
            while not failed:
                try:
                    i, c = todo.get_nowait()
                except queue.Empty:
                    return
                run_case(lane, counters, rnd, i, c)
        except BaseException as e:  # noqa: BLE001 (raised again by the main thread)
            failed.append(e)
        finally:
            if counters:
                os.unlink(counters)

    if not smoke:
        for c in cases:
            if c["id"] not in ks:
                die(f"no K for {c['id']} in {ITERATIONS}: run --calibrate")
    numbered = list(enumerate(cases, 1))
    groups = [(lanes(args), numbered)]
    if len(lanes(args)) > 1:
        size = data_bytes(args, cases)
        alone = [(i, c) for i, c in numbered if size[c["id"]] > SHARED_CACHE_BYTES]
        beside = [(i, c) for i, c in numbered if size[c["id"]] <= SHARED_CACHE_BYTES]
        groups = [(lanes(args), beside), (lanes(args)[:1], alone)]
    busy0, own0, t0 = cpu_seconds(args), own_seconds(), time.monotonic()
    for rnd in range(1, starts + 1):
        for cpu_lists, group in groups:
            todo, failed = queue.Queue(), []
            for item in group:
                todo.put(item)
            threads = [threading.Thread(target=work, args=(cpus, rnd, todo, failed))
                       for cpus in cpu_lists]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
            if failed:
                raise failed[0]
    other = None
    if busy0 is not None:
        cpus = len(re.split("[,;]", args.cpus))
        used = (cpu_seconds(args) - busy0) - (own_seconds() - own0)
        other = 100 * max(0.0, used) / (cpus * (time.monotonic() - t0))
    return runs, errors, {"max_load": max_load, "other": other}


def fmt(v, digits=2):
    return "" if v is None else f"{v:,.{digits}f}"


def med(rs, key):
    vals = [r[key] for r in rs if r.get(key) is not None]
    return statistics.median(vals) if vals else None


def mann_whitney_p(xs, ys):
    """Two-sided p-value of the Mann-Whitney U test.

    Exact distribution of U when no value repeats; with repeats, the normal
    approximation with tie correction.
    """
    n, m = len(xs), len(ys)
    pooled = sorted((v, i) for i, v in enumerate(xs + ys))
    ranks = [0.0] * (n + m)
    i = 0
    ties = 0
    while i < len(pooled):
        j = i
        while j + 1 < len(pooled) and pooled[j + 1][0] == pooled[i][0]:
            j += 1
        for t in range(i, j + 1):
            ranks[pooled[t][1]] = (i + j) / 2 + 1
        ties += (j - i + 1) ** 3 - (j - i + 1)
        i = j + 1
    u = sum(ranks[:n]) - n * (n + 1) / 2
    u = min(u, n * m - u)
    if ties == 0:
        # counts[k][u]: orderings of k x-values among the y-values with statistic u,
        # built for m y-values (the recurrence of Mann and Whitney 1947).
        prev = [[1] + [0] * (n * m) for _ in range(m + 1)]  # k = 0
        for k in range(1, n + 1):
            cur = [[0] * (n * m + 1) for _ in range(m + 1)]
            for mm in range(m + 1):
                for s in range(k * mm + 1):
                    v = prev[mm][s - mm] if s >= mm else 0
                    if mm > 0:
                        v += cur[mm - 1][s]
                    cur[mm][s] = v
            prev = cur
        dist = prev[m]
        total = sum(dist)
        return min(1.0, 2 * sum(dist[:int(u) + 1]) / total)
    mu = n * m / 2
    sigma = math.sqrt(n * m / 12 * ((n + m + 1) - ties / ((n + m) * (n + m - 1))))
    if sigma == 0:
        return 1.0
    z = (u - mu + 0.5) / sigma
    return min(1.0, math.erfc(-z / math.sqrt(2)))


def benjamini_hochberg(ps):
    """Adjusted p-values (q) in the order of `ps`."""
    order = sorted(range(len(ps)), key=lambda i: ps[i])
    q = [1.0] * len(ps)
    best = 1.0
    for rank in range(len(ps), 0, -1):
        i = order[rank - 1]
        best = min(best, ps[i] * len(ps) / rank)
        q[i] = best
    return q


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
            pooled = sorted(w for r in rs for w in r["per_call"])
            cpus = [r["cpu"] for r in rs if r.get("cpu") is not None]
            row[name] = {
                "p50": med(rs, "p50"),
                "p99": percentile(pooled, 99) if pooled else None,
                "cpu": statistics.mean(cpus) if cpus else None,
                "rss_hwm_mb": med(rs, "rss_hwm_mb"),
                "instructions": med(rs, "instructions"), "cycles": med(rs, "cycles"),
                "starts": [{k: v for k, v in r.items() if k not in ("result", "per_call")}
                           for r in rs],
            }
        e, a = row["erts"]["p50"], row["arinsal"]["p50"]
        row["speedup"] = e / a if e is not None and a is not None and a > 0 else None
        row["p_value"] = None
        if status == "ok" and len(er) > 1 and len(ar) > 1:
            row["p_value"] = mann_whitney_p([r["p50"] for r in er], [r["p50"] for r in ar])
        out.append(row)
    tested = [r for r in out if r["p_value"] is not None]
    for r, q in zip(tested, benjamini_hochberg([r["p_value"] for r in tested])):
        r["q_value"] = q
        if q >= FDR:
            r["verdict"] = "same"
        else:
            r["verdict"] = "faster" if r["arinsal"]["p50"] < r["erts"]["p50"] else "slower"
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


def disturbed(noise, own):
    """Why the numbers of a run cannot be published, or None. What other work did on the pinned
    CPUs decides; without pinning, the load of the machine."""
    if noise["other"] is not None:
        if noise["other"] > OTHER_LIMIT:
            return (f"other work used {noise['other']:.1f} % of the benchmark's CPUs "
                    f"(limit {OTHER_LIMIT:.0f} %)")
    elif noise["max_load"] > LOAD_LIMIT + own:
        return (f"the 1-min load reached {noise['max_load']:.2f} (limit {LOAD_LIMIT:.2f} plus "
                f"{own:.2f} for the benchmark's own VMs)")
    return None


def machine_header(args, noise, date):
    parts = []
    if LINUX:
        cpuinfo = read("/proc/cpuinfo")
        model = re.search(r"^model name\s*:\s*(.+)$", cpuinfo, re.M)
        cores = {(p, c) for p, c in re.findall(
            r"^physical id\s*:\s*(\d+)$\n(?:.*\n)*?^core id\s*:\s*(\d+)$", cpuinfo, re.M)}
        threads = len(re.findall(r"^processor\s*:", cpuinfo, re.M))
        cpu0 = re.split("[,;]", args.cpus)[0] if args.cpus else "0"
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
    parts.append(f"Arinsal {args.arinsal_version}")
    parts.append(f"Elixir {args.elixir_version}")
    parts.append(f"schedulers {FLAGS[1]} ({' '.join(FLAGS)})")
    if LINUX and args.cpus:
        n = len(lanes(args))
        parts.append(f"{n} cases at a time, " * (n > 1) + f"pinned to CPUs {args.cpus}")
    else:
        parts.append("not pinned")
    parts.append(date)
    if noise["other"] is not None:
        parts.append(f"{noise['other']:.1f} % of these CPUs used by other work")
    else:
        parts.append(f"max 1-min load {noise['max_load']:.2f} "
                     "(including the benchmark's own VMs)")
    return ", ".join(parts)


def otp_version(erl):
    p = subprocess.run([erl, "-noshell", "-eval",
                        'R = erlang:system_info(otp_release), '
                        '{ok, V} = file:read_file(filename:join([code:root_dir(), "releases", R, '
                        '"OTP_VERSION"])), io:format("~s", [string:trim(V)]), halt().'],
                       stdout=subprocess.PIPE, text=True, env=vm_env(), stdin=subprocess.DEVNULL)
    return p.stdout.strip()


def arinsal_version(erl):
    """The version of the measured package, from the first line of its shell: [arinsal <version>]."""
    p = subprocess.run([erl, "-noshell", "-eval",
                        'io:put_chars(erlang:system_info(system_version)), halt().'],
                       stdout=subprocess.PIPE, text=True, env=vm_env(), stdin=subprocess.DEVNULL)
    m = re.search(r"\[arinsal ([^\]]+)\]", p.stdout)
    return m.group(1) if m else "of an unknown version"


def elixir_version(ebin):
    m = re.search(r'\{vsn,\s*"([^"]+)"\}', read(os.path.join(ebin, "elixir.app")))
    return m.group(1) if m else "unknown"


# Output

def strip_samples(v):
    """Per-sample timings stay out of the raw file; it keeps min/p50/p90/p99/max per round."""
    if isinstance(v, dict):
        return {k: strip_samples(x) for k, x in v.items() if k != "work_ns"}
    if isinstance(v, list):
        return [strip_samples(x) for x in v]
    return v


def write_results(args, rows, header, noise):
    os.makedirs(DOCS, exist_ok=True)
    params = {"target_sample_ns": TARGET_NS, "warmup_samples": WARMUP,
              "samples": SAMPLES, "starts": STARTS, "fdr": FDR,
              "flags": FLAGS, "cpus": args.cpus, "walk_inputs": 10000}
    os.makedirs(os.path.dirname(RAW), exist_ok=True)
    with open(RAW, "w") as f:
        json.dump({"header": header, "noise": noise, "params": params,
                   "cases": strip_samples(rows)}, f, indent=1)
        f.write("\n")

    render_md(rows, header, noise, own_load(args))


def pct(e, a):
    """Arinsal relative to ERTS in percent: negative is less time, CPU or memory."""
    if e is None or a is None or e <= 0:
        return ""
    v = (a - e) / e * 100
    return f" ({'+' if v > 0 else '-' if v < 0 else '±'}{abs(v):.1f}%)"


def geo_pct(rows, key):
    pairs = [(r["erts"][key], r["arinsal"][key]) for r in rows
             if r["erts"].get(key) and r["arinsal"].get(key)
             and r["erts"][key] > 0 and r["arinsal"][key] > 0]
    if not pairs:
        return None
    return (math.exp(sum(math.log(a / e) for e, a in pairs) / len(pairs)) - 1) * 100


def signed(v):
    return f"{'+' if v > 0 else '-' if v < 0 else '±'}{abs(v):.1f}%"


VERDICT = {"faster": "🟢", "slower": "🔴", "same": "⚪"}


def render_md(rows, header, noise, own):
    ok = [r for r in rows if r["status"] == "ok" and r["speedup"]]
    count = {v: sum(1 for r in ok if r.get("verdict") == v) for v in VERDICT}
    instr = any(r["erts"].get("instructions") is not None for r in ok)
    md = ["# Library function benchmarks: results", "",
          f"{header}.", ""]
    if (why := disturbed(noise, own)):
        md += [f"**Warning: {why}; the numbers are not publishable.**", ""]
    md += ["Generated by `bench/modules/run.py`; method in [README.md](README.md).",
           "",
           f"ns = wall-clock nanoseconds per loop iteration: one call plus the loop step, the "
           f"median over {STARTS} VM starts of each start's p50 ({SAMPLES} samples). The "
           "percentage after an Arinsal value is its difference from ERTS: (Arinsal - ERTS) / "
           "ERTS; negative means less time, CPU or memory than ERTS.",
           "",
           "🟢 Arinsal is faster, 🔴 Arinsal is slower, ⚪ this run cannot tell the two runtimes "
           "apart, whatever the sign of the percentage: the result of the Mann-Whitney U test over "
           f"the {STARTS} per-start p50s of each runtime at a {FDR:.0%} false discovery rate "
           "(Benjamini-Hochberg over all cases).",
           ""]
    if ok:
        md += [f"Of {len(ok)} cases: 🟢 {count['faster']}, 🔴 {count['slower']}, "
               f"⚪ {count['same']}. Geometric mean "
               f"against ERTS: time {signed(geo_pct(ok, 'p50'))}, p99 {signed(geo_pct(ok, 'p99'))}"
               + (f", CPU {signed(geo_pct(ok, 'cpu'))}" if geo_pct(ok, 'cpu') is not None else "")
               + (f", RSS {signed(geo_pct(ok, 'rss_hwm_mb'))}"
                  if geo_pct(ok, 'rss_hwm_mb') is not None else "")
               + (f", instructions {signed(geo_pct(ok, 'instructions'))}" if instr else "")
               + f". Failed cases: {len(rows) - len(ok)}.", ""]
    cols = ["function", "input", "ERTS ns", "Arinsal ns", "", "p99 ERTS / Arinsal ns",
            "CPU ns ERTS / Arinsal", "RSS MB ERTS / Arinsal"]
    if instr:
        cols.append("instructions ERTS / Arinsal")
    for key, title in SECTIONS:
        sec = [r for r in rows if r["section"] == key]
        if not sec:
            continue
        md += [f"## {title}", "", "| " + " | ".join(cols) + " |",
               "|---|---|" + "--:|" * 2 + ":-:|" + "--:|" * (len(cols) - 5)]
        for r in sec:
            e, a = r["erts"], r["arinsal"]
            if r["status"] != "ok":
                md.append(f"| `{r['function']}` | {r['input']} | {fmt(e.get('p50'))} | FAIL | ❌ |"
                          + " |" * (len(cols) - 5))
                continue
            line = (f"| `{r['function']}` | {r['input']} | {fmt(e['p50'])} "
                    f"| {fmt(a['p50'])}{pct(e['p50'], a['p50'])} "
                    f"| {VERDICT.get(r.get('verdict'), '')} "
                    f"| {fmt(e['p99'])} / {fmt(a['p99'])}{pct(e['p99'], a['p99'])} "
                    f"| {fmt(e['cpu'])} / {fmt(a['cpu'])}{pct(e['cpu'], a['cpu'])} "
                    f"| {fmt(e['rss_hwm_mb'], 1)} / {fmt(a['rss_hwm_mb'], 1)}"
                    f"{pct(e['rss_hwm_mb'], a['rss_hwm_mb'])} |")
            if instr:
                line += (f" {fmt(e.get('instructions'), 0)} / {fmt(a.get('instructions'), 0)}"
                         f"{pct(e.get('instructions'), a.get('instructions'))} |")
            md.append(line)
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
                    help=f"taskset CPU list (default {CPUS}; empty: no pinning); several lists "
                    "separated by `;` run that many cases at a time")
    ap.add_argument("--cases", help="comma-separated case ids (default: all)")
    ap.add_argument("--ebin", default=os.path.join(REPO, "tmp", "bench_modules_ebin"),
                    help="where the benchmark modules are compiled")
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
        render_md(raw["cases"], raw["header"], raw["noise"],
                  OWN_LOAD * len(raw["params"]["cpus"].split(";")))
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
    args.arinsal_version = arinsal_version(args.arinsal)
    args.elixir_version = elixir_version(args.elixir_ebin)
    date = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
    ks = read_iterations()
    runs, errors, noise = measure(args, cases, ks, STARTS, WARMUP, SAMPLES, False)
    if (why := disturbed(noise, own_load(args))):
        print(f"warning: {why}: not publishable")
    rows = summarize(cases, runs, errors)
    write_results(args, rows, machine_header(args, noise, date), noise)


if __name__ == "__main__":
    main()
