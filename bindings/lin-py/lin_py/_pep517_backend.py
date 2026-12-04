"""PEP 517 build backend for `lin-py` backed by `lin_py.wheel_builder` (`LIN-1949`)."""

from __future__ import annotations

import os
import platform
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path
from typing import Any

from . import wheel_builder

_PROJECT_DIR = Path(__file__).resolve().parent.parent


def _shared_lib_filename() -> str:
    if sys.platform == "darwin":
        return "liblin_ffi.dylib"
    if sys.platform.startswith("win"):
        return "lin_ffi.dll"
    return "liblin_ffi.so"


def _ensure_native_lib() -> Path:
    env_lib = os.environ.get("LIN_FFI_LIB_PATH")
    if env_lib:
        cand = Path(env_lib).expanduser().resolve()
        if cand.is_file():
            return cand
        raise FileNotFoundError(f"LIN_FFI_LIB_PATH does not exist: {cand}")

    ffi_dir = _PROJECT_DIR.parent / "lin-ffi"
    lib_name = _shared_lib_filename()
    built = ffi_dir / "target" / "release" / lib_name
    if built.is_file():
        return built

    if shutil.which("cargo") is None:
        raise RuntimeError(
            "Rust toolchain (`cargo`) is required to build `lin-py` from source when `LIN_FFI_LIB_PATH` is not set"
        )
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "--manifest-path", str(ffi_dir / "Cargo.toml")],
        check=True,
    )
    if not built.is_file():
        raise FileNotFoundError(f"expected compiled FFI library at {built}")
    return built


def get_requires_for_build_wheel(config_settings: dict[str, Any] | None = None) -> list[str]:
    return []


def get_requires_for_build_sdist(config_settings: dict[str, Any] | None = None) -> list[str]:
    return []


def prepare_metadata_for_build_wheel(
    metadata_directory: str,
    config_settings: dict[str, Any] | None = None,
) -> str:
    del config_settings
    out = Path(metadata_directory)
    out.mkdir(parents=True, exist_ok=True)
    wheel_path = wheel_builder.build_wheel(
        out,
        project_dir=_PROJECT_DIR,
        lib_path=None,
        python_tag="py3",
        abi_tag="none",
        platform_tag=wheel_builder.default_host_platform_tag(),
    )
    dist_info_name = ""
    import zipfile

    with zipfile.ZipFile(wheel_path, "r") as zf:
        for member in zf.namelist():
            if ".dist-info/" in member:
                dist_info_name = member.split("/", 1)[0]
                dest = out / member
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(zf.read(member))
    wheel_path.unlink(missing_ok=True)
    return dist_info_name


def build_wheel(
    wheel_directory: str,
    config_settings: dict[str, Any] | None = None,
    metadata_directory: str | None = None,
) -> str:
    del config_settings, metadata_directory
    lib_path = _ensure_native_lib()
    wheel_path = wheel_builder.build_wheel(
        Path(wheel_directory),
        project_dir=_PROJECT_DIR,
        lib_path=lib_path,
        python_tag="py3",
        abi_tag="none",
        platform_tag=wheel_builder.default_host_platform_tag(),
    )
    wheel_builder.verify_wheel(wheel_path)
    return wheel_path.name


def build_sdist(
    sdist_directory: str,
    config_settings: dict[str, Any] | None = None,
) -> str:
    del config_settings
    report = wheel_builder.validate_wheel_matrix(_PROJECT_DIR)
    version = wheel_builder._load_toml_bytes((_PROJECT_DIR / "pyproject.toml").read_bytes())["project"]["version"]
    assert report["package"] == "lin-py"
    name = f"lin_py-{version}"
    out_dir = Path(sdist_directory).expanduser().resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    sdist_path = out_dir / f"{name}.tar.gz"
    include_files = [
        _PROJECT_DIR / "pyproject.toml",
        _PROJECT_DIR / "README.md",
        _PROJECT_DIR / "wheel-matrix.json",
        _PROJECT_DIR / "lin_py" / "__init__.py",
        _PROJECT_DIR / "lin_py" / "_ffi.py",
        _PROJECT_DIR / "lin_py" / "_pep517_backend.py",
        _PROJECT_DIR / "lin_py" / "wheel_builder.py",
    ]
    repo_license = _PROJECT_DIR.parent.parent / "LICENSE"
    with tarfile.open(sdist_path, "w:gz") as tf:
        for src in include_files:
            if src.is_file():
                rel = src.relative_to(_PROJECT_DIR)
                tf.add(src, arcname=f"{name}/{rel}")
        if repo_license.is_file():
            tf.add(repo_license, arcname=f"{name}/LICENSE")
    return sdist_path.name


__all__ = [
    "platform",
    "shutil",
    "get_requires_for_build_wheel",
    "get_requires_for_build_sdist",
    "prepare_metadata_for_build_wheel",
    "build_wheel",
    "build_sdist",
]
