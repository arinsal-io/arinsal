#!/usr/bin/env python3
"""Download the pinned projects and the Hex packages that their lock files name.

usage: fetch.py <download dir> [project ...]

Nothing of a project is evaluated here: archives are unpacked and lock files are read as text.
<dir>/src/<project> gets the sources, <dir>/hex/<package>-<version>.tar the packages, and
<dir>/deps/<project>.txt the packages of one project, a line `name version` for each,
<dir>/extras/<project> the dependencies of extras.txt, and <dir>/tools Hex and rebar3.
"""

import concurrent.futures
import hashlib
import io
import pathlib
import re
import shutil
import sys
import tarfile
import urllib.request

# The build tools: Hex for Elixir 1.20 on OTP 29 and rebar3, with their SHA-512.
TOOLS = {
    "hex.ez": (
        "https://builds.hex.pm/installs/1.20.0/hex-2.8.0-otp-29.ez",
        "1d10ab72a0db26ad19488d4bee21d5367da6b42279fba688f66ae051a8284a63"
        "133888c9f4dedb1e40707ff4b88e64d7f6373770e755a22f0164112a5186164c",
    ),
    "rebar3": (
        "https://builds.hex.pm/installs/1.18.4/rebar3-3.28.0-otp-29",
        "b51946058fbe4aa823185bfe27204be59be439982ac3a3e1dbd9f8260b9af046"
        "fcfdfbd9066283c3fbba5a2a45dc3570550c12a9a548daf223b80cac222a6d0f",
    ),
}
HERE = pathlib.Path(__file__).resolve().parent
SUMS = HERE / "projects.sha256"
# "jason": {:hex, :jason, "1.4.4", "<inner checksum>", [:mix], [<deps>], "hexpm", "<outer checksum>"}
MIX_LOCK = re.compile(
    r'\{:hex, :"?([A-Za-z0-9_]+)"?, "([^"]+)", "[0-9a-f]{64}", .*, "hexpm", "([0-9a-f]{64})"\}'
)
# {<<"cowlib">>,{pkg,<<"cowlib">>,<<"2.13.0">>},0}, and the outer checksums in `pkg_hash_ext`.
REBAR_LOCK = re.compile(r'\{pkg,\s*<<"([^"]+)">>,\s*<<"([^"]+)">>\}')
REBAR_HASH = re.compile(r'\{<<"([^"]+)">>,\s*<<"([0-9A-F]{64})">>\}')


def table(name: str) -> list[list[str]]:
    lines = (HERE / name).read_text().splitlines()
    return [line.split() for line in lines if line and not line.startswith("#")]


def projects() -> list[tuple[str, str, str, str]]:
    """(name, repository, tag, directory of the project in the repository)."""
    return [(*line, ".")[:4] for line in table("projects.txt")]


def get(url: str) -> bytes:
    request = urllib.request.Request(url, headers={"User-Agent": "eco-fetch"})
    with urllib.request.urlopen(request, timeout=60) as response:
        return response.read()


def locked(source: pathlib.Path) -> set[tuple[str, str, str]]:
    """(package, version, checksum of the archive) of each lock file at the top of a project."""
    found = set()
    if (source / "mix.lock").is_file():
        found |= set(MIX_LOCK.findall((source / "mix.lock").read_text()))
    if (source / "rebar.lock").is_file():
        text = (source / "rebar.lock").read_text()
        hashes = dict(REBAR_HASH.findall(text.partition("pkg_hash_ext")[2]))
        for name, version in REBAR_LOCK.findall(text):
            if name not in hashes:
                raise SystemExit(f"{source.name}: rebar.lock has no checksum of {name}")
            found.add((name, version, hashes[name].lower()))
    return found


def pinned(sums: dict[str, str], key: str, data: bytes) -> bytes:
    digest = hashlib.sha256(data).hexdigest()
    if sums.setdefault(key, digest) != digest:
        raise SystemExit(f"{key}: checksum {digest}, projects.sha256 has {sums[key]}")
    return data


def fetch_sources(target: pathlib.Path, repository: str, ref: str, sums: dict[str, str]) -> None:
    archive = get(f"https://codeload.github.com/{repository}/tar.gz/{ref}")
    pinned(sums, f"{repository}@{ref.removeprefix('refs/tags/')}", archive)
    shutil.rmtree(target, ignore_errors=True)
    unpacked = target.with_name(f".{target.name}")
    shutil.rmtree(unpacked, ignore_errors=True)
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as tar:
        tar.extractall(unpacked, filter="data")
    (top,) = unpacked.iterdir()
    top.rename(target)
    unpacked.rmdir()


def fetch_extra(root: pathlib.Path, extra: list[str], sums: dict[str, str]) -> None:
    """A dependency that the project does not lock: a line of extras.txt.

    A Mix project without a lock file gets one, <dir>/extras/<project>/mix.lock, and the package goes
    to <dir>/hex as for the other projects."""
    project, app, source, version = extra
    target = root / "extras" / project / app
    target.parent.mkdir(parents=True, exist_ok=True)
    kind, _, package = source.partition(":")
    if kind != "hex":
        fetch_sources(target, source, version, sums)
        return
    package = package or app
    url = f"https://repo.hex.pm/tarballs/{package}-{version}.tar"
    archive = pinned(sums, f"hex:{package}@{version}", get(url))
    shutil.rmtree(target, ignore_errors=True)
    with tarfile.open(fileobj=io.BytesIO(archive)) as outer:
        contents = outer.extractfile("contents.tar.gz").read()
        inner = outer.extractfile("CHECKSUM").read().decode().strip().lower()
        metadata = outer.extractfile("metadata.config").read().decode()
    source_tree = root / "src" / project
    if (source_tree / "test" / "test_helper.exs").is_file() and not (source_tree / "mix.lock").is_file():
        (root / "hex" / f"{package}-{version}.tar").write_bytes(archive)
        outer_sum = hashlib.sha256(archive).hexdigest()
        # Mix compiles a dependency before its users only when the lock file names it with them.
        tool = "mix" if '<<"mix">>' in metadata else "rebar3"
        named = set(re.findall(r'<<"app">>,\s*<<"(\w+)">>', metadata.partition('<<"requirements">>')[2]))
        named &= {line[1] for line in table("extras.txt") if line[0] == project} - {app}
        needs = [f'{{:{n}, ">= 0.0.0", [hex: :{n}, repo: "hexpm", optional: false]}}' for n in sorted(named)]
        entry = f'{{:hex, :{package}, "{version}", "{inner}", [:{tool}], [{", ".join(needs)}], "hexpm", "{outer_sum}"}}'
        with open(target.parent / "mix.lock", "a") as lock:
            lock.write(f'  "{app}": {entry},\n')
        return
    with tarfile.open(fileobj=io.BytesIO(contents), mode="r:gz") as tar:
        tar.extractall(target, filter="data")


def fetch_project(root: pathlib.Path, project: tuple[str, str, str, str], sums: dict[str, str]):
    name, repository, tag, subdir = project
    target = root / "src" / name
    fetch_sources(target, repository, f"refs/tags/{tag}", sums)
    packages = locked(target / subdir)
    lines = [f"{package} {version}" for package, version, _ in sorted(packages)]
    (root / "deps" / f"{name}.txt").write_text("".join(line + "\n" for line in lines))
    return packages


def fetch_package(root: pathlib.Path, package: tuple[str, str, str]) -> None:
    name, version, checksum = package
    target = root / "hex" / f"{name}-{version}.tar"
    data = target.read_bytes() if target.is_file() else None
    if data is None or hashlib.sha256(data).hexdigest() != checksum:
        data = get(f"https://repo.hex.pm/tarballs/{name}-{version}.tar")
    if hashlib.sha256(data).hexdigest() != checksum:
        raise SystemExit(f"{name} {version}: the archive does not match the lock file")
    target.write_bytes(data)


def fetch_tool(root: pathlib.Path, name: str) -> None:
    url, checksum = TOOLS[name]
    data = get(url)
    if hashlib.sha512(data).hexdigest() != checksum:
        raise SystemExit(f"{url}: another checksum than the pinned one")
    (root / "tools" / name).write_bytes(data)


def main() -> None:
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    root, wanted = pathlib.Path(sys.argv[1]), set(sys.argv[2:])
    chosen = [p for p in projects() if not wanted or p[0] in wanted]
    unknown = wanted - {p[0] for p in chosen}
    if unknown:
        sys.exit(f"not in projects.txt: {', '.join(sorted(unknown))}")
    for part in ("src", "hex", "deps", "tools", "extras"):
        (root / part).mkdir(parents=True, exist_ok=True)
    lines = SUMS.read_text().splitlines() if SUMS.is_file() else []
    sums = {key: digest for digest, key in (line.split() for line in lines)}
    for name in TOOLS:
        fetch_tool(root, name)
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        packages = set().union(*pool.map(lambda p: fetch_project(root, p, sums), chosen))
        list(pool.map(lambda p: fetch_package(root, p), sorted(packages)))
        extras = [e for e in table("extras.txt") if e[0] in {p[0] for p in chosen}]
        for name in {e[0] for e in extras}:
            shutil.rmtree(root / "extras" / name, ignore_errors=True)
        list(pool.map(lambda e: fetch_extra(root, e, sums), extras))
    SUMS.write_text("".join(f"{digest} {key}\n" for key, digest in sorted(sums.items())))
    print(f"{len(chosen)} projects, {len(packages)} packages")


if __name__ == "__main__":
    main()
