"""Stage the matching smolvm Windows release for the Node and Python packages."""
import argparse
import gzip
import hashlib
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from zipfile import ZipFile

import zstandard


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("checksums", type=Path)
    parser.add_argument("engine", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    sums = dict(line.split()[::-1] for line in args.checksums.read_text().splitlines() if line.strip())
    with args.archive.open("rb") as source:
        if hashlib.file_digest(source, "sha256").hexdigest() != sums[args.archive.name]:
            raise ValueError(f"SHA-256 mismatch for {args.archive.name}")

    dest = args.destination
    dest.mkdir(parents=True, exist_ok=True)
    prefix = args.archive.stem + "/"
    compressor = zstandard.ZstdCompressor()
    with ZipFile(args.archive) as archive, tempfile.TemporaryDirectory() as tmp:
        for name, output in [("krun.dll", "krun.dll"), ("libkrunfw.dll", "libkrunfw.dll"),
                             ("smolvm.exe", "smol-vmm.exe")]:
            with archive.open(prefix + name) as src, (dest / output).open("wb") as dst:
                shutil.copyfileobj(src, dst)
        for name in ["overlay-template.ext4", "storage-template.ext4"]:
            with archive.open(prefix + name) as src, (dest / (name + ".zst")).open("wb") as dst:
                compressor.copy_stream(src, dst)
        rootfs = Path(tmp) / "agent-rootfs.tar.gz"
        with archive.open(prefix + rootfs.name) as src, rootfs.open("wb") as dst:
            shutil.copyfileobj(src, dst)
        with gzip.open(rootfs) as src, (dest / "agent-rootfs.tar.zst").open("wb") as dst:
            compressor.copy_stream(src, dst)
        subprocess.run([sys.executable, Path(__file__).with_name("third_party_notices.py"),
                        dest, "--engine", args.engine, "--rootfs", rootfs], check=True)


if __name__ == "__main__":
    main()
