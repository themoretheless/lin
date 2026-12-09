use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::Instant;
unsafe extern "C" { fn fcntl(fd: i32, cmd: i32, ...) -> i32; fn fsync(fd: i32) -> i32; }
fn write_pending(dir: &Path, i: usize) {
    let p = dir.join(format!("f{i}"));
    let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&p).unwrap();
    f.write_all(&[7u8; 4096]).unwrap();
    let _ = unsafe { fcntl(f.as_raw_fd(), 85) };
    drop(f);
    let a = dir.join(format!("a{i}"));
    let _ = fs::rename(&p, &a);
}
fn stats(mut v: Vec<f64>) -> String { v.sort_by(|a,b| a.partial_cmp(b).unwrap()); format!("min {:.3} p50 {:.3} max {:.3}", v[0], v[v.len()/2], v[v.len()-1]) }
fn main() {
    let root = std::env::temp_dir().join(format!("dirsyncprobe-{}", std::process::id()));
    for (name, mode) in [("rust sync_all", 0), ("raw fsync", 1), ("F_FULLFSYNC", 2), ("F_BARRIERFSYNC", 3)] {
        let dir = root.join(name.replace(' ', "_"));
        fs::create_dir_all(&dir).unwrap();
        let mut ts = vec![];
        for i in 0..10 {
            write_pending(&dir, i);
            let dfd = File::open(&dir).unwrap();
            let t = Instant::now();
            match mode {
                0 => dfd.sync_all().unwrap(),
                1 => { let _ = unsafe { fsync(dfd.as_raw_fd()) }; },
                2 => { let _ = unsafe { fcntl(dfd.as_raw_fd(), 51) }; },
                _ => { let _ = unsafe { fcntl(dfd.as_raw_fd(), 85) }; },
            }
            ts.push(t.elapsed().as_secs_f64() * 1e3);
        }
        println!("{name:16} {}", stats(ts));
    }
    let _ = fs::remove_dir_all(&root);
}
