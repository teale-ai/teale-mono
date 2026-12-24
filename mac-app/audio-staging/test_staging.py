"""Offline preflight tests. No model download or application launch."""
from pathlib import Path
import os
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent


class Preflight(unittest.TestCase):
    def setUp(self):
        home = tempfile.TemporaryDirectory()
        self.addCleanup(home.cleanup)
        self.home = Path(home.name).resolve()
        self.cache = self.home / "Library/Application Support/Teale/whisperkit/models"
        self.addCleanup(os.umask, os.umask(0o077))

    def stage(self, script):
        with patch.object(Path, "home", return_value=self.home), \
             patch("subprocess.run", side_effect=AssertionError("unexpected download")):
            runpy.run_path(str(HERE / script))

    def test_unexpected_manifest_stops_before_download(self):
        with patch("subprocess.check_output", return_value=b'{"sha":"other","siblings":[]}'):
            with self.assertRaisesRegex(SystemExit, "Unexpected model manifest"):
                self.stage("stage_weights.py")

    def test_cache_symlink_rejected(self):
        self.cache.parent.mkdir(parents=True)
        self.cache.symlink_to(self.home)
        with patch("subprocess.check_output", side_effect=AssertionError("unexpected request")):
            for script in ("stage_tokenizer.py", "stage_weights.py"):
                with self.assertRaisesRegex(SystemExit, "symlink"):
                    self.stage(script)

    def test_incompatible_vocabulary_stops_before_download(self):
        model = self.cache / "argmaxinc/whisperkit-coreml/openai_whisper-large-v3-v20240930_turbo"
        model.mkdir(parents=True)
        (model / "config.json").write_text('{"vocab_size":1}')
        (model / "generation_config.json").write_text('{"lang_to_id":{}}')
        with self.assertRaisesRegex(SystemExit, "Unexpected model version"):
            self.stage("stage_tokenizer.py")

    def test_canary_requires_a_pinned_build_and_signer(self):
        script = str(HERE / "verify-canary.sh")
        subprocess.run(["bash", "-n", script], check=True)
        result = subprocess.run(["bash", script, "bad"], capture_output=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn(b"Usage", result.stderr)


if __name__ == "__main__":
    unittest.main()
