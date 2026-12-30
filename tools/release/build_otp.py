#!/usr/bin/env python3
"""Build a self-contained Erlang/OTP library tree using Arinsal + third_party/otp.

No installed Erlang/OTP (`erl`/`erlc`) is required:
  1. Boots the built `arinsal` binary against `third_party/otp/bootstrap`.
  2. Compiles bootstrap applications (`parsetools`, `compiler`, `stdlib`, `kernel`, `sasl`),
     then switches to the freshly built OTP compiler and compiles every OTP
     application's `.erl` modules, generators (yecc, asn1, diameter, snmp, unicode),
     `.app`/`.appup` files, and `erts` preloaded modules.
  3. Compiles the C code of the OTP applications (`asn1`, `crypto` with OpenSSL, `erl_interface`,
     `runtime_tools`, `os_mon`; `wx` only with `--wx`) with the flags OTP's configure finds.
  4. Generates the OTP release files (boot scripts, `RELEASES.src`) via `systools`.
  5. Copies the source files OTP installs and the runtime (`install_runtime.sh`).

Never writes into `third_party/otp`; all intermediates and outputs live under `--out`
and `--work`.
"""

from __future__ import annotations

import argparse
import os
import pathlib
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor, as_completed


def erl_str(s: str) -> str:
    escaped = s.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def erl_atom(a: str) -> str:
    if re.fullmatch(r"[a-z][a-zA-Z0-9_@]*", a):
        return a
    escaped = a.replace("\\", "\\\\").replace("'", "\\'")
    return f"'{escaped}'"


def erl_term(v: object) -> str:
    if isinstance(v, tuple):
        return "{" + ", ".join(erl_term(x) for x in v) + "}"
    if isinstance(v, list):
        return "[" + ", ".join(erl_term(x) for x in v) + "]"
    if isinstance(v, Atom):
        return erl_atom(v.name)
    if isinstance(v, str):
        return erl_str(v)
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, int):
        return str(v)
    raise TypeError(f"unsupported Erlang term: {v!r}")


class Atom:
    __slots__ = ("name",)

    def __init__(self, name: str) -> None:
        self.name = name

    def __repr__(self) -> str:
        return f"Atom({self.name!r})"


A = Atom


def read_mk_vars(path: pathlib.Path) -> dict[str, str]:
    """Parse simple KEY = VAL (with backslash continuations) from a Makefile/.mk."""
    text = path.read_text(errors="replace")
    joined = re.sub(r"\\\r?\n[ \t]*", " ", text)
    out: dict[str, str] = {}
    for line in joined.splitlines():
        line = line.split("#", 1)[0].strip()
        if not line:
            continue
        m = re.match(r"^([A-Za-z0-9_]+)\s*[:?+]?=\s*(.*)$", line)
        if not m:
            continue
        key, val = m.group(1), m.group(2).strip()
        if "+=" in line[: m.start(2)]:
            out[key] = (out.get(key, "") + " " + val).strip()
        else:
            out[key] = val
    return out


def expand_mk_list(vars_map: dict[str, str], value: str) -> list[str]:
    """Expand simple $(VAR) references inside a space-separated Makefile list."""
    prev = None
    cur = value
    for _ in range(8):
        if cur == prev:
            break
        prev = cur
        cur = re.sub(r"\$\(([A-Za-z0-9_]+)\)", lambda m: vars_map.get(m.group(1), ""), cur)
    return [tok for tok in cur.split() if tok and "$(" not in tok]


def read_app_version(otp_src: pathlib.Path, app: str) -> str:
    vsn_mk = otp_src / "lib" / app / "vsn.mk"
    vars_map = read_mk_vars(vsn_mk)
    for k, v in vars_map.items():
        if k.endswith("VSN") and v:
            return v
    raise RuntimeError(f"could not determine version from {vsn_mk}")


def read_erts_version(otp_src: pathlib.Path) -> str:
    vars_map = read_mk_vars(otp_src / "erts/vsn.mk")
    return vars_map["VSN"]


def read_epmd_vars(otp_src: pathlib.Path) -> dict[str, str]:
    return read_mk_vars(otp_src / "erts/epmd/epmd.mk")


def generate_beam_opcodes(genop_tab: pathlib.Path, out_dir: pathlib.Path) -> None:
    """Port of erts/emulator/utils/makeops/beam_makeops -compiler (OTP-29.1.1)."""
    out_dir.mkdir(parents=True, exist_ok=True)
    text = genop_tab.read_text()
    format_number = None
    ops: list[tuple[int, str, int, bool]] = []
    max_arity = 0
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("BEAM_FORMAT_NUMBER="):
            format_number = int(line.split("=", 1)[1].strip())
            continue
        m = re.match(r"^(\d+):\s*(-?)([A-Za-z0-9_]+)/(\d+)$", line)
        if m:
            num = int(m.group(1))
            deprecated = m.group(2) == "-"
            name = m.group(3)
            arity = int(m.group(4))
            ops.append((num, name, arity, deprecated))
            max_arity = max(max_arity, arity)
    assert format_number is not None and ops, f"failed to parse {genop_tab}"
    max_op = ops[-1][0]

    hrl_lines = [
        "%%  Warning: Do not edit this file.",
        "%%  Auto-generated by 'beam_makeops'.",
        "",
        "-define(tag_u, 0).",
        "-define(tag_i, 1).",
        "-define(tag_a, 2).",
        "-define(tag_x, 3).",
        "-define(tag_y, 4).",
        "-define(tag_f, 5).",
        "-define(tag_h, 6).",
        "-define(tag_z, 7).",
        "",
    ]
    for num, name, arity, _ in ops:
        hrl_lines.append(f"-define(BEAMop_{name}, {num}).")
        hrl_lines.append(f"-define(BEAMop_ARGS_{name}, {arity}).")
    (out_dir / "beam_opcodes.hrl").write_text("\n".join(hrl_lines) + "\n")

    erl_lines = [
        "-module(beam_opcodes).",
        "-moduledoc false.%%  Warning: Do not edit this file.",
        "%%  Auto-generated by 'beam_makeops'.",
        "",
        "-export([format_number/0]).",
        "-export([opcode/2,opname/1]).",
        "",
        f"-spec format_number() -> {format_number}.",
        f"format_number() -> {format_number}.",
        "",
        f"-spec opcode(atom(), 0..{max_arity}) -> 1..{max_op}.",
    ]
    erlang_keywords = {
        "after", "and", "andalso", "band", "begin", "bnot", "bor", "bsl", "bsr",
        "bxor", "case", "catch", "cond", "div", "else", "end", "fun", "if", "let",
        "maybe", "not", "of", "or", "orelse", "receive", "rem", "try", "when", "xor",
    }

    def fmt_op_atom(op: str) -> str:
        return f"'{op}'" if op in erlang_keywords else op

    for num, name, arity, deprecated in ops:
        prefix = "%%" if deprecated else ""
        erl_lines.append(f"{prefix}opcode({fmt_op_atom(name)}, {arity}) -> {num};")
    erl_lines.append("opcode(Name, Arity) -> erlang:error(badarg, [Name,Arity]).")
    erl_lines.append("")
    erl_lines.append(f"-spec opname(1..{max_op}) -> {{atom(),0..{max_arity}}}.")
    for num, name, arity, _ in ops:
        erl_lines.append(f"opname({num}) -> {{{fmt_op_atom(name)},{arity}}};")
    erl_lines.append("opname(Number) -> erlang:error(badarg, [Number]).")
    (out_dir / "beam_opcodes.erl").write_text("\n".join(erl_lines) + "\n")


def generate_inet_dns_record_adts(otp_src: pathlib.Path, out_file: pathlib.Path) -> None:
    out_file.parent.mkdir(parents=True, exist_ok=True)
    script = otp_src / "lib/kernel/src/inet_dns_record_adts.pl"
    proc = subprocess.run(
        ["perl", str(script)],
        check=True,
        capture_output=True,
        text=True,
        env={**os.environ, "LANG": "C"},
    )
    out_file.write_text(proc.stdout)


def detect_cc() -> str:
    cc = os.environ.get("CC")
    if cc:
        return cc
    if sys.platform == "darwin":
        return "clang"
    return "cc"


def generate_int_sizes_header(cc: str, dest: pathlib.Path) -> None:
    proc = subprocess.run(
        [cc, "-dM", "-E", "-x", "c", "-"],
        input="",
        text=True,
        capture_output=True,
        check=True,
    )
    macros: dict[str, str] = {}
    for line in proc.stdout.splitlines():
        if line.startswith("#define __SIZEOF_"):
            parts = line.split(None, 2)
            if len(parts) == 3:
                macros[parts[1]] = parts[2].strip()
    content = (
        "/* Generated from target C compiler type sizes (erl_int_sizes_config.h.in). */\n"
        "#define SIZEOF_CHAR 1\n"
        f"#define SIZEOF_SHORT {macros['__SIZEOF_SHORT__']}\n"
        f"#define SIZEOF_INT {macros['__SIZEOF_INT__']}\n"
        f"#define SIZEOF_LONG {macros['__SIZEOF_LONG__']}\n"
        f"#define SIZEOF_LONG_LONG {macros['__SIZEOF_LONG_LONG__']}\n"
        f"#define SIZEOF_VOID_P {macros['__SIZEOF_POINTER__']}\n"
    )
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_text(content)


def populate_headers(otp_src: pathlib.Path, out_root: pathlib.Path, erts_vsn: str, cc: str) -> pathlib.Path:
    beam = otp_src / "erts/emulator/beam"
    erts_inc = otp_src / "erts/include"
    unix_inc = otp_src / "erts/emulator/sys/unix"
    header_files = [
        beam / "erl_nif.h",
        beam / "erl_nif_api_funcs.h",
        beam / "erl_drv_nif.h",
        beam / "erl_driver.h",
        erts_inc / "erl_fixed_size_int_types.h",
        unix_inc / "driver_int.h",
    ]
    for target_dir in [out_root / f"erts-{erts_vsn}/include", out_root / "usr/include"]:
        target_dir.mkdir(parents=True, exist_ok=True)
        for h in header_files:
            shutil.copy2(h, target_dir / h.name)
        generate_int_sizes_header(cc, target_dir / "erl_int_sizes_config.h")
    return out_root / "usr/include"


def write_substituted(src: pathlib.Path, dst: pathlib.Path, subs: dict[str, str]) -> None:
    text = src.read_text(errors="replace")
    for k, v in subs.items():
        text = text.replace(k, v)
    dst.parent.mkdir(parents=True, exist_ok=True)
    dst.write_text(text)


# Where the modules of an OTP release say they were compiled (`Mod:module_info(compile)`). OTP is
# compiled with `deterministic`, which leaves the path of this build out, but tools find the source
# of a module by the part of its path after the application: IEx, Mix and debuggers do.
SOURCE_ROOT = pathlib.PurePosixPath("/buildroot/otp")

# Generated sources (a directory of `gen`, or one module in it) that OTP does not have in
# `lib/<app>/src`.
GENERATED_SOURCE_DIRS = {
    "diameter": "src/gen",
    "eldap": "src/../ebin",
    "megaco/binary": "src/binary",
    "megaco/text": "src/text",
    "snmp/snmp_pdus_basic": "src/misc",
    "snmp/snmpc_mib_gram": "src/compile",
}


# Files of the source tree that OTP's release targets do not install.
NOT_INSTALLED = shutil.ignore_patterns(
    ".gitignore", "Makefile", "Makefile.in", "*.mk", "*.license", "vendor.info", "*.bat"
)


def copy_tree_if_exists(src: pathlib.Path, dst: pathlib.Path) -> None:
    if not src.is_dir():
        return
    if dst.exists():
        shutil.rmtree(dst)
    shutil.copytree(src, dst, ignore=NOT_INSTALLED)
    # A directory that held only such files is not installed either.
    for directory, _, _ in os.walk(dst, topdown=False):
        if not os.listdir(directory):
            os.rmdir(directory)


def copy_matching_files(src_dir: pathlib.Path, dst_dir: pathlib.Path, names: list[str]) -> None:
    dst_dir.mkdir(parents=True, exist_ok=True)
    for name in names:
        p = src_dir / name
        if p.is_file():
            shutil.copy2(p, dst_dir / p.name)


class OtpBuilder:
    def __init__(
        self,
        otp_src: pathlib.Path,
        out_root: pathlib.Path,
        work_dir: pathlib.Path,
        arinsal_bin: pathlib.Path,
        erl_child_setup: pathlib.Path,
        enable_wx: bool,
        jobs: int,
    ) -> None:
        self.otp_src = otp_src.resolve()
        self.out_root = out_root.resolve()
        self.work_dir = work_dir.resolve()
        self.arinsal = arinsal_bin.resolve()
        self.erl_child_setup = erl_child_setup.resolve()
        self.enable_wx = enable_wx
        self.jobs = jobs
        self.cc = detect_cc()
        self.otp_version = (self.otp_src / "OTP_VERSION").read_text().strip()
        self.otp_major = self.otp_version.split(".")[0]
        self.erts_vsn = read_erts_version(self.otp_src)
        self.epmd_vars = read_epmd_vars(self.otp_src)
        self.repo_tools = pathlib.Path(__file__).resolve().parent
        self.versions: dict[str, str] = {}
        self.skipped: list[tuple[str, str]] = []
        for d in sorted((self.otp_src / "lib").iterdir()):
            if d.name == "jinterface":
                # OTP's configure leaves it out as well on a host without javac.
                self.skipped.append((d.name, "Java-only application (requires a JDK)"))
            elif d.is_dir() and (d / "vsn.mk").is_file():
                self.versions[d.name] = read_app_version(self.otp_src, d.name)
        self.manifest_idx = 0

    def app_out(self, app: str) -> pathlib.Path:
        return self.out_root / "lib" / f"{app}-{self.versions[app]}"

    def app_ebin(self, app: str) -> pathlib.Path:
        p = self.app_out(app) / "ebin"
        p.mkdir(parents=True, exist_ok=True)
        return p

    def app_src(self, app: str) -> pathlib.Path:
        return self.otp_src / "lib" / app

    def run_arinsal(
        self,
        root_dir: pathlib.Path,
        boot_base: pathlib.Path,
        extra_pa: list[pathlib.Path],
        args: list[str],
        cwd: pathlib.Path | None = None,
    ) -> None:
        cmd = [
            str(self.arinsal),
            "-noinput",
            "-noshell",
            "-mode",
            "minimal",
            "-boot",
            str(boot_base),
        ]
        for pa in extra_pa:
            cmd.extend(["-pa", str(pa)])
        cmd.extend(args)
        env = os.environ.copy()
        env["ERL_ROOTDIR"] = str(root_dir)
        env["ROOTDIR"] = str(root_dir)
        env["BINDIR"] = str(root_dir / f"erts-{self.erts_vsn}/bin")
        # Clear any external ERL_LIBS/ERL_FLAGS so an installed OTP cannot leak in.
        env.pop("ERL_LIBS", None)
        env.pop("ERL_FLAGS", None)
        env.pop("ERL_AFLAGS", None)
        env.pop("ERL_ZFLAGS", None)
        env.pop("ARINSAL_OTP_ROOT", None)
        proc = subprocess.run(cmd, env=env, cwd=cwd)
        if proc.returncode != 0:
            raise RuntimeError(f"arinsal failed (exit {proc.returncode}): {' '.join(cmd[:12])} ...")

    def source_in_release(self, src: pathlib.Path, app: str) -> str:
        """The path a module compiled from `src` has in the build of an OTP release."""
        if src.is_relative_to(self.otp_src):
            return str(SOURCE_ROOT / src.relative_to(self.otp_src))
        generated = src.relative_to(self.work_dir / "gen")
        directory = GENERATED_SOURCE_DIRS.get(
            str(generated.with_suffix("")), GENERATED_SOURCE_DIRS.get(str(generated.parent), "src")
        )
        return str(SOURCE_ROOT / "lib" / app / directory / src.name)

    def with_source_paths(self, step: object) -> object:
        """Record the source path of each module a compile step writes to an installed directory."""
        if not isinstance(step, tuple) or step[0].name not in ("compile_batch", "compile_seq"):
            return step
        items = []
        for src, opts in step[1]:
            outdir = next(pathlib.Path(o[1]) for o in opts if isinstance(o, tuple) and o[0].name == "outdir")
            if outdir.name in ("ebin", "proper_ext"):
                app = outdir.parent.name.split("-")[0]
                source = self.source_in_release(pathlib.Path(src), app)
                opts = [*opts, (A("compile_info"), [(A("source"), source)])]
            items.append((src, opts))
        return (step[0], items)

    def run_manifest(
        self,
        root_dir: pathlib.Path,
        boot_base: pathlib.Path,
        extra_pa: list[pathlib.Path],
        steps: list[object],
        label: str,
    ) -> None:
        self.manifest_idx += 1
        manifest = self.work_dir / f"manifest_{self.manifest_idx:02d}_{label}.terms"
        manifest.parent.mkdir(parents=True, exist_ok=True)
        lines = [erl_term(self.with_source_paths(step)) + "." for step in steps]
        manifest.write_text("\n".join(lines) + "\n")
        self.run_arinsal(
            root_dir=root_dir,
            boot_base=boot_base,
            extra_pa=[self.work_dir / "driver_ebin", *extra_pa],
            args=["-s", "otp_compile", "run", str(manifest)],
        )

    def setup_bootstrap_root(self) -> tuple[pathlib.Path, pathlib.Path]:
        broot = self.work_dir / "bootstrap_root"
        if broot.exists():
            shutil.rmtree(broot)
        (broot / "lib" / f"erts-{self.erts_vsn}").mkdir(parents=True)
        (broot / "releases" / self.otp_major).mkdir(parents=True)
        (broot / f"erts-{self.erts_vsn}" / "bin").mkdir(parents=True)
        os.symlink(
            self.otp_src / "erts/preloaded/ebin",
            broot / "lib" / f"erts-{self.erts_vsn}" / "ebin",
        )
        for app in ("kernel", "stdlib", "compiler"):
            os.symlink(self.otp_src / "bootstrap/lib" / app, broot / "lib" / app)
        for boot in ("no_dot_erlang.boot", "start.boot", "start_clean.boot"):
            os.symlink(
                self.otp_src / "bootstrap/bin" / boot,
                broot / "releases" / self.otp_major / boot,
            )
        os.symlink(
            self.erl_child_setup,
            broot / f"erts-{self.erts_vsn}" / "bin/erl_child_setup",
        )
        # Compile otp_compile.erl into driver_ebin
        driver_ebin = self.work_dir / "driver_ebin"
        driver_ebin.mkdir(parents=True, exist_ok=True)
        boot_base = broot / "releases" / self.otp_major / "no_dot_erlang"
        eval_code = (
            f'case compile:file({erl_str(str(self.repo_tools / "otp_compile.erl"))}, '
            f'[{{outdir, {erl_str(str(driver_ebin))}}}, report_errors, report_warnings]) of '
            f'{{ok, _}} -> halt(0); Err -> io:format(standard_error, "otp_compile build failed: ~p~n", [Err]), halt(1) end.'
        )
        self.run_arinsal(
            root_dir=broot,
            boot_base=boot_base,
            extra_pa=[broot / "lib/compiler/ebin"],
            args=["-eval", eval_code],
        )
        return broot, boot_base

    def generate_unicode_util(self, broot: pathlib.Path, boot_base: pathlib.Path) -> pathlib.Path:
        uc_work = self.work_dir / "gen/stdlib_uc"
        uc_src = uc_work / "src"
        if uc_work.exists():
            shutil.rmtree(uc_work)
        uc_src.mkdir(parents=True)
        os.symlink(self.otp_src / "lib/stdlib/uc_spec", uc_work / "uc_spec")
        self.run_arinsal(
            root_dir=broot,
            boot_base=boot_base,
            extra_pa=[broot / "lib/compiler/ebin"],
            args=["-run", "escript", "start", "-extra", "../uc_spec/gen_unicode_mod.escript"],
            cwd=uc_src,
        )
        out = uc_src / "unicode_util.erl"
        assert out.is_file(), f"gen_unicode_mod.escript did not produce {out}"
        return out

    def generate_asn1_templates(self, broot: pathlib.Path, boot_base: pathlib.Path) -> None:
        a1_src = self.app_src("asn1") / "src"
        a1_gen = self.work_dir / "gen/asn1"
        a1_gen.mkdir(parents=True, exist_ok=True)
        rt_templates = [
            "asn1rtt_check",
            "asn1rtt_ext",
            "asn1rtt_per_common",
            "asn1rtt_real_common",
            "asn1rtt_ber",
            "asn1rtt_jer",
            "asn1rtt_per",
            "asn1rtt_uper",
        ]
        a1_inc = [self.app_src("stdlib"), a1_src]
        a1_gen_opts = self.std_opts(a1_gen, includes=a1_inc)
        shutil.copy2(a1_src / "asn1ct_eval_ext.funcs", a1_gen / "asn1ct_eval_ext.funcs")
        s2_pa = [self.app_ebin(a) for a in ("compiler", "stdlib", "kernel", "parsetools", "sasl")]
        self.run_manifest(
            root_dir=broot,
            boot_base=boot_base,
            extra_pa=s2_pa,
            steps=[
                (
                    A("compile_batch"),
                    [
                        (str(a1_src / "prepare_templates.erl"), a1_gen_opts),
                        (str(a1_src / "asn1ct_func.erl"), a1_gen_opts),
                    ]
                    + [(str(a1_src / f"{t}.erl"), a1_gen_opts) for t in rt_templates],
                )
            ],
            label="asn1_templates_compile",
        )
        # prepare_templates:gen_asn1ct_rtt/1 and gen_asn1ct_eval/1 call halt(0) on completion.
        self.run_arinsal(
            root_dir=broot,
            boot_base=boot_base,
            extra_pa=[a1_gen, *s2_pa],
            args=["-run", "prepare_templates", "gen_asn1ct_rtt", *[f"{t}.beam" for t in rt_templates]],
            cwd=a1_gen,
        )
        assert (a1_gen / "asn1ct_rtt.erl").is_file()
        self.run_manifest(
            root_dir=broot,
            boot_base=boot_base,
            extra_pa=[a1_gen, *s2_pa],
            steps=[(A("compile_seq"), [(str(a1_gen / "asn1ct_rtt.erl"), a1_gen_opts)])],
            label="asn1_rtt_compile",
        )
        self.run_arinsal(
            root_dir=broot,
            boot_base=boot_base,
            extra_pa=[a1_gen, *s2_pa],
            args=["-run", "prepare_templates", "gen_asn1ct_eval", "asn1ct_eval_ext.funcs"],
            cwd=a1_gen,
        )
        assert (a1_gen / "asn1ct_eval_ext.erl").is_file()

    def std_opts(
        self,
        outdir: pathlib.Path,
        includes: list[pathlib.Path] | None = None,
        defines: list[tuple[str, object] | str] | None = None,
        extra: list[object] | None = None,
    ) -> list[object]:
        opts: list[object] = [
            (A("outdir"), str(outdir)),
            A("debug_info"),
            A("deterministic"),
            A("nowarn_missing_doc"),
            A("nowarn_missing_spec_documented"),
            A("nowarn_deprecated_catch"),
        ]
        for inc in includes or []:
            opts.append((A("i"), str(inc)))
        for d in defines or []:
            if isinstance(d, tuple):
                opts.append((A("d"), A(d[0]), d[1]))
            else:
                opts.append((A("d"), A(d)))
        if extra:
            opts.extend(extra)
        return opts

    def sys_pre_attributes(self, app: str) -> list[object]:
        app_vsn = f"{app}-{self.versions[app]}"
        return [
            (A("parse_transform"), A("sys_pre_attributes")),
            (A("attribute"), A("insert"), A("app_vsn"), app_vsn),
        ]

    def write_app_files(self, app: str, extra_subs: dict[str, str] | None = None) -> None:
        vsn = self.versions[app]
        subs = {"%VSN%": vsn, **(extra_subs or {})}
        ebin = self.app_ebin(app)
        src_dir = self.app_src(app) / "src"
        # Search src/ and subdirs (e.g. inets/src/inets_app, megaco/src/app, snmp/src/app)
        candidates = [
            src_dir,
            src_dir / f"{app}_app",
            src_dir / "app",
            self.app_src(app) / "ebin",
        ]
        for suffix in (f"{app}.app.src", f"{app}.appup.src"):
            out_name = suffix[:-4]
            for cand in candidates:
                f = cand / suffix
                if f.is_file():
                    write_substituted(f, ebin / out_name, subs)
                    break

    def read_modules_from_mk(
        self,
        mk_path: pathlib.Path,
        var_names: tuple[str, ...] = ("MODULES",),
    ) -> list[str]:
        v = read_mk_vars(mk_path)
        mods: list[str] = []
        for vn in var_names:
            if vn in v:
                mods.extend(expand_mk_list(v, v[vn]))
        return mods

    def build_core_steps(
        self,
        unicode_util_erl: pathlib.Path,
        beam_opcodes_gen: pathlib.Path,
        kernel_gen: pathlib.Path,
        out_prefix: pathlib.Path | None = None,
    ) -> list[object]:
        """Build parsetools, compiler, stdlib, kernel, sasl into out_root (or out_prefix)."""
        steps: list[object] = []

        def ebin_of(app: str) -> pathlib.Path:
            if out_prefix is not None:
                p = out_prefix / app / "ebin"
                p.mkdir(parents=True, exist_ok=True)
                inc_src = self.app_src(app) / "include"
                inc_dst = out_prefix / app / "include"
                if inc_src.is_dir() and not inc_dst.exists():
                    os.symlink(inc_src, inc_dst)
                return p
            return self.app_ebin(app)

        # 1. parsetools
        pt_src = self.app_src("parsetools") / "src"
        pt_ebin = ebin_of("parsetools")
        pt_mods = self.read_modules_from_mk(pt_src / "Makefile")
        pt_opts = self.std_opts(pt_ebin, includes=[self.app_src("stdlib") / "include"])
        steps.append((A("log"), "  [otp] compiling parsetools"))
        steps.append((A("compile_batch"), [(str(pt_src / f"{m}.erl"), pt_opts) for m in pt_mods]))
        steps.append((A("pa"), [str(pt_ebin)]))

        # 2. compiler (core_parse.yrl + beam_opcodes + modules)
        comp_src = self.app_src("compiler") / "src"
        comp_ebin = ebin_of("compiler")
        comp_gen = self.work_dir / "gen/compiler"
        comp_gen.mkdir(parents=True, exist_ok=True)
        steps.append((A("log"), "  [otp] compiling compiler"))
        steps.append((A("yecc"), str(comp_src / "core_parse.yrl"), str(comp_gen / "core_parse.erl"), [A("deterministic")]))
        comp_mods = self.read_modules_from_mk(comp_src / "Makefile")
        comp_inc = [self.app_src("stdlib") / "include", comp_src, beam_opcodes_gen]
        comp_items = []
        for m in comp_mods:
            if m == "beam_opcodes":
                src = beam_opcodes_gen / "beam_opcodes.erl"
                opts = self.std_opts(comp_ebin, includes=comp_inc, extra=[A("inline")])
            elif m == "core_parse":
                src = comp_gen / "core_parse.erl"
                opts = self.std_opts(comp_ebin, includes=comp_inc)
            elif m == "beam_asm":
                src = comp_src / "beam_asm.erl"
                opts = self.std_opts(
                    comp_ebin,
                    includes=comp_inc,
                    defines=[("COMPILER_VSN", self.versions["compiler"])],
                    extra=[A("inline")],
                )
            else:
                src = comp_src / f"{m}.erl"
                opts = self.std_opts(comp_ebin, includes=comp_inc, extra=[A("inline")])
            comp_items.append((str(src), opts))
        steps.append((A("compile_batch"), comp_items))

        # 3. stdlib (erl_parse.yrl + unicode_util.erl + erl_id_trans.erl + modules)
        std_src = self.app_src("stdlib") / "src"
        std_ebin = ebin_of("stdlib")
        std_gen = self.work_dir / "gen/stdlib"
        std_gen.mkdir(parents=True, exist_ok=True)
        steps.append((A("log"), "  [otp] compiling stdlib"))
        steps.append((A("yecc"), str(std_src / "erl_parse.yrl"), str(std_gen / "erl_parse.erl"), [A("deterministic")]))
        std_mods = self.read_modules_from_mk(std_src / "Makefile")
        std_inc = [self.app_src("stdlib") / "include", self.app_src("kernel") / "include", std_src]
        std_opts = self.std_opts(std_ebin, includes=std_inc)
        std_items = []
        # Behaviours first (gen_server, gen_statem, gen_event, supervisor, supervisor_bridge, io_lib)
        beh_first = {"gen_server", "gen_statem", "gen_event", "supervisor", "supervisor_bridge"}
        std_beh_items = []
        for m in std_mods:
            if m == "erl_parse":
                src = std_gen / "erl_parse.erl"
            elif m == "unicode_util":
                src = unicode_util_erl
            else:
                src = std_src / f"{m}.erl"
            item = (str(src), std_opts)
            if m in beh_first:
                std_beh_items.append(item)
            else:
                std_items.append(item)
        steps.append((A("compile_batch"), std_beh_items))
        steps.append((A("compile_batch"), std_items))

        # 4. kernel
        kern_src = self.app_src("kernel") / "src"
        kern_ebin = ebin_of("kernel")
        kern_mods = self.read_modules_from_mk(kern_src / "Makefile")
        kern_inc = [self.app_src("kernel") / "include", kern_src, kernel_gen]
        kern_opts = self.std_opts(kern_ebin, includes=kern_inc)
        epmd_defines: list[tuple[str, object]] = [
            ("epmd_port_no", int(self.epmd_vars["EPMD_PORT_NO"])),
            ("epmd_node_type", int(self.epmd_vars["EPMD_NODE_TYPE"])),
            ("epmd_dist_low", int(self.epmd_vars["EPMD_DIST_LOW"])),
            ("epmd_dist_high", int(self.epmd_vars["EPMD_DIST_HIGH"])),
            ("erlang_daemon_port", int(self.epmd_vars["EPMD_PORT_NO"])),
        ]
        epmd_opts = self.std_opts(kern_ebin, includes=kern_inc, defines=epmd_defines)
        steps.append((A("log"), "  [otp] compiling kernel"))
        kern_beh = {"application", "gen_sctp", "gen_tcp", "gen_udp", "logger_handler"}
        kern_beh_items = []
        kern_rest = []
        for m in kern_mods:
            opts = epmd_opts if m == "erl_epmd" else kern_opts
            item = (str(kern_src / f"{m}.erl"), opts)
            if m in kern_beh:
                kern_beh_items.append(item)
            else:
                kern_rest.append(item)
        steps.append((A("compile_batch"), kern_beh_items))
        steps.append((A("compile_batch"), kern_rest))

        # 5. sasl
        sasl_src = self.app_src("sasl") / "src"
        sasl_ebin = ebin_of("sasl")
        sasl_mods = self.read_modules_from_mk(sasl_src / "Makefile")
        sasl_opts = self.std_opts(sasl_ebin, includes=[self.app_src("stdlib") / "include", sasl_src])
        steps.append((A("log"), "  [otp] compiling sasl"))
        steps.append((A("compile_batch"), [(str(sasl_src / f"{m}.erl"), sasl_opts) for m in sasl_mods]))

        return steps

    def build_erts_preloaded_steps(self) -> list[object]:
        pre_src = self.otp_src / "erts/preloaded/src"
        erts_ebin = self.out_root / "lib" / f"erts-{self.erts_vsn}" / "ebin"
        erts_ebin.mkdir(parents=True, exist_ok=True)
        inc = [
            self.app_src("kernel") / "src",
            self.app_src("kernel") / "include",
            self.app_src("stdlib") / "include",
            pre_src,
        ]
        opts = self.std_opts(erts_ebin, includes=inc)
        v = read_mk_vars(pre_src / "Makefile")
        erl_mods = expand_mk_list(v, v["PRE_LOADED_ERL_MODULES"])
        steps: list[object] = [
            (A("log"), "  [otp] compiling erts preloaded"),
            (A("compile_batch"), [(str(pre_src / f"{m}.erl"), opts) for m in erl_mods]),
            (
                A("prim_eval"),
                str(pre_src / "prim_eval.S"),
                str(pre_src / "prim_eval.erl"),
                str(erts_ebin),
                str(self.work_dir / "gen/prim_eval"),
                [
                    *self.std_opts(erts_ebin, includes=inc),
                    (A("compile_info"), [(A("source"), self.source_in_release(pre_src / "prim_eval.S", "erts"))]),
                ],
            ),
        ]
        write_substituted(
            pre_src / "erts.app.src",
            erts_ebin / "erts.app",
            {
                "%VSN%": self.erts_vsn,
                "%ESOCK_MODS%": "prim_net, prim_socket, socket_registry,",
            },
        )
        return steps

    def build_remaining_apps_steps(self) -> list[object]:
        steps: list[object] = []
        lib_dir = self.otp_src / "lib"

        # Ensure all core ebins are on code path
        for core in ("parsetools", "compiler", "stdlib", "kernel", "sasl"):
            self.write_app_files(core)
            copy_tree_if_exists(self.app_src(core) / "include", self.app_out(core) / "include")
            copy_tree_if_exists(self.app_src(core) / "priv", self.app_out(core) / "priv")

        # --- syntax_tools (two-pass merl_transform bootstrap) ---
        st_src = self.app_src("syntax_tools") / "src"
        st_ebin = self.app_ebin("syntax_tools")
        st_boot = self.work_dir / "gen/syntax_tools"
        st_boot.mkdir(parents=True, exist_ok=True)
        st_inc = [self.app_src("syntax_tools") / "include", st_src]
        st_opts = self.std_opts(st_ebin, includes=st_inc)
        st_boot_opts = self.std_opts(st_boot, includes=st_inc, defines=["MERL_NO_TRANSFORM"])
        st_mods = [
            "erl_syntax",
            "erl_prettypr",
            "erl_syntax_lib",
            "erl_comment_scan",
            "erl_recomment",
            "epp_dodger",
            "prettypr",
            "merl",
        ]
        steps.append((A("log"), "  [otp] compiling syntax_tools"))
        steps.append((A("compile_batch"), [(str(st_src / f"{m}.erl"), st_opts) for m in st_mods]))
        steps.append((A("pa"), [str(st_ebin)]))
        steps.append((A("compile_seq"), [(str(st_src / "merl_transform.erl"), st_boot_opts)]))
        steps.append((A("pa"), [str(st_boot)]))
        steps.append((A("compile_seq"), [(str(st_src / "merl_transform.erl"), st_opts)]))
        self.write_app_files("syntax_tools")
        copy_tree_if_exists(self.app_src("syntax_tools") / "include", self.app_out("syntax_tools") / "include")

        # --- xmerl (3 .yrl + 5 .erlsrc concatenations) ---
        xm_src = self.app_src("xmerl") / "src"
        xm_ebin = self.app_ebin("xmerl")
        xm_gen = self.work_dir / "gen/xmerl"
        xm_gen.mkdir(parents=True, exist_ok=True)
        base_erlsrc = (xm_src / "xmerl_sax_parser_base.erlsrc").read_text()
        sax_mods = [
            "xmerl_sax_parser_list",
            "xmerl_sax_parser_latin1",
            "xmerl_sax_parser_utf8",
            "xmerl_sax_parser_utf16be",
            "xmerl_sax_parser_utf16le",
        ]
        for sm in sax_mods:
            (xm_gen / f"{sm}.erl").write_text((xm_src / f"{sm}.erlsrc").read_text() + base_erlsrc)
        steps.append((A("log"), "  [otp] compiling xmerl"))
        yrl_mods = ["xmerl_xpath_parse", "xmerl_b64Bin", "xmerl_xsd_re_parse"]
        for ym in yrl_mods:
            steps.append((A("yecc"), str(xm_src / f"{ym}.yrl"), str(xm_gen / f"{ym}.erl"), [A("deterministic")]))
        xm_mods = self.read_modules_from_mk(xm_src / "Makefile")
        xm_opts = self.std_opts(xm_ebin, includes=[self.app_src("xmerl") / "include", xm_src])
        xm_items = []
        for m in xm_mods:
            src = xm_gen / f"{m}.erl" if (xm_gen / f"{m}.erl").is_file() or m in yrl_mods else xm_src / f"{m}.erl"
            xm_items.append((str(src), xm_opts))
        steps.append((A("compile_batch"), xm_items))
        steps.append((A("pa"), [str(xm_ebin)]))
        self.write_app_files("xmerl")
        copy_tree_if_exists(self.app_src("xmerl") / "include", self.app_out("xmerl") / "include")

        # --- edoc ---
        ed_src = self.app_src("edoc") / "src"
        ed_ebin = self.app_ebin("edoc")
        ed_gen = self.work_dir / "gen/edoc"
        ed_gen.mkdir(parents=True, exist_ok=True)
        steps.append((A("log"), "  [otp] compiling edoc"))
        steps.append((A("yecc"), str(ed_src / "edoc_parser.yrl"), str(ed_gen / "edoc_parser.erl"), [A("deterministic")]))
        ed_inc = [self.app_src("edoc") / "include", self.app_src("xmerl") / "include", lib_dir, ed_src]
        ed_opts = self.std_opts(ed_ebin, includes=ed_inc, extra=[A("no_docs")])
        ed_items = [(str(ed_gen / "edoc_parser.erl"), ed_opts)]
        for p in sorted(ed_src.glob("*.erl")):
            ed_items.append((str(p), ed_opts))
        steps.append((A("compile_batch"), ed_items))
        steps.append((A("pa"), [str(ed_ebin)]))
        self.write_app_files("edoc")
        copy_tree_if_exists(self.app_src("edoc") / "include", self.app_out("edoc") / "include")
        copy_tree_if_exists(self.app_src("edoc") / "priv", self.app_out("edoc") / "priv")

        # --- asn1 (uses pre-generated asn1ct_rtt.erl and asn1ct_eval_ext.erl) ---
        a1_src = self.app_src("asn1") / "src"
        a1_ebin = self.app_ebin("asn1")
        a1_gen = self.work_dir / "gen/asn1"
        a1_inc = [self.app_src("stdlib"), a1_src]
        a1_opts = self.std_opts(a1_ebin, includes=a1_inc)
        steps.append((A("log"), "  [otp] compiling asn1"))
        a1_mods = self.read_modules_from_mk(a1_src / "Makefile", ("CT_MODULES", "RT_MODULES"))
        a1_items = []
        for m in a1_mods:
            if m in ("asn1ct_rtt", "asn1ct_eval_ext"):
                src = a1_gen / f"{m}.erl"
                opts = a1_opts
            elif m == "asn1ct":
                src = a1_src / "asn1ct.erl"
                opts = self.std_opts(a1_ebin, includes=a1_inc, defines=[("vsn", self.versions["asn1"])])
            else:
                src = a1_src / f"{m}.erl"
                opts = a1_opts
            a1_items.append((str(src), opts))
        steps.append((A("compile_batch"), a1_items))
        steps.append((A("pa"), [str(a1_ebin)]))
        self.write_app_files("asn1")

        # --- crypto ---
        cr_src = self.app_src("crypto") / "src"
        cr_ebin = self.app_ebin("crypto")
        cr_opts = self.std_opts(
            cr_ebin,
            includes=[self.app_src("crypto") / "include", cr_src],
            defines=[("CRYPTO_VSN", self.versions["crypto"])],
        )
        steps.append((A("log"), "  [otp] compiling crypto"))
        steps.append((A("compile_batch"), [(str(p), cr_opts) for p in sorted(cr_src.glob("*.erl"))]))
        steps.append((A("pa"), [str(cr_ebin)]))
        self.write_app_files("crypto")

        # --- public_key (asn1/Makefile + src/Makefile) ---
        pk_asn_dir = self.app_src("public_key") / "asn1"
        pk_src = self.app_src("public_key") / "src"
        pk_ebin = self.app_ebin("public_key")
        pk_gen = self.work_dir / "gen/public_key"
        pk_gen.mkdir(parents=True, exist_ok=True)
        # Copy .asn1, .set.asn, .asn1config into pk_gen so asn1ct finds configs in cwd
        for f in pk_asn_dir.iterdir():
            if f.is_file() and f.suffix in (".asn1", ".asn", ".asn1config"):
                shutil.copy2(f, pk_gen / f.name)
        pk_asn_mods = self.read_modules_from_mk(pk_asn_dir / "Makefile", ("ASN_MODULES",))
        pk_asn_top = ["PKCS-FRAME", *pk_asn_mods]
        asn_opts = [A("ber"), A("der"), A("noobj"), A("asn1config"), A("deterministic"), (A("outdir"), str(pk_gen))]
        steps.append((A("log"), "  [otp] compiling public_key (ASN.1 + src)"))
        # PKCS-FRAME depends on AsymmetricKeyPackageModuleV1 and PKCS5v2-0; compile .asn1 modules first then PKCS-FRAME.set.asn
        # Actually asn1ct compiles PKCS-FRAME.set.asn directly from the .asn1 sources, and other .asn1 files may import from PKCS-FRAME/PKIX.
        # Follow Makefile order: ASN_TOP = PKCS-FRAME $(ASN_MODULES)
        steps.append((A("asn1"), str(pk_gen), str(pk_gen / "PKCS-FRAME.set.asn"), asn_opts))
        for m in pk_asn_mods:
            steps.append((A("asn1"), str(pk_gen), str(pk_gen / f"{m}.asn1"), asn_opts))
        pk_asn_compile_opts = self.std_opts(pk_ebin, includes=[pk_gen, self.app_src("public_key") / "include"])
        steps.append(
            (A("compile_batch"), [(str(pk_gen / f"{m}.erl"), pk_asn_compile_opts) for m in pk_asn_top])
        )
        pk_inc = [self.app_src("public_key") / "include", pk_gen, pk_src]
        pk_src_opts = self.std_opts(
            pk_ebin, includes=pk_inc, extra=self.sys_pre_attributes("public_key")
        )
        pk_mods = self.read_modules_from_mk(pk_src / "Makefile")
        steps.append((A("compile_batch"), [(str(pk_src / f"{m}.erl"), pk_src_opts) for m in pk_mods]))
        steps.append((A("pa"), [str(pk_ebin)]))
        self.write_app_files("public_key")
        copy_tree_if_exists(self.app_src("public_key") / "include", self.app_out("public_key") / "include")

        # --- eldap (ELDAPv3.asn1 + eldap.erl) ---
        el_src = self.app_src("eldap") / "src"
        el_ebin = self.app_ebin("eldap")
        el_gen = self.work_dir / "gen/eldap"
        el_gen.mkdir(parents=True, exist_ok=True)
        steps.append((A("log"), "  [otp] compiling eldap"))
        steps.append(
            (
                A("asn1"),
                str(el_gen),
                str(self.app_src("eldap") / "asn1/ELDAPv3.asn1"),
                [A("ber"), A("legacy_erlang_types"), A("noobj"), A("deterministic"), (A("outdir"), str(el_gen))],
            )
        )
        el_opts = self.std_opts(el_ebin, includes=[self.app_src("eldap") / "include", el_gen, el_src])
        steps.append(
            (
                A("compile_batch"),
                [
                    (str(el_gen / "ELDAPv3.erl"), el_opts),
                    (str(el_src / "eldap.erl"), el_opts),
                ],
            )
        )
        steps.append((A("pa"), [str(el_ebin)]))
        self.write_app_files("eldap")
        copy_tree_if_exists(self.app_src("eldap") / "include", self.app_out("eldap") / "include")

        # --- ssl, ssh, ftp, tftp ---
        for app, has_vsn in [("ssl", True), ("ssh", False), ("ftp", True), ("tftp", False)]:
            sdir = self.app_src(app) / "src"
            ebin = self.app_ebin(app)
            inc = [self.app_src("kernel") / "src", self.app_src(app) / "include", sdir]
            defs = [("VSN", self.versions[app])] if has_vsn else []
            opts = self.std_opts(ebin, includes=inc, defines=defs)
            mk = sdir / "Makefile"
            beh = self.read_modules_from_mk(mk, ("BEHAVIOUR_MODULES", "BEHAVIOUR_MODULES_1", "BEHAVIOUR_MODULES_2"))
            mods = self.read_modules_from_mk(mk, ("MODULES",))
            steps.append((A("log"), f"  [otp] compiling {app}"))
            if beh:
                # Some behaviour modules in ssh (BEHAVIOUR_MODULES_2) depend on BEHAVIOUR_MODULES_1
                b1 = self.read_modules_from_mk(mk, ("BEHAVIOUR_MODULES", "BEHAVIOUR_MODULES_1"))
                b2 = self.read_modules_from_mk(mk, ("BEHAVIOUR_MODULES_2",))
                if b1:
                    steps.append((A("compile_batch"), [(str(sdir / f"{m}.erl"), opts) for m in b1]))
                    steps.append((A("pa"), [str(ebin)]))
                if b2:
                    steps.append((A("compile_batch"), [(str(sdir / f"{m}.erl"), opts) for m in b2]))
            beh_set = set(beh)
            rest = [m for m in mods if m not in beh_set]
            steps.append((A("compile_batch"), [(str(sdir / f"{m}.erl"), opts) for m in rest]))
            steps.append((A("pa"), [str(ebin)]))
            self.write_app_files(app)
            copy_tree_if_exists(self.app_src(app) / "include", self.app_out(app) / "include")

        # --- inets (inets_app, http_lib, http_client, http_server) ---
        in_ebin = self.app_ebin("inets")
        in_root = self.app_src("inets")
        in_spa = self.sys_pre_attributes("inets")
        steps.append((A("log"), "  [otp] compiling inets"))
        for sub, extra_inc, defs in [
            ("inets_app", [], []),
            ("http_lib", [in_root / "include", in_root / "src/inets_app"], []),
            ("http_client", [in_root / "include", in_root / "src/inets_app", in_root / "src/http_lib"], []),
            (
                "http_server",
                [in_root / "include", in_root / "src/inets_app", in_root / "src/http_lib"],
                [("SERVER_SOFTWARE", f"inets/{self.versions['inets']}")],
            ),
        ]:
            sdir = in_root / "src" / sub
            opts = self.std_opts(in_ebin, includes=[sdir, *extra_inc], defines=defs, extra=in_spa)
            beh = self.read_modules_from_mk(sdir / "Makefile", ("BEHAVIOUR_MODULES",))
            mods = self.read_modules_from_mk(sdir / "Makefile", ("MODULES",))
            if beh:
                steps.append((A("compile_batch"), [(str(sdir / f"{m}.erl"), opts) for m in beh]))
                steps.append((A("pa"), [str(in_ebin)]))
            rest = [m for m in mods if m not in set(beh)]
            steps.append((A("compile_batch"), [(str(sdir / f"{m}.erl"), opts) for m in rest]))
            steps.append((A("pa"), [str(in_ebin)]))
        self.write_app_files("inets")
        copy_tree_if_exists(in_root / "include", self.app_out("inets") / "include")

        # --- snmp (compile -> mibs -> app + misc + agent + manager) ---
        sn_root = self.app_src("snmp")
        sn_ebin = self.app_ebin("snmp")
        sn_gen = self.work_dir / "gen/snmp"
        sn_gen.mkdir(parents=True, exist_ok=True)
        sn_mibs_out = self.app_out("snmp") / "priv/mibs"
        sn_mibs_out.mkdir(parents=True, exist_ok=True)
        sn_inc_out = self.app_out("snmp") / "include"
        copy_tree_if_exists(sn_root / "include", sn_inc_out)
        copy_tree_if_exists(sn_root / "priv", self.app_out("snmp") / "priv")
        sn_spa = self.sys_pre_attributes("snmp")
        sn_vsn_def: list[tuple[str, object]] = [
            ("default_verbosity", A("silence")),
            ("version", self.versions["snmp"]),
        ]
        steps.append((A("log"), "  [otp] compiling snmp (compile)"))
        steps.append(
            (
                A("yecc"),
                str(sn_root / "src/compile/snmpc_mib_gram.yrl"),
                str(sn_gen / "snmpc_mib_gram.erl"),
                [A("deterministic")],
            )
        )
        # 1. Compile snmp/src/compile first (needed by snmpc for MIBs)
        sdir = sn_root / "src/compile"
        comp_opts = self.std_opts(
            sn_ebin, includes=[sdir, sn_inc_out, sn_root / "src/misc"], defines=sn_vsn_def, extra=sn_spa
        )
        comp_mk = sdir / "modules.mk"
        comp_mods = self.read_modules_from_mk(comp_mk, ("MODULES",))
        comp_items = [(str(sn_gen / "snmpc_mib_gram.erl"), comp_opts)] + [
            (str(sdir / f"{m}.erl"), comp_opts) for m in comp_mods if m != "snmpc_mib_gram"
        ]
        steps.append((A("compile_batch"), comp_items))
        steps.append((A("pa"), [str(sn_ebin)]))

        # 2. Compile SNMP MIBs -> priv/mibs/*.bin and include/*.hrl
        steps.append((A("log"), "  [otp] compiling snmp MIBs"))
        mib_mk = read_mk_vars(sn_root / "mibs/Makefile.in")
        mibs = expand_mk_list(mib_mk, mib_mk["MIBS"])
        mib_dir = sn_root / "mibs"
        for mib in mibs:
            mib_opts: list[object] = [A("version")]
            if mib in ("STANDARD-MIB", "SNMPv2-MIB", "SNMP-NOTIFICATION-MIB", "SNMP-TARGET-MIB"):
                mib_opts.append((A("group_check"), False))
            steps.append(
                (
                    A("snmp_mib"),
                    str(mib_dir),
                    str(mib_dir / f"{mib}.mib"),
                    str(sn_mibs_out),
                    [str(sn_mibs_out)],
                    mib_opts,
                )
            )
            steps.append((A("snmp_hrl"), str(sn_mibs_out / f"{mib}.bin"), str(sn_inc_out / f"{mib}.hrl")))

        # 3. Generate snmp_pdus_basic.erl from snmp_pdus_basic.set.asn
        for fn in ("snmp_pdus_basic.asn", "snmp_pdus_basic.set.asn"):
            shutil.copy2(sn_root / "src/misc" / fn, sn_gen / fn)
        steps.append(
            (
                A("asn1"),
                str(sn_gen),
                str(sn_gen / "snmp_pdus_basic.set.asn"),
                [A("ber"), A("noobj"), A("deterministic"), (A("outdir"), str(sn_gen))],
            )
        )

        # 4. Compile snmp app, misc, agent, manager (using generated include/*.hrl)
        steps.append((A("log"), "  [otp] compiling snmp (app, misc, agent, manager)"))
        for sub, extra_inc, extra_defs in [
            ("app", [sn_inc_out, sn_root / "src/misc", sn_root / "src/agent", sn_root / "src/manager"], sn_vsn_def),
            ("misc", [sn_inc_out, sn_root / "src/app", sn_root / "src/compile", self.app_src("stdlib")], sn_vsn_def),
            (
                "agent",
                [sn_inc_out, sn_root / "src/app", sn_root / "src/misc"],
                [*sn_vsn_def, ("empty_pdu_size", 21)],
            ),
            ("manager", [sn_inc_out, sn_root / "src/app", sn_root / "src/misc"], sn_vsn_def),
        ]:
            sdir = sn_root / "src" / sub
            opts = self.std_opts(
                sn_ebin, includes=[sdir, *extra_inc], defines=extra_defs, extra=sn_spa
            )
            mk = sdir / "modules.mk"
            if not mk.is_file():
                mk = sdir / "Makefile"
            beh = self.read_modules_from_mk(mk, ("BEHAVIOUR_MODULES",))
            mods = self.read_modules_from_mk(mk, ("MODULES",))
            if beh:
                steps.append((A("compile_batch"), [(str(sdir / f"{m}.erl"), opts) for m in beh]))
                steps.append((A("pa"), [str(sn_ebin)]))
            items = []
            for m in mods:
                if m in set(beh):
                    continue
                if sub == "misc" and m == "snmp_pdus_basic":
                    items.append((str(sn_gen / "snmp_pdus_basic.erl"), opts))
                else:
                    items.append((str(sdir / f"{m}.erl"), opts))
            steps.append((A("compile_batch"), items))
        self.write_app_files("snmp")

        # --- wx (Erlang modules always compiled; C driver only with --wx) ---
        wx_root = self.app_src("wx")
        wx_src = wx_root / "src"
        wx_ebin = self.app_ebin("wx")
        wx_inc = [wx_root / "include", lib_dir, wx_src, wx_src / "gen"]
        wx_defs = ["CAN_BUILD_DRIVER"] if self.enable_wx else []
        wx_opts = self.std_opts(wx_ebin, includes=wx_inc, defines=wx_defs)
        core_wx = ["wx", "wx_object", "wxe_master", "wxe_server", "wxe_util"]
        gen_wx = sorted((wx_src / "gen").glob("wx*.erl")) + [wx_src / "gen/glu.erl", wx_src / "gen/gl.erl"]
        gen_wx_mods = [p.stem for p in gen_wx]
        steps.append((A("log"), f"  [otp] compiling wx ({len(core_wx) + len(gen_wx)} modules)"))
        steps.append((A("compile_batch"), [(str(wx_src / f"{m}.erl"), wx_opts) for m in core_wx]))
        steps.append((A("pa"), [str(wx_ebin)]))
        steps.append((A("compile_batch"), [(str(p), wx_opts) for p in gen_wx]))
        self.write_app_files("wx", extra_subs={"%GEN_MODS%": ",".join(gen_wx_mods) + ","})
        copy_tree_if_exists(wx_root / "include", self.app_out("wx") / "include")

        # --- et ---
        et_root = self.app_src("et")
        et_src = et_root / "src"
        et_ebin = self.app_ebin("et")
        et_opts = self.std_opts(
            et_ebin,
            includes=[et_root / "include", lib_dir, et_src],
            defines=["debug"],
        )
        steps.append((A("log"), "  [otp] compiling et"))
        steps.append((A("compile_batch"), [(str(p), et_opts) for p in sorted(et_src.glob("*.erl"))]))
        steps.append((A("pa"), [str(et_ebin)]))
        self.write_app_files("et")
        copy_tree_if_exists(et_root / "include", self.app_out("et") / "include")

        # --- common_test (src + proper_ext) ---
        ct_root = self.app_src("common_test")
        ct_src = ct_root / "src"
        ct_ebin = self.app_ebin("common_test")
        ct_inc = [
            ct_root / "include",
            sn_inc_out,
            self.app_src("xmerl") / "include",
            self.app_src("kernel") / "include",
            ct_src,
        ]
        ct_opts = self.std_opts(ct_ebin, includes=ct_inc)
        ct_beh = self.read_modules_from_mk(ct_src / "Makefile", ("BEHAVIOUR_MODULES",))
        ct_mods = self.read_modules_from_mk(ct_src / "Makefile", ("MODULES",))
        steps.append((A("log"), "  [otp] compiling common_test"))
        if ct_beh:
            steps.append((A("compile_batch"), [(str(ct_src / f"{m}.erl"), ct_opts) for m in ct_beh]))
            steps.append((A("pa"), [str(ct_ebin)]))
        ct_rest = [m for m in ct_mods if m not in set(ct_beh)]
        steps.append((A("compile_batch"), [(str(ct_src / f"{m}.erl"), ct_opts) for m in ct_rest]))
        steps.append((A("pa"), [str(ct_ebin)]))
        self.write_app_files("common_test")
        copy_tree_if_exists(ct_root / "include", self.app_out("common_test") / "include")
        copy_tree_if_exists(ct_root / "priv", self.app_out("common_test") / "priv")
        ct_ext = self.app_out("common_test") / "proper_ext"
        steps.append(
            (
                A("compile_batch"),
                [
                    (str(p), self.std_opts(ct_ext, includes=[ct_root / "include"]))
                    for p in sorted((ct_root / "proper_ext").glob("*.erl"))
                ],
            )
        )

        # --- tools (xref_parser.yrl + modules) ---
        tl_root = self.app_src("tools")
        tl_src = tl_root / "src"
        tl_ebin = self.app_ebin("tools")
        tl_gen = self.work_dir / "gen/tools"
        tl_gen.mkdir(parents=True, exist_ok=True)
        steps.append((A("log"), "  [otp] compiling tools"))
        steps.append((A("yecc"), str(tl_src / "xref_parser.yrl"), str(tl_gen / "xref_parser.erl"), [A("deterministic")]))
        tl_mods = self.read_modules_from_mk(tl_src / "Makefile")
        tl_opts = self.std_opts(tl_ebin, includes=[tl_src])
        tl_items = [
            (str(tl_gen / "xref_parser.erl") if m == "xref_parser" else str(tl_src / f"{m}.erl"), tl_opts)
            for m in tl_mods
        ]
        steps.append((A("compile_batch"), tl_items))
        steps.append((A("pa"), [str(tl_ebin)]))
        self.write_app_files("tools")
        copy_tree_if_exists(tl_root / "priv", self.app_out("tools") / "priv")

        # --- runtime_tools ---
        rt_root = self.app_src("runtime_tools")
        rt_src = rt_root / "src"
        rt_ebin = self.app_ebin("runtime_tools")
        rt_opts = self.std_opts(rt_ebin, includes=[rt_root / "include", et_root / "include", rt_src])
        rt_mods = self.read_modules_from_mk(rt_src / "Makefile")
        steps.append((A("log"), "  [otp] compiling runtime_tools"))
        steps.append((A("compile_batch"), [(str(rt_src / f"{m}.erl"), rt_opts) for m in rt_mods]))
        steps.append((A("pa"), [str(rt_ebin)]))
        self.write_app_files("runtime_tools")
        copy_tree_if_exists(rt_root / "include", self.app_out("runtime_tools") / "include")

        # --- os_mon ---
        om_root = self.app_src("os_mon")
        om_src = om_root / "src"
        om_ebin = self.app_ebin("os_mon")
        om_opts = self.std_opts(om_ebin, includes=[om_root / "include", om_src])
        om_mods = self.read_modules_from_mk(om_src / "Makefile")
        steps.append((A("log"), "  [otp] compiling os_mon"))
        steps.append((A("compile_batch"), [(str(om_src / f"{m}.erl"), om_opts) for m in om_mods]))
        steps.append((A("pa"), [str(om_ebin)]))
        self.write_app_files("os_mon")

        # --- mnesia ---
        mn_root = self.app_src("mnesia")
        mn_src = mn_root / "src"
        mn_ebin = self.app_ebin("mnesia")
        mn_opts = self.std_opts(
            mn_ebin,
            includes=[mn_root / "include", mn_src],
            extra=self.sys_pre_attributes("mnesia"),
        )
        mn_mods = self.read_modules_from_mk(mn_src / "Makefile")
        steps.append((A("log"), "  [otp] compiling mnesia"))
        mn_beh = {"mnesia_backend_type", "mnesia_access"}
        steps.append((A("compile_batch"), [(str(mn_src / f"{m}.erl"), mn_opts) for m in mn_mods if m in mn_beh]))
        steps.append((A("pa"), [str(mn_ebin)]))
        steps.append((A("compile_batch"), [(str(mn_src / f"{m}.erl"), mn_opts) for m in mn_mods if m not in mn_beh]))
        self.write_app_files("mnesia")
        copy_tree_if_exists(mn_root / "include", self.app_out("mnesia") / "include")

        # --- eunit (parse_transform -> behaviours -> rest) ---
        eu_root = self.app_src("eunit")
        eu_src = eu_root / "src"
        eu_ebin = self.app_ebin("eunit")
        eu_opts = self.std_opts(eu_ebin, includes=[eu_root / "include", eu_src])
        eu_mk = read_mk_vars(eu_src / "Makefile")
        eu_pt = [s[:-4] for s in expand_mk_list(eu_mk, eu_mk.get("PARSE_TRANSFORM", "")) if s.endswith(".erl")]
        eu_beh = [s[:-4] for s in expand_mk_list(eu_mk, eu_mk.get("BEHAVIOUR_SOURCES", "")) if s.endswith(".erl")]
        eu_rest = [s[:-4] for s in expand_mk_list(eu_mk, eu_mk.get("SOURCES", "")) if s.endswith(".erl")]
        steps.append((A("log"), "  [otp] compiling eunit"))
        if eu_pt:
            steps.append((A("compile_batch"), [(str(eu_src / f"{m}.erl"), eu_opts) for m in eu_pt]))
            steps.append((A("pa"), [str(eu_ebin)]))
        if eu_beh:
            steps.append((A("compile_batch"), [(str(eu_src / f"{m}.erl"), eu_opts) for m in eu_beh]))
        steps.append((A("compile_batch"), [(str(eu_src / f"{m}.erl"), eu_opts) for m in eu_rest]))
        self.write_app_files("eunit")
        copy_tree_if_exists(eu_root / "include", self.app_out("eunit") / "include")

        # --- reltool, debugger, observer, odbc ---
        # reltool
        rl_root = self.app_src("reltool")
        rl_src = rl_root / "src"
        rl_ebin = self.app_ebin("reltool")
        rl_opts = self.std_opts(rl_ebin, includes=[lib_dir, rl_src], extra=self.sys_pre_attributes("reltool"))
        rl_mods = self.read_modules_from_mk(rl_src / "files.mk")
        steps.append((A("log"), "  [otp] compiling reltool"))
        steps.append((A("compile_batch"), [(str(rl_src / f"{m}.erl"), rl_opts) for m in rl_mods]))
        self.write_app_files("reltool")

        # debugger
        db_root = self.app_src("debugger")
        db_src = db_root / "src"
        db_ebin = self.app_ebin("debugger")
        db_opts = self.std_opts(db_ebin, includes=[lib_dir, db_src])
        db_mods = self.read_modules_from_mk(db_src / "Makefile")
        steps.append((A("log"), "  [otp] compiling debugger"))
        steps.append((A("compile_batch"), [(str(db_src / f"{m}.erl"), db_opts) for m in db_mods]))
        self.write_app_files("debugger")
        copy_tree_if_exists(db_root / "priv", self.app_out("debugger") / "priv")

        # observer
        ob_root = self.app_src("observer")
        ob_src = ob_root / "src"
        ob_ebin = self.app_ebin("observer")
        ob_opts = self.std_opts(
            ob_ebin,
            includes=[ob_root / "include", et_root / "include", lib_dir, ob_src],
        )
        ob_mods = self.read_modules_from_mk(ob_src / "Makefile")
        steps.append((A("log"), "  [otp] compiling observer"))
        ob_beh = {"cdv_detail_wx", "cdv_tab_cb_area"}
        steps.append((A("compile_batch"), [(str(ob_src / f"{m}.erl"), ob_opts) for m in ob_mods if m in ob_beh]))
        steps.append((A("pa"), [str(ob_ebin)]))
        steps.append((A("compile_batch"), [(str(ob_src / f"{m}.erl"), ob_opts) for m in ob_mods if m not in ob_beh]))
        self.write_app_files("observer")
        copy_tree_if_exists(ob_root / "include", self.app_out("observer") / "include")
        copy_tree_if_exists(ob_root / "priv", self.app_out("observer") / "priv")

        # odbc (Erlang modules)
        od_root = self.app_src("odbc")
        od_src = od_root / "src"
        od_ebin = self.app_ebin("odbc")
        od_opts = self.std_opts(
            od_ebin,
            includes=[od_root / "include", od_src],
            defines=["debug", ("SERVER_SOFTWARE", f"odbc/{self.versions['odbc']}")],
            extra=self.sys_pre_attributes("odbc"),
        )
        od_mods = self.read_modules_from_mk(od_src / "Makefile")
        steps.append((A("log"), "  [otp] compiling odbc"))
        steps.append((A("compile_batch"), [(str(od_src / f"{m}.erl"), od_opts) for m in od_mods]))
        self.write_app_files("odbc")
        copy_tree_if_exists(od_root / "include", self.app_out("odbc") / "include")

        # --- dialyzer ---
        dz_root = self.app_src("dialyzer")
        dz_src = dz_root / "src"
        dz_ebin = self.app_ebin("dialyzer")
        dz_mods = self.read_modules_from_mk(dz_src / "Makefile")
        dz_vsn_mods = {"dialyzer_cl_parse", "dialyzer_plt", "dialyzer_cplt", "dialyzer_iplt", "typer"}
        dz_opts = self.std_opts(dz_ebin, includes=[dz_src])
        dz_vsn_opts = self.std_opts(dz_ebin, includes=[dz_src], defines=[("VSN", f"v{self.versions['dialyzer']}")])
        steps.append((A("log"), "  [otp] compiling dialyzer"))
        steps.append(
            (
                A("compile_batch"),
                [
                    (str(dz_src / f"{m}.erl"), dz_vsn_opts if m in dz_vsn_mods else dz_opts)
                    for m in dz_mods
                ],
            )
        )
        self.write_app_files("dialyzer")

        # --- diameter (yecc -> compiler -> .dia dicts -> rest) ---
        dm_root = self.app_src("diameter")
        dm_src = dm_root / "src"
        dm_ebin = self.app_ebin("diameter")
        dm_gen = self.work_dir / "gen/diameter"
        dm_gen.mkdir(parents=True, exist_ok=True)
        dm_mk = read_mk_vars(dm_src / "modules.mk")
        dm_dicts = expand_mk_list(dm_mk, dm_mk["DICTS"])
        dm_rt = expand_mk_list(dm_mk, dm_mk["RT_MODULES"])
        dm_ct = expand_mk_list(dm_mk, dm_mk["CT_MODULES"])
        dm_info = expand_mk_list(dm_mk, dm_mk["INFO_MODULES"])
        dm_reg = expand_mk_list(dm_mk, dm_mk.get("REGISTERED", ""))
        dm_inc = [dm_root / "include", dm_gen, dm_src / "base", dm_src / "compiler", dm_src / "transport"]
        dm_opts = self.std_opts(
            dm_ebin, includes=dm_inc, defines=["debug"], extra=self.sys_pre_attributes("diameter")
        )
        steps.append((A("log"), "  [otp] compiling diameter"))
        steps.append(
            (
                A("yecc"),
                str(dm_src / "compiler/diameter_dict_parser.yrl"),
                str(dm_gen / "diameter_dict_parser.erl"),
                [A("deterministic")],
            )
        )
        # Build base/diameter_types, base/diameter_lib, compiler modules + diameter_dict_parser first
        dm_ct_items = [(str(dm_gen / "diameter_dict_parser.erl"), dm_opts)]
        for entry in dm_ct:
            stem = entry.split("/")[-1]
            if stem != "diameter_dict_parser":
                dm_ct_items.append((str(dm_src / f"{entry}.erl"), dm_opts))
        dm_pre_rt = ["base/diameter_types", "base/diameter_lib", "base/diameter_codec", "base/diameter_gen"]
        steps.append(
            (
                A("compile_batch"),
                [(str(dm_src / f"{e}.erl"), dm_opts) for e in dm_pre_rt] + dm_ct_items,
            )
        )
        steps.append((A("pa"), [str(dm_ebin)]))
        # Generate dicts in dependency order: base_rfc3588 & base_rfc6733 first (inherited by accounting)
        for d in dm_dicts:
            steps.append((A("diameter_codec"), str(dm_src / "dict" / f"{d}.dia"), str(dm_gen), str(dm_ebin)))
            steps.append((A("compile_seq"), [(str(dm_gen / f"diameter_gen_{d}.erl"), dm_opts)]))
        dm_pre_set = set(dm_pre_rt)
        dm_rest_items = [
            (str(dm_src / f"{e}.erl"), dm_opts) for e in dm_rt + dm_info if e not in dm_pre_set
        ]
        steps.append((A("compile_batch"), dm_rest_items))
        app_mods = [e.split("/")[-1] for e in dm_rt] + [f"diameter_gen_{d}" for d in dm_dicts]
        comp_mods = [e.split("/")[-1] for e in dm_ct]
        info_mods = [e.split("/")[-1] for e in dm_info]
        self.write_app_files(
            "diameter",
            extra_subs={
                "%MODULES%": ",".join(app_mods),
                "%COMPILER%": ",".join(comp_mods),
                "%INFO%": ",".join(info_mods),
                "%REGISTERED%": ",".join(dm_reg),
            },
        )
        copy_tree_if_exists(dm_root / "include", self.app_out("diameter") / "include")

        # --- megaco (7 subdirs, 4 .yrl, 6 .set.asn) ---
        mg_root = self.app_src("megaco")
        mg_ebin = self.app_ebin("megaco")
        mg_gen = self.work_dir / "gen/megaco"
        mg_bin_gen = mg_gen / "binary"
        mg_txt_gen = mg_gen / "text"
        mg_bin_gen.mkdir(parents=True, exist_ok=True)
        mg_txt_gen.mkdir(parents=True, exist_ok=True)
        for f in (mg_root / "src/binary").iterdir():
            if f.is_file() and f.suffix in (".asn", ".asn1config"):
                shutil.copy2(f, mg_bin_gen / f.name)
        mg_spa = self.sys_pre_attributes("megaco")
        steps.append((A("log"), "  [otp] compiling megaco (ASN.1 + yecc + 7 subdirs)"))
        # ASN.1 specs
        for vnum in (1, 2, 3):
            steps.append(
                (
                    A("asn1"),
                    str(mg_bin_gen),
                    str(mg_bin_gen / f"megaco_ber_media_gateway_control_v{vnum}.set.asn"),
                    [A("ber"), A("noobj"), A("legacy_erlang_types"), A("asn1config"), A("deterministic"), (A("outdir"), str(mg_bin_gen))],
                )
            )
            steps.append(
                (
                    A("asn1"),
                    str(mg_bin_gen),
                    str(mg_bin_gen / f"megaco_per_media_gateway_control_v{vnum}.set.asn"),
                    [A("per"), A("noobj"), A("legacy_erlang_types"), A("deterministic"), (A("outdir"), str(mg_bin_gen))],
                )
            )
        # Yecc parsers
        txt_mk = mg_root / "src/text/modules.mk"
        for yf in self.read_modules_from_mk(txt_mk, ("INTERNAL_YRL_FILES",)):
            stem = yf[:-4]
            steps.append((A("yecc"), str(mg_root / "src/text" / yf), str(mg_txt_gen / f"{stem}.erl"), [A("deterministic")]))
        # Compile engine behaviours first
        mg_inc_common = [
            mg_root / "include",
            mg_root / "src/app",
            mg_root / "src/engine",
            mg_root / "src/binary",
            mg_root / "src/text",
            mg_root / "src/tcp",
            mg_root / "src/udp",
            mg_root / "src/flex",
            mg_bin_gen,
            mg_txt_gen,
        ]
        mg_opts = self.std_opts(
            mg_ebin, includes=mg_inc_common, defines=["megaco_parser_inline"], extra=mg_spa
        )
        eng_beh = self.read_modules_from_mk(mg_root / "src/engine/modules.mk", ("BEHAVIOUR_MODULES",))
        steps.append((A("compile_batch"), [(str(mg_root / "src/engine" / f"{m}.erl"), mg_opts) for m in eng_beh]))
        steps.append((A("pa"), [str(mg_ebin)]))
        mg_items = []
        for sub in ("app", "engine", "binary", "text", "tcp", "udp", "flex"):
            sdir = mg_root / "src" / sub
            mods = self.read_modules_from_mk(sdir / "modules.mk", ("MODULES",))
            yrls = [y[:-4] for y in self.read_modules_from_mk(sdir / "modules.mk", ("INTERNAL_YRL_FILES",))]
            for m in mods + yrls:
                if sub == "engine" and m in set(eng_beh):
                    continue
                if sub == "binary" and (m.startswith("megaco_ber_media_gateway") or m.startswith("megaco_per_media_gateway")):
                    src = mg_bin_gen / f"{m}.erl"
                elif sub == "text" and m in set(yrls):
                    src = mg_txt_gen / f"{m}.erl"
                else:
                    src = sdir / f"{m}.erl"
                opts = mg_opts
                if sub == "flex":
                    opts = self.std_opts(
                        mg_ebin,
                        includes=mg_inc_common,
                        defines=[
                            "megaco_parser_inline",
                            ("ENABLE_MEGACO_FLEX_SCANNER", False),
                            ("MEGACO_REENTRANT_FLEX_SCANNER", True),
                            ("ENABLE_MEGACO_FLEX_SCANNER_LINENO", True),
                        ],
                        extra=mg_spa,
                    )
                mg_items.append((str(src), opts))
        steps.append((A("compile_batch"), mg_items))
        self.write_app_files("megaco")
        copy_tree_if_exists(mg_root / "include", self.app_out("megaco") / "include")
        copy_tree_if_exists(mg_root / "priv", self.app_out("megaco") / "priv")

        # --- erl_interface (C library headers & .app) ---
        ei_root = self.app_src("erl_interface")
        self.write_app_files("erl_interface")
        copy_tree_if_exists(ei_root / "include", self.app_out("erl_interface") / "include")

        return steps

    def configure(self, app: str, *args: str) -> dict[str, list[str]]:
        """Run lib/<app>/configure outside the source tree and return its output variables.

        OTP's Makefiles take their compiler, flags and defines from there: it knows what the
        C sources need with the compiler, the libraries and the platform at hand.
        """
        conf_dir = self.work_dir / "configure" / app
        conf_dir.mkdir(parents=True, exist_ok=True)
        proc = subprocess.run(
            [str(self.app_src(app) / "configure"), *args],
            cwd=conf_dir,
            env={**os.environ, "ERL_TOP": str(self.otp_src)},
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"lib/{app}/configure failed:\n{proc.stdout}\n{proc.stderr}")
        # The end of config.log lists every output variable as NAME='value'.
        log = (conf_dir / "config.log").read_text()
        found = re.findall(r"^(\w+)='(.*?)'$", log, re.M | re.S)
        return {name: shlex.split(value) for name, value in found}

    def shlib_flags(self, ldflags: list[str]) -> list[str]:
        """Linker flags for a library that the runtime loads.

        On macOS configure names the program that loads it, ERL_TOP/bin/<host>/beam.smp, for the
        linker to check the NIF symbols against. This build has no such file: the symbols are
        looked up when the library is loaded.
        """
        if "-bundle_loader" not in ldflags:
            return ldflags
        at = ldflags.index("-bundle_loader")
        return [*ldflags[:at], "-undefined", "dynamic_lookup", *ldflags[at + 2 :]]

    def run_cc(self, cmd: list[str], what: str, cwd: pathlib.Path | None = None) -> None:
        proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True)
        if proc.returncode != 0:
            raise RuntimeError(f"C build failed ({what}):\n{shlex.join(cmd)}\n{proc.stderr}")

    def compile_all(self, commands: dict[pathlib.Path, list[str]]) -> None:
        """Run compiler commands that end with `-c <source>` in parallel, one for each object file.

        As in OTP's Makefiles the compiler runs in the directory of the source: exceptions of
        crypto hold the file name that the compiler was given.
        """

        def compile_one(item: tuple[pathlib.Path, list[str]]) -> None:
            obj, [*cmd, source] = item
            path = pathlib.Path(source)
            self.run_cc([*cmd, path.name, "-o", str(obj)], source, cwd=path.parent)

        with ThreadPoolExecutor(max_workers=self.jobs) as pool:
            for _ in pool.map(compile_one, commands.items()):
                pass

    def build_native_libs(self, usr_include: pathlib.Path) -> None:
        print("  [otp] compiling native NIFs and port programs...")
        # Homebrew's openssl@3 is keg-only: neither the compiler nor configure finds it alone.
        ssl_args = []
        if sys.platform == "darwin":
            brew = subprocess.run(
                ["brew", "--prefix", "openssl@3"], capture_output=True, text=True, check=True
            )
            ssl_args = [f"--with-ssl={brew.stdout.strip()}"]
        crypto = self.configure("crypto", *ssl_args)
        # The DED_* flags (dynamic Erlang drivers) are the same in every configure of OTP;
        # asn1 and runtime_tools have none of their own.
        ded_cc = [*crypto["DED_CC"], *crypto["DED_CFLAGS"], f"-I{usr_include}"]
        ded_ld = [*crypto["DED_LD"], *self.shlib_flags(crypto["DED_LDFLAGS"])]

        self.build_asn1_native(ded_cc, ded_ld)
        self.build_crypto_native(crypto, ded_cc, ded_ld)
        self.build_runtime_tools_native(ded_cc, ded_ld)
        ei = self.configure("erl_interface")
        self.build_erl_interface(ei)
        self.build_os_mon_native(ei)

        self.skipped.append(("public_key/c_src", "Windows-only NIF (Makefile restricts to TARGET=win32)"))
        self.skipped.append(("odbc/c_src", "optional port program (odbcserver requires unixODBC)"))
        if self.enable_wx:
            self.build_wx_native(usr_include)
        else:
            self.skipped.append(("wx/c_src", "desktop -wx variant only (pass --wx / ARINSAL_WX=1)"))

    def build_asn1_native(self, ded_cc: list[str], ded_ld: list[str]) -> None:
        # The files and rules of lib/asn1/c_src/Makefile.
        obj = self.work_dir / "obj/asn1_erl_nif.o"
        obj.parent.mkdir(parents=True, exist_ok=True)
        lib = self.app_out("asn1") / "priv/lib/asn1rt_nif.so"
        lib.parent.mkdir(parents=True, exist_ok=True)
        src = self.app_src("asn1") / "c_src/asn1_erl_nif.c"
        self.compile_all({obj: [*ded_cc, "-O3", "-c", str(src)]})
        self.run_cc([*ded_ld, "-o", str(lib), str(obj)], lib.name)

    def build_crypto_native(
        self, conf: dict[str, list[str]], ded_cc: list[str], ded_ld: list[str]
    ) -> None:
        # The files and rules of lib/crypto/c_src/Makefile.in.
        c_src = self.app_src("crypto") / "c_src"
        obj_dir = self.work_dir / "obj/crypto"
        obj_dir.mkdir(parents=True, exist_ok=True)
        lib_dir = self.app_out("crypto") / "priv/lib"
        lib_dir.mkdir(parents=True, exist_ok=True)
        if conf["SSL_DYNAMIC_ONLY"] != ["yes"]:
            raise RuntimeError("lib/crypto/configure found no shared libcrypto")
        cflags = [
            *ded_cc,
            *conf["SSL_FLAGS"],
            *conf["DEFS"],
            "-DHAVE_DYNAMIC_CRYPTO_LIB",
            f"-DDISABLE_EVP_DH={conf['CRYPTO_DISABLE_EVP_DH'][0]}",
            f"-DDISABLE_EVP_HMAC={conf['CRYPTO_DISABLE_EVP_HMAC'][0]}",
            *conf["SSL_INCLUDE"],
        ]
        link = [
            *conf["SSL_DED_LD_RUNTIME_LIBRARY_PATH"],
            f"-L{conf['SSL_LIBDIR'][0]}",
            f"-l{conf['SSL_CRYPTO_LIBNAME'][0]}",
            *conf["SSL_EXTRA_LIBS"],
        ]
        makefile = (c_src / "Makefile.in").read_text()
        listed = re.search(r"^CRYPTO_OBJS = (.*?[^\\])\n", makefile, re.M | re.S)
        assert listed, "CRYPTO_OBJS is missing in lib/crypto/c_src/Makefile.in"
        libs = {
            "crypto": (re.findall(r"\$\(OBJDIR\)/(\w+)", listed[1]), link),
            "crypto_callback": (["crypto_callback"], []),
        }
        if conf["DISABLE_OTP_TEST_ENGINE"] == ["yes"]:
            self.skipped.append(("crypto/otp_test_engine.so", "OpenSSL without the ENGINE API"))
        else:
            libs["otp_test_engine"] = (["otp_test_engine"], link)
        commands = {}
        for stem in (stem for stems, _ in libs.values() for stem in stems):
            extra = []
            if stem in ("engine", "pkey", "otp_test_engine"):
                extra = conf["CRYPTO_NO_DEPRECATE_WARN"]
            commands[obj_dir / f"{stem}.o"] = [*cflags, *extra, "-c", str(c_src / f"{stem}.c")]
        self.compile_all(commands)
        for name, (stems, libs_flags) in libs.items():
            objs = [str(obj_dir / f"{stem}.o") for stem in stems]
            self.run_cc(
                [*ded_ld, "-o", str(lib_dir / f"{name}.so"), *objs, *libs_flags], f"{name}.so"
            )

    def build_runtime_tools_native(self, ded_cc: list[str], ded_ld: list[str]) -> None:
        # The files and rules of lib/runtime_tools/c_src/Makefile.in. It compiles against the
        # headers of the emulator; these three have what the sources use of them:
        # erts/emulator/beam/sys.h (SET_NONBLOCKING) and dtrace-wrapper.h without DTrace or LTTng.
        c_cfg_dir = self.work_dir / "c_config"
        c_cfg_dir.mkdir(parents=True, exist_ok=True)
        (c_cfg_dir / "config.h").write_text("#define HAVE_SOCKLEN_T 1\n")
        (c_cfg_dir / "sys.h").write_text(
            "#include <fcntl.h>\n"
            "#include <stdint.h>\n"
            "#include <stdio.h>\n"
            "#include <string.h>\n"
            "#ifdef WANT_NONBLOCKING\n"
            "#define SET_NONBLOCKING(fd) fcntl((fd), F_SETFL, fcntl((fd), F_GETFL, 0) | O_NONBLOCK)\n"
            "#endif\n"
        )
        (c_cfg_dir / "dtrace-wrapper.h").write_text("/* DTrace disabled */\n")
        c_src = self.app_src("runtime_tools") / "c_src"
        obj_dir = self.work_dir / "obj/runtime_tools"
        obj_dir.mkdir(parents=True, exist_ok=True)
        lib_dir = self.app_out("runtime_tools") / "priv/lib"
        lib_dir.mkdir(parents=True, exist_ok=True)
        names = ("dyntrace", "trace_file_drv", "trace_ip_drv")
        self.compile_all(
            {
                obj_dir / f"{name}.o": [
                    *ded_cc, "-DHAVE_CONFIG_H", f"-I{c_cfg_dir}", f"-I{c_src}", "-c", str(c_src / f"{name}.c"),
                ]
                for name in names
            }
        )
        for name in names:
            lib = lib_dir / f"{name}.so"
            self.run_cc([*ded_ld, "-o", str(lib), str(obj_dir / f"{name}.o")], lib.name)

    def build_erl_interface(self, conf: dict[str, list[str]]) -> None:
        """libei.a and libei_st.a, which port programs, C nodes and NIFs link (`-lei`)."""
        # The files and rules of lib/erl_interface/src/Makefile.in.
        src = self.app_src("erl_interface") / "src"
        mk = read_mk_vars(src / "Makefile.in")
        sources = [
            src / name for name in expand_mk_list(mk, mk["EISOURCES"]) if not name.startswith("erts/")
        ]
        # The Makefile copies these from the emulator into src/erts.
        beam = self.otp_src / "erts/emulator/beam"
        if not (beam / "erl_md5.c").is_file():
            raise RuntimeError(f"{beam}/erl_md5.c is missing; run ./tools/otp_sources.sh dev")
        erts = self.work_dir / "obj/erl_interface/erts"
        erts.mkdir(parents=True, exist_ok=True)
        for name in ("erl_md5.c", "erl_md5.h"):
            shutil.copy2(beam / name, erts / name)
        sources.append(erts / "erl_md5.c")

        target = conf["TARGET"][0]
        generated = self.work_dir / "configure/erl_interface/src" / target
        include = [self.app_src("erl_interface") / "include", src, generated, erts]
        include += [src / sub for sub in ("connect", "encode", "decode", "misc", "epmd")]
        cflags = [
            *conf["CC"], *conf["LIB_CFLAGS"], *conf["DEFS"], *conf["WFLAGS"], "-DEI_NO_DEPR_WARN",
            *(f"-I{path}" for path in include), "-DERL_INTERFACE",
        ]
        for name, defines in (("libei.a", conf["THR_DEFS"]), ("libei_st.a", [])):
            obj_dir = self.work_dir / "obj/erl_interface" / name
            obj_dir.mkdir(parents=True, exist_ok=True)
            objs = {obj_dir / f"{s.stem}.o": [*cflags, *defines, "-c", str(s)] for s in sources}
            self.compile_all(objs)
            for lib_dir in (self.app_out("erl_interface") / "lib", self.out_root / "usr/lib"):
                lib_dir.mkdir(parents=True, exist_ok=True)
                lib = lib_dir / name
                lib.unlink(missing_ok=True)
                self.run_cc([*conf["AR"], "rc", str(lib), *map(str, objs)], name)
                self.run_cc([*conf["RANLIB"], str(lib)], name)
        for header in (self.app_src("erl_interface") / "include").glob("*.h"):
            if header.name in ("ei.h", "ei_connect.h", "eicode.h"):
                shutil.copy2(header, self.out_root / "usr/include" / header.name)
            else:
                (self.app_out("erl_interface") / "include" / header.name).unlink(missing_ok=True)
        eidefs = self.app_out("erl_interface") / "src/eidefs.mk"
        eidefs.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(generated / "eidefs.mk", eidefs)

    def build_os_mon_native(self, conf: dict[str, list[str]]) -> None:
        # The files and rules of lib/os_mon/c_src/Makefile.in. Its programs are plain C programs;
        # on Linux and macOS they need no library beyond libc (CPU_SUP_LIBS).
        c_src = self.app_src("os_mon") / "c_src"
        bin_dir = self.app_out("os_mon") / "priv/bin"
        bin_dir.mkdir(parents=True, exist_ok=True)
        for prog in ("memsup", "cpu_sup"):
            obj = self.work_dir / f"obj/{prog}.o"
            self.compile_all({obj: [*conf["CC"], *conf["CFLAGS"], "-c", str(c_src / f"{prog}.c")]})
            self.run_cc([*conf["LD"], *conf["LDFLAGS"], "-o", str(bin_dir / prog), str(obj)], prog)

    def build_wx_native(self, usr_include: pathlib.Path) -> None:
        conf = self.configure("wx", "--with-wx=yes")
        wx_c = self.app_src("wx") / "c_src"
        wx_obj = self.work_dir / "obj/wx"
        wx_obj.mkdir(parents=True, exist_ok=True)
        wx_priv = self.app_out("wx") / "priv"
        wx_priv.mkdir(parents=True, exist_ok=True)

        # The files and rules of lib/wx/c_src/Makefile.in.
        driver = [
            "wxe_nif", "wxe_ps_init", "wxe_main", "wxe_impl",
            "wxe_helpers", "wxe_callback_impl", "wxe_return", "wxe_gl",
            *(f"gen/wxe_wrapper_{n}" for n in range(1, 9)),
            "gen/wxe_events", "gen/wxe_init", "gen/wxe_func_table",
        ]
        opengl = ["gen/gl_nif", "gen/glu_nif", "egl_impl"]
        common = [*conf["DEFS"], f"-I{usr_include}", f"-I{wx_c}", f"-I{wx_c / 'gen'}"]
        cc = [*conf["CC"], "-O2", *conf["CFLAGS"], *conf["WX_CFLAGS"], *common]
        cxx = [*conf["CXX"], "-O2", *conf["CXXFLAGS"], *conf["GLIB_CFLAGS"], *conf["WX_CXXFLAGS"], *common]
        cxx_gen = [
            *conf["CXX"], *conf["CXXNOOPTFLAGS"], *conf["GLIB_CFLAGS"], *conf["WX_CXXFLAGS"], *common,
        ]

        def compile_wx(stem: str) -> pathlib.Path:
            obj = wx_obj / f"{stem.replace('/', '_')}.o"
            src = wx_c / f"{stem}.c"
            if src.exists():
                cmd = [*cc, *(conf["OBJC_CFLAGS"] if stem == "wxe_ps_init" else [])]
            else:
                src = wx_c / f"{stem}.cpp"
                cmd = cxx_gen if stem.startswith("gen/") else cxx
            self.run_cc([*cmd, "-c", str(src), "-o", str(obj)], src.name)
            return obj

        with ThreadPoolExecutor(max_workers=self.jobs) as pool:
            driver_objs = pool.map(compile_wx, driver)
            opengl_objs = pool.map(compile_wx, opengl)
            link = [*conf["CXX"], *self.shlib_flags(conf["LDFLAGS"])]
            for name, objs, libs in (
                ("wxe_driver.so", driver_objs, [*conf["WX_LIBS"], *conf["GLIB_LIBS"], *conf["GL_LIBS"]]),
                ("erl_gl.so", opengl_objs, conf["GL_LIBS"]),
            ):
                self.run_cc([*link, *map(str, objs), *libs, "-o", str(wx_priv / name)], name)

    def build_releases(self, self_boot_root: pathlib.Path, self_boot_base: pathlib.Path) -> None:
        rel_dir = self.out_root / "releases" / self.otp_major
        rel_dir.mkdir(parents=True, exist_ok=True)
        ss = self.otp_src / "erts/start_scripts"
        subs = {
            "%SYS_VSN%": self.otp_major,
            "%ERTS_VSN%": self.erts_vsn,
            "%KERNEL_VSN%": self.versions["kernel"],
            "%STDLIB_VSN%": self.versions["stdlib"],
            "%SASL_VSN%": self.versions["sasl"],
            "%OS_MON_VSN%": self.versions["os_mon"],
            "%MNESIA_VSN%": self.versions["mnesia"],
            "%SNMP_VSN%": self.versions["snmp"],
            "%INETS_VSN%": self.versions["inets"],
        }
        for name in ("start_clean", "no_dot_erlang", "start_sasl", "start_all_example"):
            write_substituted(ss / f"{name}.rel.src", rel_dir / f"{name}.rel", subs)

        script_path = [
            str(self.app_ebin("kernel")),
            str(self.app_ebin("stdlib")),
            str(self.app_ebin("sasl")),
        ]
        steps: list[object] = [
            (A("log"), "  [otp] generating release boot scripts"),
            (A("pa"), script_path),
            (
                A("make_script"),
                str(rel_dir),
                "start_clean",
                [A("no_warn_sasl"), (A("path"), script_path)],
            ),
            (
                A("make_script"),
                str(rel_dir),
                "no_dot_erlang",
                [A("no_dot_erlang"), A("no_warn_sasl"), (A("path"), script_path)],
            ),
            (
                A("make_script"),
                str(rel_dir),
                "start_sasl",
                [(A("path"), script_path)],
            ),
            (A("create_releases"), str(self.out_root / "releases"), str(rel_dir / "start_sasl.rel")),
        ]
        self.run_manifest(
            root_dir=self_boot_root,
            boot_base=self_boot_base,
            extra_pa=[self.app_ebin(a) for a in ("kernel", "stdlib", "compiler", "sasl")],
            steps=steps,
            label="releases",
        )
        # As release_spec of erts/start_scripts/Makefile and the top Makefile do.
        shutil.copy2(rel_dir / "start_clean.boot", rel_dir / "start.boot")
        shutil.copy2(rel_dir / "start_clean.script", rel_dir / "start.script")
        shutil.copy2(self.otp_src / "sys.config", rel_dir / "sys.config")
        (rel_dir / "OTP_VERSION").write_text(f"{self.otp_version}\n")
        apps = [p.name for p in sorted((self.out_root / "lib").iterdir()) if p.is_dir()]
        (rel_dir / "installed_application_versions").write_text("".join(f"{a}\n" for a in apps))

        self.run_cc(
            [str(self.repo_tools / "install_runtime.sh"), str(self.arinsal.parent), str(self.out_root)],
            "install_runtime.sh",
        )

    def install_sources(self) -> None:
        """Copy the files besides ebin, include and priv that OTP installs with its applications.

        Programs include headers from src (`-include_lib("kernel/src/inet_dns.hrl")`), editors
        and the debugger open the source of a module, and snmpc and asn1ct import MIBs and
        ASN.1 modules.
        """
        suffixes = {".erl", ".hrl", ".yrl", ".xrl", ".asn", ".asn1", ".asn1config", ".dia", ".c", ".h"}

        def copy(src: pathlib.Path, dst: pathlib.Path) -> None:
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)

        for app in self.versions:
            out = self.app_out(app)
            if not out.is_dir():
                continue
            for sub in ("src", "asn1"):
                top = self.app_src(app) / sub
                for f in top.rglob("*"):
                    if f.is_file() and f.suffix in suffixes:
                        copy(f, out / sub / f.relative_to(top))
        gen = self.work_dir / "gen"
        for app, src_dir, pattern, sub in (
            ("asn1", "asn1", "asn1ct_*.erl", "src"),
            ("compiler", "beam_opcodes", "beam_opcodes.*rl", "src"),
            ("compiler", "compiler", "*.erl", "src"),
            ("diameter", "diameter", "*.erl", "src/gen"),
            ("diameter", "diameter", "*.hrl", "include"),
            ("edoc", "edoc", "*.erl", "src"),
            ("eldap", "eldap", "*.hrl", "ebin"),
            ("kernel", "kernel", "*.hrl", "src"),
            ("megaco", "megaco/binary", "*.[eh]rl", "src/binary"),
            ("megaco", "megaco/text", "*.erl", "src/text"),
            ("public_key", "public_key", "*.erl", "src"),
            ("snmp", "snmp", "snmpc_mib_gram.erl", "src/compile"),
            ("snmp", "snmp", "snmp_pdus_basic.erl", "src/misc"),
            ("stdlib", "stdlib", "*.erl", "src"),
            ("stdlib", "stdlib_uc/src", "*.erl", "src"),
            ("tools", "tools", "*.erl", "src"),
            ("xmerl", "xmerl", "*.erl", "src"),
        ):
            files = sorted((gen / src_dir).glob(pattern))
            if not files:
                raise RuntimeError(f"no generated {pattern} of {app} in {gen / src_dir}")
            for f in files:
                copy(f, self.app_out(app) / sub / f.name)

        for f in (self.otp_src / "erts/preloaded/src").iterdir():
            if f.suffix in (".erl", ".S"):
                copy(f, self.out_root / f"lib/erts-{self.erts_vsn}/src" / f.name)
        # os_mon and snmp install these under other names than in the source tree.
        os_mon = self.app_src("os_mon")
        for f in (os_mon / "c_src/cpu_sup.c", os_mon / "c_src/memsup.c", os_mon / "include/memsup.hrl"):
            copy(f, self.app_out("os_mon") / "src" / f.name)
        (self.app_out("os_mon") / "include/memsup.hrl").unlink()
        (self.app_out("snmp") / "src/compile").rename(self.app_out("snmp") / "src/compiler")

        snmp = self.app_src("snmp")
        mib_makefile = read_mk_vars(snmp / "mibs/Makefile.in")
        v1 = set(expand_mk_list(mib_makefile, mib_makefile["STD_v1_MIB_FILES"]))
        for f in (snmp / "mibs").iterdir():
            if f.suffix in (".mib", ".funcs"):
                copy(f, self.app_out("snmp") / "mibs" / ("v1" if f.name in v1 else "") / f.name)
        for f in (self.app_src("tools") / "emacs").iterdir():
            if f.suffix == ".el" or f.name == "README":
                copy(f, self.app_out("tools") / "emacs" / f.name)
        copy(
            self.app_src("asn1") / "c_src/asn1_erl_nif.c",
            self.app_out("asn1") / "c_src/asn1_erl_nif.c",
        )
        for f in (self.app_src("common_test") / "proper_ext").glob("*.erl"):
            copy(f, self.app_out("common_test") / "proper_ext" / f.name)

        # User programs written as escripts (snmpc.src: the rule in snmp/src/compile/Makefile).
        copy(self.app_src("diameter") / "bin/diameterc", self.app_out("diameter") / "bin/diameterc")
        copy(self.app_src("edoc") / "bin/edoc", self.app_out("edoc") / "bin/edoc")
        snmpc = self.app_out("snmp") / "bin/snmpc"
        write_substituted(snmp / "src/compile/snmpc.src", snmpc, {"%VSN%": self.versions["snmp"]})
        # What the Makefiles install with INSTALL_SCRIPT.
        for program in (
            "diameter/bin/diameterc",
            "edoc/bin/edoc",
            "edoc/priv/edoc_generate",
            "observer/priv/bin/cdv",
            "observer/priv/bin/etop",
            "snmp/bin/snmpc",
        ):
            app, rest = program.split("/", 1)
            os.chmod(self.app_out(app) / rest, 0o755)

    def build_all(self) -> None:
        print(f"build_otp.py: building OTP {self.otp_version} (ERTS {self.erts_vsn}) into {self.out_root}")
        self.work_dir.mkdir(parents=True, exist_ok=True)
        self.out_root.mkdir(parents=True, exist_ok=True)

        usr_include = populate_headers(self.otp_src, self.out_root, self.erts_vsn, self.cc)
        beam_opcodes_gen = self.work_dir / "gen/beam_opcodes"
        generate_beam_opcodes(self.otp_src / "lib/compiler/src/genop.tab", beam_opcodes_gen)
        kernel_gen = self.work_dir / "gen/kernel"
        generate_inet_dns_record_adts(self.otp_src, kernel_gen / "inet_dns_record_adts.hrl")

        broot, bboot = self.setup_bootstrap_root()
        print("  [otp] generating stdlib unicode_util.erl via arinsal")
        unicode_util_erl = self.generate_unicode_util(broot, bboot)

        # Stage 1: compile core apps with bootstrap compiler
        print("  [otp] Stage 1: bootstrapping core apps (parsetools, compiler, stdlib, kernel, sasl)")
        stage1_dir = self.work_dir / "stage1"
        stage1_steps = self.build_core_steps(
            unicode_util_erl, beam_opcodes_gen, kernel_gen, out_prefix=stage1_dir
        )
        self.run_manifest(
            root_dir=broot,
            boot_base=bboot,
            extra_pa=[broot / "lib/compiler/ebin"],
            steps=stage1_steps,
            label="stage1_bootstrap",
        )

        # Copy all apps' static include/ trees ahead of time so -include_lib(...) resolves.
        for app_name in self.versions:
            copy_tree_if_exists(self.app_src(app_name) / "include", self.app_out(app_name) / "include")

        # Stage 2: compile core apps + erts preloaded using our freshly compiled OTP compiler
        print(f"  [otp] Stage 2: compiling core apps + erts preloaded with OTP {self.otp_version} compiler")
        s1_pa = [stage1_dir / a / "ebin" for a in ("compiler", "stdlib", "kernel", "parsetools", "sasl")]
        stage2_steps = (
            self.build_core_steps(unicode_util_erl, beam_opcodes_gen, kernel_gen, out_prefix=None)
            + self.build_erts_preloaded_steps()
        )
        self.run_manifest(
            root_dir=broot,
            boot_base=bboot,
            extra_pa=s1_pa,
            steps=stage2_steps,
            label="stage2_core",
        )

        # Generate asn1ct_rtt.erl and asn1ct_eval_ext.erl (prepare_templates calls halt(0)).
        print("  [otp] generating asn1 runtime templates via arinsal")
        self.generate_asn1_templates(broot, bboot)

        # Stage 3: compile all remaining OTP applications using Stage 2 OTP core
        print("  [otp] Stage 3: compiling remaining OTP applications")
        # Put all out_root/lib/<app>-<vsn>/ebin directories on the code path and temporarily
        # symlink src/ so -include_lib("<app>/src/...") and -include_lib("<app>/include/...")
        # resolve identically to OTP's source tree during compilation.
        temp_src_links: list[pathlib.Path] = []
        for app_name in self.versions:
            self.app_ebin(app_name)
            src_src = self.app_src(app_name) / "src"
            src_dst = self.app_out(app_name) / "src"
            if src_src.is_dir() and not src_dst.exists():
                os.symlink(src_src, src_dst)
                temp_src_links.append(src_dst)
        s2_pa = [self.app_ebin(a) for a in ("compiler", "stdlib", "kernel", "parsetools", "sasl")] + [
            self.app_ebin(a)
            for a in sorted(self.versions)
            if a not in ("compiler", "stdlib", "kernel", "parsetools", "sasl")
        ]
        stage3_steps = self.build_remaining_apps_steps()
        try:
            self.run_manifest(
                root_dir=broot,
                boot_base=bboot,
                extra_pa=s2_pa,
                steps=stage3_steps,
                label="stage3_apps",
            )
        finally:
            for link in temp_src_links:
                if link.is_symlink():
                    link.unlink()

        # Copy PKCS-FRAME.hrl generated by public_key asn1 into public_key/include
        pk_hrl = self.work_dir / "gen/public_key/PKCS-FRAME.hrl"
        if pk_hrl.is_file():
            shutil.copy2(pk_hrl, self.app_out("public_key") / "include/PKCS-FRAME.hrl")

        # Stage 4: native NIFs & port programs
        self.build_native_libs(usr_include)

        # Stage 5: sources, release files, runtime
        self.install_sources()
        self.build_releases(broot, bboot)

        beam_count = sum(1 for _ in (self.out_root / "lib").rglob("*.beam"))
        print(f"build_otp.py: complete — {beam_count} .beam files built under {self.out_root}")
        if self.skipped:
            print("build_otp.py: explicitly skipped components:")
            for name, reason in self.skipped:
                print(f"  - {name}: {reason}")

    def compare_with_ref(self, ref_otp_root: pathlib.Path) -> None:
        print(f"\nComparing {self.out_root / 'lib'} against {ref_otp_root / 'lib'}:")
        boot_base = self.out_root / "releases" / self.otp_major / "no_dot_erlang"
        self.run_arinsal(
            root_dir=self.out_root,
            boot_base=boot_base,
            extra_pa=[self.work_dir / "driver_ebin"],
            args=[
                "-s",
                "otp_compile",
                "compare",
                str(self.out_root / "lib"),
                str(ref_otp_root / "lib"),
            ],
        )


def main() -> int:
    parser = argparse.ArgumentParser(description="Self-build OTP libraries using Arinsal.")
    parser.add_argument("--otp-src", type=pathlib.Path, required=True, help="Path to third_party/otp")
    parser.add_argument("--out", type=pathlib.Path, required=True, help="Output OTP root directory")
    parser.add_argument("--work", type=pathlib.Path, required=True, help="Temporary build work directory")
    parser.add_argument("--arinsal", type=pathlib.Path, required=True, help="Path to built arinsal binary; the other programs of the runtime are beside it")
    parser.add_argument("--erl-child-setup", type=pathlib.Path, required=True, help="Path to erl_child_setup")
    parser.add_argument("--wx", action="store_true", help="Also build wx C++ NIFs (requires wx-config)")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4, help="Parallel C compile jobs")
    parser.add_argument("--compare", type=pathlib.Path, help="Optional reference OTP root to compare .beam files against")
    args = parser.parse_args()

    builder = OtpBuilder(
        otp_src=args.otp_src,
        out_root=args.out,
        work_dir=args.work,
        arinsal_bin=args.arinsal,
        erl_child_setup=args.erl_child_setup,
        enable_wx=args.wx,
        jobs=args.jobs,
    )
    builder.build_all()
    if args.compare:
        builder.compare_with_ref(args.compare.resolve())
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
