#!/usr/bin/env python3
"""Package the checksum-verified LGPL sources alongside the app's source archive."""
import argparse
import hashlib
from pathlib import Path
import tarfile
import tempfile
import tomllib
import urllib.request


def package(root, output):
    lock = tomllib.loads((root / "Cargo.lock").read_text())
    packages = [p for p in lock["package"] if p["name"] in {"soundtouch", "soundtouch-ffi"}]
    if len(packages) != 2:
        raise ValueError("Expected the two pinned SoundTouch source packages")
    output.parent.mkdir(parents=True, exist_ok=True)
    # Scratch stays beside the archive, outside /tmp.
    with tempfile.TemporaryDirectory(prefix=".soundtouch-source-", dir=output.parent) as scratch:
        scratch = Path(scratch)
        for pkg in packages:
            if pkg["source"] != "registry+https://github.com/rust-lang/crates.io-index":
                raise ValueError("SoundTouch source packaging needs a crates.io lock entry")
            url = f"https://static.crates.io/crates/{pkg['name']}/{pkg['version']}/download"
            with urllib.request.urlopen(url, timeout=60) as response:
                data = response.read()
            if hashlib.sha256(data).hexdigest() != pkg["checksum"]:
                raise ValueError(f"Checksum mismatch for {pkg['name']}")
            (scratch / f"{pkg['name']}-{pkg['version']}.crate").write_bytes(data)
        with tarfile.open(output, "w:gz") as archive:
            for source in sorted(scratch.iterdir()):
                archive.add(source, arcname=source.name)
            for source in [root / "LICENSE-SOUNDTOUCH", root / "packaging/soundtouch-relink.md"]:
                archive.add(source, arcname=source.name)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    package(Path(__file__).resolve().parent.parent, args.output)
