#!/usr/bin/env python3
"""Compare two trees of compiler output: the same files, with the same bytes.

usage: compare_beams.py <expected dir> <actual dir>
A beam that differs is reported with the chunks that differ. Exits with 1 on any difference.
"""

import pathlib
import struct
import sys


def chunks(data: bytes) -> dict[str, bytes]:
    if data[:4] != b"FOR1" or data[8:12] != b"BEAM":
        return {"(not a beam)": data}
    found, pos = {}, 12
    while pos + 8 <= len(data):
        size = struct.unpack(">I", data[pos + 4 : pos + 8])[0]
        found[data[pos : pos + 4].decode("latin1")] = data[pos + 8 : pos + 8 + size]
        pos += 8 + (size + 3) // 4 * 4
    return found


def files(root: pathlib.Path) -> dict[str, pathlib.Path]:
    return {str(p.relative_to(root)): p for p in root.rglob("*") if p.is_file()}


def compare(expected: pathlib.Path, actual: pathlib.Path) -> tuple[int, list[str]]:
    """The number of files compared and a line for each difference."""
    left, right = files(expected), files(actual)
    problems = [f"{name}: only in expected" for name in sorted(left.keys() - right.keys())]
    problems += [f"{name}: only in actual" for name in sorted(right.keys() - left.keys())]
    common = sorted(left.keys() & right.keys())
    for name in common:
        a, b = left[name].read_bytes(), right[name].read_bytes()
        if a == b:
            continue
        ca, cb = chunks(a), chunks(b)
        differ = [k for k in dict.fromkeys([*ca, *cb]) if ca.get(k) != cb.get(k)]
        problems.append(f"{name}: differs in {', '.join(differ) or 'chunk order'}")
    return len(common), problems


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    count, problems = compare(pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]))
    print("\n".join(problems))
    print(f"{count} files compared, {len(problems)} differences")
    sys.exit(1 if problems or not count else 0)
