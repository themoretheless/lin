"""PEP 427 `.whl` builder, RECORD SHA-256 verifier, and wheel matrix validator (`LIN-1949`)."""

from __future__ import annotations

import base64
import hashlib
import json
import os
import platform
import re
import sys
import zipfile
from pathlib import Path
from typing import Any

try:
    import tomllib as _tomllib  # Python 3.11+
except ModuleNotFoundError:  # pragma: no cover - Python 3.10 fallback
    try:
        import tomli as _tomllib  # type: ignore[import-not-found,no-redef]
    except ModuleNotFoundError:
        _tomllib = None  # type: ignore[assignment]


def _parse_simple_toml(text: str) -> dict[str, Any]:
    """Minimal stdlib TOML subset parser used only on Python 3.10 when `tomli` is absent."""
    root: dict[str, Any] = {}
    cur: dict[str, Any] = root
    buf = ""
    for raw_line in text.splitlines():
        line = raw_line.split("#", 1)[0].strip()
        if not line:
            continue
        if buf:
            buf = f"{buf} {line}"
            if buf.count("[") > buf.count("]"):
                continue
            line = buf
            buf = ""
        elif line.startswith("[") and "=" in line and line.count("[") > line.count("]"):
            buf = line
            continue
        if line.startswith("[") and line.endswith("]"):
            cur = root
            for part in line[1:-1].strip().split("."):
                part = part.strip().strip('"').strip("'")
                cur = cur.setdefault(part, {})
            continue
        if "=" in line:
            key, val = line.split("=", 1)
            key = key.strip().strip('"').strip("'")
            val = val.strip()
            if "=" in line and val.startswith("[") and val.count("[") > val.count("]"):
                buf = f"{key} = {val}"
                continue
            cur[key] = _parse_toml_val(val)
    return root


def _parse_toml_val(val: str) -> Any:
    if (val.startswith('"') and val.endswith('"')) or (
        val.startswith("'") and val.endswith("'")
    ):
        return val[1:-1]
    if val == "true":
        return True
    if val == "false":
        return False
    if val.startswith("[") and val.endswith("]"):
        inner = val[1:-1].strip()
        if not inner:
            return []
        return [
            _parse_toml_val(item.strip())
            for item in re.findall(r'"[^"]*"|\'[^\']*\'|[^,]+', inner)
            if item.strip()
        ]
    return val


def _load_toml_bytes(data: bytes) -> dict[str, Any]:
    if _tomllib is not None:
        return _tomllib.loads(data.decode("utf-8"))
    return _parse_simple_toml(data.decode("utf-8"))

REQUIRED_PLATFORMS = (
    "manylinux_2_28_x86_64",
    "manylinux_2_28_aarch64",
    "musllinux_1_2_x86_64",
    "macosx_11_0_arm64",
    "macosx_10_12_x86_64",
    "win_amd64",
)

REQUIRED_PYTHON_VERSIONS = ("3.10", "3.11", "3.12", "3.13")


def pep427_digest(data: bytes) -> str:
    digest = hashlib.sha256(data).digest()
    encoded = base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")
    return f"sha256={encoded}"


def default_host_platform_tag() -> str:
    machine = platform.machine().lower()
    if sys.platform == "darwin":
        if machine in ("arm64", "aarch64"):
            return "macosx_11_0_arm64"
        return "macosx_10_12_x86_64"
    if sys.platform.startswith("win"):
        return "win_amd64"
    arch = "aarch64" if machine in ("aarch64", "arm64") else "x86_64"
    libc_name, libc_ver = platform.libc_ver()
    if libc_name == "glibc" and libc_ver:
        parts = libc_ver.split(".")
        if len(parts) >= 2 and parts[0].isdigit() and parts[1].isdigit():
            maj, min_v = int(parts[0]), int(parts[1])
            if (maj, min_v) >= (2, 17):
                return f"manylinux_{maj}_{min_v}_{arch}"
    elif libc_name == "musl" or any(Path("/lib").glob("ld-musl-*.so*")):
        return f"musllinux_1_2_{arch}"
    return f"manylinux_2_28_{arch}"


def validate_wheel_matrix(project_dir: str | os.PathLike[str] | None = None) -> dict[str, Any]:
    """Validate PEP 621 / cibuildwheel / wheel-matrix.json consistency across all 24 targets."""
    root = (
        Path(project_dir).resolve()
        if project_dir is not None
        else Path(__file__).resolve().parent.parent
    )
    pyproject_path = root / "pyproject.toml"
    matrix_path = root / "wheel-matrix.json"

    with pyproject_path.open("rb") as f:
        pyproject = _load_toml_bytes(f.read())
    with matrix_path.open("r", encoding="utf-8") as f:
        matrix = json.load(f)

    proj = pyproject["project"]
    cibw = pyproject["tool"]["cibuildwheel"]
    decl = pyproject["tool"]["lin_wheel_matrix"]

    if proj["name"] != "lin-py" or matrix["package"] != "lin-py":
        raise ValueError("package name mismatch between pyproject.toml and wheel-matrix.json")
    if proj["version"] != matrix["version"]:
        raise ValueError("version mismatch between pyproject.toml and wheel-matrix.json")

    py_versions = tuple(matrix["python_versions"])
    if py_versions != REQUIRED_PYTHON_VERSIONS or tuple(decl["python_versions"]) != REQUIRED_PYTHON_VERSIONS:
        raise ValueError(f"expected Python versions {REQUIRED_PYTHON_VERSIONS}, got {py_versions}")

    expected_cp = [f"cp{v.replace('.', '')}-*" for v in REQUIRED_PYTHON_VERSIONS]
    if cibw["build"] != expected_cp:
        raise ValueError(f"cibuildwheel.build mismatch: {cibw['build']} != {expected_cp}")

    target_platforms = tuple(t["platform_tag"] for t in matrix["targets"])
    if target_platforms != REQUIRED_PLATFORMS or tuple(decl["platforms"]) != REQUIRED_PLATFORMS:
        raise ValueError(f"expected platforms {REQUIRED_PLATFORMS}, got {target_platforms}")

    combinations = [
        f"lin_py-{proj['version']}-{cp}-{cp}-{target['platform_tag']}.whl"
        for cp in matrix["cp_tags"]
        for target in matrix["targets"]
    ]
    return {
        "package": proj["name"],
        "version": proj["version"],
        "python_versions": list(py_versions),
        "platforms": list(target_platforms),
        "wheel_count": len(combinations),
        "wheels": combinations,
    }


def build_wheel(
    out_dir: str | os.PathLike[str],
    *,
    project_dir: str | os.PathLike[str] | None = None,
    lib_path: str | os.PathLike[str] | None = None,
    python_tag: str = "py3",
    abi_tag: str = "none",
    platform_tag: str | None = None,
) -> Path:
    """Build a deterministic PEP 427 `.whl` archive with SHA-256 `RECORD` digests."""
    root = (
        Path(project_dir).resolve()
        if project_dir is not None
        else Path(__file__).resolve().parent.parent
    )
    with (root / "pyproject.toml").open("rb") as f:
        pyproject = _load_toml_bytes(f.read())

    version = pyproject["project"]["version"]
    summary = pyproject["project"]["description"]
    req_py = pyproject["project"]["requires-python"]

    resolved_lib: Path | None = None
    if lib_path is not None:
        resolved_lib = Path(lib_path).expanduser().resolve()
    elif os.environ.get("LIN_FFI_LIB_PATH"):
        cand = Path(os.environ["LIN_FFI_LIB_PATH"]).expanduser().resolve()
        if cand.is_file():
            resolved_lib = cand

    plat = platform_tag or (default_host_platform_tag() if resolved_lib else "any")
    dist_name = "lin_py"
    dist_info = f"{dist_name}-{version}.dist-info"
    wheel_filename = f"{dist_name}-{version}-{python_tag}-{abi_tag}-{plat}.whl"

    out_path = Path(out_dir).expanduser().resolve()
    out_path.mkdir(parents=True, exist_ok=True)
    wheel_path = out_path / wheel_filename

    pkg_src = root / "lin_py"
    excluded_builder_files = {"wheel_builder.py", "_pep517_backend.py"}
    entries: list[tuple[str, bytes]] = []
    for py_file in sorted(pkg_src.glob("*.py")):
        if py_file.name in excluded_builder_files:
            continue
        entries.append((f"lin_py/{py_file.name}", py_file.read_bytes()))

    if resolved_lib is not None:
        if not resolved_lib.is_file():
            raise FileNotFoundError(f"native shared library not found: {resolved_lib}")
        entries.append((f"lin_py/_lib/{resolved_lib.name}", resolved_lib.read_bytes()))

    license_path = root.parent.parent / "LICENSE"
    if license_path.is_file():
        entries.append((f"{dist_info}/LICENSE", license_path.read_bytes()))

    readme_text = (root / "README.md").read_text(encoding="utf-8")
    metadata_content = (
        "Metadata-Version: 2.1\n"
        "Name: lin-py\n"
        f"Version: {version}\n"
        f"Summary: {summary}\n"
        "License: MIT\n"
        f"Requires-Python: {req_py}\n"
        "\n"
        f"{readme_text.strip()}\n"
    ).encode("utf-8")

    root_is_purelib = "false" if resolved_lib is not None else "true"
    wheel_content = (
        "Wheel-Version: 1.0\n"
        f"Generator: lin-py-wheel-builder ({version})\n"
        f"Root-Is-Purelib: {root_is_purelib}\n"
        f"Tag: {python_tag}-{abi_tag}-{plat}\n"
    ).encode("utf-8")

    entries.append((f"{dist_info}/METADATA", metadata_content))
    entries.append((f"{dist_info}/WHEEL", wheel_content))

    record_lines: list[str] = []
    for arcname, payload in entries:
        record_lines.append(f"{arcname},{pep427_digest(payload)},{len(payload)}")
    record_arcname = f"{dist_info}/RECORD"
    record_lines.append(f"{record_arcname},,")
    record_bytes = ("\n".join(record_lines) + "\n").encode("utf-8")
    entries.append((record_arcname, record_bytes))

    with zipfile.ZipFile(wheel_path, mode="w", compression=zipfile.ZIP_DEFLATED) as zf:
        for arcname, payload in entries:
            info = zipfile.ZipInfo(arcname, date_time=(2026, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = 0o644 << 16
            zf.writestr(info, payload)

    return wheel_path


def verify_wheel(wheel_path: str | os.PathLike[str]) -> dict[str, Any]:
    """Verify PEP 427 `WHEEL`, `METADATA`, and every SHA-256 entry in `RECORD`."""
    path = Path(wheel_path).expanduser().resolve()
    if not path.is_file():
        raise FileNotFoundError(f"wheel not found: {path}")

    stem_parts = path.stem.split("-")
    if len(stem_parts) < 5:
        raise ValueError(f"invalid PEP 427 wheel filename: {path.name}")

    with zipfile.ZipFile(path, mode="r") as zf:
        names = zf.namelist()
        dist_infos = sorted({n.split("/")[0] for n in names if ".dist-info/" in n})
        if len(dist_infos) != 1:
            raise ValueError(f"expected exactly 1 .dist-info directory, found {dist_infos}")
        dist_info = dist_infos[0]

        metadata_arc = f"{dist_info}/METADATA"
        wheel_arc = f"{dist_info}/WHEEL"
        record_arc = f"{dist_info}/RECORD"
        for req in (metadata_arc, wheel_arc, record_arc, "lin_py/__init__.py", "lin_py/_ffi.py"):
            if req not in names:
                raise ValueError(f"wheel missing required file: {req}")

        metadata_txt = zf.read(metadata_arc).decode("utf-8")
        wheel_txt = zf.read(wheel_arc).decode("utf-8")
        if "Name: lin-py" not in metadata_txt or "Metadata-Version: 2.1" not in metadata_txt:
            raise ValueError("invalid METADATA header in wheel")
        if "Wheel-Version: 1.0" not in wheel_txt or "Tag: " not in wheel_txt:
            raise ValueError("invalid WHEEL metadata in wheel")

        record_txt = zf.read(record_arc).decode("utf-8")
        recorded: dict[str, tuple[str, str]] = {}
        for line in record_txt.splitlines():
            if not line.strip():
                continue
            parts = line.split(",")
            if len(parts) != 3:
                raise ValueError(f"malformed RECORD line: {line!r}")
            recorded[parts[0]] = (parts[1], parts[2])

        if set(recorded.keys()) != set(names):
            raise ValueError(
                f"RECORD entries mismatch archive members: {set(recorded) ^ set(names)}"
            )

        verified_files = 0
        for name in names:
            expected_hash, expected_len = recorded[name]
            if name == record_arc:
                if expected_hash != "" or expected_len != "":
                    raise ValueError("RECORD self-entry must have empty hash and size")
                continue
            payload = zf.read(name)
            actual_hash = pep427_digest(payload)
            if actual_hash != expected_hash:
                raise ValueError(
                    f"RECORD digest mismatch for {name}: {actual_hash} != {expected_hash}"
                )
            if str(len(payload)) != expected_len:
                raise ValueError(
                    f"RECORD size mismatch for {name}: {len(payload)} != {expected_len}"
                )
            verified_files += 1

    return {
        "wheel": str(path),
        "dist_info": dist_info,
        "verified_files": verified_files,
        "bundled_native_lib": any(n.startswith("lin_py/_lib/") for n in names),
    }
