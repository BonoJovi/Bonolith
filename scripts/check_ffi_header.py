#!/usr/bin/env python3
"""Check that the C header the Fcitx5 addon compiles against matches the Rust FFI.

Every `extern "C" fn` exported from src/ffi.rs must be declared in
fcitx5/bonolith_ffi.h with the same number of parameters, and the header must
not declare functions that Rust no longer exports. A mismatch compiles on both
sides and only fails when the addon is linked or, worse, called at runtime.

Usage: python3 scripts/check_ffi_header.py   (from anywhere in the repository)
Exit status 1 when they differ.
"""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
RUST_FILE = ROOT / "src/ffi.rs"
HEADER_FILE = ROOT / "fcitx5/bonolith_ffi.h"


def strip_comments(text):
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    return re.sub(r"//[^\n]*", "", text)


def count_params(params):
    params = params.strip()
    if params in ("", "void"):
        return 0
    return len([p for p in params.split(",") if p.strip()])


def rust_exports():
    text = strip_comments(RUST_FILE.read_text(encoding="utf-8"))
    pattern = r'extern\s+"C"\s+fn\s+(\w+)\s*\(([^)]*)\)'
    return {name: count_params(params) for name, params in re.findall(pattern, text)}


def header_declarations():
    text = strip_comments(HEADER_FILE.read_text(encoding="utf-8"))
    pattern = r"\b(bonolith_\w+)\s*\(([^)]*)\)\s*;"
    return {name: count_params(params) for name, params in re.findall(pattern, text)}


def main():
    rust = rust_exports()
    header = header_declarations()
    problems = []
    for name in sorted(rust.keys() - header.keys()):
        problems.append(f"{name}: exported by src/ffi.rs but not declared in fcitx5/bonolith_ffi.h")
    for name in sorted(header.keys() - rust.keys()):
        problems.append(f"{name}: declared in fcitx5/bonolith_ffi.h but not exported by src/ffi.rs")
    for name in sorted(rust.keys() & header.keys()):
        if rust[name] != header[name]:
            problems.append(f"{name}: {rust[name]} parameter(s) in src/ffi.rs, {header[name]} in fcitx5/bonolith_ffi.h")
    if not rust:
        problems.append("no extern \"C\" functions found in src/ffi.rs; the pattern in this script needs updating")
    if problems:
        print("\n".join(problems))
        return 1
    print(f"OK: {len(rust)} FFI functions match between src/ffi.rs and fcitx5/bonolith_ffi.h.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
