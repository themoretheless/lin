/*
 * lin.h — Official C99 / C11 / C++ ABI header for Lin (`LIN-1950`).
 *
 * Thread safety & ownership rules:
 * - Separate `LinDbHandle*` instances may be used concurrently on distinct threads;
 *   a single `LinDbHandle*` requires external synchronization if shared across threads.
 * - `lin_last_error_code()` and `lin_last_error_message()` read thread-local diagnostic state.
 * - `lin_version_str()` returns a `'static` NUL-terminated string and MUST NOT be freed.
 * - Strings written into `*out_json` (`lin_db_query_json`) and `*out_msg`
 *   (`lin_last_error_message`) MUST be released via `lin_string_free()`.
 */

#ifndef LIN_H
#define LIN_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/** Current C ABI revision number. */
#define LIN_ABI_VERSION 1u

/** Status codes returned by `lin_*` functions. */
#define LIN_OK                     0
#define LIN_ERR_NULL_POINTER      (-1)
#define LIN_ERR_INVALID_UTF8      (-2)
#define LIN_ERR_PARSE             (-3)
#define LIN_ERR_CHECK             (-4)
#define LIN_ERR_RUNTIME           (-5)
#define LIN_ERR_IO                (-6)
#define LIN_ERR_NOT_FOUND         (-7)
#define LIN_ERR_UNIQUE_VIOLATION  (-8)
#define LIN_ERR_CAS_MISMATCH      (-9)
#define LIN_ERR_RESOURCE_LIMIT    (-10)
#define LIN_ERR_CLOSED            (-11)
#define LIN_ERR_PANIC             (-99)

/** Opaque handle representing an open in-memory or durable Lin database. */
typedef struct LinDbHandle LinDbHandle;

/** Return the compiled C ABI revision (`LIN_ABI_VERSION`). */
uint32_t lin_abi_version(void);

/**
 * Return the static NUL-terminated UTF-8 library version string (e.g. `"1.0.0"`).
 * Do NOT pass the returned pointer to `lin_string_free`.
 */
const char *lin_version_str(void);

/**
 * Open a fresh in-memory database handle and store it in `*out_db`.
 * Returns `LIN_OK` (0) on success or a negative `LIN_ERR_*` code on failure.
 */
int32_t lin_db_open_memory(LinDbHandle **out_db);

/**
 * Open or create a durable database directory at `path_utf8` and store it in `*out_db`.
 * Returns `LIN_OK` (0) on success or a negative `LIN_ERR_*` code on failure.
 */
int32_t lin_db_open_path(const char *path_utf8, LinDbHandle **out_db);

/**
 * Flush/checkpoint (if durable), close, and unconditionally free `db`.
 * Caller MUST hold exclusive ownership of `db` with zero concurrent in-flight calls on other
 * threads; `db` is always freed even if `lin_db_close` returns an error code, so after
 * `lin_db_close(db)` returns, `db` is invalid and must never be used or freed again.
 */
int32_t lin_db_close(LinDbHandle *db);

/**
 * Execute a UTF-8 DDL or DML statement (`col`, `insert`, `update`, `delete`, etc.).
 * When `out_affected` is non-NULL, receives the number of affected rows.
 */
int32_t lin_db_execute(LinDbHandle *db, const char *query_utf8, uint64_t *out_affected);

/**
 * Execute a UTF-8 Lin query/program and serialize result rows as a JSON array (`[{...}, ...]`).
 * On `LIN_OK`, `*out_json` points to a NUL-terminated heap string that MUST be freed with
 * `lin_string_free(*out_json)`.
 */
int32_t lin_db_query_json(LinDbHandle *db, const char *query_utf8, char **out_json);

/**
 * Force a durable checkpoint and WAL compaction on `db` (no-op for in-memory handles).
 */
int32_t lin_db_checkpoint(LinDbHandle *db);

/**
 * Return the negative `LIN_ERR_*` status code from the most recent failed call on the
 * current thread, or `LIN_OK` (0) if the last operation succeeded.
 */
int32_t lin_last_error_code(void);

/**
 * Allocate a NUL-terminated UTF-8 copy of the current thread's last error message into `*out_msg`.
 * Caller MUST free `*out_msg` with `lin_string_free(*out_msg)`.
 */
int32_t lin_last_error_message(char **out_msg);

/**
 * Free a heap string allocated by `lin_db_query_json` or `lin_last_error_message`.
 * Safe no-op when `ptr` is `NULL`.
 */
void lin_string_free(char *ptr);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* LIN_H */
