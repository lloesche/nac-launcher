#!/usr/bin/env python3
"""Writes the licence texts and copyright notices of the Rust crates linked into one or more
workspace programs.

    release/app-licenses.py <target>:<package> [<target>:<package> ...]

Each crate's licence/notice files come from cargo's local crate source; a crate without one gets
the standard text of Apache-2.0 or MIT from the installed Rust toolchain, or that of MPL-2.0 from
`LICENSES/`. A crate with an unknown licence or an unrecognised embedded font is an error.
"""

import json
import re
import shutil
import subprocess
import sys
from html import unescape
from pathlib import Path

LICENCE_FILE = re.compile(
    r"^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE|COPYRIGHT)([.-].*)?$", re.IGNORECASE
)
UNUSED = {"tests", "examples", "benches", "assets"}


def run(*cmd):
    res = subprocess.run(cmd, check=True, stdout=subprocess.PIPE, text=True, encoding="utf-8")
    return res.stdout


RUST_DOCS = Path(run("rustc", "--print", "sysroot").strip()) / "share/doc/rust"
# The licences that a crate without a text of its own may have, by preference.
STANDARD_TEXTS = {
    "Apache-2.0": RUST_DOCS / "licenses/Apache-2.0.txt",
    "MIT": RUST_DOCS / "licenses/MIT.txt",
    "MPL-2.0": Path(__file__).resolve().parent.parent / "LICENSES/MPL-2.0.txt",
}


def section(title, *parts):
    bar = "=" * len(title)
    print(f"{title}\n{bar}\n")
    for part in parts:
        text = part.strip()
        if text:
            print(text)
            print()


def crates_for(specs):
    """Returns deduplicated third-party crates linked into the given (target, package) pairs."""
    by_key = {}
    targets = set()
    for spec in specs:
        if ":" not in spec:
            raise SystemExit(f"app-licenses.py: expected <target>:<package>, got {spec!r}")
        target, pkg = spec.split(":", 1)
        targets.add(target)
        tree = run(
            "cargo",
            "tree",
            "--locked",
            "-p",
            pkg,
            "--target",
            target,
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}",
        )
        used = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
        data = json.loads(
            run(
                "cargo",
                "metadata",
                "--locked",
                "--format-version=1",
                "--filter-platform",
                target,
            )
        )
        packages = [p for p in data["packages"] if (p["name"], "v" + p["version"]) in used]
        if len(packages) != len(used):
            raise SystemExit(
                f"app-licenses.py: cargo tree and cargo metadata disagree for {pkg} ({target})"
            )
        for p in packages:
            if p["source"] is None:
                continue
            by_key[(p["name"], p["version"])] = p
    return sorted(by_key.values(), key=lambda p: (p["name"], p["version"])), sorted(targets)


def files_of(folder, wanted):
    return sorted(
        f
        for f in folder.rglob("*")
        if f.is_file() and wanted(f) and not UNUSED & set(f.relative_to(folder).parts)
    )


def read(file):
    return file.read_text(encoding="utf-8", errors="replace")


def standard_text(package):
    """The licence of a crate that ships no licence file of its own."""
    lic = package.get("license") or ""
    offered = set(re.split(r"[\s/()]+", lic))
    for licence, file in STANDARD_TEXTS.items():
        if licence in offered:
            break
    else:
        raise SystemExit(
            f"app-licenses.py: {package['name']} has no licence text ({lic or 'none'})"
        )
    text = read(file)
    if licence == "MIT":
        holders = ", ".join(package["authors"]) or f"the authors of {package['name']}"
        text = re.sub(
            r"^Copyright \(c\).*$", lambda _: f"Copyright (c) {holders}", text, flags=re.MULTILINE
        )
        if holders not in text:
            raise SystemExit("app-licenses.py: Rust's text of the MIT licence has changed")
    return f"The crate has no licence text with it. This is the standard text of {licence}.\n\n{text}"


def check_fonts(package, folder):
    fonts = files_of(folder, lambda f: f.suffix.lower() in (".ttf", ".otf"))
    if fonts:
        names = ", ".join(f.name for f in fonts)
        raise SystemExit(
            f"app-licenses.py: {package['name']} embeds fonts ({names}) whose licence isn't listed"
        )


def source_line(package):
    src = package["source"]
    name, version = package["name"], package["version"]
    if src == "registry+https://github.com/rust-lang/crates.io-index":
        return f"Source: https://static.crates.io/crates/{name}/{name}-{version}.crate"
    return f"Source: {src}"


def main(specs):
    if not specs:
        raise SystemExit(
            "usage: release/app-licenses.py <target>:<package> [<target>:<package> ...]"
        )
    packages, targets = crates_for(specs)
    for package in packages:
        folder = Path(package["manifest_path"]).parent
        check_fonts(package, folder)
        texts = [
            read(f)
            for f in files_of(folder, lambda f: LICENCE_FILE.match(f.name) and f.suffix != ".rs")
        ]
        name, version = package["name"], package["version"]
        lic = package.get("license") or "see licence text"
        section(
            f"{name} {version} ({lic})",
            source_line(package),
            *(texts or [standard_text(package)]),
        )

    text = re.sub(r"<[^>]+>", "", read(RUST_DOCS / "COPYRIGHT-library.html"))
    section("Rust's standard library", re.sub(r"\n\s*\n+", "\n\n", unescape(text)))

    if any("-musl" in t for t in targets):
        musl_copyright = Path("data/zig/zig/lib/libc/musl/COPYRIGHT")
        if not musl_copyright.is_file():
            raise SystemExit(
                f"app-licenses.py: missing {musl_copyright} (run `make zig` first)"
            )
        section("musl libc", read(musl_copyright))

    if any(t.endswith("-windows-gnu") for t in targets):
        gcc = shutil.which("gcc")
        if not gcc:
            raise SystemExit("app-licenses.py: gcc not found in PATH for mingw-w64 licences")
        licences = Path(gcc).parent.parent / "share/licenses"
        section("mingw-w64's C runtime", read(licences / "crt/COPYING.MinGW-w64-runtime.txt"))
        section("mingw-w64's winpthreads", read(licences / "libwinpthread/COPYING"))


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    main(sys.argv[1:])
