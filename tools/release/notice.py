#!/usr/bin/env python3
"""Writes NOTICE: where Arinsal comes from, and the licences of the other code in a release package.

usage: notice.py [--check]

--check fails when the file is not the one this program writes. The Rust libraries are those that
Cargo links into the programs of the release on any of its targets (no build scripts, macros or
tests); their texts come from the sources of the libraries. OTHERS lists C code, code ported from
other projects, the Rust standard library, and the parts of the Erlang/OTP libraries whose files
in the package do not carry the text of their licence."""
import json
import re
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
OUT = REPO / "NOTICE"
TARGETS = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "aarch64-apple-darwin"]
# The packages whose programs package.sh ships.
PROGRAMS = {"arinsal_erl_main", "arinsal_vm", "arinsal_erts_etc"}
LICENSES = REPO / "tools/release/licenses"
# The release whose standard library licenses/rust.txt describes: its libraries are the packages
# in library/Cargo.lock of the component rust-src.
RUST = "1.98.1"


def zlib_text():
    """The licence stands in the first comment of zlib.h."""
    head = (REPO / "crates/zlib-sys/vendor/zlib.h").read_text(encoding="utf-8").split("*/")[0]
    return "\n".join(line.removeprefix("  ") for line in head.removeprefix("/* ").splitlines())


def rust_text():
    toolchain = (REPO / "rust-toolchain.toml").read_text(encoding="utf-8")
    if f'channel = "{RUST}"' not in toolchain:
        raise SystemExit(f"rust-toolchain.toml is not at {RUST}: check the libraries in licenses/rust.txt, then change RUST")
    return (LICENSES / "rust.txt").read_text(encoding="utf-8")


def jquery_text():
    """OTP keeps the licence beside the file; a package has only the file."""
    text = (REPO / "third_party/otp/lib/common_test/priv/jquery-latest.js.license").read_text(encoding="utf-8")
    return "\n".join(line for line in text.splitlines() if not line.startswith(("%Copyright", "SPDX-")))


def mit_text():
    """The MIT licence without a copyright line."""
    text = (LICENSES / "rust.txt").read_text(encoding="utf-8")
    return text[text.index("Permission is hereby granted"):]


# name, address, what of it is in the programs, licence, text
OTHERS = [
    ("AsmJit", "https://github.com/asmjit/asmjit", "ported to Rust: the encoders and the memory of the JIT",
     "Zlib", lambda: (LICENSES / "asmjit.txt").read_text(encoding="utf-8")),
    ("jQuery and jQuery Migrate", "https://jquery.com", "in the Erlang/OTP library common_test (priv)", "MIT", jquery_text),
    ("OpenGL reference pages", "https://github.com/KhronosGroup/OpenGL-Refpages",
     "in the Erlang/OTP library wx (the documentation of the modules gl and glu)", "SGI-B-2.0",
     lambda: "Copyright 2017-2026 The Khronos Group, Inc.\n\n" + (LICENSES / "sgi_b.txt").read_text(encoding="utf-8")),
    ("PCRE2", "https://github.com/PCRE2Project/pcre2", "C sources (crates/re/pcre2)",
     "BSD-3-Clause WITH PCRE2-exception", lambda: (REPO / "crates/re/pcre2/LICENCE").read_text(encoding="utf-8")),
    ("Ryu", "https://github.com/ulfjack/ryu", "ported to Rust: the conversion of floats to text",
     "BSL-1.0", lambda: "Copyright 2018 Ulf Adams\n\n" + (LICENSES / "ryu.txt").read_text(encoding="utf-8")),
    ("STL", "https://github.com/microsoft/STL", "to_chars, ported to Rust from the copy in Erlang/OTP",
     "Apache-2.0 WITH LLVM-exception AND BSL-1.0 (see Ryu)",
     lambda: "Copyright (c) Microsoft Corporation.\nCopyright 2018 Ulf Adams\n"
     "Copyright 2021 Thomas Depierre\nCopyright Ericsson AB 2025\n\n" + (LICENSES / "stl.txt").read_text(encoding="utf-8")),
    ("The Rust standard library", "https://github.com/rust-lang/rust", "linked into each program",
     "MIT OR Apache-2.0", rust_text),
    ("tablesorter", "https://github.com/Mottie/tablesorter", "in the Erlang/OTP library common_test (priv)",
     "MIT OR GPL", lambda: "Copyright (c) 2007 Christian Bach\nfork maintained by Rob Garrison\n\n" + mit_text()),
    ("Unicode Character Database", "https://www.unicode.org",
     "tables made from it: in PCRE2, in the Rust standard library, in the normalization of file names,\n"
     "and in the Erlang/OTP library stdlib (the module unicode_util)",
     "Unicode-3.0", lambda: "\u00a9 2025 Unicode\u00ae, Inc.\n\n" + (LICENSES / "unicode.txt").read_text(encoding="utf-8")),
    ("zlib", "https://zlib.net", "C sources (crates/zlib-sys/vendor)", "Zlib", zlib_text),
]


def metadata(target):
    command = ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target]
    return json.loads(subprocess.run(command, cwd=REPO, check=True, stdout=subprocess.PIPE).stdout)


def linked():
    """The external packages reached from PROGRAMS through normal dependencies."""
    found = {}
    for target in TARGETS:
        data = metadata(target)
        packages = {package["id"]: package for package in data["packages"]}
        nodes = {node["id"]: node for node in data["resolve"]["nodes"]}
        macros = {i for i, p in packages.items() if any("proc-macro" in t["kind"] for t in p["targets"])}
        todo = [i for i, p in packages.items() if p["name"] in PROGRAMS and p["source"] is None]
        seen = set(todo)
        while todo:
            for dependency in nodes[todo.pop()]["deps"]:
                normal = any(kind["kind"] is None for kind in dependency["dep_kinds"])
                if normal and dependency["pkg"] not in seen | macros:
                    seen.add(dependency["pkg"])
                    todo.append(dependency["pkg"])
        for i in seen:
            if packages[i]["source"] is not None:
                found[packages[i]["name"], packages[i]["version"]] = packages[i]
    return [found[key] for key in sorted(found)]


def crate_texts(package):
    """The licence texts in the sources of a library; MIT where it leaves the choice."""
    root = Path(package["manifest_path"]).parent
    files = sorted(f for f in root.iterdir() if re.match(r"(?i)(licen[sc]e|copying|copyright|notice|unlicense)", f.name) and f.is_file())
    if re.search(r"\bOR\b|/", package["license"] or "") and any(re.search(r"(?i)licen[sc]e-mit", f.name) for f in files):
        files = [f for f in files if not re.search(r"(?i)apache|unlicense|copying", f.name)]
    # C code that a -sys package brings along. COPYING of zstd is the GPL, the other choice.
    if package["name"].endswith("-sys"):
        files += sorted(d / "LICENSE" for d in root.iterdir() if (d / "LICENSE").is_file())
    if not files:
        raise SystemExit(f"{package['name']} {package['version']} ({package['license']}): no licence text in {root}")
    return [f.read_text(encoding="utf-8", errors="replace") for f in files]


def tidy(text):
    return "\n".join(line.rstrip() for line in text.replace("\r\n", "\n").replace("\f", "").strip("\n").splitlines())


def otp_version():
    text = subprocess.run([REPO / "tools/otp_version.sh"], check=True, stdout=subprocess.PIPE, text=True).stdout
    return re.search(r"^OTP_VERSION=['\"]?([0-9.]+)", text, re.M)[1]


def render():
    otp = otp_version()
    line = "=" * 80
    out = [
        "Arinsal",
        "Copyright 2026 The Arinsal authors",
        "",
        "Arinsal includes code ported from Erlang/OTP.",
        "Erlang/OTP is Copyright Ericsson AB 1996-2026 and is licensed under",
        "the Apache License, Version 2.0.",
        "",
        f"The third_party/otp git submodule pins Erlang/OTP {otp} sources.",
        f"Release packages include the Erlang/OTP {otp} libraries without changes.",
        "",
        "A release package also contains code of the projects below. Other parts of the",
        "Erlang/OTP libraries with a licence of their own have its text in their source",
        "files in the package (lib/arinsal/otp/lib).",
        "",
        "Written by tools/release/notice.py.",
        "",
    ]
    for name, address, what, licence, text in OTHERS:
        out += [line, f"{name}", f"{address}", f"{what}", f"Licence: {licence}", line, "", tidy(text()), "", ""]
    groups = {}
    for package in linked():
        key = "\n\n".join(tidy(text) for text in crate_texts(package))
        groups.setdefault(key, []).append(package)
    for text, packages in groups.items():
        out += [line, "Rust libraries:"]
        out += [f"  {p['name']} {p['version']}, {p['license']}, {p['repository'] or 'https://crates.io/crates/' + p['name']}" for p in packages]
        out += [line, "", text, "", ""]
    return "\n".join(out).rstrip("\n") + "\n"


def main():
    if sys.argv[1:] not in ([], ["--check"]):
        raise SystemExit(__doc__)
    text = render()
    if sys.argv[1:] == ["--check"]:
        if not OUT.is_file() or OUT.read_text(encoding="utf-8") != text:
            raise SystemExit(f"{OUT.name} is out of date: run tools/release/notice.py")
        print(f"{OUT.name}: ok")
    else:
        OUT.write_text(text, encoding="utf-8")


if __name__ == "__main__":
    main()
