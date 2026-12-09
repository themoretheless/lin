use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::time::Instant;
unsafe extern "C" { fn fcntl(fd: i32, cmd: i32, ...) -> i32; }
fn stats(mut v: Vec<f64>) -> String { v.sort_by(|a,b| a.partial_cmp(b).unwrap()); format!("min {:.3} p50 {:.3} p90 {:.3} max {:.3} ms", v[0], v[v.len()/2], v[(v.len()*9)/10], v[v.len()-1]) }
fn main() {
    let dir = std::env::temp_dir().join(format!("filebarrier-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut barrier = vec![]; let mut full = vec![]; let mut syncd = vec![];
    for i in 0..15 {
        let p = dir.join(format!("f{i}"));
        let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&p).unwrap();
        f.write_all(&[7u8; 8192]).unwrap();
        let fd = f.as_raw_fd();
        let t=Instant::now(); let _=unsafe{fcntl(fd,85)}; barrier.push(t.elapsed().as_secs_f64()*1e3);
        let t=Instant::now(); let _=unsafe{fcntl(fd,51)}; full.push(t.elapsed().as_secs_f64()*1e3);
        let t=Instant::now(); f.sync_data().unwrap(); syncd.push(t.elapsed().as_secs_f64()*1e3);
    }
    println!("fcntl F_BARRIERFSYNC(file) {}", stats(barrier));
    println!("fcntl F_FULLFSYNC(file)    {}", stats(full));
    println!("Rust sync_data(file)       {}", stats(syncd));
    let _ = fs::remove_dir_all(&dir);
}
