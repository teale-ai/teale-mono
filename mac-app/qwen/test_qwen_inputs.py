"""Offline checks of the Qwen input scripts with synthetic archives. Nothing unpacked is run."""
import hashlib
import io
import json
from pathlib import Path
import re
import sys
import tarfile
import tempfile
import unittest
import zipfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import inputs
import make_lock
import stage
import unpack


def tar_gz(members):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        for name, data in members:
            info = tarfile.TarInfo(name)
            if isinstance(data, str):
                info.type, info.linkname = tarfile.SYMTYPE, data
                tar.addfile(info)
            else:
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
    return buf.getvalue()


def wheel(members):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        for name, data in members:
            if isinstance(data, str):
                info = zipfile.ZipInfo(name)
                info.external_attr = 0o120777 << 16
                z.writestr(info, data)
            else:
                z.writestr(name, data)
    return buf.getvalue()


class InputTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.downloads = self.root / "downloads"
        self.downloads.mkdir()
        self.sources = {"format": "teale-qwen-sources-v1", "wheels": [], "notices": [],
                        "model": {"revision": "r", "files": []}}
        self.sources["cpython"] = self.put("cpython.tar.gz", tar_gz([
            ("python/bin/python3.12", b"\xcf\xfa\xed\xfe interpreter"), ("python/bin/python3", "python3.12"),
            ("python/bin/pip3", b"#!/bin/sh\n"), ("python/lib/python3.12/os.py", b"# os"),
            ("python/lib/python3.12/encodings/__pycache__/x.cpython-312.pyc", b"pyc")]))
        self.add_wheel("demo_pkg-1.0-py3-none-any.whl", [
            ("demo_pkg/__init__.py", b"# demo"), ("demo_pkg-1.0.dist-info/METADATA", b"Name: demo-pkg\nVersion: 1.0\n"),
            ("demo_pkg-1.0.dist-info/RECORD", b"record"), ("demo_pkg/__pycache__/m.cpython-312.pyc", b"pyc")])
        notice = self.put("src.tar.gz", tar_gz([("src-1.0/LICENSE", b"license text"), ("src-1.0/other", b"x")]))
        self.sources["notices"].append({**notice, "component": "demo-pkg", "members": {"src-1.0/LICENSE": "demo-pkg/LICENSE"}})

    def put(self, name, data):
        (self.downloads / name).write_bytes(data)
        return {"name": name, "url": "https://example.com/" + name, "bytes": len(data),
                "sha256": hashlib.sha256(data).hexdigest()}

    def add_wheel(self, name, members):
        self.sources["wheels"].append(self.put(name, wheel(members)))

    def tree(self, out):
        return {p.relative_to(out).as_posix(): p.read_bytes() for p in out.rglob("*") if p.is_file() or p.is_symlink()}

    def test_plain_unpacking_in_a_fixed_order(self):
        for out in ("one", "two"):
            unpack.unpack(self.sources, self.downloads, self.root / out)
        first = self.tree(self.root / "one")
        self.assertEqual(first, self.tree(self.root / "two"))
        self.assertEqual(sorted(first), ["base/bin/python3.12", "base/lib/python3.12/os.py",
                                         "notices/demo-pkg/LICENSE", "site/demo_pkg-1.0.dist-info/METADATA",
                                         "site/demo_pkg/__init__.py"])
        self.assertEqual(first["notices/demo-pkg/LICENSE"], b"license text")
        with self.assertRaises(FileExistsError):
            unpack.unpack(self.sources, self.downloads, self.root / "one")

    def refused(self, error=ValueError):
        with self.assertRaises(error):
            unpack.unpack(self.sources, self.downloads, self.root / "out")
        self.assertFalse((self.root / "out").exists())

    def test_changed_or_linked_input(self):
        (self.downloads / "cpython.tar.gz").write_bytes(b"changed")
        self.refused()
        (self.downloads / "cpython.tar.gz").unlink()
        (self.downloads / "cpython.tar.gz").symlink_to(self.downloads / "src.tar.gz")
        self.refused(OSError)

    def test_unsafe_wheel_members(self):
        for members in ([("../escape.py", b"x")], [("demo/link", "/etc/passwd")], [("demo-1.0.data/scripts/tool", b"x")],
                        [("Demo_Pkg/__init__.py", b"case collides on macOS")]):
            with self.subTest(members=members[0][0]):
                self.add_wheel("other-1.0-py3-none-any.whl", members)
                self.refused()
                self.sources["wheels"].pop()

    def components(self, **changes):
        comps = {
            "cpython": {"artifact": "cpython.tar.gz", "artifact_sha256": self.sources["cpython"]["sha256"]},
            "demo-pkg": {"artifact": self.sources["wheels"][0]["name"], "artifact_sha256": self.sources["wheels"][0]["sha256"]},
            stage.MODEL: {"version": "r", "artifact": "weights", "artifact_sha256": hashlib.sha256(b"weights").hexdigest()}}
        comps.update(changes)
        return json.dumps({"components": {k: v for k, v in comps.items() if v is not None}}).encode()

    def check(self, lock_raw=None, approved=None, model=None):
        lock_raw = lock_raw or self.components()
        lock = self.root / "lock.json"
        lock.write_bytes(lock_raw)
        folder = self.root / "model"
        folder.mkdir(exist_ok=True)
        (folder / "weights").write_bytes(b"weights")
        entry = {"name": "weights", "url": "https://example.com/weights", "bytes": 7,
                 "sha256": hashlib.sha256(b"weights").hexdigest()}
        self.sources["model"]["files"] = [entry]
        worker = self.root / "worker.py"
        worker.write_text(f"REVISION = 'r'\nASSETS = {model or {'weights': (7, entry['sha256'])}!r}\nimport numpy\n")
        inputs.check(self.sources, self.downloads, folder, lock, approved or unpack.sha(lock_raw), worker)

    def test_inputs_bound_to_the_lock_and_worker_pins(self):
        self.check()
        with self.assertRaisesRegex(ValueError, "approved digest"):
            self.check(approved="0" * 64)
        with self.assertRaisesRegex(ValueError, "different archives"):
            self.check(lock_raw=self.components(**{"cpython": {"artifact": "cpython.tar.gz", "artifact_sha256": "1" * 64}}))
        with self.assertRaisesRegex(ValueError, "worker pins"):
            self.check(model={"weights": (7, "2" * 64)})
        (self.downloads / self.sources["wheels"][0]["name"]).write_bytes(b"other bytes")
        with self.assertRaisesRegex(ValueError, "wrong size|digest"):
            self.check()

    def test_lock_names_the_pinned_model(self):
        weights = hashlib.sha256(b"weights").hexdigest()
        with self.assertRaisesRegex(ValueError, "no model component"):
            self.check(lock_raw=self.components(**{stage.MODEL: None}))
        for model in ({"version": "other", "artifact": "weights", "artifact_sha256": weights},
                      {"version": "r", "artifact": "weights", "artifact_sha256": "3" * 64},
                      {"version": "r", "artifact": "other", "artifact_sha256": weights}):
            with self.subTest(model=model), self.assertRaisesRegex(ValueError, "pinned model differ"):
                self.check(lock_raw=self.components(**{stage.MODEL: model}))
        # The model's weights are not a pinned archive of any other component.
        with self.assertRaisesRegex(ValueError, "different archives"):
            self.check(lock_raw=self.components(**{"demo-pkg": {"artifact": "weights", "artifact_sha256": weights}}))

    def notice_files(self, entries):
        # The rows make_lock.generate keeps for notice entries, by staged name.
        return {"share/licenses/" + dest: {"root": "notices", "path": dest, "component": n["component"]}
                for n in entries for dest in n["members"].values()}

    def test_cpython_notices_cover_every_listed_library(self):
        names = sorted(n for names in make_lock.CPYTHON_LIBRARIES.values() for n in names)
        pinned = [{"component": "cpython", "members": {"": "cpython/" + n}} for n in names]
        files = self.notice_files(pinned)
        self.assertEqual(make_lock.cpython_notices({"notices": pinned}, files),
                         ["lib/python3.12/LICENSE.txt"] + ["share/licenses/cpython/" + n for n in names])
        # Pinned but not kept, or kept outside share/licenses/cpython/.
        for dest, kept in (("cpython/LICENSE.zlib.txt", False), ("zlib/LICENSE.zlib.txt", True)):
            extra = [{"component": "cpython", "members": {"": dest}}]
            with self.subTest(dest=dest), self.assertRaisesRegex(ValueError, "lands nowhere"):
                make_lock.cpython_notices({"notices": pinned + extra}, {**files, **(self.notice_files(extra) if kept else {})})
        extra = [{"component": "cpython", "members": {"": "cpython/LICENSE.zlib.txt"}}]
        with self.assertRaisesRegex(ValueError, "for no listed library"):
            make_lock.cpython_notices({"notices": pinned + extra}, {**files, **self.notice_files(extra)})
        fewer = [n for n in pinned if n["members"][""] != "cpython/LICENSE.sqlite.txt"]
        with self.assertRaisesRegex(ValueError, "no license notice for CPython library sqlite"):
            make_lock.cpython_notices({"notices": fewer}, self.notice_files(fewer))

    def test_model_component_from_its_card(self):
        folder = "share/licenses/" + stage.MODEL + "/"
        pinned = [{"component": stage.MODEL, "members": {"": stage.MODEL + "/" + n}} for n in make_lock.MODEL_NOTICES]
        sources = {"notices": pinned, "model": {"revision": "r", "files": [
            {"name": "config.json", "sha256": "2" * 64}, {"name": "model.safetensors", "sha256": "1" * 64}]}}
        files = self.notice_files(pinned)
        data = {folder + "LICENSE-2.0.txt": b"license text", folder + "README.md": b"---\nlicense: apache-2.0\ntags:\n- mlx\n---\n# card\n"}
        self.assertEqual(make_lock.model_component(sources, files, data), {
            "version": "r", "artifact": "model.safetensors", "artifact_sha256": "1" * 64, "license": "Apache-2.0",
            "notices": [folder + "LICENSE-2.0.txt", folder + "README.md"]})
        for card in (b"---\nlicense: mit\n---\n", b"---\ntags: []\n---\nlicense: apache-2.0\n", b"license: apache-2.0\n"):
            with self.subTest(card=card), self.assertRaisesRegex(ValueError, "another license"):
                make_lock.model_component(sources, files, {**data, folder + "README.md": card})
        extra = {folder + "NOTICE": {"root": "notices", "path": stage.MODEL + "/NOTICE", "component": stage.MODEL}}
        for changed in ({**files, **extra}, {p: r for p, r in files.items() if not p.endswith("README.md")}):
            with self.subTest(files=sorted(changed)), self.assertRaisesRegex(ValueError, "unexpected notices"):
                make_lock.model_component(sources, changed, data)
        sources["model"]["files"].pop()
        with self.assertRaisesRegex(ValueError, "no pinned model.safetensors"):
            make_lock.model_component(sources, files, data)

    def test_committed_lock_job_digest_and_sources_agree(self):
        raw = (HERE / "teale-qwen-runtime-v1.json").read_bytes()
        lock = json.loads(raw)
        self.assertEqual(make_lock.serialize(lock), raw)
        job = (HERE.parents[1] / ".github/workflows/mac-app-release.yml").read_text()
        self.assertEqual(re.findall(r"QWEN_LOCK_SHA256: ([0-9a-f]{64})", job), [unpack.sha(raw)])
        sources = unpack.load_sources(HERE / "sources.json")
        pinned = {e["name"]: e["sha256"] for e in [sources["cpython"], *sources["wheels"]]}
        self.assertEqual(pinned, {c["artifact"]: c["artifact_sha256"] for n, c in lock["components"].items() if n != stage.MODEL})
        self.assertNotIn("lib/libpython3.12.dylib", {r["path"] for r in lock["files"]})

    def test_committed_lock_ships_the_notices(self):
        lock = json.loads((HERE / "teale-qwen-runtime-v1.json").read_bytes())
        sources = unpack.load_sources(HERE / "sources.json")
        rows = {"share/licenses/" + r["path"]: r for r in lock["files"] if r["root"] == "notices"}
        self.assertEqual(rows.keys(), {"share/licenses/" + d for n in sources["notices"] for d in n["members"].values()})
        self.assertEqual(lock["components"]["cpython"]["notices"], ["lib/python3.12/LICENSE.txt"] + sorted(
            "share/licenses/cpython/" + n for names in make_lock.CPYTHON_LIBRARIES.values() for n in names))
        folder = "share/licenses/" + stage.MODEL + "/"
        weights, = (f for f in sources["model"]["files"] if f["name"] == "model.safetensors")
        self.assertEqual(lock["components"][stage.MODEL], {
            "version": sources["model"]["revision"], "artifact": "model.safetensors", "artifact_sha256": weights["sha256"],
            "license": "Apache-2.0", "notices": [folder + "LICENSE-2.0.txt", folder + "README.md"]})
        self.assertEqual(sorted(p for p, r in rows.items() if r["component"] == stage.MODEL),
                         lock["components"][stage.MODEL]["notices"])
        self.assertEqual([r for r in lock["files"] if r["component"] == stage.MODEL and r["root"] != "notices"], [])
        # Each new notice is one raw file at a pinned revision, and the lock holds its bytes.
        for n in sources["notices"]:
            if n["component"] in ("cpython", stage.MODEL):
                dest, = n["members"].values()
                self.assertEqual((rows["share/licenses/" + dest]["bytes"], rows["share/licenses/" + dest]["sha256"]),
                                 (n["bytes"], n["sha256"]))
                self.assertRegex(n["url"], r"^https://(raw\.githubusercontent\.com/astral-sh/python-build-standalone/[0-9a-f]{40}/"
                                 r"LICENSE\.[a-z0-9.-]+\.txt|huggingface\.co/mlx-community/Qwen3-ASR-1\.7B-8bit/resolve/"
                                 + sources["model"]["revision"] + r"/README\.md|www\.apache\.org/licenses/LICENSE-2\.0\.txt)$")


if __name__ == "__main__":
    unittest.main()
