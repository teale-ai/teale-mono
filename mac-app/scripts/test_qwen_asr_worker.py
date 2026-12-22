"""Portable tests. NumPy is real; the recognizer is a strict in-memory double."""
import hashlib
import io
from pathlib import Path
import signal
import struct
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import numpy as np
import qwen_asr_worker as worker


class Engine:
    def __init__(self, text="你好。"):
        self.text = text
        self.calls = 0

    def generate(self, audio, *, language, temperature, max_tokens, chunk_duration,
                 batch_size, stream, verbose):
        self.calls += 1
        if (language, temperature, max_tokens, chunk_duration, batch_size, stream, verbose) != (
                "zh", 0.0, 512, 30.0, 1, False, False):
            raise AssertionError("unexpected generation arguments")
        self.samples = audio
        return SimpleNamespace(text=self.text.strip(), language=["Chinese"], generation_tokens=4,
                               segments=[dict(language="Chinese", start=0, end=len(audio) / 16_000, text=self.text)])


def frame(payload):
    return struct.pack(">I", len(payload)) + payload


# The app's half of the reply framing: status byte, 4-byte length, text.
def answer(text):
    return b"\x00" + struct.pack(">I", len(text)) + text


FAILED = b"\x01\x00\x00\x00\x00"


class AutoEngine:
    """The runtime with no language: it reports the name the model said."""
    def __init__(self, name="Portuguese", text="Bom dia."):
        self.name, self.text = name, text
        self.calls = 0

    def generate(self, audio, *, language, temperature, max_tokens, chunk_duration,
                 batch_size, stream, verbose):
        self.calls += 1
        if (language, temperature, max_tokens, chunk_duration, batch_size, stream, verbose) != (
                None, 0.0, 512, 30.0, 1, False, False):
            raise AssertionError("unexpected generation arguments")
        return SimpleNamespace(text=self.text.strip(), language=[self.name], generation_tokens=4,
                               segments=[dict(language=self.name, start=0, end=len(audio) / 16_000, text=self.text)])


def auto_frame(payload):
    return struct.pack(">I", 1 << 24 | len(payload)) + payload


def detected(code, text):
    return b"\x02" + struct.pack(">I", len(text)) + code.ljust(3, b"\0") + text


# The names of the pinned runtime's language table (mlx-audio 0.6.9
# qwen3_asr.py, without its "tl" alias) and the codes the gateway accepts.
RUNTIME_NAMES = (
    ("ar", "Arabic"), ("cs", "Czech"), ("da", "Danish"), ("de", "German"), ("el", "Greek"),
    ("en", "English"), ("es", "Spanish"), ("fa", "Persian"), ("fi", "Finnish"), ("fil", "Filipino"),
    ("fr", "French"), ("hi", "Hindi"), ("hu", "Hungarian"), ("id", "Indonesian"), ("it", "Italian"),
    ("ja", "Japanese"), ("ko", "Korean"), ("mk", "Macedonian"), ("ms", "Malay"), ("nl", "Dutch"),
    ("pl", "Polish"), ("pt", "Portuguese"), ("ro", "Romanian"), ("ru", "Russian"), ("sv", "Swedish"),
    ("th", "Thai"), ("tr", "Turkish"), ("vi", "Vietnamese"), ("yue", "Cantonese"), ("zh", "Chinese"),
)


class WorkerTests(unittest.TestCase):
    def test_real_pcm_conversion_and_explicit_generation_language(self):
        engine = Engine()
        self.assertEqual(worker.transcribe(engine, struct.pack("<hhh", -32768, 0, 32767)), "你好。".encode())
        np.testing.assert_array_equal(engine.samples, [-1.0, 0.0, 32767 / 32768])
        self.assertEqual(engine.samples.dtype, np.float32)
        self.assertEqual(engine.calls, 1)

    def test_limits(self):
        engine = Engine()
        for pcm in (b"", b"x", bytes(worker.MAX_PCM + 2)):
            with self.subTest(length=len(pcm)), self.assertRaises(worker.RequestFailed):
                worker.transcribe(engine, pcm)
        self.assertEqual(engine.calls, 0)
        self.assertTrue(worker.transcribe(engine, bytes(worker.MAX_PCM)))
        self.assertEqual(engine.calls, 1)
        for text in ("界" * 2731, "bad\x00text", "x" * 8193):
            with self.assertRaises(worker.RequestFailed):
                worker.transcribe(Engine(text), b"\0\0")

    def test_empty_result_is_preserved(self):
        self.assertEqual(worker.transcribe(Engine("  "), b"\0\0"), b"")

    def test_wrong_language_or_partial_generation_is_rejected(self):
        pcm = b"\0\0"
        engine = Engine()
        for field, value in (("language", ["English"]), ("language", []), ("segments", []),
                             ("generation_tokens", 512), ("text", "different")):
            result = engine.generate(np.zeros(1), language="zh", temperature=0, max_tokens=512,
                                     chunk_duration=30, batch_size=1, stream=False, verbose=False)
            setattr(result, field, value)
            with patch.object(engine, "generate", return_value=result), self.assertRaises(worker.RequestFailed):
                worker.transcribe(engine, pcm)

    def test_one_reply_per_frame_and_eof(self):
        sink = io.BytesIO()
        engine = Engine()
        worker.serve(engine, io.BytesIO(frame(b"\0\0") * 2), sink)
        self.assertEqual(engine.calls, 2)
        self.assertEqual(sink.getvalue(), worker.READY + answer("你好。".encode()) * 2)

    def serve_twice(self, spoil):
        """Serve two requests on one loop; `spoil` changes the first result only."""
        engine = Engine()
        generate = engine.generate

        def first_spoiled(audio, **kwargs):
            result = generate(audio, **kwargs)
            if engine.calls == 1:
                spoil(result)
            return result

        sink = io.BytesIO()
        with patch.object(engine, "generate", side_effect=first_spoiled):
            worker.serve(engine, io.BytesIO(frame(b"\0\0") * 2), sink)
        self.assertEqual(engine.calls, 2)
        return sink.getvalue()

    def test_token_limit_output_fails_only_that_request(self):
        replies = self.serve_twice(lambda result: setattr(result, "generation_tokens", worker.MAX_TOKENS))
        self.assertEqual(replies, worker.READY + FAILED + answer("你好。".encode()))

    def test_two_segment_output_fails_only_that_request(self):
        replies = self.serve_twice(lambda result: setattr(result, "segments", result.segments * 2))
        self.assertEqual(replies, worker.READY + FAILED + answer("你好。".encode()))

    def test_every_result_check_fails_only_its_request(self):
        def text(value):
            def spoil(result):
                result.text = result.segments[0]["text"] = value
            return spoil

        for name, spoil in (("language", lambda result: setattr(result, "language", ["English"])),
                            ("no segment", lambda result: setattr(result, "segments", [])),
                            ("segment fields", lambda result: result.segments[0].pop("language")),
                            ("tokens type", lambda result: setattr(result, "generation_tokens", None)),
                            ("oversized", text("界" * 2731)), ("control", text("bad\x00text")),
                            ("not UTF-8", text("\ud800"))):
            with self.subTest(name):
                self.assertEqual(self.serve_twice(spoil), worker.READY + FAILED + answer("你好。".encode()))

    def test_engine_error_still_ends_the_worker(self):
        engine = Engine()
        sink = io.BytesIO()
        with patch.object(engine, "generate", side_effect=RuntimeError), self.assertRaises(RuntimeError):
            worker.serve(engine, io.BytesIO(frame(b"\0\0") * 2), sink)
        signal.alarm(0)
        self.assertEqual(sink.getvalue(), worker.READY)

    def test_malformed_frames_never_reach_inference(self):
        for data in (b"\0", frame(b""), frame(b"x"), struct.pack(">I", worker.MAX_PCM + 2),
                     struct.pack(">I", 4) + b"\0\0"):
            engine = Engine()
            sink = io.BytesIO()
            with self.assertRaises((ValueError, EOFError, struct.error)):
                worker.serve(engine, io.BytesIO(data), sink)
            signal.alarm(0)
            self.assertEqual(engine.calls, 0)
            self.assertEqual(sink.getvalue(), worker.READY)

    def test_every_runtime_name_maps_to_its_code(self):
        self.assertEqual(len(RUNTIME_NAMES), 30)
        self.assertEqual(worker.CODES, {name: code for code, name in RUNTIME_NAMES})
        for code, name in RUNTIME_NAMES:
            with self.subTest(name):
                self.assertEqual(worker.detect(AutoEngine(name, "text"), b"\0\0"), (code, b"text"))

    def test_auto_without_speech_is_an_empty_answer(self):
        for name in (None, "English"):
            with self.subTest(name):
                self.assertEqual(worker.detect(AutoEngine(name, " "), b"\0\0"), ("und", b""))

    def test_auto_answers_without_a_known_single_language_fail(self):
        engine = AutoEngine()
        result = engine.generate(np.zeros(1), language=None, temperature=0.0, max_tokens=512,
                                 chunk_duration=30.0, batch_size=1, stream=False, verbose=False)
        for name, spoil in (("no name", lambda r: (setattr(r, "language", [None]), r.segments[0].update(language=None))),
                            ("unknown name", lambda r: (setattr(r, "language", ["Hebrew"]), r.segments[0].update(language="Hebrew"))),
                            ("alias", lambda r: (setattr(r, "language", ["tl"]), r.segments[0].update(language="tl"))),
                            ("lower case", lambda r: (setattr(r, "language", ["english"]), r.segments[0].update(language="english"))),
                            ("two segments", lambda r: (setattr(r, "language", ["Portuguese"] * 2), setattr(r, "segments", r.segments * 2))),
                            ("no language list", lambda r: setattr(r, "language", "Portuguese")),
                            ("token cap", lambda r: setattr(r, "generation_tokens", worker.MAX_TOKENS)),
                            ("byte cap", lambda r: (setattr(r, "text", "界" * 2731), r.segments[0].update(text="界" * 2731)))):
            spoiled = SimpleNamespace(**vars(result))
            spoiled.segments = [dict(segment) for segment in result.segments]
            spoil(spoiled)
            with self.subTest(name), patch.object(engine, "generate", return_value=spoiled), \
                    self.assertRaises(worker.RequestFailed):
                worker.detect(engine, b"\0\0")

    def test_selector_picks_the_call_and_the_reply(self):
        forced, auto, calls = Engine(), AutoEngine(), []

        def generate(audio, *, language, **kwargs):
            calls.append(language)
            return (forced if language == "zh" else auto).generate(audio, language=language, **kwargs)

        sink = io.BytesIO()
        source = io.BytesIO(frame(b"\0\0") + auto_frame(b"\0\0") + frame(b"\0\0"))
        worker.serve(SimpleNamespace(generate=generate), source, sink)
        self.assertEqual(calls, ["zh", None, "zh"])
        self.assertEqual(sink.getvalue(), worker.READY + answer("你好。".encode()) + detected(b"pt", b"Bom dia.")
                         + answer("你好。".encode()))

    def test_failed_auto_request_keeps_the_worker(self):
        engine = AutoEngine("Hebrew")
        sink = io.BytesIO()
        worker.serve(engine, io.BytesIO(auto_frame(b"\0\0") * 2), sink)
        self.assertEqual(sink.getvalue(), worker.READY + FAILED * 2)
        self.assertEqual(engine.calls, 2)

    def test_unknown_selector_never_reaches_inference(self):
        for selector in (2, 0x41, 0xFF):
            engine = Engine()
            sink = io.BytesIO()
            with self.subTest(selector), self.assertRaises(ValueError):
                worker.serve(engine, io.BytesIO(struct.pack(">I", selector << 24 | 2) + b"\0\0"), sink)
            signal.alarm(0)
            self.assertEqual(engine.calls, 0)
            self.assertEqual(sink.getvalue(), worker.READY)

    def test_warm_up_keeps_the_forced_language(self):
        # One second of silence under auto names no language; the warm-up
        # stays forced, so it answers empty and the worker becomes ready.
        self.assertIn("transcribe", worker.load.__code__.co_names)
        self.assertNotIn("detect", worker.load.__code__.co_names)
        self.assertEqual(worker.transcribe(Engine(""), bytes(32_000)), b"")
        self.assertEqual(worker.READY, b"QWEN-ASR-3\n")

    def test_plain_prefix_bootstrap_excludes_zip_and_site_hooks(self):
        worker_file = "/Private Trial/Teale.app/Contents/Resources/qwen_asr_worker.py"
        root = str(Path(worker_file).parent / "QwenRuntime")
        stdlib = root + "/lib/python3.12"

        def runtime():
            return SimpleNamespace(version_info=(3, 12, 13), prefix=root, exec_prefix=root, base_prefix=root,
                                   base_exec_prefix=root, executable=root + "/bin/python3.12",
                                   flags=SimpleNamespace(isolated=True, no_site=True, dont_write_bytecode=True),
                                   path=[root + "/lib/python312.zip", stdlib, stdlib + "/lib-dynload"])

        r = runtime()
        self.assertEqual(worker.bootstrap(worker_file, r), root)
        self.assertEqual(r.path, [stdlib, stdlib + "/lib-dynload", stdlib + "/site-packages"])
        for field, value in (("executable", "/usr/bin/python3"), ("base_prefix", "/venv"),
                             ("version_info", (3, 12, 12)), ("path", [stdlib, ""]),
                             ("path", [stdlib, "/external/site-packages"])):
            with self.subTest(field=field, value=value):
                r = runtime()
                setattr(r, field, value)
                with self.assertRaises(RuntimeError):
                    worker.bootstrap(worker_file, r)
        for flag in ("isolated", "no_site", "dont_write_bytecode"):
            r = runtime()
            setattr(r.flags, flag, False)
            with self.assertRaises(RuntimeError):
                worker.bootstrap(worker_file, r)

    def test_external_module_origins_and_linked_packages_fail(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve() / "QwenRuntime"
            root.mkdir()
            worker_file = root.parent / "qwen_asr_worker.py"
            (root / "alias").symlink_to(root.parent, target_is_directory=True)
            for path in ("", str(root.parent / "module.py"), str(root / "alias/elsewhere.py")):
                with self.assertRaises(RuntimeError):
                    worker.check_origin(path, root, worker_file)
            worker.check_origin(root / "lib/stdlib.py", root, worker_file)

    def test_snapshot_must_have_exact_contents(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp).resolve() / worker.REVISION
            folder.mkdir()
            asset = folder / "model.safetensors"
            asset.write_bytes(b"test")
            manifest = {asset.name: (4, hashlib.sha256(b"test").hexdigest())}
            with patch.object(worker, "ASSETS", manifest):
                worker.verify_snapshot(folder)
                (folder / "unexpected.py").touch()
                with self.assertRaises(ValueError):
                    worker.verify_snapshot(folder)
                (folder / "unexpected.py").unlink()
                asset.write_bytes(b"fail")
                with self.assertRaises(ValueError):
                    worker.verify_snapshot(folder)
                asset.rename(folder.parent / "external")
                asset.symlink_to(folder.parent / "external")
                with self.assertRaises(ValueError):
                    worker.verify_snapshot(folder)

    def test_missing_assets_or_runtime_never_emits_ready(self):
        run = subprocess.run([sys.executable, "-IB", worker.__file__, "/nonexistent-snapshot"],
                             input=b"", capture_output=True, timeout=20)
        self.assertNotEqual(run.returncode, 0)
        self.assertEqual((run.stdout, run.stderr), (b"", b""))


if __name__ == "__main__":
    unittest.main()
