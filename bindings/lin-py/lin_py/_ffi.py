"""Low-level ctypes bridge and structured error mapping over `liblin_ffi` (`LIN-1949`)."""

from __future__ import annotations

import ctypes
import json
import os
import sys
from pathlib import Path
from typing import Any

LIN_ABI_VERSION = 1

LIN_OK = 0
LIN_ERR_NULL_POINTER = -1
LIN_ERR_INVALID_UTF8 = -2
LIN_ERR_PARSE = -3
LIN_ERR_CHECK = -4
LIN_ERR_RUNTIME = -5
LIN_ERR_IO = -6
LIN_ERR_NOT_FOUND = -7
LIN_ERR_UNIQUE_VIOLATION = -8
LIN_ERR_CAS_MISMATCH = -9
LIN_ERR_RESOURCE_LIMIT = -10
LIN_ERR_CLOSED = -11
LIN_ERR_PANIC = -99


class LinError(Exception):
    """Base exception for all Lin FFI and validation errors."""

    def __init__(self, code: int, message: str) -> None:
        self.code = int(code)
        self.message = str(message)
        super().__init__(f"[code={self.code}] {self.message}")


class LinNullPointerError(LinError):
    """Raised when a required C pointer argument was NULL (`LIN_ERR_NULL_POINTER`)."""


class LinUtf8Error(LinError):
    """Raised on invalid UTF-8 bytes or interior NUL bytes (`LIN_ERR_INVALID_UTF8`)."""


class LinParseError(LinError):
    """Raised on Lin query or DDL syntax errors (`LIN_ERR_PARSE`)."""


class LinCheckError(LinError):
    """Raised on schema or static type-check errors (`LIN_ERR_CHECK`)."""


class LinRuntimeError(LinError):
    """Raised on runtime execution errors (`LIN_ERR_RUNTIME`)."""


class LinIoError(LinError):
    """Raised on durable filesystem I/O errors (`LIN_ERR_IO`)."""


class LinNotFoundError(LinError):
    """Raised when a target record or resource does not exist (`LIN_ERR_NOT_FOUND`)."""


class LinConstraintError(LinError):
    """Raised on unique or foreign-key constraint violations (`LIN_ERR_UNIQUE_VIOLATION`)."""


class LinCasMismatchError(LinError):
    """Raised on optimistic concurrency CAS mismatches (`LIN_ERR_CAS_MISMATCH`)."""


class LinResourceLimitError(LinError):
    """Raised when query quotas, memory, or deadlines are exceeded (`LIN_ERR_RESOURCE_LIMIT`)."""


class LinClosedError(LinError):
    """Raised when operating on an already-closed `LinDb` (`LIN_ERR_CLOSED`)."""


class LinPanicError(LinError):
    """Raised if an internal Rust panic was caught at the FFI boundary (`LIN_ERR_PANIC`)."""


_ERROR_CLASS_BY_CODE: dict[int, type[LinError]] = {
    LIN_ERR_NULL_POINTER: LinNullPointerError,
    LIN_ERR_INVALID_UTF8: LinUtf8Error,
    LIN_ERR_PARSE: LinParseError,
    LIN_ERR_CHECK: LinCheckError,
    LIN_ERR_RUNTIME: LinRuntimeError,
    LIN_ERR_IO: LinIoError,
    LIN_ERR_NOT_FOUND: LinNotFoundError,
    LIN_ERR_UNIQUE_VIOLATION: LinConstraintError,
    LIN_ERR_CAS_MISMATCH: LinCasMismatchError,
    LIN_ERR_RESOURCE_LIMIT: LinResourceLimitError,
    LIN_ERR_CLOSED: LinClosedError,
    LIN_ERR_PANIC: LinPanicError,
}


def make_lin_error(code: int, message: str) -> LinError:
    cls = _ERROR_CLASS_BY_CODE.get(code, LinError)
    return cls(code, message)


def encode_strict_utf8_cstr(value: str | bytes, arg_name: str = "input") -> bytes:
    """Validate strict UTF-8 and reject interior NUL bytes before crossing ctypes."""
    if isinstance(value, str):
        try:
            raw = value.encode("utf-8", errors="strict")
        except UnicodeEncodeError as exc:
            raise LinUtf8Error(
                LIN_ERR_INVALID_UTF8,
                f"invalid UTF-8 string in `{arg_name}`: {exc}",
            ) from exc
    elif isinstance(value, (bytes, bytearray, memoryview)):
        raw = bytes(value)
        try:
            raw.decode("utf-8", errors="strict")
        except UnicodeDecodeError as exc:
            raise LinUtf8Error(
                LIN_ERR_INVALID_UTF8,
                f"invalid UTF-8 byte sequence in `{arg_name}`: {exc}",
            ) from exc
    else:
        raise TypeError(f"`{arg_name}` must be str or bytes, got {type(value).__name__}")

    if b"\x00" in raw:
        raise LinUtf8Error(
            LIN_ERR_INVALID_UTF8,
            f"interior NUL byte is not allowed in `{arg_name}`",
        )
    return raw


def _candidate_lib_names() -> list[str]:
    if sys.platform == "darwin":
        return ["liblin_ffi.dylib"]
    if sys.platform.startswith("win"):
        return ["lin_ffi.dll", "liblin_ffi.dll"]
    return ["liblin_ffi.so"]


def _discover_lib_path(explicit_path: str | os.PathLike[str] | None = None) -> Path:
    if explicit_path is not None:
        p = Path(explicit_path).expanduser().resolve()
        if p.is_file():
            return p
        raise FileNotFoundError(f"explicit liblin_ffi path does not exist: {p}")

    env_path = os.environ.get("LIN_FFI_LIB_PATH")
    if env_path:
        p = Path(env_path).expanduser().resolve()
        if p.is_file():
            return p
        raise FileNotFoundError(f"LIN_FFI_LIB_PATH does not exist: {p}")

    pkg_dir = Path(__file__).resolve().parent
    names = _candidate_lib_names()

    # 1. Bundled wheel shared library directory (`lin_py/_lib/`)
    for name in names:
        bundled = pkg_dir / "_lib" / name
        if bundled.is_file():
            return bundled

    # 2. Adjacent workspace build directories (`bindings/lin-ffi/target/{release,debug}/`)
    ffi_dir = pkg_dir.parent.parent / "lin-ffi" / "target"
    for profile in ("release", "debug"):
        for name in names:
            cand = ffi_dir / profile / name
            if cand.is_file():
                return cand

    raise FileNotFoundError(
        "could not locate `liblin_ffi`; set LIN_FFI_LIB_PATH or build `bindings/lin-ffi`"
    )


class _FfiBinding:
    """Configured ctypes CDLL wrapper with exact C ABI prototypes."""

    def __init__(self, lib_path: Path) -> None:
        self.lib_path = lib_path
        lib = ctypes.CDLL(str(lib_path))

        lib.lin_abi_version.argtypes = []
        lib.lin_abi_version.restype = ctypes.c_uint32

        lib.lin_version_str.argtypes = []
        lib.lin_version_str.restype = ctypes.c_void_p

        lib.lin_db_open_memory.argtypes = [ctypes.POINTER(ctypes.c_void_p)]
        lib.lin_db_open_memory.restype = ctypes.c_int32

        lib.lin_db_open_path.argtypes = [ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p)]
        lib.lin_db_open_path.restype = ctypes.c_int32

        lib.lin_db_close.argtypes = [ctypes.c_void_p]
        lib.lin_db_close.restype = ctypes.c_int32

        lib.lin_db_execute.argtypes = [
            ctypes.c_void_p,
            ctypes.c_char_p,
            ctypes.POINTER(ctypes.c_uint64),
        ]
        lib.lin_db_execute.restype = ctypes.c_int32

        lib.lin_db_query_json.argtypes = [
            ctypes.c_void_p,
            ctypes.c_char_p,
            ctypes.POINTER(ctypes.c_void_p),
        ]
        lib.lin_db_query_json.restype = ctypes.c_int32

        lib.lin_db_checkpoint.argtypes = [ctypes.c_void_p]
        lib.lin_db_checkpoint.restype = ctypes.c_int32

        lib.lin_last_error_code.argtypes = []
        lib.lin_last_error_code.restype = ctypes.c_int32

        lib.lin_last_error_message.argtypes = [ctypes.POINTER(ctypes.c_void_p)]
        lib.lin_last_error_message.restype = ctypes.c_int32

        lib.lin_string_free.argtypes = [ctypes.c_void_p]
        lib.lin_string_free.restype = None

        abi = int(lib.lin_abi_version())
        if abi != LIN_ABI_VERSION:
            raise RuntimeError(
                f"incompatible liblin_ffi ABI version: expected {LIN_ABI_VERSION}, got {abi}"
            )
        self.lib = lib

    def read_and_free_c_string(self, raw_ptr: ctypes.c_void_p) -> str:
        if not raw_ptr or not raw_ptr.value:
            return ""
        try:
            data = ctypes.string_at(raw_ptr.value)
            return data.decode("utf-8", errors="replace")
        finally:
            self.lib.lin_string_free(raw_ptr)

    def raise_last_error(self, fallback_code: int) -> None:
        code = int(self.lib.lin_last_error_code()) or int(fallback_code)
        msg_ptr = ctypes.c_void_p(0)
        rc = int(self.lib.lin_last_error_message(ctypes.byref(msg_ptr)))
        if rc == LIN_OK and msg_ptr.value:
            msg = self.read_and_free_c_string(msg_ptr)
        else:
            msg = f"FFI call failed with status {code}"
        raise make_lin_error(code, msg)


_LOADED_BINDINGS: dict[Path, _FfiBinding] = {}


def load_binding(lib_path: str | os.PathLike[str] | None = None) -> _FfiBinding:
    resolved = _discover_lib_path(lib_path)
    cached = _LOADED_BINDINGS.get(resolved)
    if cached is not None:
        return cached
    binding = _FfiBinding(resolved)
    _LOADED_BINDINGS[resolved] = binding
    return binding


def abi_version(lib_path: str | os.PathLike[str] | None = None) -> int:
    return int(load_binding(lib_path).lib.lin_abi_version())


def version(lib_path: str | os.PathLike[str] | None = None) -> str:
    ptr = load_binding(lib_path).lib.lin_version_str()
    if not ptr:
        return ""
    return ctypes.string_at(ptr).decode("utf-8")


def parse_query_rows_json(raw_json: str) -> list[dict[str, Any]]:
    parsed = json.loads(raw_json)
    if not isinstance(parsed, list):
        raise LinRuntimeError(LIN_ERR_RUNTIME, "expected JSON array from lin_db_query_json")
    return parsed
