#!/usr/bin/env python3
"""Primitive parity matrix: erl vs Arinsal, interleaved rounds, median per primitive.

usage: run.py ARINSAL_ERL [ROUNDS] [TOLERANCE]
  ARINSAL_ERL  path to Arinsal's `erl` launcher (a package bin/erl)
  ROUNDS       interleaved rounds per runtime (default 3)
  TOLERANCE    ratio still counted as parity (default 1.05)
"""
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))


# Linux default runtime flags for both runtimes: 8 schedulers bound with +sbt db measured a 3.3% median
# spread against 5% for the default +S 16 on the 8c/16t Ryzen box. An exported ERL_FLAGS (even empty) wins.
if sys.platform.startswith("linux") and "ERL_FLAGS" not in os.environ:
    os.environ["ERL_FLAGS"] = "+S 8 +sbt db"

WHOLE = {"erl": [], "ars": []}
SCHED = {"erl": set(), "ars": set()}


def run(erl, ebin, rnd, name):
    proc = subprocess.Popen(
        [erl, "-noshell", "-pa", ebin, "-run", "parity", "run", str(rnd)],
        stdout=subprocess.PIPE, text=True,
    )
    out = proc.stdout.read()
    # Whole-run process CPU and peak RSS of the runtime (macOS ru_maxrss is bytes).
    _, status, ru = os.wait4(proc.pid, 0)
    proc.returncode = os.waitstatus_to_exitcode(status)
    if proc.returncode:
        raise RuntimeError(f"{name} round {rnd} exited {proc.returncode}\n{out}")
    peak_mb = ru.ru_maxrss / (1024 * 1024 if sys.platform == "darwin" else 1024)
    WHOLE[name].append((ru.ru_utime + ru.ru_stime, peak_mb))
    res = {}
    for line in out.splitlines():
        if line.startswith("SCHEDULERS "):
            SCHED[name].add(line.split(" ", 1)[1].strip())
        parts = line.split()
        if len(parts) >= 4 and parts[0] == "RESULT":
            cpu = float(parts[4]) if len(parts) > 4 else float("nan")
            rss = float(parts[5]) if len(parts) > 5 else float("nan")
            res[parts[2]] = (float(parts[3]), cpu, rss)
    if not res:
        raise RuntimeError(f"{name} round {rnd} produced no results\n{out}")
    raw_dir = os.environ.get("PARITY_RAW_DIR")
    if raw_dir:
        Path(raw_dir, f"{name}-{rnd}.log").write_text(out)
    return res


def main():
    ars = sys.argv[1]
    rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 3
    tol = float(sys.argv[3]) if len(sys.argv) > 3 else 1.05
    samples = {"erl": {}, "ars": {}}
    cpu = {"erl": {}, "ars": {}}
    rss = {"erl": {}, "ars": {}}
    runtimes = (("erl", "erl"), ("ars", ars))
    expected_ops = None
    with tempfile.TemporaryDirectory(prefix="parity_") as ebin:
        subprocess.run(["erlc", "-o", ebin, os.path.join(HERE, "parity.erl")], check=True)
        for rnd in range(rounds):
            for name, erl in (runtimes if rnd % 2 == 0 else reversed(runtimes)):
                result = run(erl, ebin, rnd, name)
                if expected_ops is None:
                    expected_ops = result.keys()
                if result.keys() != expected_ops:
                    raise RuntimeError(f"{name} round {rnd} produced a different set of operations")
                for op, (ns, cns, kb) in result.items():
                    samples[name].setdefault(op, []).append(ns)
                    cpu[name].setdefault(op, []).append(cns)
                    rss[name].setdefault(op, []).append(kb)
    # Both runtimes must run multi-scheduler with the same counts: a single-scheduler run
    # once hid a scheduler bug.
    print(f"ERL_FLAGS {os.environ.get('ERL_FLAGS', '')!r}")
    print(f"SCHEDULERS erl {sorted(SCHED['erl'])} ars {sorted(SCHED['ars'])}")
    if SCHED["erl"] != SCHED["ars"] or any(int(s.split()[0]) < 2 for s in SCHED["erl"] | SCHED["ars"]):
        sys.exit("parity: scheduler counts differ or a runtime runs one scheduler")
    ops = sorted(set(samples["erl"]) | set(samples["ars"]))
    ok = 0
    rows = []
    for op in ops:
        e = statistics.median(samples["erl"].get(op, [float("nan")]))
        a = statistics.median(samples["ars"].get(op, [float("nan")]))
        ratio = a / e if e > 0 else float("inf")
        ce = statistics.median(cpu["erl"].get(op, [float("nan")]))
        ca = statistics.median(cpu["ars"].get(op, [float("nan")]))
        cratio = ca / ce if ce > 0 else float("inf")
        good = ratio <= tol
        ok += good
        re_ = statistics.median(rss["erl"].get(op, [float("nan")]))
        ra = statistics.median(rss["ars"].get(op, [float("nan")]))
        rows.append((ratio, op, e, a, good, ce, ca, cratio, re_, ra))
    rows.sort(reverse=True)
    print(f"{'primitive':24} {'erl ns':>11} {'arinsal ns':>11} {'ratio':>7}"
          f" {'erl cpu ns':>11} {'ars cpu ns':>11} {'cpu ratio':>9}"
          f" {'erl rss+KB':>10} {'ars rss+KB':>10}")
    for ratio, op, e, a, good, ce, ca, cratio, re_, ra in rows:
        mark = "" if good else "  SLOWER"
        print(f"{op:24} {e:11.2f} {a:11.2f} {ratio:7.2f} {ce:11.2f} {ca:11.2f} {cratio:9.2f}"
              f" {re_:10.0f} {ra:10.0f}{mark}")
    cok = sum(1 for r in rows if r[7] <= tol)
    print(f"\nPARITY {ok}/{len(ops)} = {100.0 * ok / len(ops):.1f}% (ratio <= {tol})")
    print(f"CPU PARITY {cok}/{len(ops)} = {100.0 * cok / len(ops):.1f}% (process CPU ratio <= {tol})")
    for name in ("erl", "ars"):
        cpus = [c for c, _ in WHOLE[name]]
        peaks = [m for _, m in WHOLE[name]]
        print(f"WHOLE {name} cpu_s {statistics.median(cpus):.2f} peak_rss_mb {statistics.median(peaks):.1f}")


if __name__ == "__main__":
    main()
