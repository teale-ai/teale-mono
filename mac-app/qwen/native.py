"""Inspect supported Darwin images without executing them or touching signatures."""
from collections import defaultdict
from dataclasses import dataclass, field
import posixpath
import struct


class Invalid(ValueError):
    pass


def need(ok, reason):
    if not ok:
        raise Invalid(reason)


THIN = bytes.fromhex("cffaedfe")
FAT = bytes.fromhex("cafebabe")
FAT64 = bytes.fromhex("cafebabf")
OTHER = {bytes.fromhex(x) for x in ("feedface", "cefaedfe", "feedfacf", "bebafeca", "bfbafeca")}
ARM, X86 = 0x0100000C, 0x01000007
ARCH = {ARM: "arm64", X86: "x86_64"}
LOAD = {0xc, 0x80000018, 0x8000001f, 0x80000023, 0x20}
IDENT, RPATH, DYLD = 0xd, 0x8000001c, 0xe
# Only known commands that do not add an executable/library search path.
PASS = {0x19, 0x2, 0xb, 0x1b, 0x1d, 0x1e, 0x22, 0x80000022, 0x24,
        0x26, 0x29, 0x2a, 0x80000028, 0x2b, 0x2e, 0x32, 0x80000033, 0x80000034}
EXE = "bin/python3.12"
LIBPYTHON = "lib/libpython3.12.dylib"


@dataclass
class Slice:
    kind: int
    loads: list = field(default_factory=list)
    paths: list = field(default_factory=list)
    ids: list = field(default_factory=list)


def slices(data):
    magic = data[:4]
    if magic == THIN:
        return [(0, len(data), None)]
    need(magic in (FAT, FAT64), "unsupported native binary format")
    fmt = ">IIIII" if magic == FAT else ">IIQQII"
    n, = struct.unpack_from(">I", data, 4)
    size = struct.calcsize(fmt)
    need(1 <= n <= 2 and len(data) >= 8 + n * size, "bad fat header")
    parts = []
    for i in range(n):
        cpu, _, off, length, align, *_ = struct.unpack_from(fmt, data, 8 + i * size)
        need(align <= 30 and off % (1 << align) == 0, "invalid fat alignment")
        parts.append((off, length, cpu))
    end = 8 + n * size
    for off, length, _ in sorted(parts):
        need(off >= end and length >= 32 and off + length <= len(data), "overlapping or truncated fat slices")
        end = off + length
    return parts


def inspect(data, changes):
    """Apply only reviewed in-place string edits fitting the original command."""
    buf = bytearray(data) if changes else data
    result = {}
    edits = dict(changes)
    for off, size, declared in slices(data):
        magic, cpu, _, kind, count, total, _, _ = struct.unpack_from("<8I", buf, off)
        need(magic == 0xfeedfacf and cpu in ARCH and declared in (None, cpu), "bad slice architecture")
        arch = ARCH[cpu]
        need(arch not in result and kind in (2, 6, 8), "unsupported slice type")
        sl = result[arch] = Slice(kind)
        p = off + 32
        limit = p + total
        need(total <= size - 32 and count <= total // 8, "bad command region")
        for i in range(count):
            need(p + 8 <= limit, "short command")
            cmd, length = struct.unpack_from("<II", buf, p)
            end = p + length
            need(length >= 8 and length % 8 == 0 and end <= limit, "bad command length")
            if cmd in LOAD | {IDENT, RPATH, DYLD}:
                base = 24 if cmd in LOAD | {IDENT} else 12
                need(length > base, "short path command")
                start, = struct.unpack_from("<I", buf, p + 8)
                need(base <= start < length, "bad string offset")
                start += p
                nul = buf.find(b"\0", start, end)
                need(nul > start, "invalid load string")
                value = bytes(buf[start:nul]).decode("ascii")
                key = f"{arch}/{i}"
                if key in edits:
                    need(cmd != DYLD and not any(buf[nul:end]), "unsupported load edit")
                    value = edits.pop(key)
                    encoded = value.encode("ascii") + b"\0"
                    need(len(encoded) <= end - start, "relocation needs more header space; supply reviewed rebuilt input")
                    buf[start:end] = encoded.ljust(end - start, b"\0")
                if cmd == DYLD:
                    need(value == "/usr/lib/dyld" and kind == 2, "external dynamic linker")
                elif cmd == RPATH:
                    sl.paths.append(value)
                elif cmd == IDENT:
                    sl.ids.append(value)
                else:
                    sl.loads.append(value)
            else:
                need(cmd in PASS, "unsupported Mach-O load command " + hex(cmd))
                if cmd == 0x32:
                    need(length >= 24 and struct.unpack_from("<I", buf, p+8)[0] == 1, "non-macOS build")
            p = end
        need(p == limit and len(sl.ids) == int(kind == 6), "inconsistent Mach-O header")
    need("arm64" in result and not edits, "arm64 missing or unused relocation")
    return bytes(buf), result


def system_path(path):
    return (path.startswith(("/usr/lib/", "/System/Library/Frameworks/", "/System/Library/PrivateFrameworks/"))
            and posixpath.normpath(path) == path and "\\" not in path)


def local(value, loader):
    for tag, base in (("@loader_path", posixpath.dirname(loader)), ("@executable_path", "bin")):
        if value == tag or value.startswith(tag + "/"):
            tail = value[len(tag):].removeprefix("/")
            dest = posixpath.normpath(posixpath.join(base, tail))
            need(not dest.startswith(("/", "../")) and dest != ".." and "\\" not in dest, "native path escapes prefix")
            return dest
    raise Invalid("external or unresolved native search path")


def python_runtime(path):
    return path.rsplit("/", 1)[-1].startswith("libpython") or "/Python.framework/" in "/" + path


def roots(images):
    # Images that start a static load chain: the interpreter and every module
    # Python can import from the stdlib or site-packages.
    return {f for f in images if f == EXE or f.startswith("lib/python3.12/") and f.endswith(".so")}


def chain_target(images, edges, f, arch, candidates):
    """Resolve an @rpath tail the way dyld does, through every static load chain to f."""
    parents = defaultdict(set)
    for g, variants in edges.items():
        for dep in variants.get(arch, ()):
            parents[dep].add(g)
    starts = roots(images)
    found = []
    def climb(g, chain, dirs):
        dirs = dirs | {local(p, g) for p in images[g][arch].paths}
        if g in starts:
            found.append(candidates(dirs))
        for h in sorted(parents[g] - chain):
            climb(h, chain | {h}, dirs)
    climb(f, {f}, set())
    need(found and all(len(m) == 1 for m in found) and len({m for m, in found}) == 1,
         "ambiguous or unproven rpath")
    return found[0]


def audit(images, files):
    need(EXE in images, "missing native interpreter")
    directories = {"."}
    for f in files:
        parts = f.split("/")
        directories.update("/".join(parts[:k]) for k in range(1, len(parts)))
    all_paths = defaultdict(set)
    for f, variants in images.items():
        for arch, sl in variants.items():
            need((f == EXE) == (sl.kind == 2), "unexpected native entry point")
            for value in sl.paths:
                dest = local(value, f)
                need(dest in directories, "absent runpath directory")
                all_paths[arch].add(dest)
            for value in sl.ids:
                if value.startswith("@rpath/"):
                    tail = value[7:]
                    need(tail and posixpath.normpath(tail) == tail and not tail.startswith(("/", "../"))
                         and (f == tail or f.endswith("/" + tail)), "invalid dylib identity")
                else:
                    need(local(value, f) == f, "external or mismatched dylib identity")
    def lookup(tail):
        return lambda dirs: {posixpath.normpath(posixpath.join(d, tail)) for d in dirs} & files
    def link(f, arch, dep, dest):
        need(dest in images and arch in images[dest] and images[dest][arch].kind == 6, "missing native dependency")
        need(not (python_runtime(dep) or python_runtime(dest)) or dest == LIBPYTHON,
             "links a Python runtime other than the staged libpython")
        edges[f][arch].append(dest)
    edges = {f: {arch: [] for arch in variants} for f, variants in images.items()}
    chained = []
    for f, variants in images.items():
        for arch, sl in variants.items():
            for dep in sl.loads:
                if system_path(dep):
                    need(not python_runtime(dep), "links a Python runtime other than the staged libpython")
                    edges[f][arch].append(dep)
                    continue
                if dep.startswith("@rpath/"):
                    tail = dep[7:]
                    need(tail and posixpath.normpath(tail) == tail and not tail.startswith(("/", "../"))
                         and tail != "..", "bad rpath suffix")
                    candidates = lookup(tail)
                    matches = candidates(local(p, f) for p in sl.paths)
                    if not matches:
                        # dyld also searches the runpaths of the images that loaded
                        # this one. Resolve those loads after every other edge is known.
                        chained.append((f, arch, dep, candidates))
                        continue
                    need(len(matches) == 1 and matches == candidates(all_paths[arch]), "ambiguous or unproven rpath")
                    dest, = matches
                else:
                    dest = local(dep, f)
                link(f, arch, dep, dest)
    resolved = []
    for f, arch, dep, candidates in chained:
        matches = chain_target(images, edges, f, arch, candidates)
        need(matches == candidates(all_paths[arch]), "ambiguous or unproven rpath")
        resolved.append(matches)
    for (f, arch, dep, candidates), matches in zip(chained, resolved):
        dest, = matches
        link(f, arch, dep, dest)
    # Edges found through load chains can form new chains: every chained load
    # must resolve to the same file over the complete graph.
    for (f, arch, dep, candidates), matches in zip(chained, resolved):
        need(chain_target(images, edges, f, arch, candidates) == matches, "ambiguous or unproven rpath")
    for variants in edges.values():
        for arch in variants:
            variants[arch].sort()
    return edges
