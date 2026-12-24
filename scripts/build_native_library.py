#!/usr/bin/env python3
"""Build and check libish_core the way every SDK package bundles it (npm, PyPI wheels, NuGet, Maven and the Go modules).

    build_native_library.py build [--out DIR]   build for this runner's platform; copy the library to DIR (default target/release)
    build_native_library.py check LIBRARY       fail when the library would not load on a clean machine of its platform
    build_native_library.py features SYSTEM     print the cargo features of the bundled build for linux, macos or windows

Linux: built inside the manylinux_2_28 container (glibc 2.28, the oldest glibc the packages support), with the host's Rust toolchain
mounted in, and with rustls plus the system's root certificates (feature rustls-tls-native-roots) instead of the system OpenSSL. The
library then loads on any glibc Linux from 2.28 on (RHEL 8, Debian 10, Ubuntu 18.10 and newer) with or without libssl installed. The
check refuses a NEEDED entry outside the C runtime and any glibc symbol version above 2.28.

macOS: the default features (native-tls: the system's Security framework), built with MACOSX_DEPLOYMENT_TARGET set to
MACOS_MINIMUM, the oldest macOS the packages claim (the wheel's platform tag, build_wheel.py, is computed from the same constant).
The check refuses a dependency outside /usr/lib and /System/Library, and a minimum macOS (LC_BUILD_VERSION minos, or
LC_VERSION_MIN_MACOSX) above MACOS_MINIMUM or missing.

Every platform: the check refuses a library that holds a test hook (TEST_HOOKS): the variables that make Rust fail an operation or alter
its answer (cargo feature abi-mutation-hook of ish-core) and the switches of the embedded job supervisor (test-hooks of ish-caps).

Windows: the default features (native-tls: SChannel) with the C runtime linked in statically (+crt-static), so the DLL needs no
Visual C++ redistributable. The check refuses an import of the VC runtime or the UCRT.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# The oldest glibc the bundled Linux library supports: the manylinux_2_28 baseline (AlmaLinux 8).
GLIBC_BASELINE = (2, 28)
# The build image, pinned by digest: its compiler and linker produce the released Linux library. To update one, read the digest of
# the `latest` tag of quay.io/pypa/manylinux_2_28_<arch>.
MANYLINUX_IMAGES = {
    "x86_64": "quay.io/pypa/manylinux_2_28_x86_64@sha256:70ef1f19865cfe172f19bc340a8937d119f29a00822803ae3f1880a6e5ae4de7",
    "aarch64": "quay.io/pypa/manylinux_2_28_aarch64@sha256:1f465d74b21124b939ef162897c89b92d97d287e3e82480618edd5a9ae5126a6",
}
FEATURES = {
    "linux": "wasm,server,rustls-tls-native-roots,node-api",
    "macos": "wasm,server,native-tls,node-api",
    "windows": "wasm,server,native-tls,node-api",
}
FILES = {"linux": "libish_core.so", "macos": "libish_core.dylib", "windows": "ish_core.dll"}
# The C runtime of glibc and the dynamic loader: present on every glibc Linux.
LINUX_NEEDED = {"libc.so.6", "libm.so.6", "libdl.so.2", "libpthread.so.0", "librt.so.1", "libgcc_s.so.1",
                "ld-linux-x86-64.so.2", "ld-linux-aarch64.so.1"}
# The Visual C++ runtime and the universal CRT (its api sets): absent from a Windows without the redistributable.
WINDOWS_RUNTIME = re.compile(r"^(vcruntime|msvcp|msvcr|concrt|vccorlib|ucrtbase|api-ms-win-crt-)", re.IGNORECASE)
MACOS_SYSTEM = ("/usr/lib/", "/System/Library/")
# The oldest macOS the packages claim: the bundled library is built for it (MACOSX_DEPLOYMENT_TARGET) and the macOS wheel is tagged
# macosx_<major>_<minor>_<arch> from it (build_wheel.py). 11.0 is the first macOS on Apple silicon and the default of Rust's
# aarch64-apple-darwin target.
MACOS_MINIMUM = (11, 0)
# Names of variables only a library built for tests reads (the last one starts the names of all the supervisor's switches).
TEST_HOOKS = (b"ISH_ABI_MUTATE", b"ISH_ABI_FAULT_INJECT", b"ISH_ABI_CALLBACK_TIMEOUT_MS", b"ISH_SUPERVISOR_NO_CGROUP", b"ISH_SUPERVISOR_TEST_")


def macos_minimum() -> str:
    return ".".join(map(str, MACOS_MINIMUM))


def system() -> str:
    return "windows" if sys.platform == "win32" else "macos" if sys.platform == "darwin" else "linux"


def host_triple() -> str:
    out = subprocess.run(["rustc", "-vV"], check=True, capture_output=True, text=True).stdout
    return re.search(r"(?m)^host: (\S+)$", out).group(1)


def cargo_args(triple: str, features: str) -> list[str]:
    return ["cargo", "build", "-p", "ish-core", "--release", "--locked", "--no-default-features", "--features", features,
            "--target", triple]


def build_linux(triple: str, target_dir: Path) -> None:
    """cargo build inside the manylinux container, as the current user, with the host's rustup and cargo homes mounted at the same paths."""
    home = Path.home()
    cargo_home = Path(os.environ.get("CARGO_HOME", home / ".cargo")).resolve()
    rustup_home = Path(os.environ.get("RUSTUP_HOME", home / ".rustup")).resolve()
    arch = triple.split("-")[0]
    image = MANYLINUX_IMAGES[arch]
    env = {"HOME": str(home), "CARGO_HOME": str(cargo_home), "RUSTUP_HOME": str(rustup_home), "CARGO_TARGET_DIR": str(target_dir),
           "CARGO_INCREMENTAL": "0", "ISH_PORTABLE_SUPERVISOR": "1"}
    if os.environ.get("CARGO_BUILD_JOBS"):
        env["CARGO_BUILD_JOBS"] = os.environ["CARGO_BUILD_JOBS"]
    command = ["docker", "run", "--rm", "--user", f"{os.getuid()}:{os.getgid()}"]
    for name, value in env.items():
        command += ["-e", f"{name}={value}"]
    for path in (ROOT, cargo_home, rustup_home):
        command += ["-v", f"{path}:{path}"]
    # The image's own PATH carries its gcc toolset (the compiler and linker of the glibc 2.28 baseline); cargo comes first.
    script = 'export PATH="$CARGO_HOME/bin:$PATH" && exec "$@"'
    command += ["-w", str(ROOT), image, "sh", "-c", script, "sh", *cargo_args(triple, FEATURES["linux"])]
    print("$ " + " ".join(command), flush=True)
    subprocess.run(command, check=True)


def build(out: Path) -> Path:
    for name in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"):
        if os.environ.get(name):
            raise SystemExit(f"{name} is set; it would replace the flags of the bundled build. Unset it.")
    here = system()
    triple = host_triple()
    if here == "linux":
        target_dir = ROOT / "target" / "manylinux"
        build_linux(triple, target_dir)
    else:
        target_dir = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
        env = dict(os.environ)
        if here == "windows":
            # Only the library's own artifacts (--target): build scripts and proc macros keep the host defaults.
            env[f"CARGO_TARGET_{triple.upper().replace('-', '_')}_RUSTFLAGS"] = "-C target-feature=+crt-static"
        if here == "macos":
            # rustc and the cc crate (C code of dependencies) both read it; the check below verifies the result.
            env["MACOSX_DEPLOYMENT_TARGET"] = macos_minimum()
        command = cargo_args(triple, FEATURES[here])
        print("$ " + " ".join(command), flush=True)
        subprocess.run(command, cwd=ROOT, env=env, check=True)
    built = target_dir / triple / "release" / FILES[here]
    out.mkdir(parents=True, exist_ok=True)
    destination = out / FILES[here]
    if destination.exists():
        destination.unlink()
    shutil.copy2(built, destination)
    print(f"Built {destination} ({here}, {triple}, features {FEATURES[here]})")
    return destination


# ---- checks ----

def glibc_versions(version_info: str) -> list[tuple[int, ...]]:
    """The GLIBC_x.y[.z] versions `readelf --version-info` lists (the symbol versions the library needs)."""
    return sorted({tuple(int(p) for p in m.group(1).split(".")) for m in re.finditer(r"\bGLIBC_([0-9]+(?:\.[0-9]+)+)\b", version_info)})


def needed(dynamic: str) -> list[str]:
    """The NEEDED entries of `readelf --dynamic`."""
    return re.findall(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]", dynamic)


def elf_problems(dynamic: str, version_info: str) -> list[str]:
    problems = [f"NEEDED {name} is not part of every glibc Linux (no system TLS or C++ library may be needed)"
                for name in needed(dynamic) if name not in LINUX_NEEDED]
    versions = glibc_versions(version_info)
    if versions and versions[-1] > GLIBC_BASELINE:
        newest = ".".join(map(str, versions[-1]))
        problems.append(f"needs GLIBC_{newest}, newer than the GLIBC_{'.'.join(map(str, GLIBC_BASELINE))} baseline")
    if not versions:
        problems.append("lists no GLIBC symbol versions: readelf output not understood")
    return problems


def _rva_to_offset(sections: list[tuple[int, int, int, int]], rva: int) -> int:
    for virtual_address, virtual_size, raw_pointer, raw_size in sections:
        if virtual_address <= rva < virtual_address + max(virtual_size, raw_size):
            return raw_pointer + rva - virtual_address
    raise ValueError(f"RVA {rva:#x} is in no section")


def _c_string(data: bytes, offset: int) -> str:
    return data[offset:data.index(b"\0", offset)].decode("ascii")


def pe_imports(data: bytes) -> list[str]:
    """The DLL names a PE file imports, normally and delay-loaded (its import and delay-import directories)."""
    if data[:2] != b"MZ":
        raise ValueError("not a PE file")
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    if data[pe:pe + 4] != b"PE\0\0":
        raise ValueError("no PE signature")
    sections_count, optional_size = struct.unpack_from("<H", data, pe + 6)[0], struct.unpack_from("<H", data, pe + 20)[0]
    optional = pe + 24
    magic = struct.unpack_from("<H", data, optional)[0]
    directories = optional + (112 if magic == 0x20B else 96)
    table = optional + optional_size
    sections = []
    for index in range(sections_count):
        entry = table + 40 * index
        virtual_size, virtual_address, raw_size, raw_pointer = struct.unpack_from("<IIII", data, entry + 8)
        sections.append((virtual_address, virtual_size, raw_pointer, raw_size))
    names: list[str] = []
    for directory, size, name_field in ((1, 20, 12), (13, 32, 4)):
        rva = struct.unpack_from("<I", data, directories + 8 * directory)[0]
        if not rva:
            continue
        offset = _rva_to_offset(sections, rva)
        while True:
            descriptor = data[offset:offset + size]
            if len(descriptor) < size or not any(descriptor):
                break
            name_rva = struct.unpack_from("<I", descriptor, name_field)[0]
            names.append(_c_string(data, _rva_to_offset(sections, name_rva)))
            offset += size
    return names


def pe_problems(imports: list[str]) -> list[str]:
    problems = [f"imports {name}: the C runtime must be linked in statically (+crt-static)" for name in imports if WINDOWS_RUNTIME.match(name)]
    if not any(name.lower() == "kernel32.dll" for name in imports):
        problems.append(f"imports no KERNEL32.dll: import table not understood ({imports})")
    return problems


def macho_problems(otool: str) -> list[str]:
    libraries = [line.strip().split(" (")[0] for line in otool.splitlines()[1:] if line.strip()]
    return [f"links {path}, which is not part of macOS" for path in libraries
            if not path.startswith(MACOS_SYSTEM) and not path.endswith("/libish_core.dylib")]


def macho_minimum_versions(load_commands: str) -> list[tuple[int, ...]]:
    """The minimum macOS versions `otool -l` lists: LC_BUILD_VERSION minos (platform macOS) and LC_VERSION_MIN_MACOSX version."""
    versions = []
    for block in re.split(r"(?m)^Load command \d+\s*$", load_commands)[1:]:
        command = re.search(r"(?m)^\s*cmd (\S+)", block)
        if not command:
            continue
        if command.group(1) == "LC_BUILD_VERSION":
            platform = re.search(r"(?m)^\s*platform (\S+)", block)
            if not platform or platform.group(1) not in ("1", "MACOS", "macos"):
                continue
            found = re.search(r"(?m)^\s*minos ([0-9]+(?:\.[0-9]+)*)\s*$", block)
        elif command.group(1) == "LC_VERSION_MIN_MACOSX":
            found = re.search(r"(?m)^\s*version ([0-9]+(?:\.[0-9]+)*)\s*$", block)
        else:
            continue
        versions.append(tuple(int(part) for part in found.group(1).split(".")) if found else ())
    return versions


def _pad(version: tuple[int, ...]) -> tuple[int, ...]:
    return version + (0,) * (3 - len(version))


def macho_version_problems(load_commands: str) -> list[str]:
    versions = macho_minimum_versions(load_commands)
    if not versions:
        return ["names no minimum macOS (no LC_BUILD_VERSION for macOS or LC_VERSION_MIN_MACOSX): otool -l output not understood"]
    if any(not version for version in versions):
        return ["a minimum-macOS load command has no readable version: otool -l output not understood"]
    return [f"is built for macOS {'.'.join(map(str, version))} or newer, above the claimed minimum macOS {macos_minimum()}"
            " (set MACOSX_DEPLOYMENT_TARGET)" for version in versions if _pad(version) > _pad(MACOS_MINIMUM)]


def test_hook_problems(data: bytes) -> list[str]:
    return [f"holds the test hook {name.decode()}: it was built with a cargo feature for tests" for name in TEST_HOOKS if name in data]


def check(library: Path) -> int:
    data = library.read_bytes()
    if data[:4] == b"\x7fELF":
        dynamic = subprocess.run(["readelf", "--wide", "--dynamic", str(library)], check=True, capture_output=True, text=True).stdout
        versions = subprocess.run(["readelf", "--wide", "--version-info", str(library)], check=True, capture_output=True, text=True).stdout
        problems = elf_problems(dynamic, versions)
        newest = ".".join(map(str, glibc_versions(versions)[-1])) if glibc_versions(versions) else "none"
        summary = f"NEEDED {needed(dynamic)}, newest glibc symbol GLIBC_{newest}"
    elif data[:2] == b"MZ":
        imports = pe_imports(data)
        problems = pe_problems(imports)
        summary = f"imports {imports}"
    else:
        otool = subprocess.run(["otool", "-L", str(library)], check=True, capture_output=True, text=True).stdout
        load_commands = subprocess.run(["otool", "-l", str(library)], check=True, capture_output=True, text=True).stdout
        problems = macho_problems(otool) + macho_version_problems(load_commands)
        minimums = ", ".join(".".join(map(str, v)) for v in macho_minimum_versions(load_commands)) or "none"
        summary = otool.strip().replace("\n", "; ") + f"; minimum macOS {minimums} (claimed {macos_minimum()})"
    problems += test_hook_problems(data)
    print(f"{library}: {summary}")
    for problem in problems:
        print(f"{library}: {problem}", file=sys.stderr)
    return 1 if problems else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    build_parser = commands.add_parser("build")
    build_parser.add_argument("--out", type=Path, default=ROOT / "target" / "release")
    check_parser = commands.add_parser("check")
    check_parser.add_argument("library", type=Path)
    features_parser = commands.add_parser("features")
    features_parser.add_argument("system", choices=sorted(FEATURES))
    image_parser = commands.add_parser("image", help="print the pinned Linux build image")
    image_parser.add_argument("arch", choices=sorted(MANYLINUX_IMAGES))
    args = parser.parse_args(argv)
    if args.command == "image":
        print(MANYLINUX_IMAGES[args.arch])
        return 0
    if args.command == "build":
        return check(build(args.out.resolve()))
    if args.command == "check":
        return check(args.library)
    print(FEATURES[args.system])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
