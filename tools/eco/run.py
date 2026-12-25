#!/usr/bin/env python3
"""Compile the fetched projects and run their tests on `erl` and on Arinsal, and compare.

usage: run.py --erl <OTP root> --arinsal <OTP root> --elixir <Elixir root> <download dir> <out dir>
              [project ...]

Each run is a container without a network (the code of the projects is not trusted); the two runtimes
run at the same time, on two cores each. Beams that differ and do not hold the same terms are compiled
up to four times more on `erl`: what differs there too is no finding. When the sets of failed tests differ, the tests run three times more
on both, and only a test that always fails on one runtime and never on the other is a finding.

The table has a line for each project. <out dir>/<project> has the logs of <runtime>.<step>, the beams
that differ (beams.txt) and the tests that fail (tests.txt). Exits with 1 when there is a finding.
"""

import argparse
import concurrent.futures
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
CORES = {"erl": "0-1", "arinsal": "2-3", "control": "0-1"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")
FAILED = [
    re.compile(r"^\s+\d+\) ((?:test|property|doctest|feature) .*\(\S+\))\s*$", re.M),  # ExUnit
    re.compile(r"^\s*(\S+: \S+.*?)\.\.\.(?:\[[\d.]+ m?s\] )?\*failed\*", re.M),  # EUnit
    re.compile(r"^\s+\d+\) (\w+:\S+:\d+)\s*$", re.M),  # EUnit of rebar3
    re.compile(r"^%%% (\S+ ==> \S+): FAILED", re.M),  # common_test of rebar3
    re.compile(r"^Testing (\S+: \*\*\* FAILED .*?) \*\*\*", re.M),  # common_test
]
# The image has no compiler and no git; it has the system of the host, so those of the host fit.
HOST = ["/usr", "/etc/alternatives", "/etc/ssl"]


def beam(problem: str) -> str:
    """The file that a line of compare_beams names."""
    return problem.split(": ")[0]


class Project:
    def __init__(self, args: argparse.Namespace, name: str, subdir: str):
        self.args, self.name, self.subdir = args, name, subdir
        self.out = args.out.resolve() / name
        shutil.rmtree(self.out, ignore_errors=True)

    def container(self, runtime: str, step: str) -> pathlib.Path:
        """Run one step; the project stays in <out>/work.<runtime> for the next one."""
        out, work = self.out / f"{runtime}.{step}", self.out / f"work.{runtime}"
        out.mkdir(parents=True)
        work.mkdir(exist_ok=True)
        command = self.docker(runtime, ["-v", f"{out}:/out", "-v", f"{work}:/work"])
        command += ["bash", "/eco/in_container.sh", self.name, self.subdir, step]
        with open(out / "container.log", "w") as log:
            subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, check=False)
        return out

    def docker(self, runtime: str, mounts: list[str]) -> list[str]:
        root = self.args.arinsal if runtime == "arinsal" else self.args.erl
        read_only = [(s, s) for s in HOST] + [(HERE, "/eco"), (root, "/rt")]
        read_only += [(self.args.elixir, "/elixir"), (self.args.downloads, "/downloads")]
        command = ["docker", "run", "-i", "--rm", "--network", "none"]
        command += ["--cpuset-cpus", CORES[runtime], "--user", f"{os.getuid()}:{os.getgid()}"]
        for source, target in read_only:
            command += ["-v", f"{pathlib.Path(source).resolve()}:{target}:ro"]
        return command + mounts + [IMAGE]

    def same_terms(self, problems: list[str]) -> set[str]:
        """The beams among `problems` whose chunks hold the same terms on both runtimes."""
        names = [beam(p) for p in problems if ": differs in " in p]
        if not names:
            return set()
        command = self.docker("erl", ["-v", f"{self.out}:/beams:ro"]) + ["/rt/bin/escript"]
        command += ["/eco/same_terms.escript", "/beams/erl.build/beams", "/beams/arinsal.build/beams"]
        done = subprocess.run(command, input="\n".join(names), text=True, capture_output=True, check=True)
        return set(done.stdout.splitlines())

    def both(self, step: str) -> tuple[pathlib.Path, pathlib.Path]:
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            erl, arinsal = pool.map(lambda r: self.container(r, step), ("erl", "arinsal"))
        return erl, arinsal

    def beams(self, erl: pathlib.Path, arinsal: pathlib.Path) -> tuple[int, list[str]]:
        """The number of beams and the ones that differ only between the runtimes."""
        count, problems = compare(erl / "beams", arinsal / "beams")
        notes = dict.fromkeys(self.same_terms(problems), " (the same terms)")
        for round_ in range(1, 5):
            real = [p for p in problems if beam(p) not in notes]
            if not real:
                break
            control = self.container("control", f"build{round_}") / "beams"
            shutil.rmtree(self.out / "work.control", ignore_errors=True)
            notes |= dict.fromkeys(map(beam, compare(erl / "beams", control)[1]), " (also on erl)")
        real = [p for p in problems if beam(p) not in notes]
        lines = [p + notes.get(beam(p), "") + "\n" for p in problems]
        (self.out / "beams.txt").write_text("".join(lines))
        problems = real
        return count, problems


def phases(out: pathlib.Path) -> list[tuple[str, int, float]]:
    file = out / "phases.txt"
    lines = [line.split() for line in file.read_text().splitlines()] if file.is_file() else []
    return [(name, int(status), float(seconds)) for name, status, seconds in lines]


class Tests:
    """The result of one run of the tests."""

    def __init__(self, out: pathlib.Path):
        text = ANSI.sub("", (out / "test.log").read_text(errors="replace"))
        ((_, self.status, self.seconds),) = phases(out)
        self.failed = {name for pattern in FAILED for name in pattern.findall(text)}
        self.passed = self.skipped = self.failures = 0
        counts = re.findall(r"(\d+)(?:/(\d+))? (passed|failed|skipped|excluded)", self.summary(text))
        for count, total, word in counts:
            if word == "passed":
                self.passed += int(count)
                self.failures += int(total or count) - int(count)
            elif word == "failed":
                self.failures += int(count)
            else:
                self.skipped += int(count)
        if self.status and not self.failed:
            self.failed.add(f"exit {self.status}")

    @staticmethod
    def summary(text: str) -> str:
        """The summary of the test tool, as `<n> passed, <n> failed, <n> skipped`."""
        # `Result: 9/10 passed (5/5 doctests, 4/5 tests), 1 excluded`
        parts = [re.sub(r"\(.*?\)", "", line) for line in re.findall(r"^Result: .*", text, re.M)]
        for pattern in (
            r"^Finished in .*\n(?:.*\n)?(\d+) tests, (\d+) failures(?:, (\d+) skipped)?",  # rebar3 eunit
            r"^\s*Failed: (\d+)\.\s+Skipped: (\d+)\.\s+Passed: (\d+)\.",
        ):
            for found in re.findall(pattern, text, re.M)[-1:]:
                numbers = [int(n or 0) for n in found]
                if pattern.startswith("^F"):
                    total, failed, skipped = numbers
                    parts.append(f"{total - failed - skipped} passed, {failed} failed, {skipped} skipped")
                else:
                    failed, skipped, passed = numbers
                    parts.append(f"{passed} passed, {failed} failed, {skipped} skipped")
        for count in re.findall(r"^\s*(?:All )?(\d+) tests? passed\b", text, re.M):
            parts.append(f"{count} passed")
        for word, count in re.findall(r"(Skipped|Passed|Failed) (\d+)(?: \(\d+, \d+\))? tests\.", text):
            parts.append(f"{count} {word.lower()}")
        # A line for each suite of common_test.
        for ok, failed, skipped in re.findall(r"COMPLETE, (\d+) ok, (\d+) failed(?:, (\d+) skipped)? of", text):
            parts.append(f"{ok} passed, {failed} failed, {skipped or 0} skipped")
        return ", ".join(parts)

    def __str__(self) -> str:
        return f"{self.passed} / {self.failures} / {self.skipped}"


def run(project: Project, tag: str) -> bool:
    """Prints the line of a project and returns whether it is a finding."""
    outs = project.both("build")
    built = [phases(out) for out in outs]
    broken = [p[-1][0] if p and p[-1][1] else "container" if not p else "" for p in built]
    count, problems = project.beams(*outs)
    seconds = [sum(s for n, _, s in p if n in ("deps", "compile")) for p in built]
    cells = [project.name, tag, f"{count}", f"{len(problems)}", *(f"{s:.1f}" for s in seconds)]
    finding = bool(problems) or broken[0] != broken[1]
    if any(broken):
        cells += [f"{b} failed" if b else "built" for b in broken] + ["", "", ""]
    else:
        rounds = [[Tests(out) for out in project.both("1")]]
        if rounds[0][0].failed != rounds[0][1].failed or rounds[0][0].passed != rounds[0][1].passed:
            rounds += [[Tests(out) for out in project.both(str(n))] for n in (2, 3, 4)]
        lines, real = [], 0
        for test in sorted(set().union(*(t.failed for pair in rounds for t in pair))):
            erl, arinsal = (sum(test in pair[side].failed for pair in rounds) for side in (0, 1))
            real += {erl, arinsal} == {0, len(rounds)}
            lines.append(f"erl {erl}/{len(rounds)} arinsal {arinsal}/{len(rounds)}: {test}\n")
        (project.out / "tests.txt").write_text("".join(lines))
        finding = finding or real > 0
        cells += [*map(str, rounds[0]), *(f"{t.seconds:.1f}" for t in rounds[0]), f"{real}"]
    print(f"| {' | '.join(cells)} |", flush=True)
    if not project.args.keep:
        for work in project.out.glob("work.*"):
            shutil.rmtree(work, ignore_errors=True)
    return finding


def main() -> None:
    parser = argparse.ArgumentParser(usage=__doc__)
    for option in ("--erl", "--arinsal", "--elixir"):
        parser.add_argument(option, required=True)
    parser.add_argument("--keep", action="store_true", help="keep the compiled projects")
    parser.add_argument("downloads")
    parser.add_argument("out", type=pathlib.Path)
    parser.add_argument("project", nargs="*")
    args = parser.parse_args()
    chosen = [p for p in projects() if not args.project or p[0] in args.project]
    print("| project | version | beams | differ | build s erl | arinsal | passed / failed / skipped erl ", end="")
    print("| arinsal | test s erl | arinsal | fail on one only |")
    print("|---" * 11 + "|", flush=True)
    findings = [run(Project(args, name, subdir), tag) for name, _, tag, subdir in chosen]
    sys.exit(1 if any(findings) else 0)


if __name__ == "__main__":
    main()
