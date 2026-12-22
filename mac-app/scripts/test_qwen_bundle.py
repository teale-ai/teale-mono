"""Offline packaging checks using inert bytes and recorded codesign responses."""
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import qwen_bundle as bundle


class BundleTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.app = self.root / "Trial App/Teale.app"
        self.resources = self.app / "Contents/Resources"
        self.prefix = self.resources / "QwenRuntime"
        self.main = self.app / "Contents/MacOS/Teale"
        self.cli = self.main.with_name("teale-cli")
        self.lib = "lib/libpython3.12.dylib"
        self.plugin = "lib/python3.12/site-packages/mlx/extension"
        deps = {bundle.EXE: [self.lib], self.plugin: [self.lib], self.lib: []}
        self.inventory = {"native_loads": {p: {"arm64": d} for p, d in deps.items()}}
        for p in [self.prefix / name for name in deps] + [self.main, self.cli]:
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(bytes.fromhex("cffaedfe") + b"inert fixture")
        self.resource_bundle = self.resources / "Shaders.bundle"
        self.resource_bundle.mkdir()
        self.identity = "Developer ID Application: Test (ABCDEFGHIJ)"
        self.team = "ABCDEFGHIJ"

    def test_content_inventory_and_inside_out_order(self):
        plan = bundle.native_plan(self.app, self.inventory, True)
        self.assertEqual(plan, [self.prefix / self.lib, self.prefix / self.plugin, self.prefix / bundle.EXE,
                                self.cli, self.resource_bundle, self.app])
        self.cli.unlink()
        with self.assertRaisesRegex(ValueError, "native content"):
            bundle.native_plan(self.app, self.inventory, True)
        self.assertNotIn(self.cli, bundle.native_plan(self.app, self.inventory, False))
        self.inventory["native_loads"].pop(self.plugin)
        with self.assertRaisesRegex(ValueError, "native content"):
            bundle.native_plan(self.app, self.inventory, False)

    def test_reject_unexpected_native_missing_native_or_links(self):
        extra = self.resource_bundle / "data"
        extra.write_bytes(bytes.fromhex("cafebabf"))
        with self.assertRaises(ValueError):
            bundle.native_plan(self.app, self.inventory, True)
        extra.unlink()
        extra.symlink_to(self.prefix)
        with self.assertRaises(ValueError):
            bundle.native_plan(self.app, self.inventory, True)
        extra.unlink()
        (self.prefix / self.plugin).write_bytes(b"unsigned text")
        with self.assertRaises(ValueError):
            bundle.native_plan(self.app, self.inventory, True)

    def test_kit_pin_is_the_committed_kit(self):
        kit = bundle.SCRIPTS.parent / "qwen"
        for name, expected in bundle.KIT_SHA.items():
            self.assertEqual(bundle.digest(kit / name), expected)

    def test_reviewed_kit_under_a_symlinked_temporary_directory(self):
        # macOS TMPDIR sits under /var, a link to /private/var.
        real = self.root / "private-tmp"
        real.mkdir()
        link = self.root / "tmp-link"
        link.symlink_to(real, target_is_directory=True)
        before = list(sys.path)
        with patch.object(tempfile, "tempdir", str(link)):
            with bundle.reviewed_kit(bundle.SCRIPTS.parent / "qwen", None) as stage:
                self.assertEqual(stage.native.EXE, bundle.EXE)
        self.assertEqual(sys.path, before)
        self.assertNotIn("native", sys.modules)
        self.assertEqual(list(real.iterdir()), [])

    def test_changed_kit_cannot_supply_verifier(self):
        (self.root / "stage.py").write_text("raise AssertionError")
        with self.assertRaisesRegex(ValueError, "unreviewed kit"):
            with bundle.reviewed_kit(self.root, self.root):
                self.fail("unreviewed verifier loaded")

    def test_sign_flags_and_strict_signature_checks(self):
        path = self.prefix / self.plugin
        path.chmod(0o444)
        with patch.object(bundle, "apple") as apple:
            bundle.sign(path, self.app, self.identity)
            self.assertEqual(apple.call_args.args, ("/usr/bin/codesign", "--force", "--sign", self.identity,
                                                    "--timestamp", "--options", "runtime", path))
            self.assertEqual(path.stat().st_mode & 0o777, 0o444)
            bundle.sign(self.app, self.app, self.identity)
            self.assertIn(str(bundle.ENTITLEMENTS), apple.call_args.args)

        req = bundle.identity_requirement(self.identity, self.team)
        for bad in ("-", "Apple Development: Test (ABCDEFGHIJ)", self.identity.replace(self.team, "ZZZZZZZZZZ")):
            with self.assertRaises(ValueError):
                bundle.identity_requirement(bad, self.team)
        good = ["Authority=" + self.identity, "TeamIdentifier=" + self.team,
                "CodeDirectory v=20500 flags=0x10000(runtime)", "Timestamp=fixture", "CDHash=" + "c"*40]
        def verify(messages, entitlements, target=path, changed_arch=None):
            calls = []
            def fake(*args):
                calls.append(args)
                out = err = b""
                if "-archs" in args:
                    out = b"arm64 x86_64"
                if "--verbose=4" in args:
                    err = "\n".join(messages if changed_arch is None or changed_arch in args else good).encode()
                if "--entitlements" in args:
                    out = plistlib.dumps(entitlements)
                return subprocess.CompletedProcess(args, 0, out, err)
            with patch.object(bundle, "apple", side_effect=fake):
                bundle.verify_code(target, self.app, self.identity, self.team, req)
            return calls

        calls = verify(good, {})
        self.assertIn("--strict", calls[0])
        self.assertIn("--all-architectures", calls[0])
        self.assertIn("-R=" + req, calls[0])
        outer = plistlib.loads(bundle.ENTITLEMENTS.read_bytes())
        self.assertIn("--deep", verify(good, outer, target=self.app)[0])
        for i in range(len(good)):
            with self.assertRaises(ValueError):
                verify(good[:i] + good[i+1:], {}, changed_arch="x86_64")
        with self.assertRaises(ValueError):
            verify(good, {"com.apple.security.cs.disable-library-validation": True})
        with self.assertRaises(ValueError):
            verify(good, {}, target=self.app)
        with self.assertRaises(ValueError):
            verify(good, {**outer, "com.apple.security.app-sandbox": 0}, target=self.app)

    def test_entitlements_are_read_as_xml(self):
        # Since macOS 12, codesign -d --entitlements - prints this [Dict] text
        # form unless --xml is given; plistlib cannot read it.
        outer = plistlib.loads(bundle.ENTITLEMENTS.read_bytes())
        text = ("[Dict]\n" + "".join(f"\t[Key] {k}\n\t[Value]\n\t\t[Bool] {str(v).lower()}\n"
                                     for k, v in outer.items())).encode()
        good = ["Authority=" + self.identity, "TeamIdentifier=" + self.team,
                "CodeDirectory v=20500 flags=0x10000(runtime)", "Timestamp=fixture", "CDHash=" + "c"*40]
        def codesign(honours_xml):
            def fake(*args):
                out = err = b""
                if "-archs" in args:
                    out = b"arm64"
                if "--verbose=4" in args:
                    err = "\n".join(good).encode()
                if "--entitlements" in args:
                    out = plistlib.dumps(outer) if honours_xml and "--xml" in args else text
                return subprocess.CompletedProcess(args, 0, out, err)
            return fake
        req = bundle.identity_requirement(self.identity, self.team)
        with patch.object(bundle, "apple", side_effect=codesign(True)), patch("sys.stdout"):
            bundle.verify_code(self.app, self.app, self.identity, self.team, req)
        with patch.object(bundle, "apple", side_effect=codesign(False)), self.assertRaises(ValueError):
            bundle.verify_code(self.app, self.app, self.identity, self.team, req)

    def test_shell_selects_qwen_only_for_complete_real_signing_inputs(self):
        script = bundle.SCRIPTS.parent / "bundle.sh"
        marker = self.root / "invoked"
        xcode = self.root / "xcodebuild"
        xcode.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$MARKER"\nexit 72\n')
        xcode.chmod(0o755)
        env = {"PATH": str(self.root) + ":/usr/bin:/bin", "MARKER": str(marker), "HOME": str(self.root)}
        inputs = dict(TEALE_QWEN_RUNTIME="/staged/QwenRuntime", TEALE_QWEN_SNAPSHOT="/snapshot",
                      TEALE_QWEN_LOCK="/lock", TEALE_QWEN_LOCK_SHA256="a"*64, TEALE_QWEN_KIT="/kit",
                      TEALE_QWEN_TEAM_ID=self.team, TEALE_QWEN_BUILD_PYTHON=sys.executable,
                      SIGNING_IDENTITY=self.identity)

        def run(extra):
            marker.unlink(missing_ok=True)
            result = subprocess.run(["/bin/bash", script], env={**env, **extra}, cwd=self.root, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            return marker.read_text() if marker.exists() else ""

        self.assertNotIn("CODE_SIGNING_ALLOWED", run({}))
        self.assertIn("platform=macOS", run({}))
        for invalid in ({"TEALE_QWEN_SNAPSHOT": ""}, {"TEALE_QWEN_RUNTIME": "/staged/QwenRuntime"},
                        {**inputs, "TEALE_QWEN_FRAMEWORK": "/framework"}, {**inputs, "SIGNING_IDENTITY": "-"},
                        {**inputs, "TEALE_QWEN_TEAM_ID": "1234567890"}, {**inputs, "TEALE_QWEN_LOCK_SHA256": ""}):
            self.assertEqual(run(invalid), "")
        self.assertIn("CODE_SIGNING_ALLOWED=NO", run(inputs))


if __name__ == "__main__":
    unittest.main()
