"""Build or verify a private Qwen app. Run with the trusted builder Python -I -B -S."""
import argparse
from contextlib import contextmanager
import hashlib
import importlib.util
from pathlib import Path
import json
import os
import plistlib
import re
import runpy
import shutil
import stat
import subprocess
import sys
import tempfile
from graphlib import TopologicalSorter

SCRIPTS = Path(__file__).resolve().parent
WORKER = SCRIPTS / "qwen_asr_worker.py"
ENTITLEMENTS = SCRIPTS.parent / "Sources/InferencePoolApp/InferencePool.entitlements"
KIT_SHA = {
    "stage.py": "35ed1bee3da534958d815746cb1e47d35ef6eb4733ee8c500bf51e981dc956a2",
    "native.py": "e684250bff939ab3e10edeaacc3751a9261a6677e0da769e70528028d007ce44",
}
EXE = "bin/python3.12"
MACH = {bytes.fromhex(x) for x in (
    "feedface", "cefaedfe", "feedfacf", "cffaedfe", "cafebabe", "bebafeca", "cafebabf", "bfbafeca",
)}


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def real(path):
    require(path.is_absolute() and path == path.resolve(strict=True), f"expected an absolute real path: {path}")
    return path


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


@contextmanager
def reviewed_kit(kit, temp):
    # The supplied kit directory can contain other Python modules. Only import
    # the two reviewed byte strings, from a new private directory.
    with tempfile.TemporaryDirectory(dir=temp) as private:
        # stage.py puts its resolved directory on sys.path. On macOS TMPDIR is
        # under /var, a link to /private/var: remove the same resolved string.
        private = str(Path(private).resolve(strict=True))
        for name, expected in KIT_SHA.items():
            source = real(kit / name).read_bytes()
            require(hashlib.sha256(source).hexdigest() == expected, "unreviewed kit file: " + name)
            (Path(private) / name).write_bytes(source)
        spec = importlib.util.spec_from_file_location("stage", Path(private) / "stage.py")
        stage = importlib.util.module_from_spec(spec)
        require("native" not in sys.modules, "verifier requires a fresh build interpreter")
        spec.loader.exec_module(stage)
        try:
            yield stage
        finally:
            sys.path.remove(private)
            sys.modules.pop("native", None)


def copy_inputs(resources, staged, snapshot, worker, inventory, stage):
    # Copy data forks only, using the verified list and no-follow descriptor
    # walks. No aliases, xattrs, inherited ACLs or extra files enter the prefix.
    prefix = resources / "QwenRuntime"
    prefix.mkdir()
    fd = os.open(staged, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        for row in inventory["files"]:
            dest = prefix / row["path"]
            dest.parent.mkdir(parents=True, exist_ok=True)
            with stage.open_input(fd, row["path"]) as src, dest.open("xb") as out:
                shutil.copyfileobj(src, out)
            dest.chmod(int(row["mode"], 8))
    finally:
        os.close(fd)
    # The private staging account has 0700 directories. The delivered app
    # must be traversable by the trial account.
    for parent, _, _ in os.walk(prefix, onerror=fail_walk):
        os.chmod(parent, 0o755)
    dest = resources / "QwenASR" / worker["REVISION"]
    dest.mkdir(parents=True)
    for name in worker["ASSETS"]:
        src = real(snapshot / name)
        require(src.is_file() and src.stat().st_nlink == 1, "expected a materialized snapshot asset")
        shutil.copyfile(src, dest / name)
        (dest / name).chmod(0o444)
    shutil.copyfile(WORKER, resources / WORKER.name)
    (resources / WORKER.name).chmod(0o444)


def fail_walk(exc):
    raise exc


def file_tree(folder):
    for parent, dirs, files in os.walk(folder, onerror=fail_walk):
        for name in dirs:
            require(not (Path(parent) / name).is_symlink(), "symlink directory in candidate")
        for name in files:
            path = Path(parent) / name
            info = path.lstat()
            require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, f"linked or special file: {path}")
            yield path


def native_plan(app, inventory, cli_bundled):
    contents = app / "Contents"
    resources = contents / "Resources"
    prefix = resources / "QwenRuntime"
    main = contents / "MacOS/Teale"
    names = {"Teale", "teale-cli"} if cli_bundled else {"Teale"}
    require({p.name for p in main.parent.iterdir()} == names, "native content differs in Contents/MacOS")
    cli = main.with_name("teale-cli")
    edges = inventory["native_loads"]
    graph = {p: {dep for deps in arches.values() for dep in deps if not dep.startswith("/")}
             for p, arches in edges.items()}
    require(EXE in graph and all(deps <= graph.keys() for deps in graph.values()), "incomplete native graph")
    # No native bundle may depend on the executable. Sign dylibs before their
    # dependents, including extension modules with arbitrary filenames.
    require(all(EXE not in deps for deps in graph.values()), "dependency on interpreter")
    ordered = [prefix / p for p in TopologicalSorter(graph).static_order() if p != EXE]
    ordered.append(prefix / EXE)
    if cli_bundled:
        ordered.append(cli)
    expected = set(ordered) | {main}
    actual = set()
    for path in file_tree(app):
        with path.open("rb") as stream:
            if stream.read(4) in MACH:
                actual.add(path)
    require(expected == actual, "native content differs from reviewed runtime and app products")
    # Existing SwiftPM bundles are resource-only. New native build products
    # need an explicit signing contract before they can join this candidate.
    bundles = sorted(p for p in resources.glob("*.bundle") if p.is_dir())
    return ordered + bundles + [app]


def signed_payload(resources, inventory, worker):
    prefix = resources / "QwenRuntime"
    expected = {r["path"]: r for r in inventory["files"]}
    observed = {p.relative_to(prefix).as_posix() for p in file_tree(prefix)}
    require(observed == expected.keys(), "runtime file set changed")
    for name, row in expected.items():
        path = prefix / name
        require(stat.S_IMODE(path.stat().st_mode) == int(row["mode"], 8), "runtime mode changed")
        if name not in inventory["native_loads"]:
            require(digest(path) == row["sha256"], "unsigned runtime data changed")
    require(digest(resources / WORKER.name) == digest(WORKER), "worker differs from reviewed source")
    worker["verify_snapshot"](resources / "QwenASR" / worker["REVISION"])


def apple(*args):
    return subprocess.run(args, check=True, capture_output=True,
                          env={"HOME": os.environ["HOME"], "PATH": "/usr/bin:/bin", "LC_ALL": "C"})


def identity_requirement(identity, team):
    require(re.fullmatch(r"[A-Z0-9]{10}", team) and identity.startswith("Developer ID Application: ")
            and identity.endswith(" (" + team + ")"), "expected full Developer ID Application identity and team")
    return ("anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and "
            'certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "' + team + '"')


def sign(path, app, identity):
    args = ["--force", "--sign", identity, "--timestamp", "--options", "runtime"]
    if path == app:
        args += ["--entitlements", str(ENTITLEMENTS)]
    # The pre-sign kit uses 0444/0555. Only the build owner needs temporary
    # write access while codesign adds an embedded signature to a Mach-O.
    mode = stat.S_IMODE(path.stat().st_mode)
    if path.is_file():
        path.chmod(mode | stat.S_IWUSR)
    try:
        apple("/usr/bin/codesign", *args, path)
    finally:
        if path.is_file():
            path.chmod(mode)


def verify_code(path, app, identity, team, requirement):
    args = ["--verify", "--strict", "--all-architectures", "-R=" + requirement]
    if path == app:
        args += ["--deep"]
    apple("/usr/bin/codesign", *args, path)
    binary = app / "Contents/MacOS/Teale" if path == app else path
    arches = apple("/usr/bin/lipo", "-archs", binary).stdout.decode().split() if binary.is_file() else [None]
    require(bool(arches), "no signed architectures")
    expected = plistlib.loads(ENTITLEMENTS.read_bytes()) if path == app else {}
    hashes = {}
    for arch in arches:
        select = ["--arch", arch] if arch else []
        detail = apple("/usr/bin/codesign", "-d", "--verbose=4", *select, path).stderr.decode().splitlines()
        require("Authority=" + identity in detail and "TeamIdentifier=" + team in detail,
                f"unexpected signer: {path}")
        require(any(re.search(r"\bflags=0x[0-9a-f]+\([^)]*\bruntime\b", l) for l in detail)
                and any(l.startswith("Timestamp=") for l in detail), f"missing hardened runtime or timestamp: {path}")
        cdhash = next((line.removeprefix("CDHash=") for line in detail if line.startswith("CDHash=")), "")
        require(re.fullmatch(r"[a-fA-F0-9]{40}", cdhash), f"missing CodeDirectory hash: {path}")
        hashes[arch or "generic"] = cdhash
        # Without --xml, codesign prints a [Dict] text form, not a plist.
        raw = apple("/usr/bin/codesign", "-d", "--entitlements", "-", "--xml", *select, path).stdout
        actual = plistlib.loads(raw) if raw else {}
        # plistlib dumps distinguishes e.g. boolean true from integer 1.
        require(plistlib.dumps(actual) == plistlib.dumps(expected), f"unexpected signed entitlements: {path}")
    evidence = {"object": path.relative_to(app).as_posix(), "team": team, "authority": identity, "cdhash": hashes}
    if binary.is_file():
        evidence["sha256"] = digest(binary)
    print(json.dumps(evidence, sort_keys=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("build", "verify"))
    parser.add_argument("app", type=Path)
    args = parser.parse_args()
    require(sys.platform == "darwin" and sys.version_info >= (3, 11) and sys.flags.isolated
            and sys.flags.no_site and sys.flags.dont_write_bytecode, "requires trusted Darwin Python 3.11+ -I -B -S")
    app = real(args.app.absolute())
    resources = real(app / "Contents/Resources")
    prefix = resources / "QwenRuntime"
    env = os.environ
    team, identity = env["TEALE_QWEN_TEAM_ID"], env["SIGNING_IDENTITY"]
    requirement = identity_requirement(identity, team)
    cli_bundled = bool(env.get("TEALE_CLI_BINARY"))
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    require(info["CFBundleIdentifier"] == "com.teale.app" and info["TealeQwenTeamID"] == team, "unexpected app identity")
    staged = real(Path(env["TEALE_QWEN_RUNTIME"]))
    require(staged.name == "QwenRuntime" and not staged.is_relative_to(app), "expected separate staged QwenRuntime")
    receipt = real(staged.parent / "inventory.json")
    worker = runpy.run_path(str(WORKER))
    with reviewed_kit(real(Path(env["TEALE_QWEN_KIT"])), app.parent if args.action == "build" else None) as stage:
        approved = env["TEALE_QWEN_LOCK_SHA256"]
        lockfile = real(Path(env["TEALE_QWEN_LOCK"]))
        lock, files = stage.load_lock(lockfile, approved)
        inventory = stage.receipt(staged, files, lock["components"], approved)
        require(inventory == json.loads(receipt.read_bytes(), object_pairs_hook=stage.unique), "untrusted staging receipt")
        if args.action == "build":
            copy_inputs(resources, staged, real(Path(env["TEALE_QWEN_SNAPSHOT"])), worker, inventory, stage)
            subprocess.run([sys.executable, "-I", "-B", "-S", stage.__file__, "--lock", lockfile,
                            "--approved-sha256", approved, "--verify-prefix", prefix, "--inventory", receipt],
                           check=True, capture_output=True)
            worker["verify_snapshot"](resources / "QwenASR" / worker["REVISION"])
            require(digest(resources / WORKER.name) == digest(WORKER), "copied worker mismatch")
            for path in native_plan(app, inventory, cli_bundled):
                sign(path, app, identity)
    # Re-discover code and verify every signature after sealing the outer app.
    # The standalone verify action repeats this after transport/relocation.
    signed_payload(resources, inventory, worker)
    plan = native_plan(app, inventory, cli_bundled)
    for path in plan:
        verify_code(path, app, identity, team, requirement)
    print(f"Strictly verified {len(plan)} signed objects for {team} and runtime lock {approved}")


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as exc:
        sys.stderr.buffer.write(exc.stderr)
        sys.exit("Qwen build or verification tool failed")
    except (OSError, KeyError, TypeError, ValueError) as exc:
        sys.exit(f"Qwen build or verification refused: {exc}")
