#!/usr/bin/env python3
"""Write the license notices that have to accompany the prebuilt `vv` binary.

Usage: contrib/third-party-licenses.py OUTPUT.txt

Covers the crates linked into a Linux x86_64 build with `--features bundled`, the Rust
standard library, and the embedded libpdfium. Stops with an error rather than leaving out
a crate whose license text it cannot find. Needs network access once, to fetch the pdfium
archive whose `licenses/` directory describes the library that gets embedded.
"""

import hashlib
import html
import io
import json
import re
import subprocess
import sys
import tarfile
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
TARGET = "x86_64-unknown-linux-gnu"
LICENSE_FILE = re.compile(r"(?i)^(un)?(licen[cs]e|copying|copyright|notice)")
# What libstd is built from on Linux, as listed in the toolchain's COPYRIGHT-library.html.
STD_CRATES = {"cfg-if", "gimli", "hashbrown", "libc", "memchr", "rustc-demangle"}
# Also in libstd but absent from that file; all of them offer Apache-2.0.
STD_CRATES_UNLISTED = ("addr2line", "adler2", "miniz_oxide", "object")
PDFIUM_URL = (
    "https://github.com/bblanchon/pdfium-binaries/releases/download/"
    "chromium/{}/pdfium-linux-x64.tgz"
)
RULE = "=" * 80


def run(*cmd):
    return subprocess.check_output(cmd, text=True, cwd=REPO)


def linked_crates():
    """Registry crates reachable from `vecview` through normal dependencies."""
    meta = json.loads(run(
        "cargo", "metadata", "--locked", "--format-version", "1",
        "--features", "vecview/bundled", "--filter-platform", TARGET,
    ))
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    todo = [i for i, p in packages.items() if p["name"] == "vecview"]
    seen = set()
    while todo:
        current = todo.pop()
        if current in seen:
            continue
        seen.add(current)
        todo += [
            d["pkg"] for d in nodes[current]["deps"]
            if any(k["kind"] is None for k in d["dep_kinds"])
        ]
    found = [packages[i] for i in seen if packages[i]["source"]]
    return sorted(found, key=lambda p: (p["name"], p["version"]))


def license_files(directory):
    for path in sorted(directory.iterdir()):
        if path.is_file() and LICENSE_FILE.match(path.name):
            yield path
        elif path.is_dir() and path.name.lower() in ("licenses", "license"):
            yield from sorted(p for p in path.iterdir() if p.is_file())


def main(output):
    texts = {}  # normalized hash -> (text, [users])

    def add(text, user):
        text = text.replace("\r\n", "\n").strip("\n")
        key = hashlib.sha256(" ".join(text.split()).encode()).hexdigest()
        users = texts.setdefault(key, (text, []))[1]
        if user not in users:
            users.append(user)

    crates = linked_crates()
    roots = {p["name"]: Path(p["manifest_path"]).parent for p in crates}
    standard = {
        "Apache-2.0": (REPO / "LICENSE").read_text(),
        "MPL-2.0": (roots["cssparser"] / "LICENSE").read_text(),
        "CC0-1.0": (REPO / "contrib/licenses/CC0-1.0.txt").read_text(),
    }

    for p in crates:
        user = f"{p['name']} {p['version']}"
        files = list(license_files(Path(p["manifest_path"]).parent))
        for f in files:
            add(f.read_text(errors="replace"), user)
        own = REPO / "contrib/licenses" / f"{p['name']}.txt"
        if files:
            continue
        if own.exists():  # the crate leaves it out; copied from its repository
            add(own.read_text(), user)
            continue
        offered = re.split(r"\s+OR\s+|/", p["license"] or "")
        chosen = next((s for s in standard if s in offered), None)
        if chosen is None:
            sys.exit(f"error: no license text for {user} ({p['license']}, {p['repository']})")
        add(standard[chosen], user)

    # Data files that carry their own terms inside a crate.
    glyphs = (roots["read-fonts"] / "data/glyphlist.txt").read_text()
    notice = [l.lstrip("# ") for l in glyphs.split("# ---", 2)[1].splitlines()[1:]]
    add("\n".join(notice), "Adobe Glyph List (in read-fonts)")
    add(standard["MPL-2.0"], "Mozilla Bullet font and default style sheet (in blitz-dom)")

    # The Rust standard library.
    doc = Path(run("rustc", "--print", "sysroot").strip()) / "share/doc/rust"
    sections = re.split(r"<h3>\S+ ", (doc / "COPYRIGHT-library.html").read_text())[1:]
    missing = set(STD_CRATES)
    for section in sections:
        name, version = re.match(r"(.+?)-(\d[^<]*)</h3>", section).groups()
        if name not in STD_CRATES:
            continue
        missing.discard(name)
        for pre in re.findall(r"<pre>(.*?)</pre>", section, re.S):
            add(html.unescape(pre), f"{name} {version} (Rust standard library)")
    if missing:
        sys.exit(f"error: not in COPYRIGHT-library.html: {', '.join(sorted(missing))}")
    std = "Rust standard library, Copyright The Rust Project Developers"
    for name in ("MIT", "Unicode-3.0", "LLVM-exception"):
        add((doc / f"licenses/{name}.txt").read_text(), std)
    add(standard["Apache-2.0"], std)
    for name in STD_CRATES_UNLISTED:
        add(standard["Apache-2.0"], f"{name} (Rust standard library)")

    # libpdfium, and the libraries built into it.
    build = re.search(r"pdfium-(\d+)", next(
        p["version"] for p in crates if p["name"] == "pdfium-bundled")).group(1)
    with urllib.request.urlopen(PDFIUM_URL.format(build)) as response:
        archive = tarfile.open(fileobj=io.BytesIO(response.read()))
    pdfium = []
    for member in archive.getmembers():
        if member.isfile() and (member.name == "LICENSE" or member.name.startswith("licenses/")):
            name = ("pdfium-binaries" if member.name == "LICENSE"
                    else Path(member.name).name.removesuffix(".txt"))
            pdfium.append(name)
            add(archive.extractfile(member).read().decode(errors="replace"), f"{name} (libpdfium)")
    if "pdfium" not in pdfium:
        sys.exit("error: the pdfium archive has no licenses/pdfium.txt")

    mpl = [p for p in crates if p["license"] == "MPL-2.0"]
    lines = [
        "vecview is licensed under the Apache License 2.0 (the first text below is a copy).",
        "Copyright 2026 barewalker. https://github.com/barewalker/vecview",
        "",
        "The prebuilt vv binary also contains the software listed here, under the licenses",
        "that follow the list. Where a package offers a choice of licenses, the Apache",
        "License 2.0 or the MIT license applies if it is among them.",
        "",
        f"libpdfium is the unmodified build chromium/{build} from",
        "https://github.com/bblanchon/pdfium-binaries and contains: " + ", ".join(sorted(pdfium)),
        "This software is based in part on the work of the Independent JPEG Group.",
        "Portions of this software are copyright The FreeType Project (www.freetype.org).",
        "",
        "The packages below are under the Mozilla Public License 2.0 and are used unmodified.",
        "Their source code is available at these addresses:",
        *(f"  {p['name']} {p['version']}: https://crates.io/api/v1/crates/"
          f"{p['name']}/{p['version']}/download" for p in mpl),
        "The Mozilla Bullet font and the default style sheet, also MPL 2.0, are in the",
        "blitz-dom package, available at the same kind of address.",
        "",
        "Packages:",
        *(f"  {p['name']} {p['version']} ({p['license'] or 'see text'})" for p in crates),
        "",
    ]
    apache = " ".join(standard["Apache-2.0"].strip("\n").split())
    ordered = sorted(
        texts.values(), key=lambda t: (" ".join(t[0].split()) != apache, -len(t[1]), t[1]))
    for text, users in ordered:
        lines += [RULE, "Applies to: " + ", ".join(users), RULE, "", text, ""]
    Path(output).write_text("\n".join(lines))
    print(f"{len(crates)} packages, {len(texts)} license texts -> {output}")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
