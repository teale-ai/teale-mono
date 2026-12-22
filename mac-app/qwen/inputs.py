"""List and check the public Qwen inputs that the release job downloads.

list: one line per file, "downloads" or "model", its name and its upstream URL.
check: every download is a regular file with its pinned size and SHA-256; the
approved lock names exactly the pinned CPython archive and wheels, and the
model's revision and weights; the model files are the nine the worker pins.
Nothing downloaded is executed. Run with a trusted Python 3.11+ -I -B -S.
"""
import argparse
import ast
import hashlib
import json
import os
from pathlib import Path
import stat
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import stage
import unpack

from unpack import need


def worker_pins(path):
    # Read REVISION and ASSETS as literals; the worker itself is not imported.
    pins = {}
    for node in ast.parse(path.read_bytes()).body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name) \
                and node.targets[0].id in ("REVISION", "ASSETS"):
            pins[node.targets[0].id] = ast.literal_eval(node.value)
    need(pins.keys() == {"REVISION", "ASSETS"}, "worker pins not found")
    return pins


def entries(sources):
    for e in [sources["cpython"], *sources["wheels"], *sources["notices"]]:
        yield "downloads", e
    for e in sources["model"]["files"]:
        yield "model", e


def file_digest(path, size):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, "rb") as f:
        info = os.fstat(fd)
        need(stat.S_ISREG(info.st_mode) and info.st_size == size, "wrong size or not a regular file: " + path.name)
        return hashlib.file_digest(f, "sha256").hexdigest()


def check(sources, downloads, model, lockfile, approved, worker):
    raw = lockfile.read_bytes()
    need(unpack.sha(raw) == approved, "lock does not match the approved digest")
    lock = json.loads(raw, object_pairs_hook=unpack.unique)
    pinned = {sources["cpython"]["name"]: sources["cpython"]["sha256"]}
    pinned.update((w["name"], w["sha256"]) for w in sources["wheels"])
    comps = dict(lock["components"])
    # The model's component owns its notices only; it names the pinned revision and weights.
    need(stage.MODEL in comps, "the approved lock has no model component")
    speech = comps.pop(stage.MODEL)
    weights = {e["name"]: e["sha256"] for e in sources["model"]["files"]}
    need(speech["version"] == sources["model"]["revision"] and speech["artifact"] in weights
         and weights[speech["artifact"]] == speech["artifact_sha256"], "the approved lock and the pinned model differ")
    locked = {c["artifact"]: c["artifact_sha256"] for c in comps.values()}
    need(pinned == locked, "the approved lock and the pinned sources name different archives")
    pins = worker_pins(worker)
    need(sources["model"]["revision"] == pins["REVISION"] and
         {e["name"]: (e["bytes"], e["sha256"]) for e in sources["model"]["files"]} == pins["ASSETS"],
         "model sources differ from the worker pins")
    folders = {"downloads": downloads, "model": model}
    for kind, e in entries(sources):
        need(e["name"] == Path(e["name"]).name, "unsafe input name")
        need(file_digest(folders[kind] / e["name"], e["bytes"]) == e["sha256"], "input digest mismatch: " + e["name"])
    need({p.name for p in model.iterdir()} == pins["ASSETS"].keys(), "extra or missing model files")


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("action", choices=("list", "check"))
    ap.add_argument("--sources", type=Path, default=Path(__file__).resolve().parent / "sources.json")
    for flag in ("downloads", "model", "lock", "worker"):
        ap.add_argument("--" + flag, type=Path)
    ap.add_argument("--approved-sha256")
    a = ap.parse_args()
    sources = unpack.load_sources(a.sources)
    if a.action == "list":
        for kind, e in entries(sources):
            need(e["url"].startswith("https://") and not any(c in e["url"] + e["name"] for c in "\t\n "), "unsafe URL")
            print(f"{kind}\t{e['name']}\t{e['url']}")
    else:
        need(all((a.downloads, a.model, a.lock, a.worker, a.approved_sha256)), "check needs every input")
        check(sources, a.downloads, a.model, a.lock, a.approved_sha256, a.worker)
        print("checked", sum(1 for _ in entries(sources)), "pinned inputs")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, KeyError, TypeError, SyntaxError) as e:
        sys.exit(f"Qwen inputs refused: {e}")
