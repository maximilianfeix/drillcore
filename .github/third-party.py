"""Collects the licences of everything in the binary: third-party.py TARGET DIRECTORY"""

import json
import re
import shutil
import subprocess
import sys
from pathlib import Path


def run(*command):
    return subprocess.run(command, check=True, capture_output=True, encoding="utf-8").stdout


target, out = sys.argv[1], Path(sys.argv[2])
out.mkdir(parents=True)
LICENCE = re.compile(r"(licen[cs]e|unlicense|copying|copyright|notice)", re.IGNORECASE)
# Crates without a licence file, and the crate of the same project that has it.
ELSEWHERE = {"mimalloc": "libmimalloc-sys"}

# Procedural macros are not in the binary, but they are listed too.
tree = run("cargo", "tree", "--locked", "--target", target, "-e", "normal", "--prefix", "none", "-f", "{p}")
used = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version", "1"))
found = 0
with open(out / "crates.txt", "w", encoding="utf-8", newline="\n") as file:
    for package in sorted(metadata["packages"], key=lambda p: (p["name"], p["version"])):
        if (package["name"], "v" + package["version"]) not in used or package["source"] is None:
            continue
        found += 1
        directory = Path(package["manifest_path"]).parent
        file.write(f"{'=' * 80}\n{package['name']} {package['version']}\n{package['license']}\n")
        file.write(f"{package['repository'] or ''}\nAuthors: {', '.join(package['authors']) or 'not named'}\n")
        texts = 0
        # Some crates have the licences of other code in them, such as that of mimalloc.
        for path in sorted(p for p in directory.rglob("*") if p.is_file() and LICENCE.match(p.name)):
            if path.suffix == ".rs":
                continue
            text = path.read_text(encoding="utf-8", errors="replace").strip()
            file.write(f"\n--- {path.relative_to(directory).as_posix()}\n\n{text}\n")
            texts += 1
        if texts == 0 and package["name"] in ELSEWHERE:
            file.write(f"\nThe licence text is that of {ELSEWHERE[package['name']]}.\n")
        elif texts == 0:
            sys.exit(f"{package['name']} {package['version']} has no licence file")
        file.write("\n")
if found != len(used) - 1:
    sys.exit(f"{found} crates found, but {len(used) - 1} are used")

sysroot = Path(run("rustc", "--print", "sysroot").strip())
shutil.copy(sysroot / "share/doc/rust/COPYRIGHT-library.html", out / "rust-library.html")
if target.endswith("-musl"):
    # From the package musl-dev, which musl-tools needs. Rust brings its own copy of the same project.
    shutil.copy("/usr/share/doc/musl-dev/copyright", out / "musl.txt")
