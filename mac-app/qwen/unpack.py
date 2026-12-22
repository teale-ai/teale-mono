"""Unpack the pinned Qwen runtime archives into plain base, site and notices trees.

Plain unpacking in a fixed order: regular files only, byte for byte, from the
archives named in sources.json after their digests are checked. No pip, and
nothing is executed or compiled. Wheel RECORD files, bytecode, links and the
vendor's launcher scripts are not written. The release job and make_lock.py
both read the archives through members(), so the trees match the lock.
Run with a trusted Python 3.11+ -I -B -S.
"""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import stat
import sys
import tarfile
import zipfile

EXE = "bin/python3.12"


def need(ok, reason):
    if not ok:
        raise ValueError(reason)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def unique(pairs):
    obj = dict(pairs)
    need(len(obj) == len(pairs), "duplicate JSON key")
    return obj


def load_sources(path):
    sources = json.loads(path.read_bytes(), object_pairs_hook=unique)
    need(sources.get("format") == "teale-qwen-sources-v1", "wrong sources format")
    return sources


def read_checked(downloads, entry):
    # The input must be the pinned bytes: a regular file, never a link.
    fd = os.open(downloads / entry["name"], os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, "rb") as f:
        need(stat.S_ISREG(os.fstat(fd).st_mode), "non-regular input")
        data = f.read()
    need(len(data) == entry["bytes"] and sha(data) == entry["sha256"], "input digest mismatch: " + entry["name"])
    return data


def portable(name):
    need(name and not name.startswith("/") and "\\" not in name
         and all(p not in ("", ".", "..") for p in name.split("/")), "unsafe archive member name")
    return name


def bytecode(path):
    return "__pycache__" in path.split("/") or path.endswith((".pyc", ".pyo"))


def distribution(wheel):
    name, version = wheel.split("-")[:2]
    return re.sub(r"[-_.]+", "-", name).lower(), version


def members(sources, downloads):
    """Yield (root, path, component, data) for every file the trees hold, in a fixed order."""
    with tarfile.open(fileobj=io.BytesIO(read_checked(downloads, sources["cpython"])), mode="r:gz") as tar:
        for m in tar.getmembers():
            need(m.isreg() or m.isdir() or m.issym(), "unsupported CPython archive member")
            if not m.isreg():
                continue
            need(m.name.startswith("python/"), "CPython member outside python/")
            path = portable(m.name.removeprefix("python/"))
            # The vendor's launcher scripts in bin/ start other programs.
            if bytecode(path) or path.startswith("bin/") and path != EXE:
                continue
            yield "base", path, "cpython", tar.extractfile(m).read()
    for wheel in sources["wheels"]:
        component, _ = distribution(wheel["name"])
        with zipfile.ZipFile(io.BytesIO(read_checked(downloads, wheel))) as z:
            for info in z.infolist():
                if info.is_dir():
                    continue
                # Many wheels record permission bits only; refuse an explicit link or device.
                need(stat.S_IFMT(info.external_attr >> 16) in (0, stat.S_IFREG), "link or special file in wheel")
                path = portable(info.filename)
                top = path.split("/")[0]
                # Data directories install outside site-packages; no pinned wheel has one.
                need(not top.endswith(".data"), "wheel data directory")
                if bytecode(path) or top.endswith(".dist-info") and path == top + "/RECORD":
                    continue
                yield "site", path, component, z.read(info)
    for notice in sources["notices"]:
        data = read_checked(downloads, notice)
        if set(notice["members"]) == {""}:
            yield "notices", portable(notice["members"][""]), notice["component"], data
            continue
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
            for name, dest in sorted(notice["members"].items()):
                m = tar.getmember(name)
                need(m.isreg(), "notice is not a regular file")
                yield "notices", portable(dest), notice["component"], tar.extractfile(m).read()


def unpack(sources, downloads, out):
    out.mkdir(mode=0o700)  # Never write into an existing tree.
    try:
        seen = set()
        for root, path, _, data in members(sources, downloads):
            # macOS volumes are case-insensitive: refuse what would collide there.
            need((root, path.lower()) not in seen, "duplicate or case-colliding member: " + path)
            seen.add((root, path.lower()))
            dest = out / root / path
            dest.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            with dest.open("xb") as f:
                f.write(data)
    except BaseException:
        shutil.rmtree(out)
        raise


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--sources", type=Path, required=True)
    ap.add_argument("--downloads", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    a = ap.parse_args()
    os.umask(0o077)
    unpack(load_sources(a.sources), a.downloads, a.out.absolute())


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, TypeError, tarfile.TarError, zipfile.BadZipFile) as e:
        sys.exit(f"unpacking refused: {e}")
