//! End-to-end qualification suite for D49 external bindings & packaging:
//! - `LIN-1950`: C99/C11 FFI library (`bindings/lin-ffi`), C header `lin.h`, `cc` native compilation
//!   and execution against `liblin_ffi`, and `package-c-dist.sh` tarball + `SHA256SUMS` verification.
//! - `LIN-1949`: Native Python `ctypes` bindings (`bindings/lin-py`), full `unittest` execution,
//!   24-target wheel matrix validation, and PEP 427 `.whl` (`METADATA`, `WHEEL`, `RECORD`) build & verification.
//! - `LIN-1951`: WASM-safe pure-Rust package split (`bindings/lin-wasm`), `wasm32-unknown-unknown`
//!   WebAssembly binary compilation + export section verification, `package.json` & `lin_wasm.d.ts`
//!   symbol parity against `#[unsafe(no_mangle)] pub extern "C"` exports, and linear-memory guest ABI tests.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn shared_lib_filename(stem: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("lib{stem}.dylib")
    } else if cfg!(target_os = "windows") {
        format!("{stem}.dll")
    } else {
        format!("lib{stem}.so")
    }
}

fn static_lib_filename(stem: &str) -> String {
    if cfg!(target_os = "windows") {
        format!("{stem}.lib")
    } else {
        format!("lib{stem}.a")
    }
}

fn python_bin() -> &'static str {
    for cand in ["python3", "python"] {
        if Command::new(cand)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return cand;
        }
    }
    "python3"
}

/// Build `bindings/lin-ffi` once across tests in this binary so C and Python tests share
/// the compiled `cdylib` and `staticlib` without racing on the same target directory.
fn ensure_lin_ffi_built() -> PathBuf {
    static BUILT_LIB_DIR: OnceLock<PathBuf> = OnceLock::new();
    BUILT_LIB_DIR
        .get_or_init(|| {
            let manifest = repo_root().join("bindings/lin-ffi/Cargo.toml");
            let output = Command::new("cargo")
                .args(["build", "--locked", "--manifest-path"])
                .arg(&manifest)
                .arg("--release")
                .env("RUSTFLAGS", "-D warnings")
                .output()
                .expect("spawn cargo build for lin-ffi");
            assert!(
                output.status.success(),
                "cargo build lin-ffi failed:\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let lib_dir = repo_root().join("bindings/lin-ffi/target/release");
            assert!(
                lib_dir.join(shared_lib_filename("lin_ffi")).is_file(),
                "expected cdylib artifact in {}",
                lib_dir.display()
            );
            assert!(
                lib_dir.join(static_lib_filename("lin_ffi")).is_file(),
                "expected staticlib artifact in {}",
                lib_dir.display()
            );
            lib_dir
        })
        .clone()
}

fn extract_rust_extern_c_symbols(rust_src: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let lines: Vec<&str> = rust_src.lines().collect();
    for i in 0..lines.len() {
        if lines[i].trim() == "#[unsafe(no_mangle)]" {
            for line in lines.iter().skip(i + 1).take(4) {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("pub extern \"C\" fn ")
                    && let Some(name) = rest.split('(').next()
                {
                    out.insert(name.trim().to_string());
                    break;
                }
            }
        }
    }
    out
}

fn parse_wasm_exported_functions(wasm_bytes: &[u8]) -> BTreeSet<String> {
    assert!(wasm_bytes.len() >= 8, "wasm binary too short");
    assert_eq!(&wasm_bytes[0..4], b"\0asm", "invalid Wasm magic header");
    assert_eq!(&wasm_bytes[4..8], &[1, 0, 0, 0], "unexpected Wasm version");

    fn read_uleb128(buf: &[u8], pos: &mut usize) -> u32 {
        let mut result = 0u32;
        let mut shift = 0u32;
        loop {
            let byte = buf[*pos];
            *pos += 1;
            result |= u32::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return result;
            }
            shift += 7;
        }
    }

    let mut exports = BTreeSet::new();
    let mut pos = 8usize;
    while pos < wasm_bytes.len() {
        let section_id = wasm_bytes[pos];
        pos += 1;
        let section_len = read_uleb128(wasm_bytes, &mut pos) as usize;
        let section_end = pos + section_len;
        if section_id == 7 {
            let mut cur = pos;
            let count = read_uleb128(wasm_bytes, &mut cur);
            for _ in 0..count {
                let name_len = read_uleb128(wasm_bytes, &mut cur) as usize;
                let name = std::str::from_utf8(&wasm_bytes[cur..cur + name_len])
                    .expect("valid UTF-8 Wasm export name");
                cur += name_len;
                let kind = wasm_bytes[cur];
                cur += 1;
                let _index = read_uleb128(wasm_bytes, &mut cur);
                // kind 0 = function, kind 2 = memory
                if kind == 0 || kind == 2 {
                    exports.insert(name.to_string());
                }
            }
        }
        pos = section_end;
    }
    exports
}

#[test]
fn lin_1950_c_ffi_header_cc_program_and_dist_packaging() {
    let root = repo_root();
    let ffi_dir = root.join("bindings/lin-ffi");
    let lib_dir = ensure_lin_ffi_built();

    // Verify header & Rust symbol parity
    let rust_src = fs::read_to_string(ffi_dir.join("src/lib.rs")).expect("read lin-ffi/src/lib.rs");
    let header_src =
        fs::read_to_string(ffi_dir.join("include/lin.h")).expect("read lin-ffi/include/lin.h");
    let rust_syms = extract_rust_extern_c_symbols(&rust_src);
    let expected_c_syms: BTreeSet<String> = [
        "lin_abi_version",
        "lin_version_str",
        "lin_db_open_memory",
        "lin_db_open_path",
        "lin_db_close",
        "lin_db_execute",
        "lin_db_query_json",
        "lin_db_checkpoint",
        "lin_last_error_code",
        "lin_last_error_message",
        "lin_string_free",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(
        rust_syms, expected_c_syms,
        "C FFI exported symbols mismatch"
    );
    for sym in &expected_c_syms {
        assert!(
            header_src.contains(&format!("{sym}(")),
            "include/lin.h missing prototype for {sym}"
        );
    }

    // Compile and run a real C99 client program against `include/lin.h` and `liblin_ffi` on Unix
    // toolchains where `cc` and `package-c-dist.sh` (`tar`/POSIX rpath) are guaranteed.
    #[cfg(unix)]
    {
        let tmp = unique_temp_dir("lin-c-ffi-qual");
        let c_src_path = tmp.join("smoke_client.c");
        let c_bin_path = tmp.join("smoke_client");
        let db_path = tmp.join("durable_c_db");

        let c_program = r#"
#include "lin.h"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: smoke_client <db_dir>\n");
        return 2;
    }
    const char *db_dir = argv[1];

    assert(lin_abi_version() == LIN_ABI_VERSION);
    const char *ver = lin_version_str();
    assert(ver != NULL && strcmp(ver, "1.0.0") == 0);

    /* Null pointer guard check */
    assert(lin_db_open_memory(NULL) == LIN_ERR_NULL_POINTER);
    assert(lin_last_error_code() == LIN_ERR_NULL_POINTER);
    char *err_msg = NULL;
    assert(lin_last_error_message(&err_msg) == LIN_OK);
    assert(err_msg != NULL && strlen(err_msg) > 0);
    lin_string_free(err_msg);

    /* Open durable DB, execute DDL + DML, checkpoint, and close */
    LinDbHandle *db = NULL;
    assert(lin_db_open_path(db_dir, &db) == LIN_OK);
    assert(db != NULL);

    uint64_t affected = 0;
    assert(lin_db_execute(db, "col sensors { host: text, temp_c: i64 }", &affected) == LIN_OK);
    assert(lin_db_execute(
        db,
        "insert sensors [ { host: \"rack-a\", temp_c: 24 }, { host: \"rack-b\", temp_c: 39 } ]",
        &affected
    ) == LIN_OK);
    assert(affected == 2);

    /* Syntax error reporting */
    assert(lin_db_execute(db, "sensors | == broken", &affected) == LIN_ERR_PARSE);
    assert(lin_last_error_code() == LIN_ERR_PARSE);

    assert(lin_db_checkpoint(db) == LIN_OK);
    assert(lin_db_close(db) == LIN_OK);

    /* Reopen durable DB and verify JSON query result */
    LinDbHandle *reopened = NULL;
    assert(lin_db_open_path(db_dir, &reopened) == LIN_OK);
    char *json = NULL;
    assert(lin_db_query_json(
        reopened,
        "sensors | temp_c >= 30 | { host, temp_c }",
        &json
    ) == LIN_OK);
    assert(json != NULL);
    assert(strstr(json, "\"host\":\"rack-b\"") != NULL);
    assert(strstr(json, "\"temp_c\":39") != NULL);
    lin_string_free(json);
    assert(lin_db_close(reopened) == LIN_OK);

    lin_string_free(NULL);
    printf("C_FFI_SMOKE_OK\n");
    return 0;
}
"#;
        fs::write(&c_src_path, c_program).expect("write smoke_client.c");

        let mut cc_cmd = Command::new("cc");
        cc_cmd
            .args(["-std=c99", "-Wall", "-Wextra", "-Werror"])
            .arg("-I")
            .arg(ffi_dir.join("include"))
            .arg(&c_src_path)
            .arg("-L")
            .arg(&lib_dir)
            .arg("-llin_ffi");
        if cfg!(target_os = "macos") || cfg!(target_os = "linux") {
            cc_cmd.arg(format!("-Wl,-rpath,{}", lib_dir.display()));
        }
        cc_cmd.arg("-o").arg(&c_bin_path);

        let cc_out = cc_cmd.output().expect("invoke cc compiler");
        assert!(
            cc_out.status.success(),
            "cc compilation failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&cc_out.stdout),
            String::from_utf8_lossy(&cc_out.stderr)
        );

        let run_out = Command::new(&c_bin_path)
            .arg(&db_path)
            .output()
            .expect("run compiled C99 smoke_client");
        assert!(
            run_out.status.success(),
            "smoke_client failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&run_out.stdout),
            String::from_utf8_lossy(&run_out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&run_out.stdout).contains("C_FFI_SMOKE_OK"),
            "unexpected C smoke output"
        );

        // Run `package-c-dist.sh` and verify packaged tarball + SHA256SUMS + lin.pc
        let dist_out_dir = tmp.join("c-dist");
        let pkg_out = Command::new("bash")
            .arg(ffi_dir.join("package-c-dist.sh"))
            .arg("--out-dir")
            .arg(&dist_out_dir)
            .arg("--lib-dir")
            .arg(&lib_dir)
            .output()
            .expect("run package-c-dist.sh");
        assert!(
            pkg_out.status.success(),
            "package-c-dist.sh failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&pkg_out.stdout),
            String::from_utf8_lossy(&pkg_out.stderr)
        );
        let tarball = PathBuf::from(String::from_utf8_lossy(&pkg_out.stdout).trim());
        assert!(
            tarball.is_file(),
            "dist tarball missing: {}",
            tarball.display()
        );

        let tar_list = Command::new("tar")
            .args(["-tzf"])
            .arg(&tarball)
            .output()
            .expect("list tarball entries");
        assert!(tar_list.status.success());
        let listing = String::from_utf8_lossy(&tar_list.stdout);
        assert!(
            listing.contains("/include/lin.h"),
            "tarball missing include/lin.h: {listing}"
        );
        assert!(
            listing.contains("/lib/pkgconfig/lin.pc"),
            "tarball missing lin.pc: {listing}"
        );
        assert!(
            listing.contains("/SHA256SUMS"),
            "tarball missing SHA256SUMS: {listing}"
        );
        assert!(
            listing.contains(&shared_lib_filename("lin_ffi")),
            "tarball missing shared lib: {listing}"
        );
        assert!(
            listing.contains(&static_lib_filename("lin_ffi")),
            "tarball missing static lib: {listing}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
    #[cfg(not(unix))]
    {
        let _ = &lib_dir;
    }
}

#[test]
fn lin_1949_python_ctypes_suite_and_pep427_wheel_packaging() {
    let root = repo_root();
    let py_dir = root.join("bindings/lin-py");
    let lib_dir = ensure_lin_ffi_built();
    let cdylib_path = lib_dir.join(shared_lib_filename("lin_ffi"));

    let py = python_bin();

    // 1. Run full Python unittest suite against compiled liblin_ffi
    let unit_out = Command::new(py)
        .args(["-m", "unittest", "discover", "-s"])
        .arg(py_dir.join("tests"))
        .arg("-v")
        .env("LIN_FFI_LIB_PATH", &cdylib_path)
        .output()
        .expect("run python3 unittest");
    assert!(
        unit_out.status.success(),
        "python3 unittest failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&unit_out.stdout),
        String::from_utf8_lossy(&unit_out.stderr)
    );

    // 2. Build and verify a native-bundled PEP 427 `.whl` artifact via `build-wheel.py`
    let tmp = unique_temp_dir("lin-py-wheel-qual");
    let whl_out = Command::new(py)
        .arg(py_dir.join("build-wheel.py"))
        .arg("--out-dir")
        .arg(&tmp)
        .arg("--lib-path")
        .arg(&cdylib_path)
        .output()
        .expect("run build-wheel.py");
    assert!(
        whl_out.status.success(),
        "build-wheel.py failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&whl_out.stdout),
        String::from_utf8_lossy(&whl_out.stderr)
    );

    let report: serde_json::Value =
        serde_json::from_slice(&whl_out.stdout).expect("parse build-wheel.py json output");
    assert_eq!(report["status"], "ok");
    assert_eq!(report["matrix_wheel_count"], 24);
    assert_eq!(report["verification"]["bundled_native_lib"], true);
    let wheel_file = PathBuf::from(report["built_wheel"].as_str().expect("built_wheel path"));
    assert!(wheel_file.is_file());

    // 3. Extract the built `.whl` into an isolated directory without LIN_FFI_LIB_PATH
    //    and prove the bundled wheel executes queries self-sufficiently!
    let site_dir = tmp.join("extracted_site");
    fs::create_dir_all(&site_dir).unwrap();
    let unzip_script = r#"
import sys, zipfile
whl, dest = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(whl, "r") as zf:
    zf.extractall(dest)
sys.path.insert(0, dest)
import lin_py
with lin_py.LinDb.open_memory() as db:
    db.execute("col wheel_check { label: text, v: i64 }")
    db.execute('insert wheel_check { label: "bundled", v: 77 }')
    rows = db.query("wheel_check | { label, v }")
    assert rows == [{"label": "bundled", "v": 77}], f"unexpected rows: {rows}"
print("WHEEL_SELF_CONTAINED_OK")
"#;
    let isolated_out = Command::new(py)
        .arg("-c")
        .arg(unzip_script)
        .arg(&wheel_file)
        .arg(&site_dir)
        .env_remove("LIN_FFI_LIB_PATH")
        .output()
        .expect("verify extracted wheel execution");
    assert!(
        isolated_out.status.success(),
        "isolated wheel execution failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&isolated_out.stdout),
        String::from_utf8_lossy(&isolated_out.stderr)
    );
    assert!(String::from_utf8_lossy(&isolated_out.stdout).contains("WHEEL_SELF_CONTAINED_OK"));

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn lin_1951_wasm_package_split_symbol_parity_and_binary_verification() {
    let root = repo_root();
    let wasm_dir = root.join("bindings/lin-wasm");
    let manifest_path = wasm_dir.join("Cargo.toml");

    // 1. Verify TypeScript `.d.ts` and `package.json` symbol parity against `src/lib.rs`
    let rust_src =
        fs::read_to_string(wasm_dir.join("src/lib.rs")).expect("read lin-wasm/src/lib.rs");
    let dts_src = fs::read_to_string(wasm_dir.join("lin_wasm.d.ts")).expect("read lin_wasm.d.ts");
    let pkg_raw = fs::read_to_string(wasm_dir.join("package.json")).expect("read package.json");
    let pkg_json: serde_json::Value = serde_json::from_str(&pkg_raw).expect("parse package.json");

    let rust_syms = extract_rust_extern_c_symbols(&rust_src);
    let expected_wasm_syms: BTreeSet<String> = [
        "lin_wasm_alloc",
        "lin_wasm_dealloc",
        "lin_wasm_db_create",
        "lin_wasm_db_drop",
        "lin_wasm_eval_json",
        "lin_wasm_format_query",
        "lin_wasm_last_error",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(
        rust_syms, expected_wasm_syms,
        "WASM exported symbols mismatch"
    );

    let pkg_exports: BTreeSet<String> = pkg_json["linWasmAbi"]["exports"]
        .as_array()
        .expect("linWasmAbi.exports array")
        .iter()
        .map(|v| v.as_str().expect("string export").to_string())
        .collect();
    assert_eq!(
        pkg_exports, expected_wasm_syms,
        "package.json exports mismatch"
    );

    for sym in &expected_wasm_syms {
        assert!(
            dts_src.contains(&format!("{sym}(")),
            "lin_wasm.d.ts missing declaration for `{sym}`"
        );
    }

    // 2. Run native `cargo test` on `bindings/lin-wasm` with `-D warnings`
    let test_out = Command::new("cargo")
        .args(["test", "--locked", "--manifest-path"])
        .arg(&manifest_path)
        .env("RUSTFLAGS", "-D warnings")
        .output()
        .expect("run cargo test on lin-wasm");
    assert!(
        test_out.status.success(),
        "lin-wasm native tests failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );

    // 3. Check if `wasm32-unknown-unknown` target is installed; if so, compile the real `.wasm`
    //    cdylib with `-D warnings` and inspect its WebAssembly binary Export section!
    if let Ok(rustup_out) = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        && rustup_out.status.success()
        && String::from_utf8_lossy(&rustup_out.stdout)
            .lines()
            .any(|l| l.trim() == "wasm32-unknown-unknown")
    {
        let wasm_build = Command::new("cargo")
            .args([
                "build",
                "--locked",
                "--manifest-path",
                manifest_path.to_str().unwrap(),
                "--target",
                "wasm32-unknown-unknown",
                "--release",
            ])
            .env("RUSTFLAGS", "-D warnings")
            .output()
            .expect("build lin-wasm for wasm32-unknown-unknown");
        assert!(
            wasm_build.status.success(),
            "wasm32-unknown-unknown build failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&wasm_build.stdout),
            String::from_utf8_lossy(&wasm_build.stderr)
        );

        let wasm_bin_path =
            Path::new(&wasm_dir).join("target/wasm32-unknown-unknown/release/lin_wasm.wasm");
        let wasm_bytes = fs::read(&wasm_bin_path).expect("read compiled lin_wasm.wasm");
        let binary_exports = parse_wasm_exported_functions(&wasm_bytes);
        assert!(
            binary_exports.contains("memory"),
            "compiled lin_wasm.wasm must export linear `memory`: {binary_exports:?}"
        );
        for sym in &expected_wasm_syms {
            assert!(
                binary_exports.contains(sym),
                "compiled lin_wasm.wasm missing export `{sym}`: {binary_exports:?}"
            );
        }
    }
}
