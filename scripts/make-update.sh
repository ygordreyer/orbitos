#!/bin/sh
# make-update.sh os DIST VERSION [OUTPUT] | emulator CORE_libretro.so VERSION [OUTPUT]
set -eu
here=$(CDPATH='' cd "$(dirname "$0")" && pwd)
installer=$here/../static/.allium/scripts/orbitos-update.sh
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
output=${4:-orbitos-update.zip}
python3 - "$1" "$2" "$3" "$scratch/package.zip" "$installer" <<'PY'
import hashlib
import pathlib
import re
import subprocess
import sys
import zipfile

kind, source, version, dest, installer = sys.argv[1:]
source = pathlib.Path(source)
version = version.removeprefix("v")
if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[a-zA-Z0-9.-]+)?(?:\+[a-zA-Z0-9.-]+)?", version):
    sys.exit("Supply a semantic version")
if kind == "os" and source.is_dir():
    name = "orbitos"
    files = {}
    for path in sorted(source.rglob("*")):
        rel = path.relative_to(source).as_posix()
        if path.is_symlink():
            sys.exit(f"Symlink in build: {rel}")
        if path.is_file() and subprocess.run(["sh", installer, "allowed", kind, name, rel]).returncode == 0:
            files[rel] = path
    if not files:
        sys.exit("No OrbitOS files in build")
    files[".allium/version.txt"] = (version + "\n").encode()
elif kind == "emulator" and source.is_file() and source.name.endswith("_libretro.so"):
    name = source.name.removesuffix("_libretro.so")
    files = {"RetroArch/.retroarch/cores/" + source.name: source}
else:
    sys.exit("Expected os DIST VERSION or emulator CORE_libretro.so VERSION")

with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED) as archive:
    manifest = [f"1\t{kind}\t{name}\t{version}\n"]
    for rel, path in sorted(files.items()):
        body = path if isinstance(path, bytes) else path.read_bytes()
        manifest.append(f"{hashlib.sha256(body).hexdigest()}\t{rel}\n")
        archive.writestr(zipfile.ZipInfo("files/" + rel), body, zipfile.ZIP_DEFLATED)
    archive.writestr(zipfile.ZipInfo("manifest.tsv"), "".join(manifest))
PY
mkdir -p "$scratch/card"
ROOT="$scratch/card" BATTERY=100 sh "$installer" apply "$scratch/package.zip"
mv "$scratch/package.zip" "$output"
if command -v sha256sum >/dev/null; then
    sha256sum "$output"
else
    shasum -a 256 "$output"
fi
