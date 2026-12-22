"""Create an offline, pre-signing runtime from an independently pinned input lock."""
import argparse
from contextlib import ExitStack, contextmanager
from email.parser import BytesParser
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import sys

# Support python -I without importing from the caller's working directory.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import native

from native import need

STDLIB = "lib/python3.12/"
SITE = STDLIB + "site-packages/"
DIGEST = re.compile(r"[0-9a-f]{64}")
NAME = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*")
SAFE = re.compile(r"[A-Za-z0-9_.+@-]+")
PINS = {"cpython": "3.12.13", "mlx-audio": "0.6.9", "mlx": "0.32.5"}
REQUIRED = set(PINS) | {"numpy", "transformers", "tokenizers", "packaging"}
# The speech model is not a distribution: its component owns only its license
# notices. The model files stay outside the lock.
MODEL = "qwen3-asr-1-7b-8bit"
LOADERS = {SITE + "mlx_audio/" + k: v for k, v in {
    "stt/models/qwen3_asr/qwen3_asr.py": "6aea07428dd7152e9068e22d47fa4a2f66eb4c492500b5e6a248729058da2bce",
    "stt/utils.py": "3a586ccd7582e335b0b19c0e0814193cc51bcea968182532517507fbc6414f67",
    "utils.py": "2e3fa88e38fd05c42aecada47f3bc75944aeaada6e97aad1b6378d13ab17cfe0",
}.items()}
ROOTS = {"base", "site", "notices"}


def sha(data):
    return hashlib.sha256(data).hexdigest()


def unique(pairs):
    obj = dict(pairs)
    need(len(obj) == len(pairs), "duplicate JSON key")
    return obj


def fields(obj, keys):
    need(type(obj) is dict and obj.keys() == set(keys.split()), "wrong lock fields")


def digest(value):
    need(isinstance(value, str) and DIGEST.fullmatch(value), "invalid digest")
    return value


def rel(value):
    need(isinstance(value, str) and value and all(
        p not in (".", "..") and SAFE.fullmatch(p) for p in value.split("/")
    ), "invalid portable path")
    return value


def output_name(record):
    root, p = record["root"], rel(record["path"])
    need(root in ROOTS, "unknown source root")
    if root == "notices":
        return "share/licenses/" + p
    low = p.lower()
    bits = low.split("/")
    leaf = bits[-1]
    need(not (set(bits) & {"__pycache__", ".git", "bin", "scripts", ".ssh", ".aws"}) or
         (root == "base" and p == native.EXE), "excluded script or private directory")
    need(leaf not in {"pyvenv.cfg", "direct_url.json", "record", ".env", ".netrc", ".pypirc"}
         and not leaf.startswith(("sitecustomize.", "usercustomize."))
         and not (set(bits) & {"sitecustomize", "usercustomize"})
         and not low.endswith((".pyc", ".pyo", ".pth", "._pth", ".egg", ".zip", ".whl",
                               ".exe", ".bat", ".command", ".app", ".safetensors", ".gguf", ".p12", ".key")),
         "excluded startup hook, host metadata or payload")
    if root == "base":
        need(record["component"] == "cpython" and
             (p == native.EXE or p.startswith(STDLIB) and not p.startswith(SITE)
              or p.startswith("lib/") and not p.startswith(SITE) and p.endswith(".dylib")), "base destination outside runtime contract")
        return p
    need(record["component"] != "cpython", "site ownership mismatch")
    return SITE + p


def validate(lock):
    fields(lock, "format components files")
    need(lock["format"] == "teale-qwen-runtime-v1", "wrong lock format")
    comps, records = lock["components"], lock["files"]
    need(type(comps) is dict and type(records) is list and records, "empty or invalid lock")
    for name, c in comps.items():
        need(NAME.fullmatch(name), "invalid component name")
        fields(c, "version artifact artifact_sha256 license notices")
        for k in ("version", "artifact"):
            need(type(c[k]) is str and SAFE.fullmatch(c[k]), "invalid version or artifact label")
        digest(c["artifact_sha256"])
        need(type(c["license"]) is str and re.fullmatch(r"[a-zA-Z0-9(). +:-]{1,180}", c["license"]),
             "expected a license expression or NOASSERTION")
        need(type(c["notices"]) is list and c["notices"] and len(set(c["notices"])) == len(c["notices"]),
             "missing or duplicate license notice")
        for notice in c["notices"]:
            rel(notice)
    need(REQUIRED <= comps.keys(), "missing worker runtime distributions")
    for name, ver in PINS.items():
        need(name in comps and comps[name]["version"] == ver, "missing pinned component " + name)
    files, spellings = {}, {}
    for r in records:
        keys = "root path component bytes sha256 staged_sha256 edits"
        if isinstance(r, dict) and "source_path" in r:
            keys += " source_path"
            rel(r["source_path"])
        fields(r, keys)
        need(r["component"] in comps, "unknown component")
        p = output_name(r)
        need(r["component"] != MODEL or p.startswith("share/licenses/" + MODEL + "/"),
             "model component owns a file outside its notices")
        need(type(r["bytes"]) is int and r["bytes"] >= 0, "invalid byte count")
        digest(r["sha256"])
        digest(r["staged_sha256"])
        need(type(r["edits"]) is dict and all((k == "shebang" and v == "remove" or re.fullmatch(r"(arm64|x86_64)/(0|[1-9][0-9]*)", k))
             and type(v) is str and v and v.isascii() and v.isprintable() for k,v in r["edits"].items()),
             "invalid relocation map")
        need(r["edits"] or r["sha256"] == r["staged_sha256"], "digest mismatch without relocation")
        need(p not in files, "duplicate staged file")
        files[p] = r
        bits = p.split("/")
        for i in range(1, len(bits) + 1):
            name = "/".join(bits[:i])
            item = (name, i == len(bits))
            need(spellings.setdefault(name.lower(), item) == item, "case or file/directory collision")
    for p, expected in LOADERS.items():
        need(p in files and files[p]["component"] == "mlx-audio" and files[p]["staged_sha256"] == expected,
             "missing or unpinned MLX Audio loader")
    # libpython is staged only when an image loads it (native.audit checks the links).
    for p in (native.EXE, STDLIB + "os.py", STDLIB + "site.py", STDLIB + "encodings/__init__.py"):
        need(p in files, "missing CPython entry " + p)
    need(any(p.startswith(STDLIB + "lib-dynload/") and p.endswith(".so") for p in files), "missing stdlib extensions")
    need(any(p.startswith(SITE) and p.endswith(".metallib") and files[p]["bytes"] for p in files), "missing Metal assets")
    for name, c in comps.items():
        for notice in c["notices"]:
            need(notice in files and files[notice]["component"] == name and files[notice]["bytes"], "missing notice bytes")
    return files


@contextmanager
def open_input(root_fd, name):
    bits = name.split("/")
    with ExitStack() as stack:
        d = root_fd
        for part in bits[:-1]:
            d = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=d)
            stack.callback(os.close, d)
        fd = os.open(bits[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=d)
        f = stack.enter_context(os.fdopen(fd, "rb"))
        need(stat.S_ISREG(os.fstat(fd).st_mode), "non-regular input")
        yield f


def materialize(root_fd, record, out):
    with open_input(root_fd, record.get("source_path", record["path"])) as src, out.open("xb") as dst:
        size = record["bytes"]
        need(os.fstat(src.fileno()).st_size == size, "input size mismatch")
        h = hashlib.sha256()
        total = 0
        while block := src.read(1024 * 1024):
            total += len(block)
            need(total <= size, "input grew during read")
            h.update(block)
            dst.write(block)
        need(total == size and h.hexdigest() == record["sha256"], "input digest mismatch")


def metadata(prefix, files, comps):
    result = {}
    seen = set()
    for p, r in files.items():
        if not p.startswith(SITE) or not p.endswith(".dist-info/METADATA"):
            continue
        need(p.removeprefix(SITE).count("/") == 1, "nested distribution metadata")
        m = BytesParser().parsebytes((prefix / p).read_bytes(), headersonly=True)
        name = r["component"]
        need(len(m.get_all("Name", [])) == len(m.get_all("Version", [])) == 1 and
             re.sub(r"[-_.]+", "-", m["Name"]).lower() == name and m["Version"] == comps[name]["version"]
             and name not in seen, "distribution metadata identity mismatch")
        stem = p.removeprefix(SITE).split("/")[0].removesuffix(".dist-info")
        need("-" in stem and re.sub(r"[-_.]+", "-", stem.rsplit("-", 1)[0]).lower() == name
             and stem.rsplit("-", 1)[1] == comps[name]["version"], "dist-info directory mismatch")
        seen.add(name)
        # Requirements may contain private URLs. Do not export unchecked metadata into the report.
        requirements = m.get_all("Requires-Dist", [])
        need(all("@" not in v and "://" not in v and "\n" not in v for v in requirements), "non-portable Requires-Dist")
        for req in requirements:
            match = re.match(r"^([a-zA-Z0-9][a-zA-Z0-9_.-]*)", req)
            need(match is not None, "malformed distribution requirement")
            if ";" not in req:
                dependency = re.sub(r"[-_.]+", "-", match[1]).lower()
                need(dependency in comps, "missing unconditional distribution dependency")
        result[name] = sorted(requirements)
    need(seen == comps.keys() - {"cpython", MODEL}, "missing distribution metadata")
    return result


def normalize_tree(folder):
    for d, _, names in os.walk(folder, topdown=False):
        for n in names:
            os.utime(Path(d) / n, (0, 0))
        os.chmod(d, 0o700)
        os.utime(d, (0, 0))


def load_lock(lockfile, approved):
    raw = lockfile.read_bytes()
    need(sha(raw) == digest(approved), "lock does not match independent digest")
    lock = json.loads(raw, object_pairs_hook=unique)
    return lock, validate(lock)


def relocate(path, record):
    edits = record["edits"]
    if not edits:
        return
    data = path.read_bytes()
    if edits == {"shebang": "remove"}:
        first, newline, rest = data.partition(b"\n")
        need(path.suffix == ".py" and first.startswith(b"#!") and b"coding" not in first and newline,
             "unsupported shebang edit")
        data = b"#".ljust(len(first)) + newline + rest
    else:
        data, _ = native.inspect(data, edits)
    need(sha(data) == record["staged_sha256"], "relocated digest mismatch")
    path.write_bytes(data)


def receipt(prefix, files, components, approved):
    need(prefix.absolute() == prefix.resolve(strict=True) and prefix.is_dir(), "use a real prefix")
    expected_dirs = {Path(f).parent for f in files}
    expected_dirs.update(p for d in list(expected_dirs) for p in d.parents)
    seen = set()
    images = {}
    inventory = []
    def walk_error(exc):
        raise exc
    for folder, dirs, names in os.walk(prefix, onerror=walk_error):
        for name in dirs:
            d = Path(folder) / name
            need(not d.is_symlink() and d.relative_to(prefix) in expected_dirs, "unexpected directory or link")
        for name in names:
            dest = Path(folder) / name
            p = dest.relative_to(prefix).as_posix()
            info = dest.lstat()
            need(p in files and stat.S_ISREG(info.st_mode) and info.st_nlink == 1, "extra or linked file")
            r = files[p]
            mode = 0o555 if p == native.EXE else 0o444
            need(stat.S_IMODE(info.st_mode) == mode and info.st_size == r["bytes"], "staged size or mode mismatch")
            with dest.open("rb") as stream:
                magic = stream.read(8)
                stream.seek(0)
                need(hashlib.file_digest(stream, "sha256").hexdigest() == r["staged_sha256"], "staged digest mismatch")
            if p.endswith(".metallib"):
                need(magic.startswith(b"MTLB"), "invalid Metal library")
            if magic[:4] in (native.THIN, native.FAT, native.FAT64):
                need(r["root"] != "notices", "native license data")
                _, images[p] = native.inspect(dest.read_bytes(), {})
            else:
                need(not (magic[:4] in native.OTHER or magic.startswith((b"\x7fELF", b"MZ", b"!<arch>\n", b"#!"))
                     or p.endswith((".so", ".dylib", ".bundle", ".a")) or p == native.EXE),
                     "unsupported native file or external script interpreter")
            seen.add(p)
            inventory.append({"path": p, "component": r["component"], "sha256": r["staged_sha256"],
                              "bytes": r["bytes"], "mode": format(mode, "04o")})
    need(seen == files.keys(), "missing staged files")
    edges = native.audit(images, seen)
    deps = metadata(prefix, files, components)
    return {"format": "teale-qwen-presign-v1", "lock_sha256": approved,
            "files": sorted(inventory, key=lambda x: x["path"]), "components": components,
            "requires_dist": deps, "native_loads": edges}


def verify(lockfile, approved, prefix, inventory):
    lock, files = load_lock(lockfile, approved)
    computed = receipt(prefix.absolute(), files, lock["components"], approved)
    need(computed == json.loads(inventory.read_bytes(), object_pairs_hook=unique), "inventory disagrees with verified prefix")


def build(lockfile, approved, base, site, notices, out):
    lock, files = load_lock(lockfile, approved)
    out = out.absolute()
    parent = out.parent
    need(parent.resolve(strict=True) == parent and parent.stat().st_uid == os.geteuid()
         and not parent.stat().st_mode & 0o077 and out.name not in (".", ".."), "output needs an owned private parent")
    roots = {"base": base, "site": site, "notices": notices}
    with ExitStack() as stack:
        fds = {}
        for k in sorted({r["root"] for r in files.values()}):
            folder = roots[k]
            need(folder is not None and folder.absolute() == folder.resolve(strict=True), "use real source directories")
            need(not out.is_relative_to(folder.resolve()) and not folder.resolve().is_relative_to(out), "overlapping output")
            fds[k] = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            stack.callback(os.close, fds[k])
        out.mkdir(mode=0o700)  # O_EXCL directory reservation. Never remove an existing output.
        try:
            prefix = out / ".assembling"
            prefix.mkdir(mode=0o700)
            for p, r in sorted(files.items()):
                dest = prefix / p
                dest.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
                materialize(fds[r["root"]], r, dest)
                relocate(dest, r)
                os.chmod(dest, 0o555 if p == native.EXE else 0o444)
            report = receipt(prefix, files, lock["components"], approved)
            (out / "inventory.json").write_text(json.dumps(report, sort_keys=True, indent=2) + "\n", encoding="ascii")
            os.chmod(out / "inventory.json", 0o400)
            normalize_tree(out)
            prefix.rename(out / "QwenRuntime")
            os.utime(out, (0, 0))
        except BaseException:
            shutil.rmtree(out)
            raise


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    for flag in ("lock", "base", "site", "notices", "out", "verify_prefix", "inventory"):
        ap.add_argument("--" + flag.replace("_", "-"), type=Path, required=flag == "lock")
    ap.add_argument("--approved-sha256", required=True)
    a = ap.parse_args()
    os.umask(0o077)
    if a.verify_prefix:
        need(a.inventory and not any((a.base, a.site, a.notices, a.out)), "verify requires only a prefix and inventory")
        verify(a.lock, a.approved_sha256, a.verify_prefix.absolute(), a.inventory)
    else:
        need(a.base and a.site and a.out and not a.inventory, "stage requires base, site and output")
        build(a.lock, a.approved_sha256, a.base, a.site, a.notices, a.out)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, TypeError, KeyError, struct.error) as e:
        sys.exit(f"staging refused: {e}")
