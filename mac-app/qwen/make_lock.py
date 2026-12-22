"""Derive the teale-qwen-runtime-v1 lock from the pinned archives: same inputs, same bytes.

The kit's stager has no generation mode, by contract. This generator lists every
file unpack.py writes that the runtime keeps, with its digest, the reviewed
in-place relocations and the license notices, and prints a report of every
exclusion, edit and NOASSERTION. Its output is a candidate: the release reviewer
approves the lock's SHA-256 separately. Nothing is executed. Run with a trusted
Python 3.11+ -I -B -S.
"""
import argparse
from collections import Counter
from email.parser import BytesParser
import json
import os
from pathlib import Path
import re
import struct
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import native
import stage
import unpack

# Files the runtime does not keep, each with its reason. Every rule must match.
EXCLUDE = [
    ("base", r"include/.+", "C headers for compiling extensions"),
    ("base", r"lib/pkgconfig/.+", "pkg-config files for linking against CPython"),
    ("base", r"share/man/.+", "manual page"),
    ("base", r"lib/python3\.12/config-3\.12-darwin/.+",
     "build-time files for compiling and linking extensions (Makefile, Setup, object file, shell scripts)"),
    ("base", r"lib/python3\.12/site-packages/.+",
     "pip, preinstalled in the vendor archive: an installer; site-packages comes from the pinned wheels"),
    ("base", r"lib/python3\.12/ensurepip/_bundled/.+", "bundled pip wheel: an installable payload"),
    ("base", r"lib/python3\.12/venv/scripts/.+", "virtual environment activation scripts"),
    ("base", r"lib/python3\.12/ctypes/macholib/fetch_macholib(\.bat)?", "shell and batch scripts"),
    ("base", r"lib/python3\.12/idlelib/idle\.bat", "batch script"),
    ("base", r"lib/(itcl4\.3\.5|thread3\.0\.4)/.+",
     "Tcl extension plug-ins: bare install names that no in-place edit can relocate; static stubs and Tcl scripts"),
    ("base", r"lib/(tcl9|tcl9\.0|tk9\.0)/.+", "Tcl/Tk script libraries: outside the runtime layout"),
    ("base", r"lib/libtcl9\.0\.dylib|lib/libtcl9tk9\.0\.dylib|lib/python3\.12/lib-dynload/_tkinter\..+\.so",
     "Tk toolkit: cannot start without its script libraries; the worker never imports tkinter"),
    ("site", r"mlx_audio/(tts|sts)/.+/scripts/[^/]+\.py", "model conversion scripts, not on the STT import path"),
    ("site", r"scipy/.+ .+", "SciPy test data with a space in its name"),
    ("site", r"_sounddevice_data/portaudio-binaries/.+\.dll", "Windows DLLs"),
    ("site", r"numpy/.+\.a", "static libraries for compiling against NumPy"),
    ("site", r"scipy/.+/tests/_cython_examples/extending\.pyx", "Cython test sources with an interpreter line"),
    ("site", r"tqdm/completion\.sh", "shell completion script"),
]
# Reviewed in-place relocations: (load command, original string, new string).
# Rust and SciPy install names that do not name the file, and three build-host runpaths.
SITE = stage.SITE
EDITS = {SITE + p: e for p, e in {
    "kernels/_rust.abi3.so": [("arm64/4", "@rpath/kernels._rust.abi3.so", "@rpath/_rust.abi3.so")],
    "pydantic_core/_pydantic_core.cpython-312-darwin.so": [
        ("arm64/4", "@rpath/pydantic_core._pydantic_core.cpython-312-darwin.so",
         "@rpath/_pydantic_core.cpython-312-darwin.so")],
    "safetensors/_safetensors_rust.abi3.so": [
        ("arm64/4", "@rpath/safetensors._safetensors_rust.abi3.so", "@rpath/_safetensors_rust.abi3.so")],
    "tokenizers/tokenizers.abi3.so": [("arm64/4", "@rpath/tokenizers.tokenizers.abi3.so", "@rpath/tokenizers.abi3.so")],
    "scipy/.dylibs/libgfortran.5.dylib": [
        ("arm64/4", "/DLC/scipy/.dylibs/libgfortran.5.dylib", "@rpath/libgfortran.5.dylib")],
    "scipy/.dylibs/libquadmath.0.dylib": [
        ("arm64/3", "/DLC/scipy/.dylibs/libquadmath.0.dylib", "@rpath/libquadmath.0.dylib")],
    "scipy/.dylibs/libgcc_s.1.1.dylib": [("arm64/4", "/DLC/scipy/.dylibs/libgcc_s.1.1.dylib", "@rpath/libgcc_s.1.1.dylib")],
    "scipy/linalg/_fblas.cpython-312-darwin.so": [
        ("arm64/13", "/opt/homebrew/Cellar/gcc@13/13.4.0/lib/gcc/13/gcc/aarch64-apple-darwin23/13", "@loader_path/.."),
        ("arm64/14", "/opt/homebrew/Cellar/gcc@13/13.4.0/lib/gcc/13/gcc", "@loader_path/../.."),
        ("arm64/15", "/opt/homebrew/Cellar/gcc@13/13.4.0/lib/gcc/13", "@loader_path/../../..")],
}.items()}
CPYTHON_NOTICES = ["lib/python3.12/LICENSE.txt"]
# The code in the kept CPython files, from the vendor's python/PYTHON.json for
# this release and target: the interpreter and the libraries its built-in
# modules link statically. Each needs its notices in the notices root. Not
# here: Tcl/Tk (only in the excluded _tkinter), and ncurses, libedit and zlib,
# which the interpreter loads from /usr/lib.
CPYTHON_LIBRARIES = {
    "cpython": ["LICENSE.cpython.txt"],
    "bzip2": ["LICENSE.bzip2.txt"],
    "expat": ["LICENSE.expat.txt"],
    "libffi": ["LICENSE.libffi.txt"],
    "liblzma": ["LICENSE.liblzma.txt"],
    "libuuid": ["LICENSE.libuuid.txt"],
    "mpdecimal": ["LICENSE.mpdecimal.txt"],
    "openssl": ["LICENSE.openssl-1.1.txt", "LICENSE.openssl-3.txt"],
    "sqlite": ["LICENSE.sqlite.txt"],
}
# The speech model's component: the pinned weights, the license its card states,
# and its notices (the license text and the card at the pinned revision).
MODEL_ARTIFACT = "model.safetensors"
MODEL_LICENSE = "Apache-2.0"
MODEL_NOTICES = ["LICENSE-2.0.txt", "README.md"]
LICENSE_FILE = re.compile(r"(licen[cs]e|copying|notice|authors)", re.I)
LICENSE = re.compile(r"[a-zA-Z0-9(). +:-]{1,180}")


def need(ok, reason):
    if not ok:
        raise ValueError(reason)


def command_string(data, key):
    # The original string of one load command, read the way native.inspect reads it.
    arch, index = key.split("/")
    for off, size, _ in native.slices(data):
        _, cpu, _, _, count, _, _, _ = struct.unpack_from("<8I", data, off)
        if native.ARCH.get(cpu) != arch:
            continue
        p = off + 32
        for i in range(count):
            cmd, length = struct.unpack_from("<II", data, p)
            if i == int(index):
                start, = struct.unpack_from("<I", data, p + 8)
                return data[p + start:data.index(b"\0", p + start)].decode("ascii")
            p += length
    raise ValueError("no such load command " + key)


def license_of(meta):
    # PEP 639 expression first, then a one-line legacy License field.
    for field in ("License-Expression", "License"):
        value = (meta.get(field) or "").strip()
        if value and "\n" not in value and LICENSE.fullmatch(value):
            return value, field
    return "NOASSERTION", None


def cpython_notices(sources, files):
    # LICENSE.txt and every notice of component cpython; each pinned one must land
    # under share/licenses/cpython/, and each library must have its notices.
    pinned = {"share/licenses/" + dest for n in sources["notices"] if n["component"] == "cpython"
              for dest in n["members"].values()}
    kept = {p for p, r in files.items() if r["component"] == "cpython" and r["root"] == "notices"}
    need(pinned == kept and all(p.startswith("share/licenses/cpython/") for p in pinned),
         "CPython notice that lands nowhere")
    for library, names in CPYTHON_LIBRARIES.items():
        need(all("share/licenses/cpython/" + n in kept for n in names), "no license notice for CPython library " + library)
    need(kept == {"share/licenses/cpython/" + n for names in CPYTHON_LIBRARIES.values() for n in names},
         "CPython notice for no listed library")
    return CPYTHON_NOTICES + sorted(kept)


def model_component(sources, files, data_of):
    # The model owns exactly its license text and its card, and the card must state the license.
    folder = "share/licenses/" + stage.MODEL + "/"
    notices = sorted(p for p, r in files.items() if r["component"] == stage.MODEL)
    need(notices == [folder + n for n in MODEL_NOTICES], "unexpected notices for " + stage.MODEL)
    front = data_of[folder + "README.md"].split(b"\n---\n", 1)[0].split(b"\n")
    need(front[0] == b"---" and b"license: " + MODEL_LICENSE.lower().encode() in front,
         "the model card states another license")
    weights = [f for f in sources["model"]["files"] if f["name"] == MODEL_ARTIFACT]
    need(len(weights) == 1, "no pinned " + MODEL_ARTIFACT)
    return {"version": sources["model"]["revision"], "artifact": MODEL_ARTIFACT,
            "artifact_sha256": weights[0]["sha256"], "license": MODEL_LICENSE, "notices": notices}


def generate(sources, downloads):
    report = {"excluded": Counter(), "excluded_files": {}, "edits": [], "shebangs": [], "license_source": {}}
    rules = [(root, re.compile(rx), reason) for root, rx, reason in EXCLUDE]
    used = set()
    files, data_of = {}, {}
    for root, path, component, data in unpack.members(sources, downloads):
        rule = next((r for r in rules if r[0] == root and r[1].fullmatch(path)), None)
        if rule:
            used.add(rule[1].pattern)
            report["excluded"][rule[2]] += 1
            report["excluded_files"].setdefault(rule[2], []).append(root + ":" + path)
            continue
        row = {"root": root, "path": path, "component": component, "bytes": len(data),
               "sha256": stage.sha(data), "edits": {}}
        out = stage.output_name(row)  # Anything else the kit refuses stops the generator.
        staged = data
        if out in EDITS:
            for key, old, new in EDITS[out]:
                need(command_string(data, key) == old, "unexpected original string in " + out)
                row["edits"][key] = new
                report["edits"].append({"path": out, "command": key, "from": old, "to": new})
            staged = native.inspect(data, row["edits"])[0]
        elif data.startswith(b"#!"):
            need(out.endswith(".py") and b"coding" not in data.split(b"\n", 1)[0], "script outside the rules: " + out)
            row["edits"] = {"shebang": "remove"}
            first, newline, rest = data.partition(b"\n")
            staged = b"#".ljust(len(first)) + newline + rest
            report["shebangs"].append(out)
        row["staged_sha256"] = stage.sha(staged)
        need(out not in files, "duplicate staged file " + out)
        files[out], data_of[out] = row, staged
    need(used == {r[1].pattern for r in rules}, "stale exclusion rule")
    need(set(EDITS) <= files.keys(), "relocation for a file that is not kept")
    # Stage libpython only if an image loads it.
    images = {p: native.inspect(d, {})[1] for p, d in data_of.items()
              if d[:4] in (native.THIN, native.FAT, native.FAT64)}
    loaded = {dep for v in native.audit(images, set(files)).values() for deps in v.values() for dep in deps}
    if native.LIBPYTHON not in loaded:
        files.pop(native.LIBPYTHON)
        images.pop(native.LIBPYTHON)
        reason = "no image loads it: the interpreter links libpython statically"
        report["excluded"][reason] += 1
        report["excluded_files"][reason] = ["base:" + native.LIBPYTHON]
        native.audit(images, set(files))
    components = {"cpython": {"version": stage.PINS["cpython"], "artifact": sources["cpython"]["name"],
                              "artifact_sha256": sources["cpython"]["sha256"], "license": "NOASSERTION",
                              "notices": cpython_notices(sources, files)},
                  stage.MODEL: model_component(sources, files, data_of)}
    report["license_source"]["cpython"] = None
    report["license_source"][stage.MODEL] = "model card"
    for wheel in sources["wheels"]:
        name, version = unpack.distribution(wheel["name"])
        dist = next(p for p in files if p.startswith(SITE) and p.endswith(".dist-info/METADATA")
                    and files[p]["component"] == name)
        meta = BytesParser().parsebytes(data_of[dist], headersonly=True)
        license, field = license_of(meta)
        info = dist.removesuffix("METADATA")
        notices = sorted(p for p, r in files.items() if r["component"] == name and (
            p.startswith(info + "licenses/") or p.startswith(info) and LICENSE_FILE.match(p.removeprefix(info))
            or r["root"] == "notices"))
        need(notices, "no license notice for " + name)
        components[name] = {"version": version, "artifact": wheel["name"], "artifact_sha256": wheel["sha256"],
                            "license": license, "notices": notices}
        report["license_source"][name] = field
    lock = {"format": "teale-qwen-runtime-v1", "components": components,
            "files": [files[p] for p in sorted(files)]}
    stage.validate(lock)
    return lock, report


def serialize(lock):
    # One component and one file per line, so that a review can read the diff.
    def row(obj):
        return json.dumps(obj, sort_keys=True, separators=(",", ":"), ensure_ascii=True)
    comps = ",\n".join(f"{row(k)}:{row(v)}" for k, v in sorted(lock["components"].items()))
    files = ",\n".join(row(r) for r in lock["files"])
    return f'{{"components":{{\n{comps}\n}},\n"files":[\n{files}\n],\n"format":{row(lock["format"])}}}\n'.encode()


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--sources", type=Path, required=True)
    ap.add_argument("--downloads", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--report", type=Path, required=True)
    a = ap.parse_args()
    os.umask(0o022)
    lock, report = generate(unpack.load_sources(a.sources), a.downloads)
    raw = serialize(lock)
    need(json.loads(raw) == lock, "serializer changed the lock")
    a.out.write_bytes(raw)
    report["lock_sha256"] = stage.sha(raw)
    a.report.write_text(json.dumps(report, sort_keys=True, indent=1) + "\n", encoding="ascii")
    print(report["lock_sha256"])


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, TypeError) as e:
        sys.exit(f"lock generation refused: {e}")
