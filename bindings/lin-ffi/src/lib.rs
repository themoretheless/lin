//! Panic-safe C99/C11/C++ `extern "C"` ABI for Lin (`LIN-1950`).
//!
//! Every exported FFI boundary catches Rust panics via [`std::panic::catch_unwind`],
//! validates raw pointer and UTF-8 invariants before dereferencing, and records
//! structured status codes + redacted diagnostics in a thread-local error slot.

#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use lin::error::{Error, ErrorCode, ErrorKind};
use lin::{Cell, Db, Row};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

/// C ABI revision number. Incremented only on breaking C ABI changes.
pub const LIN_ABI_VERSION: u32 = 1;

/// Operation completed successfully.
pub const LIN_OK: i32 = 0;
/// Required pointer argument was `NULL`.
pub const LIN_ERR_NULL_POINTER: i32 = -1;
/// Input byte string was not valid UTF-8 or contained an unexpected NUL byte.
pub const LIN_ERR_INVALID_UTF8: i32 = -2;
/// Query or DDL syntax error.
pub const LIN_ERR_PARSE: i32 = -3;
/// Catalog schema or static type-check error.
pub const LIN_ERR_CHECK: i32 = -4;
/// General runtime execution error.
pub const LIN_ERR_RUNTIME: i32 = -5;
/// Filesystem / durable storage I/O error.
pub const LIN_ERR_IO: i32 = -6;
/// Target row, collection, or resource was not found.
pub const LIN_ERR_NOT_FOUND: i32 = -7;
/// Unique or foreign-key constraint violation.
pub const LIN_ERR_UNIQUE_VIOLATION: i32 = -8;
/// Optimistic concurrency (`cas`) version mismatch.
pub const LIN_ERR_CAS_MISMATCH: i32 = -9;
/// Resource quota, memory, or deadline limit exceeded.
pub const LIN_ERR_RESOURCE_LIMIT: i32 = -10;
/// Database handle was already closed.
pub const LIN_ERR_CLOSED: i32 = -11;
/// Caught an unexpected internal Rust panic at the FFI boundary.
pub const LIN_ERR_PANIC: i32 = -99;

static VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();

/// Opaque C handle owning a [`lin::Db`] instance.
pub struct LinDbHandle {
    inner: Option<Db>,
}

#[derive(Debug, Clone)]
struct ThreadError {
    code: i32,
    message: String,
}

impl Default for ThreadError {
    fn default() -> Self {
        Self {
            code: LIN_OK,
            message: String::new(),
        }
    }
}

thread_local! {
    static LAST_ERROR: RefCell<ThreadError> = RefCell::new(ThreadError::default());
}

#[inline]
fn clear_last_error() {
    LAST_ERROR.with(|slot| {
        let mut err = slot.borrow_mut();
        err.code = LIN_OK;
        err.message.clear();
    });
}

#[inline]
fn record_error(code: i32, message: impl Into<String>) -> i32 {
    let msg = message.into();
    LAST_ERROR.with(|slot| {
        let mut err = slot.borrow_mut();
        err.code = code;
        err.message = msg;
    });
    code
}

fn map_lin_error(err: &Error) -> i32 {
    match err.code() {
        ErrorCode::ParseSyntax | ErrorCode::ParseUnterminatedStr | ErrorCode::ParseTrailing => {
            LIN_ERR_PARSE
        }
        ErrorCode::CheckSchema | ErrorCode::CheckType | ErrorCode::MissingSchema => LIN_ERR_CHECK,
        ErrorCode::Io | ErrorCode::PermissionDenied => LIN_ERR_IO,
        ErrorCode::NotFound => LIN_ERR_NOT_FOUND,
        ErrorCode::UniqueViolation | ErrorCode::FkViolation => LIN_ERR_UNIQUE_VIOLATION,
        ErrorCode::CasMismatch => LIN_ERR_CAS_MISMATCH,
        ErrorCode::ResourceLimit
        | ErrorCode::AllocationFailure
        | ErrorCode::DeadlineExceeded
        | ErrorCode::Canceled => LIN_ERR_RESOURCE_LIMIT,
        _ => match err.kind() {
            ErrorKind::Parse => LIN_ERR_PARSE,
            ErrorKind::Check => LIN_ERR_CHECK,
            ErrorKind::Runtime => LIN_ERR_RUNTIME,
        },
    }
}

fn record_lin_error(err: Error) -> i32 {
    let code = map_lin_error(&err);
    record_error(code, format!("[{}] {}", err.code().as_str(), err.message))
}

fn ffi_guard<F>(op_name: &'static str, f: F) -> i32
where
    F: FnOnce() -> i32,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(status) => status,
        Err(_) => record_error(
            LIN_ERR_PANIC,
            format!("internal panic caught at FFI boundary in {op_name}"),
        ),
    }
}

fn read_c_utf8<'a>(ptr: *const c_char, arg_name: &'static str) -> Result<&'a str, i32> {
    if ptr.is_null() {
        return Err(record_error(
            LIN_ERR_NULL_POINTER,
            format!("null pointer passed for argument `{arg_name}`"),
        ));
    }
    // SAFETY: Caller promises a valid NUL-terminated C string when non-null.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    cstr.to_str().map_err(|_| {
        record_error(
            LIN_ERR_INVALID_UTF8,
            format!("invalid UTF-8 byte sequence in argument `{arg_name}`"),
        )
    })
}

fn with_db_mut<F>(db: *mut LinDbHandle, op_name: &'static str, f: F) -> i32
where
    F: FnOnce(&mut Db) -> i32,
{
    if db.is_null() || !db.is_aligned() {
        return record_error(
            LIN_ERR_NULL_POINTER,
            format!("null or misaligned database handle passed to `{op_name}`"),
        );
    }
    // SAFETY: Non-null handle created by `lin_db_open_*` and owned exclusively for the call.
    let handle = unsafe { &mut *db };
    match handle.inner.as_mut() {
        Some(inner) => f(inner),
        None => record_error(
            LIN_ERR_CLOSED,
            format!("database handle passed to `{op_name}` is already closed"),
        ),
    }
}

fn cell_to_json(cell: &Cell) -> JsonValue {
    match cell {
        Cell::Null => JsonValue::Null,
        Cell::Bool(b) => JsonValue::Bool(*b),
        Cell::Int(n) => JsonValue::Number(JsonNumber::from(*n)),
        Cell::Float(f) => JsonNumber::from_f64(*f).map_or(JsonValue::Null, JsonValue::Number),
        Cell::Text(s) => JsonValue::String(s.to_string()),
        Cell::SmallText(s) => JsonValue::String(s.as_str().to_string()),
        Cell::Time(ms) => JsonValue::Number(JsonNumber::from(*ms)),
        Cell::Vec(v) => JsonValue::Array(
            v.iter()
                .map(|&x| {
                    JsonNumber::from_f64(f64::from(x)).map_or(JsonValue::Null, JsonValue::Number)
                })
                .collect(),
        ),
    }
}

fn rows_to_json_string(rows: &[Row]) -> Result<String, String> {
    let mut json_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let mut obj = JsonMap::with_capacity(row.len());
        for (k, v) in row.iter() {
            obj.insert(k.clone(), cell_to_json(v));
        }
        json_rows.push(JsonValue::Object(obj));
    }
    serde_json::to_string(&json_rows).map_err(|e| format!("failed to serialize rows to JSON: {e}"))
}

fn into_heap_c_string(s: String, op_name: &'static str) -> Result<*mut c_char, i32> {
    // Sanitize any interior NUL byte defensively by escaping or rejecting; JSON never contains raw 0x00,
    // and error messages might quote arbitrary bytes if untrusted. Replace raw '\0' with "\u{fffd}" if present.
    let clean = if s.as_bytes().contains(&0) {
        s.replace('\0', "\u{fffd}")
    } else {
        s
    };
    CString::new(clean).map(CString::into_raw).map_err(|_| {
        record_error(
            LIN_ERR_INVALID_UTF8,
            format!("interior NUL byte encountered while constructing C string in `{op_name}`"),
        )
    })
}

/// Return the C ABI revision (`1`).
#[unsafe(no_mangle)]
pub extern "C" fn lin_abi_version() -> u32 {
    catch_unwind(|| LIN_ABI_VERSION).unwrap_or(0)
}

/// Return a static NUL-terminated UTF-8 string containing the Lin crate version.
///
/// The returned pointer has `'static` lifetime and MUST NOT be passed to [`lin_string_free`].
#[unsafe(no_mangle)]
pub extern "C" fn lin_version_str() -> *const c_char {
    catch_unwind(|| VERSION_CSTR.as_ptr().cast::<c_char>()).unwrap_or(ptr::null())
}

/// Open a fresh in-memory [`LinDbHandle`].
#[unsafe(no_mangle)]
pub extern "C" fn lin_db_open_memory(out_db: *mut *mut LinDbHandle) -> i32 {
    ffi_guard("lin_db_open_memory", || {
        if out_db.is_null() || !out_db.is_aligned() {
            return record_error(
                LIN_ERR_NULL_POINTER,
                "null or misaligned pointer passed for argument `out_db` in `lin_db_open_memory`",
            );
        }
        // Initialize output to NULL before fallible operations.
        unsafe {
            *out_db = ptr::null_mut();
        }
        let handle = Box::new(LinDbHandle {
            inner: Some(Db::empty()),
        });
        // SAFETY: `out_db` checked non-null above.
        unsafe {
            *out_db = Box::into_raw(handle);
        }
        clear_last_error();
        LIN_OK
    })
}

/// Open or create a durable database directory at `path_utf8`.
#[unsafe(no_mangle)]
pub extern "C" fn lin_db_open_path(path_utf8: *const c_char, out_db: *mut *mut LinDbHandle) -> i32 {
    ffi_guard("lin_db_open_path", || {
        if out_db.is_null() || !out_db.is_aligned() {
            return record_error(
                LIN_ERR_NULL_POINTER,
                "null or misaligned pointer passed for argument `out_db` in `lin_db_open_path`",
            );
        }
        // Initialize output to NULL on failure paths.
        unsafe {
            *out_db = ptr::null_mut();
        }
        let path_str = match read_c_utf8(path_utf8, "path_utf8") {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => {
                return record_error(LIN_ERR_IO, "empty path string passed to `lin_db_open_path`");
            }
            Err(code) => return code,
        };
        match Db::open(path_str) {
            Ok(db) => {
                let handle = Box::new(LinDbHandle { inner: Some(db) });
                unsafe {
                    *out_db = Box::into_raw(handle);
                }
                clear_last_error();
                LIN_OK
            }
            Err(err) => record_lin_error(err),
        }
    })
}

/// Checkpoint (if durable), close, and unconditionally free a [`LinDbHandle`].
///
/// # Safety
/// Caller MUST hold exclusive ownership of `db` with zero concurrent in-flight calls on any thread.
/// `db` is always freed (even if checkpoint/close returns an error code), so after
/// `lin_db_close(db)` returns, `db` must never be passed to any FFI function again.
#[unsafe(no_mangle)]
pub extern "C" fn lin_db_close(db: *mut LinDbHandle) -> i32 {
    ffi_guard("lin_db_close", || {
        if db.is_null() || !db.is_aligned() {
            return record_error(
                LIN_ERR_NULL_POINTER,
                "null or misaligned database handle passed to `lin_db_close`",
            );
        }
        // SAFETY: `db` was allocated by `Box::into_raw` in `lin_db_open_*` and is consumed once here.
        let mut boxed = unsafe { Box::from_raw(db) };
        if let Some(mut inner) = boxed.inner.take() {
            if let Err(err) = inner.close() {
                return record_lin_error(err);
            }
        }
        clear_last_error();
        LIN_OK
    })
}

/// Execute a DDL or DML statement (`col`, `insert`, `update`, `delete`, etc.) and optionally
/// write the affected row count into `out_affected` (when non-null).
#[unsafe(no_mangle)]
pub extern "C" fn lin_db_execute(
    db: *mut LinDbHandle,
    query_utf8: *const c_char,
    out_affected: *mut u64,
) -> i32 {
    ffi_guard("lin_db_execute", || {
        if !out_affected.is_null() {
            if !out_affected.is_aligned() {
                return record_error(
                    LIN_ERR_NULL_POINTER,
                    "misaligned pointer passed for argument `out_affected` in `lin_db_execute`",
                );
            }
            unsafe {
                *out_affected = 0;
            }
        }
        let query = match read_c_utf8(query_utf8, "query_utf8") {
            Ok(q) => q,
            Err(code) => return code,
        };
        with_db_mut(db, "lin_db_execute", |inner| match inner.execute(query) {
            Ok(done) => {
                if !out_affected.is_null() {
                    unsafe {
                        *out_affected = done.n as u64;
                    }
                }
                clear_last_error();
                LIN_OK
            }
            Err(err) => record_lin_error(err),
        })
    })
}

/// Execute a Lin query/program and serialize result rows as a UTF-8 JSON array (`[{...}, ...]`).
///
/// Ownership of `*out_json` is transferred to the caller, who MUST free it via [`lin_string_free`].
#[unsafe(no_mangle)]
pub extern "C" fn lin_db_query_json(
    db: *mut LinDbHandle,
    query_utf8: *const c_char,
    out_json: *mut *mut c_char,
) -> i32 {
    ffi_guard("lin_db_query_json", || {
        if out_json.is_null() || !out_json.is_aligned() {
            return record_error(
                LIN_ERR_NULL_POINTER,
                "null or misaligned pointer passed for argument `out_json` in `lin_db_query_json`",
            );
        }
        unsafe {
            *out_json = ptr::null_mut();
        }
        let query = match read_c_utf8(query_utf8, "query_utf8") {
            Ok(q) => q,
            Err(code) => return code,
        };
        with_db_mut(db, "lin_db_query_json", |inner| match inner.run(query) {
            Ok(handle) => match rows_to_json_string(&handle.rows) {
                Ok(json_str) => match into_heap_c_string(json_str, "lin_db_query_json") {
                    Ok(raw_ptr) => {
                        unsafe {
                            *out_json = raw_ptr;
                        }
                        clear_last_error();
                        LIN_OK
                    }
                    Err(code) => code,
                },
                Err(msg) => record_error(LIN_ERR_RUNTIME, msg),
            },
            Err(err) => record_lin_error(err),
        })
    })
}

/// Force a durable checkpoint and WAL compaction on `db` (no-op for in-memory handles).
#[unsafe(no_mangle)]
pub extern "C" fn lin_db_checkpoint(db: *mut LinDbHandle) -> i32 {
    ffi_guard("lin_db_checkpoint", || {
        with_db_mut(db, "lin_db_checkpoint", |inner| match inner.checkpoint() {
            Ok(()) => {
                clear_last_error();
                LIN_OK
            }
            Err(err) => record_lin_error(err),
        })
    })
}

/// Return the status code recorded by the most recent FFI operation on the calling thread.
#[unsafe(no_mangle)]
pub extern "C" fn lin_last_error_code() -> i32 {
    catch_unwind(|| LAST_ERROR.with(|slot| slot.borrow().code)).unwrap_or(LIN_ERR_PANIC)
}

/// Allocate a NUL-terminated UTF-8 copy of the calling thread's last error message into `*out_msg`.
///
/// Caller MUST release `*out_msg` with [`lin_string_free`].
#[unsafe(no_mangle)]
pub extern "C" fn lin_last_error_message(out_msg: *mut *mut c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if out_msg.is_null() || !out_msg.is_aligned() {
            return LIN_ERR_NULL_POINTER;
        }
        // SAFETY: `out_msg` is non-null; clear output slot before fallible allocation.
        unsafe {
            *out_msg = ptr::null_mut();
        }
        let msg = LAST_ERROR.with(|slot| slot.borrow().message.clone());
        match into_heap_c_string(msg, "lin_last_error_message") {
            Ok(raw_ptr) => {
                unsafe {
                    *out_msg = raw_ptr;
                }
                LIN_OK
            }
            Err(code) => code,
        }
    }))
    .unwrap_or(LIN_ERR_PANIC)
}

/// Free a heap-allocated NUL-terminated string returned by [`lin_db_query_json`] or
/// [`lin_last_error_message`]. Passing `NULL` is a safe no-op.
#[unsafe(no_mangle)]
pub extern "C" fn lin_string_free(ptr: *mut c_char) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !ptr.is_null() {
            // SAFETY: `ptr` was allocated via `CString::into_raw` in this crate.
            unsafe {
                drop(CString::from_raw(ptr));
            }
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_and_version_symbols_work() {
        assert_eq!(lin_abi_version(), 1);
        let ver_ptr = lin_version_str();
        assert!(!ver_ptr.is_null());
        let ver = unsafe { CStr::from_ptr(ver_ptr) }.to_str().unwrap();
        assert_eq!(ver, "1.0.0");
    }

    #[test]
    fn memory_db_ddl_insert_query_and_errors() {
        let mut db: *mut LinDbHandle = ptr::null_mut();
        assert_eq!(lin_db_open_memory(&mut db), LIN_OK);
        assert!(!db.is_null());

        let ddl = CString::new("col widgets { name: text, qty: i64 }").unwrap();
        let mut affected = 0u64;
        assert_eq!(lin_db_execute(db, ddl.as_ptr(), &mut affected), LIN_OK);

        let ins = CString::new(
            r#"insert widgets [ { name: "gear", qty: 12 }, { name: "spring", qty: 5 } ]"#,
        )
        .unwrap();
        assert_eq!(lin_db_execute(db, ins.as_ptr(), &mut affected), LIN_OK);
        assert_eq!(affected, 2);

        let q = CString::new("widgets | qty >= 10 | { name, qty }").unwrap();
        let mut json_ptr: *mut c_char = ptr::null_mut();
        assert_eq!(lin_db_query_json(db, q.as_ptr(), &mut json_ptr), LIN_OK);
        assert!(!json_ptr.is_null());
        let json_str = unsafe { CStr::from_ptr(json_ptr) }.to_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(json_str).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 1);
        assert_eq!(parsed[0]["name"], "gear");
        assert_eq!(parsed[0]["qty"], 12);
        lin_string_free(json_ptr);

        // Parse error sets thread-local error code and message
        let bad = CString::new("widgets | == ???").unwrap();
        assert_eq!(
            lin_db_execute(db, bad.as_ptr(), &mut affected),
            LIN_ERR_PARSE
        );
        assert_eq!(lin_last_error_code(), LIN_ERR_PARSE);
        let mut err_ptr: *mut c_char = ptr::null_mut();
        assert_eq!(lin_last_error_message(&mut err_ptr), LIN_OK);
        let err_msg = unsafe { CStr::from_ptr(err_ptr) }.to_str().unwrap();
        assert!(err_msg.contains("E_PARSE"), "unexpected err_msg: {err_msg}");
        lin_string_free(err_ptr);

        // Null pointer redacts cleanly without panicking
        assert_eq!(lin_db_open_memory(ptr::null_mut()), LIN_ERR_NULL_POINTER);
        assert_eq!(lin_last_error_code(), LIN_ERR_NULL_POINTER);

        assert_eq!(lin_db_checkpoint(db), LIN_OK);
        assert_eq!(lin_db_close(db), LIN_OK);
    }
}
