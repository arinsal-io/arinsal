#!/usr/bin/env python3
"""Fail when a Rust-to-Rust link-time symbol is not signature-checked.

A crate declares a symbol in an `extern "Rust"` or `extern "C"` block and a Rust crate defines
it with `#[unsafe(no_mangle)]` / `#[unsafe(export_name = "..")]`. The linker binds them by
name only, so, as C does with one header prototype for caller and definer, each pair names one
type alias:

  alias:            pub type XFn = [unsafe] [extern "C"] fn(..) -> ..;
  declaring crate:  const _: XFn = x_decl;
  defining crate:   const _: arinsal_<crate>::..::XFn = x_def;

Every `extern "Rust"` declaration is in scope (a Rust crate must define it). An `extern "C"`
declaration is in scope when a Rust crate defines its symbol; the others link C code.
Errors: a declaration or definition without its check, a declared `extern "Rust"` symbol with
no definition, and a declaration or definition whose `unsafe`-ness differs from the alias
(the compiler accepts a safe fn where an unsafe fn type is expected). Exit 1 on any.
"""

import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "crates"
sys.path.insert(0, str(ROOT / "tools" / "unsafe_census"))
from census import mask_non_code  # noqa: E402


def matching(code, open_pos, left, right):
    depth = 0
    for i in range(open_pos, len(code)):
        if code[i] == left:
            depth += 1
        elif code[i] == right:
            depth -= 1
            if depth == 0:
                return i
    return len(code)


PACKAGES = {}


def package_of(path):
    crate_dir = CRATES / path.relative_to(CRATES).parts[0]
    if crate_dir not in PACKAGES:
        with open(crate_dir / "Cargo.toml", "rb") as f:
            PACKAGES[crate_dir] = tomllib.load(f)["package"]["name"].replace("-", "_")
    return PACKAGES[crate_dir]


def code_at(source, masked, pattern):
    """Matches of `pattern` in `source` that start in code (not in a comment or literal)."""
    return (m for m in re.finditer(pattern, source) if masked[m.start()] != " ")


CHECK = re.compile(r"const\s+_\s*:\s*([^=;]*?)\s*=\s*([^;]*);", re.S)
ITEM = re.compile(
    r"(?:\A|(?<=[;}]))\s*((?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?(safe\s+|unsafe\s+)?"
    r"(fn|static)\s+(?:mut\s+)?(\w+)"
)
DEF = re.compile(
    r'#\[unsafe\((no_mangle|export_name\s*=\s*"(\w+)")\)\]\s*(?:#\[[^\]]*\]\s*)*'
    r'(?:pub(?:\([^)]*\))?\s+)?(unsafe\s+)?(?:extern\s+"(?:C|Rust)"\s+)?(fn|static)\s+(?:mut\s+)?(\w+)'
)


def main():
    files = {}
    for path in sorted(CRATES.glob("*/src/**/*.rs")):
        source = path.read_text()
        masked = mask_non_code(source)
        # Line comments blanked, literals kept: `extern "C"` and `link_name = ".."` stay readable.
        code = re.sub(r"//[^\n]*", lambda m: " " * len(m.group()), source)
        files[path] = (source, masked, code)

    # Aliases: name -> [(crate, path, unsafe, abi_c)].
    aliases = {}
    for path, (source, masked, code) in files.items():
        for m in code_at(code, masked, r"\bpub\s+type\s+(\w+)\s*(?:<[^=]*>)?\s*=\s*([^;]*);"):
            rhs = m.group(2).strip()
            aliases.setdefault(m.group(1), []).append(
                (package_of(path), path, rhs.startswith("unsafe"), 'extern "C"' in rhs)
            )

    def checks(path):
        source, masked, code = files[path]
        return [(m.group(1), m.group(2)) for m in code_at(code, masked, CHECK)]

    def resolve(ty, crate):
        """The alias a check type names: its last registered identifier, in the crate its
        path names (`arinsal_x::..`) or else the checking crate."""
        named = re.search(r"\b(arinsal_\w+)::", ty)
        for name in reversed(re.findall(r"\b[A-Z]\w*\b", ty)):
            for entry in aliases.get(name, []):
                if entry[0] == (named.group(1) if named else crate):
                    return name, entry
        return None

    errors = []
    decls = []  # (symbol, abi, ident, kind, safe, path)
    for path, (source, masked, code) in files.items():
        for m in code_at(code, masked, r'extern\s+"(Rust|C)"\s*\{'):
            body_end = matching(code, m.end() - 1, "{", "}")
            body = code[m.end() : body_end]
            for item in ITEM.finditer(body):
                attrs, qual, kind, ident = item.groups()
                link = re.search(r'link_name\s*=\s*"(\w+)"', attrs)
                safe = (qual or "").strip() == "safe"
                decls.append((link.group(1) if link else ident, m.group(1), ident, kind, safe, path))

    defs = {}  # symbol -> [(ident, kind, unsafe, path)]
    for path, (source, masked, code) in files.items():
        for m in code_at(code, masked, DEF):
            _, export, unsafe, kind, ident = m.groups()
            defs.setdefault(export or ident, []).append((ident, kind, bool(unsafe), path))

    in_scope = [d for d in decls if d[1] == "Rust" or d[0] in defs]
    by_symbol = {}  # symbol -> {alias name: entry}
    for symbol, abi, ident, kind, safe, path in in_scope:
        rel = path.relative_to(ROOT)
        crate = package_of(path)
        found = None
        for ty, rhs in checks(path):
            if re.search(rf"\b{re.escape(ident)}\b", rhs):
                found = resolve(ty, crate)
                if found:
                    break
        if found is None:
            errors.append(f"{rel}: declaration of `{symbol}` has no `const _: <pub type alias> = {ident};`")
            continue
        name, (alias_crate, _, unsafe, abi_c) = found
        if kind == "fn" and unsafe == safe:
            errors.append(
                f"{rel}: `{symbol}` is declared {'safe' if safe else 'unsafe'} but its alias {name} is "
                f"{'unsafe' if unsafe else 'safe'}"
            )
        if kind == "fn" and abi_c != (abi == "C"):
            errors.append(f'{rel}: `{symbol}` is declared extern "{abi}" but its alias {name} is not')
        by_symbol.setdefault(symbol, {})[name] = found[1]
        if not defs.get(symbol):
            errors.append(f"{rel}: `{symbol}` is declared but no crate defines it")

    all_checks = [(p, ty, rhs) for p in files for ty, rhs in checks(p)]
    pairs = 0
    for symbol, named in sorted(by_symbol.items()):
        for ident, kind, def_unsafe, path in defs.get(symbol, []):
            crate = package_of(path)
            rel = path.relative_to(ROOT)
            for name, (alias_crate, _, unsafe, _) in named.items():
                checked = False
                for p, ty, rhs in all_checks:
                    if p == path:
                        hit = re.search(rf"\b{re.escape(ident)}\b", rhs)
                    else:
                        hit = re.search(rf"\b{crate}::(?:\w+::)*{re.escape(ident)}\b", rhs)
                    if hit and resolve(ty, package_of(p)) and resolve(ty, package_of(p))[0] == name:
                        checked = True
                        break
                if not checked:
                    where = name if crate == alias_crate else f"{alias_crate}::..::{name}"
                    errors.append(f"{rel}: definition of `{symbol}` has no `const _: {where} = {ident};`")
                    continue
                pairs += 1
                if kind == "fn" and def_unsafe != unsafe:
                    errors.append(
                        f"{rel}: `{symbol}` is defined {'unsafe' if def_unsafe else 'safe'} but its "
                        f"declared type {name} is {'unsafe' if unsafe else 'safe'}"
                    )

    for e in errors:
        print(e)
    rust = sum(1 for d in in_scope if d[1] == "Rust")
    print(
        f"extern_sigcheck: {rust} extern \"Rust\" + {len(in_scope) - rust} extern \"C\" declarations, "
        f"{pairs} checked definitions, {len(errors)} errors"
    )
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
