import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import zipfile
from pathlib import Path

WINDOWS_TARGET = "x86_64-pc-windows-msvc"
WINDOWS_CLIENT = f"zess-client-{WINDOWS_TARGET}.zip"
WINDOWS_CLIENT_METADATA = "client-metadata.json"
TARGETS = {
    "x86_64-unknown-linux-gnu": "zess-server-x86_64-unknown-linux-gnu.tar.gz",
    WINDOWS_TARGET: f"zess-server-{WINDOWS_TARGET}.exe",
}


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def debian_owners(output, candidate):
    owners = []
    for line in output.splitlines():
        match = re.fullmatch(
            r"([a-z0-9][a-z0-9+.-]*(?::[a-z0-9-]+)?"
            r"(?:, [a-z0-9][a-z0-9+.-]*(?::[a-z0-9-]+)?)*)"
            r": (/.+)",
            line,
        )
        if match and match.group(2) == str(candidate):
            owners.extend(name.split(":")[0] for name in match.group(1).split(", "))
    return owners


def record_build_runtime():
    runtime = binary = None
    for line in sys.stdin:
        message = json.loads(line)
        if message["reason"] == "build-script-executed":
            directory = dict(message["env"]).get("ZESS_CARGO_RUNTIME")
            if directory is not None:
                runtime = directory
        elif (
            message["reason"] == "compiler-artifact"
            and message["target"]["name"] == "zess"
            and message["executable"] is not None
        ):
            binary = Path(message["executable"])
    if binary is None:
        raise ValueError("Cargo build did not produce the Zess binary")
    runtime_path = binary.with_name("zess-runtime-path")
    if runtime is None:
        runtime_path.unlink(missing_ok=True)
        raise ValueError("Cargo build did not produce the Zess binary and its grammar runtime")
    runtime_path.write_text(runtime + "\n", encoding="utf-8")


def runtime_files(binary, extension):
    runtime = Path(binary.with_name("zess-runtime-path").read_text(encoding="utf-8").strip())
    queries = sorted(
        Path("queries/rust") / path.name for path in (runtime / "queries/rust").glob("*.scm")
    )
    files = [
        Path(f"grammars/rust.{extension}"),
        Path("grammars/LICENSE-rust"),
        Path("queries/LICENSE"),
        Path("queries/NOTICE"),
        *queries,
    ]
    for query in ("highlights.scm", "tags.scm", "textobjects.scm"):
        if Path("queries/rust") / query not in queries:
            raise ValueError(f"Cargo runtime is missing the Rust query {query}")
    for path in files:
        yield runtime / path, Path("runtime") / path


def linux_bundle(binary, destination, patchelf, licenses):
    program_headers = subprocess.check_output(["readelf", "-l", str(binary)], text=True)
    match = re.search(r"Requesting program interpreter:\s*(\S+)\]", program_headers)
    if not match or Path(match.group(1)).name != "ld-linux-x86-64.so.2":
        raise ValueError("expected x86_64 glibc interpreter")
    headers = subprocess.check_output(["readelf", "-l", str(patchelf)], text=True)
    dynamic = subprocess.check_output(["readelf", "-d", str(patchelf)], text=True)
    if re.search(r"\bINTERP\b", headers) or "(NEEDED)" in dynamic:
        raise ValueError("patchelf must be statically linked")
    subprocess.run([str(patchelf.resolve()), "--version"], check=True, stdout=subprocess.DEVNULL)

    dependencies = subprocess.check_output(["ldd", str(binary.resolve())], text=True)
    libraries = {"ld-linux-x86-64.so.2": Path(match.group(1))}
    for line in dependencies.splitlines():
        line = line.strip()
        if "not found" in line:
            raise ValueError(f"missing dynamic dependency: {line}")
        match = re.match(r"(\S+)\s+=>\s+(/\S+)", line)
        if match and "/" not in match.group(1):
            libraries[match.group(1)] = Path(match.group(2))

    if not licenses.is_dir() or not any(licenses.iterdir()):
        raise ValueError("runtime and patchelf license files are required")
    with tempfile.TemporaryDirectory(prefix="zess-server-package-") as temporary:
        root = Path(temporary)
        (root / "lib").mkdir()
        shutil.copy2(binary, root / "zess")
        shutil.copy2(patchelf, root / "patchelf")
        for name, path in libraries.items():
            shutil.copy2(path.resolve(), root / "lib" / name)
        shutil.copytree(licenses, root / "licenses")
        for path, relative in runtime_files(binary, "so"):
            destination_path = root / relative
            destination_path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(path, destination_path)
        if os.environ.get("ZESS_DEBIAN_LICENSES") == "1":
            for path in libraries.values():
                for candidate in (path, path.resolve()):
                    result = subprocess.run(
                        ["dpkg-query", "-S", str(candidate)],
                        capture_output=True,
                        text=True,
                        env={**os.environ, "LC_ALL": "C", "LANGUAGE": "C"},
                    )
                    owners = debian_owners(result.stdout, candidate)
                    if result.returncode == 0 and owners:
                        break
                else:
                    raise ValueError(f"cannot find package owning {path}")
                for package in owners:
                    copyright = Path("/usr/share/doc") / package / "copyright"
                    if not copyright.is_file():
                        raise ValueError(f"missing copyright information for {package}")
                    shutil.copyfile(copyright, root / "licenses" / f"{package}-copyright")
        with tarfile.open(destination, "w:gz") as archive:
            for path in sorted(root.iterdir()):
                archive.add(path, arcname=path.name)


def verify_binary_version(binary, expected_version):
    version = subprocess.check_output([str(binary.resolve()), "--version"], text=True).strip()
    if version != f"zess {expected_version}":
        raise ValueError(f"expected zess {expected_version}, got {version!r}")


def write_metadata(destination, target, version, metadata_file):
    metadata = {
        "version": version,
        "target": target,
        "file": destination.name,
        "sha256": sha256(destination),
    }
    destination.with_name(metadata_file).write_text(json.dumps(metadata) + "\n", encoding="utf-8")


def package(target, binary, output, patchelf=None, licenses=None):
    output.mkdir(parents=True, exist_ok=True)
    expected_version = os.environ["ZESS_RELEASE_VERSION"]
    verify_binary_version(binary, expected_version)
    file = TARGETS[target]
    destination = output / file
    if target == "x86_64-unknown-linux-gnu":
        if patchelf is None or licenses is None:
            raise ValueError("Linux package requires patchelf and license directory")
        linux_bundle(binary, destination, patchelf, licenses)
    else:
        shutil.copyfile(binary, destination)
    write_metadata(destination, target, expected_version, "metadata.json")


def smoke_windows_client(destination, version):
    with tempfile.TemporaryDirectory(prefix="zess-client-smoke-") as temporary:
        root = Path(temporary)
        runtime = root / "runtime"
        with zipfile.ZipFile(destination) as archive:
            archive.extractall(root)
        verify_binary_version(root / "zess.exe", version)
        for relative_path in (
            "queries/LICENSE",
            "queries/NOTICE",
            "queries/rust/highlights.scm",
            "queries/rust/tags.scm",
            "queries/rust/textobjects.scm",
            "grammars/LICENSE-rust",
        ):
            if not (runtime / relative_path).stat().st_size:
                raise ValueError(f"empty runtime file: {relative_path}")

        # Load DLLs in a child process so Windows releases their file handles before cleanup.
        load_grammar = textwrap.dedent("""\
            import ctypes
            import sys

            library = ctypes.CDLL(sys.argv[1])
            entry = library.tree_sitter_rust
            entry.argtypes = ()
            entry.restype = ctypes.c_void_p
            if not entry():
                raise ValueError("Rust grammar export returned a null pointer")
            """)
        subprocess.run(
            [sys.executable, "-c", load_grammar, str(runtime / "grammars/rust.dll")],
            check=True,
        )


def package_windows_client(binary, output):
    output.mkdir(parents=True, exist_ok=True)
    version = os.environ["ZESS_RELEASE_VERSION"]
    destination = output / WINDOWS_CLIENT
    with zipfile.ZipFile(destination, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        archive.write(binary, "zess.exe")
        for path, relative in runtime_files(binary, "dll"):
            archive.write(path, relative)
    smoke_windows_client(destination, version)
    write_metadata(destination, WINDOWS_TARGET, version, WINDOWS_CLIENT_METADATA)


def release_asset(artifacts, output, version, target, filename, metadata_file):
    directory = artifacts / target
    metadata = json.loads((directory / metadata_file).read_text(encoding="utf-8"))
    if metadata["target"] != target or metadata["file"] != filename:
        raise ValueError(f"artifact metadata does not match {filename} for {target}")
    if metadata["version"] != version:
        raise ValueError(f"expected version {version} for {filename}, got {metadata['version']}")
    asset = directory / filename
    if sha256(asset) != metadata["sha256"]:
        raise ValueError(f"SHA-256 mismatch for {filename}")
    shutil.copyfile(asset, output / filename)
    return {"target": target, "file": filename, "sha256": metadata["sha256"]}


def manifest(artifacts, output, version):
    output.mkdir(parents=True, exist_ok=True)
    entries = []
    for target, filename in TARGETS.items():
        entries.append(release_asset(artifacts, output, version, target, filename, "metadata.json"))
    release_asset(artifacts, output, version, WINDOWS_TARGET, WINDOWS_CLIENT, WINDOWS_CLIENT_METADATA)
    (output / "manifest.json").write_text(
        json.dumps({"version": version, "artifacts": entries}, indent=2) + "\n",
        encoding="utf-8",
    )


if __name__ == "__main__":
    if sys.argv[1:] == ["record-build-runtime"]:
        record_build_runtime()
    elif len(sys.argv) in (5, 7) and sys.argv[1] == "package":
        extra = [Path(value) for value in sys.argv[5:]]
        package(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), *extra)
    elif len(sys.argv) == 4 and sys.argv[1] == "package-windows-client":
        package_windows_client(Path(sys.argv[2]), Path(sys.argv[3]))
    elif len(sys.argv) == 5 and sys.argv[1] == "manifest":
        manifest(Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4])
    else:
        sys.exit(
            "usage: server-release.py record-build-runtime"
            " | package TARGET BINARY OUTPUT [PATCHELF LICENSES]"
            " | package-windows-client BINARY OUTPUT | manifest ARTIFACTS OUTPUT VERSION"
        )
