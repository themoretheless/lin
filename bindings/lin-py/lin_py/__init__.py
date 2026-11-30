"""Public Python API for Lin (`LIN-1949`)."""

from __future__ import annotations

import ctypes
import os
import threading
from typing import Any

from ._ffi import (
    LIN_ABI_VERSION,
    LIN_ERR_CAS_MISMATCH,
    LIN_ERR_CHECK,
    LIN_ERR_CLOSED,
    LIN_ERR_INVALID_UTF8,
    LIN_ERR_IO,
    LIN_ERR_NOT_FOUND,
    LIN_ERR_NULL_POINTER,
    LIN_ERR_PANIC,
    LIN_ERR_PARSE,
    LIN_ERR_RESOURCE_LIMIT,
    LIN_ERR_RUNTIME,
    LIN_ERR_UNIQUE_VIOLATION,
    LIN_OK,
    LinCasMismatchError,
    LinCheckError,
    LinClosedError,
    LinConstraintError,
    LinError,
    LinIoError,
    LinNotFoundError,
    LinNullPointerError,
    LinPanicError,
    LinParseError,
    LinResourceLimitError,
    LinRuntimeError,
    LinUtf8Error,
    _FfiBinding,
    abi_version,
    encode_strict_utf8_cstr,
    load_binding,
    parse_query_rows_json,
    version,
)

__version__ = "1.0.0"

__all__ = [
    "LIN_ABI_VERSION",
    "LIN_OK",
    "LIN_ERR_NULL_POINTER",
    "LIN_ERR_INVALID_UTF8",
    "LIN_ERR_PARSE",
    "LIN_ERR_CHECK",
    "LIN_ERR_RUNTIME",
    "LIN_ERR_IO",
    "LIN_ERR_NOT_FOUND",
    "LIN_ERR_UNIQUE_VIOLATION",
    "LIN_ERR_CAS_MISMATCH",
    "LIN_ERR_RESOURCE_LIMIT",
    "LIN_ERR_CLOSED",
    "LIN_ERR_PANIC",
    "LinDb",
    "LinError",
    "LinNullPointerError",
    "LinUtf8Error",
    "LinParseError",
    "LinCheckError",
    "LinRuntimeError",
    "LinIoError",
    "LinNotFoundError",
    "LinConstraintError",
    "LinCasMismatchError",
    "LinResourceLimitError",
    "LinClosedError",
    "LinPanicError",
    "abi_version",
    "version",
    "__version__",
]


class LinDb:
    """Deterministic Python wrapper over `LinDbHandle*` supporting `with` blocks."""

    def __init__(self, binding: _FfiBinding, handle: ctypes.c_void_p) -> None:
        self._binding = binding
        self._lock = threading.RLock()
        self._handle: ctypes.c_void_p | None = handle

    @classmethod
    def open_memory(cls, *, lib_path: str | os.PathLike[str] | None = None) -> LinDb:
        """Open a fresh in-memory Lin database."""
        binding = load_binding(lib_path)
        out_handle = ctypes.c_void_p(0)
        rc = int(binding.lib.lin_db_open_memory(ctypes.byref(out_handle)))
        if rc != LIN_OK or not out_handle.value:
            binding.raise_last_error(rc)
        return cls(binding, out_handle)

    @classmethod
    def open(
        cls,
        path: str | bytes | os.PathLike[str],
        *,
        lib_path: str | os.PathLike[str] | None = None,
    ) -> LinDb:
        """Open or create a durable Lin database directory at `path`."""
        binding = load_binding(lib_path)
        if isinstance(path, os.PathLike):
            raw_path: str | bytes = os.fspath(path)
        else:
            raw_path = path
        encoded = encode_strict_utf8_cstr(raw_path, "path")
        out_handle = ctypes.c_void_p(0)
        rc = int(binding.lib.lin_db_open_path(encoded, ctypes.byref(out_handle)))
        if rc != LIN_OK or not out_handle.value:
            binding.raise_last_error(rc)
        return cls(binding, out_handle)

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._handle is None or not self._handle.value

    def _require_handle(self) -> ctypes.c_void_p:
        with self._lock:
            if self._handle is None or not self._handle.value:
                raise LinClosedError(LIN_ERR_CLOSED, "LinDb handle is already closed")
            return self._handle

    def execute(self, stmt: str | bytes) -> int:
        """Execute a DDL/DML statement and return the affected row count."""
        encoded = encode_strict_utf8_cstr(stmt, "stmt")
        affected = ctypes.c_uint64(0)
        with self._lock:
            handle = self._require_handle()
            rc = int(
                self._binding.lib.lin_db_execute(handle, encoded, ctypes.byref(affected))
            )
            if rc != LIN_OK:
                self._binding.raise_last_error(rc)
        return int(affected.value)

    def query(self, stmt: str | bytes) -> list[dict[str, Any]]:
        """Execute a Lin query/program and decode result rows as `list[dict]`."""
        encoded = encode_strict_utf8_cstr(stmt, "stmt")
        out_json = ctypes.c_void_p(0)
        with self._lock:
            handle = self._require_handle()
            rc = int(
                self._binding.lib.lin_db_query_json(
                    handle, encoded, ctypes.byref(out_json)
                )
            )
            if rc != LIN_OK:
                self._binding.raise_last_error(rc)
            raw_json = self._binding.read_and_free_c_string(out_json)
        return parse_query_rows_json(raw_json)

    def checkpoint(self) -> None:
        """Force a durable checkpoint and WAL compaction."""
        with self._lock:
            handle = self._require_handle()
            rc = int(self._binding.lib.lin_db_checkpoint(handle))
            if rc != LIN_OK:
                self._binding.raise_last_error(rc)

    def close(self) -> None:
        """Idempotently close and deallocate the underlying native handle."""
        with self._lock:
            if self._handle is None or not self._handle.value:
                self._handle = None
                return
            handle = self._handle
            try:
                rc = int(self._binding.lib.lin_db_close(handle))
            finally:
                self._handle = None
            if rc != LIN_OK:
                self._binding.raise_last_error(rc)

    def __enter__(self) -> LinDb:
        with self._lock:
            self._require_handle()
            return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def __del__(self) -> None:
        lock = getattr(self, "_lock", None)
        handle = getattr(self, "_handle", None)
        binding = getattr(self, "_binding", None)
        if lock is not None:
            with lock:
                handle = getattr(self, "_handle", None)
                if handle is not None and getattr(handle, "value", None) and binding is not None:
                    self._handle = None
                    try:
                        binding.lib.lin_db_close(handle)
                    except Exception:
                        pass
        elif handle is not None and getattr(handle, "value", None) and binding is not None:
            self._handle = None
            try:
                binding.lib.lin_db_close(handle)
            except Exception:
                pass
