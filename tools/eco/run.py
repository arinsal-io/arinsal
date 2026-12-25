#!/usr/bin/env python3
"""Compile the fetched projects and run their tests on `erl` and on Arinsal, and compare.

usage: run.py --erl <OTP root> --arinsal <OTP root> --elixir <Elixir root> <download dir> <out dir>
              [project ...]

Each run is one container without a network (the code of the projects is not trusted). A test suite
that fails on Arinsal only runs twice more on both runtimes. The table has a line for each project;
the logs are in <out dir>/<project>/<runtime>.<round>. Exits with 1 when a project is a finding.
"""

import argparse
import os
import pathlib
import re
import shutil
import subprocess
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from compare_beams import compare  # noqa: E402
from fetch import projects  # noqa: E402

HERE = pathlib.Path(__file__).resolve().parent
IMAGE = "ubuntu:26.04"
RESULTS = [
    r"^Result: .*",  # ExUnit
    r"^\s*(?:All )?\d+ tests? passed\.$|^\s*Failed: \d+\.\s+Skipped: \d+\.\s+Passed: \d+\.$",  # EUnit
    r"^\d+ tests?, \d+ failures?.*",  # rebar3 eunit
]
# The image has no compiler and no git; it has the system of the host, so those of the host fit.
HOST = ["/usr", "/etc/alternatives", "/etc/ssl"]


def container(args: argparse.Namespace, project: str, runtime: str, out: pathlib.Path) -> None:
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)
    root = args.arinsal if runtime == "arinsal" else args.erl
    mounts = {root: "/rt", args.elixir: "/elixir", args.downloads: "/downloads", HERE: "/eco"}
    command = ["docker", "run", "--rm", "--network", "none", "--memory", "4g", "--cpus", "4"]
    command += ["--user", f"{os.getuid()}:{os.getgid()}", "--tmpfs", "/work:exec,mode=1777"]
    for source in HOST:
        command += ["-v", f"{source}:{source}:ro"]
    for source, target in mounts.items():
        command += ["-v", f"{pathlib.Path(source).resolve()}:{target}:ro"]
    command += ["-v", f"{out.resolve()}:/out", IMAGE, "bash", "/eco/in_container.sh", project]
    with open(out / "container.log", "w") as log:
        subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, check=False)


def outcome(out: pathlib.Path) -> tuple[bool, str, float]:
    """Whether the tests passed, their summary, and their seconds."""
    lines = (out / "phases.txt").read_text().splitlines() if (out / "phases.txt").is_file() else []
    if not lines:
        return False, "container failed", 0.0
    name, status, seconds = lines[-1].split()
    if name != "test":
        return False, f"{name} failed", 0.0
    text = (out / "test.log").read_text(errors="replace")
    found = [line.strip() for pattern in RESULTS for line in re.findall(pattern, text, re.M)]
    return status == "0", found[-1] if found else f"exit {status}", float(seconds)


def main() -> None:
    parser = argparse.ArgumentParser(usage=__doc__)
    for option in ("--erl", "--arinsal", "--elixir"):
        parser.add_argument(option, required=True)
    parser.add_argument("downloads")
    parser.add_argument("out", type=pathlib.Path)
    parser.add_argument("project", nargs="*")
    args = parser.parse_args()
    chosen = [p for p in projects() if not args.project or p[0] in args.project]
    findings = 0
    print("| project | version | erl | arinsal | erl s | arinsal s | beams | differ |")
    print("|---|---|---|---|---|---|---|---|", flush=True)
    for name, _, tag in chosen:
        for round_ in range(1, 4):
            outs = {r: args.out / name / f"{r}.{round_}" for r in ("erl", "arinsal")}
            for runtime, out in outs.items():
                container(args, name, runtime, out)
            erl, arinsal = outcome(outs["erl"]), outcome(outs["arinsal"])
            if arinsal[0] or not erl[0]:
                break
        count, problems = compare(outs["erl"] / "beams", outs["arinsal"] / "beams")
        (args.out / name / "beams.txt").write_text("".join(p + "\n" for p in problems))
        findings += bool(problems) or (erl[0] and not arinsal[0])
        cells = [name, tag, erl[1], arinsal[1], f"{erl[2]:.1f}", f"{arinsal[2]:.1f}"]
        print(f"| {' | '.join(cells)} | {count} | {len(problems)} |", flush=True)
    sys.exit(1 if findings else 0)


if __name__ == "__main__":
    main()
