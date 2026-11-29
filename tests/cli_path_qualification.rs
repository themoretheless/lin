//! Path arguments of the `lin` binary: `--data`, `run --file` and `backup export|import`
//! accept directories and files whose names contain spaces and non-ASCII characters, and
//! on Windows also native backslash paths, forward-slash paths and verbatim `\\?\` paths.
//! Each form must open the same database and see the same rows.

use std::path::{Path, PathBuf};
use std::process::Command;

fn lin(args: &[&std::ffi::OsStr]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_lin")).args(args).output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

fn base() -> PathBuf {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let d = std::env::temp_dir().join(format!("lin cli paths ёж {}-{n}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Every way of spelling `dir` this platform should accept.
fn spellings(dir: &Path) -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut v = vec![dir.to_path_buf()];
    #[cfg(windows)]
    {
        let s = dir.to_string_lossy().into_owned();
        v.push(PathBuf::from(s.replace('\\', "/")));
        if !s.starts_with(r"\\?\") {
            v.push(PathBuf::from(format!(r"\\?\{s}")));
        }
    }
    v
}

#[test]
fn path_arguments_with_spaces_unicode_and_native_separators() {
    let root = base();
    let data = root.join("data dir");
    let program = root.join("программа запросов.lin");
    std::fs::write(&program, "col t { id: text }\ninsert t [{ id: \"a\" }, { id: \"b\" }]").unwrap();
    let (ok, _, err) = lin(&["--data".as_ref(), data.as_os_str(), "run".as_ref(), "--file".as_ref(), program.as_os_str()]);
    assert!(ok, "run --file failed: {err}");
    for spelling in spellings(&data) {
        let (ok, out, err) = lin(&["--data".as_ref(), spelling.as_os_str(), "run".as_ref(), "t | count".as_ref()]);
        assert!(ok, "{}: {err}", spelling.display());
        assert!(out.contains("hits: 2"), "{}: {out}", spelling.display());
    }
    let backup = root.join("резервная копия.json");
    let (ok, _, err) = lin(&["--data".as_ref(), data.as_os_str(), "backup".as_ref(), "export".as_ref(), backup.as_os_str()]);
    assert!(ok, "backup export failed: {err}");
    let restored = root.join("restored dir");
    let (ok, _, err) = lin(&["backup".as_ref(), "import".as_ref(), backup.as_os_str(), "--data".as_ref(), restored.as_os_str()]);
    assert!(ok, "backup import failed: {err}");
    let (ok, out, err) = lin(&["--data".as_ref(), restored.as_os_str(), "run".as_ref(), "t | count".as_ref()]);
    assert!(ok && out.contains("hits: 2"), "restored: {out} {err}");
    let _ = std::fs::remove_dir_all(&root);
}
