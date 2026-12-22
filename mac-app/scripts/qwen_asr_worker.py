"""Private local Qwen worker. stdin/stdout are app-owned framed pipes."""
import sys


def bootstrap(worker, runtime):
    # Only the built-in sys module is needed to reject a host prefix/search
    # path. -S keeps site initialization and .pth processing out of startup.
    if (not worker.startswith("/") or not worker.endswith("/Contents/Resources/qwen_asr_worker.py")
            or runtime.version_info[:3] != (3, 12, 13) or not runtime.flags.isolated
            or not runtime.flags.no_site or not runtime.flags.dont_write_bytecode):
        raise RuntimeError("invalid worker startup")
    prefix = worker.rsplit("/", 1)[0] + "/QwenRuntime"
    stdlib = prefix + "/lib/python3.12"
    paths = [stdlib, stdlib + "/lib-dynload", stdlib + "/site-packages"]
    if (runtime.executable != prefix + "/bin/python3.12"
            or any(p != prefix for p in (runtime.prefix, runtime.exec_prefix,
                                         runtime.base_prefix, runtime.base_exec_prefix))
            or stdlib not in runtime.path or not set(runtime.path) <= {*paths, prefix + "/lib/python312.zip"}):
        raise RuntimeError("invalid bundled prefix")
    runtime.path[:] = paths
    return prefix


if __name__ == "__main__":
    try:
        bootstrap(__file__, sys)
    except RuntimeError:
        sys.exit(1)

import hashlib
import importlib.metadata
import os
from pathlib import Path
import platform
import resource
import signal
import stat
import struct

REVISION = "a8379a2e2f9e313c9292cdf1af4055ab56d50d55"
# mlx-community/Qwen3-ASR-1.7B-8bit, the complete set of loader inputs.
ASSETS = {
    "chat_template.json": (1161, "75a8cfca24f00de72d796fbfed6858fc9614ef3dabd8696684cc3bc03a9c58ff"),
    "config.json": (7188, "1b76b3b6c655fc54595da025f7a96474ad9fa86363303fbdd61a7d8483ccfaf7"),
    "generation_config.json": (142, "1da527824d81e07118facff437e03f2e24a23311e3bdeb2368973fe77e5f275c"),
    "merges.txt": (1671853, "8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5"),
    "model.safetensors": (2463307541, "bf304b009cc7eca79283056f787b44c952d24ac22cec787b39732bba3c23c13c"),
    "model.safetensors.index.json": (78968, "0a5d0ec11188602242ff81a9969883d0fdeb98cd5d85cd1413089d897c201af5"),
    "preprocessor_config.json": (330, "45e120a4eda2c20c5d7f2ea9354e63536bf35e27aa573fb7cdf78017b378770d"),
    "tokenizer_config.json": (12487, "4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c"),
    "vocab.json": (2776833, "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910"),
}
MAX_PCM = 960_000
MAX_TEXT = 8192
MAX_TOKENS = 512
READY = b"QWEN-ASR-3\n"
# A request's 4-byte header is a selector byte and a 3-byte length. FORCED
# pins Chinese as before; AUTO lets the model name the language.
FORCED, AUTO = 0, 1
# Each reply is a status byte and a 4-byte length: ANSWERED with the UTF-8
# text, or FAILED with none when only that request failed its checks. An AUTO
# request is answered DETECTED: a 3-byte NUL-padded language code, then the text.
ANSWERED, FAILED, DETECTED = 0, 1, 2
# The language names of the pinned runtime and the codes the app reports.
CODES = {
    "Arabic": "ar", "Czech": "cs", "Danish": "da", "German": "de", "Greek": "el", "English": "en",
    "Spanish": "es", "Persian": "fa", "Finnish": "fi", "Filipino": "fil", "French": "fr", "Hindi": "hi",
    "Hungarian": "hu", "Indonesian": "id", "Italian": "it", "Japanese": "ja", "Korean": "ko",
    "Macedonian": "mk", "Malay": "ms", "Dutch": "nl", "Polish": "pl", "Portuguese": "pt",
    "Romanian": "ro", "Russian": "ru", "Swedish": "sv", "Thai": "th", "Turkish": "tr",
    "Vietnamese": "vi", "Cantonese": "yue", "Chinese": "zh",
}
# An AUTO request with no speech: empty text, no language.
UNDETERMINED = "und"


class RequestFailed(ValueError):
    """This request failed its checks; the same process serves the next one."""


def verify_snapshot(folder):
    # Release staging materializes regular files inside the signed app.
    if folder.name != REVISION or folder != folder.resolve(strict=True):
        raise ValueError
    entries = {p.name for p in folder.iterdir()}
    if entries != ASSETS.keys():
        raise ValueError
    for name in entries:
        path = folder / name
        if not stat.S_ISREG(path.lstat().st_mode):
            raise ValueError
        size, digest = ASSETS[name]
        with path.open("rb") as asset:
            if os.fstat(asset.fileno()).st_size != size:
                raise ValueError
            if hashlib.file_digest(asset, "sha256").hexdigest() != digest:
                raise ValueError


def check_origin(path, prefix, worker):
    path = Path(path)
    if not path.is_absolute() or path.resolve() != path or not (path.is_relative_to(prefix) or path == worker):
        raise RuntimeError("external Python origin")


def check_modules(prefix, worker):
    for entry in sys.path:
        check_origin(entry, prefix, worker)
    for module in list(sys.modules.values()):
        if module is None:
            continue
        state = vars(module)
        origin = getattr(state.get("__spec__"), "origin", None)
        if origin not in (None, "built-in", "frozen"):
            check_origin(origin, prefix, worker)
        if state.get("__file__"):
            check_origin(state["__file__"], prefix, worker)
        for path in state.get("__path__", ()):
            check_origin(path, prefix, worker)


def guard_imports(prefix, worker):
    def audit(event, args):
        if event == "import" and args[1] is not None:
            check_origin(args[1], prefix, worker)
        elif event == "exec":
            filename = args[0].co_filename
            if not (filename.startswith("<") and filename.endswith(">")):
                check_origin(filename, prefix, worker)
    sys.addaudithook(audit)


def load(folder):
    if (platform.system() != "Darwin" or platform.machine() != "arm64"
            or int(platform.mac_ver()[0].split(".")[0]) < 27
            or os.environ.get("HF_HUB_OFFLINE") != "1" or os.environ.get("TRANSFORMERS_OFFLINE") != "1"):
        raise RuntimeError
    worker = Path(__file__)
    prefix = Path(bootstrap(str(worker), sys))
    if (prefix.resolve(strict=True) != prefix or worker.resolve(strict=True) != worker
            or folder != worker.parent / "QwenASR" / REVISION
            or os.environ.get("HOME") != "/var/empty"
            or any(k.startswith(("PYTHON", "DYLD_")) for k in os.environ)):
        raise RuntimeError
    check_modules(prefix, worker)
    guard_imports(prefix, worker)
    verify_snapshot(folder)
    if (importlib.metadata.version("mlx-audio"), importlib.metadata.version("mlx")) != ("0.6.9", "0.32.5"):
        raise RuntimeError
    runtime = importlib.metadata.distribution("mlx-audio")
    for name, digest in {
        "stt/models/qwen3_asr/qwen3_asr.py": "6aea07428dd7152e9068e22d47fa4a2f66eb4c492500b5e6a248729058da2bce",
        "stt/utils.py": "3a586ccd7582e335b0b19c0e0814193cc51bcea968182532517507fbc6414f67",
        "utils.py": "2e3fa88e38fd05c42aecada47f3bc75944aeaada6e97aad1b6378d13ab17cfe0",
    }.items():
        path = runtime.locate_file("mlx_audio/" + name)
        check_origin(path, prefix, worker)
        if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise ValueError
    import mlx.core as mx
    from mlx_audio.stt.utils import load_model

    if not mx.metal.is_available():
        raise RuntimeError
    mx.set_memory_limit(6 * 1024**3)
    mx.set_cache_limit(256 * 1024**2)
    from transformers import AutoTokenizer, WhisperFeatureExtractor

    # 0.6.9's post-load hook supplies trust_remote_code=True. Constrain both
    # factories in this dedicated process before the first load.
    def offline_loader(factory):
        def from_snapshot(path, **kwargs):
            if path != str(folder):
                raise ValueError
            kwargs.update(trust_remote_code=False, local_files_only=True)
            return factory(path, **kwargs)
        return staticmethod(from_snapshot)

    for factory in (AutoTokenizer, WhisperFeatureExtractor):
        factory.from_pretrained = offline_loader(factory.from_pretrained)
    model = load_model(folder, strict=True, lazy=False)
    # Exercise tokenizer, feature extractor and GPU before publishing readiness.
    transcribe(model, bytes(32_000))
    check_modules(prefix, worker)
    return model


def generate(model, pcm, language):
    if not 0 < len(pcm) <= MAX_PCM or len(pcm) % 2:
        raise RequestFailed
    import numpy as np

    audio = np.frombuffer(pcm, dtype="<i2").astype(np.float32)
    audio *= 1.0 / 32768
    return model.generate(audio, language=language, temperature=0.0, max_tokens=MAX_TOKENS,
                          chunk_duration=30.0, batch_size=1, stream=False, verbose=False)


def transcribe(model, pcm):
    result = generate(model, pcm, "zh")
    try:
        return checked(result, len(pcm), "Chinese")
    except Exception as error:
        # A result that fails a check fails this request only. An error
        # raised by the engine itself ends the process; the app starts anew.
        raise RequestFailed from error


def detect(model, pcm):
    """The model names the language (the runtime wants None): (code, text)."""
    result = generate(model, pcm, None)
    try:
        name, = result.language
        text = checked(result, len(pcm), name)
        # A name outside the table fails; so does text without a name.
        code = UNDETERMINED if name is None else CODES[name]
        if name is None and text:
            raise ValueError
        return (code if text else UNDETERMINED), text
    except Exception as error:
        raise RequestFailed from error


def checked(result, size, language):
    if result.language != [language] or len(result.segments) != 1:
        raise ValueError
    segment = result.segments[0]
    if (segment["language"] != language or segment["start"] != 0
            or not 0 < segment["end"] <= size / 32_000
            or type(result.generation_tokens) is not int
            or not 0 <= result.generation_tokens < MAX_TOKENS):
        raise ValueError
    text = result.text
    if not isinstance(text, str) or text != segment["text"].strip() or len(text) > MAX_TEXT:
        raise ValueError
    if any(ord(c) < 32 and c not in "\n\t\r" for c in text):
        raise ValueError
    encoded = text.encode("utf-8")
    if len(encoded) > MAX_TEXT:
        raise ValueError
    # Empty speech is an empty successful recognition; the gateway owns no_speech.
    return encoded


def serve(model, source, sink):
    sink.write(READY)
    sink.flush()
    while True:
        header = source.read(4)
        if not header:
            return
        word, = struct.unpack(">I", header)
        selector, length = word >> 24, word & 0xFFFFFF
        if selector not in (FORCED, AUTO) or not 0 < length <= MAX_PCM or length % 2:
            raise ValueError
        signal.alarm(30)
        pcm = source.read(length)
        if len(pcm) != length:
            raise EOFError
        try:
            if selector == FORCED:
                status, code, text = ANSWERED, b"", transcribe(model, pcm)
            else:
                language, text = detect(model, pcm)
                status, code = DETECTED, language.encode().ljust(3, b"\0")
        except RequestFailed:
            status, code, text = FAILED, b"", b""
        sink.write(struct.pack(">BI", status, len(text)) + code + text)
        sink.flush()
        signal.alarm(0)
        del pcm, text


def main():
    # Suppress native-library chatter as well as Python output. Only this
    # private descriptor can write to the app's reply stream.
    with os.fdopen(os.dup(1), "wb") as sink, open(os.devnull, "wb") as quiet:
        os.dup2(quiet.fileno(), 1)
        os.dup2(quiet.fileno(), 2)
        resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
        signal.signal(signal.SIGALRM, signal.SIG_DFL)
        signal.alarm(120)
        model = load(Path(sys.argv[1]))
        signal.alarm(0)
        serve(model, sys.stdin.buffer, sink)


if __name__ == "__main__":
    try:
        main()
    except BaseException:
        os._exit(1)
