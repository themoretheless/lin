use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::time::Instant;
unsafe extern "C" { fn fcntl(fd: i32, cmd: i32, ...) -> i32; fn fsync(fd: i32) -> i32; }
fn ms(f: impl FnOnce()) -> f64 { let t = Instant::now(); f(); t.elapsed().as_secs_f64()*1e3 }
fn stats(mut v: Vec<f64>) -> String { v.sort_by(|a,b| a.partial_cmp(b).unwrap()); format!("min {:.3} p50 {:.3} max {:.3}", v[0], v[v.len()/2], v[v.len()-1]) }
fn main() {
    let dir = std::env::temp_dir().join(format!("syncprobe2-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let dfd = File::open(&dir).unwrap();
    let fd = dfd.as_raw_fd();
    let mut a=vec![]; let mut b=vec![]; let mut c=vec![]; let mut d=vec![];
    for i in 0..12 {
        let p = dir.join(format!("f{i}"));
        let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&p).unwrap();
        f.write_all(&[7u8; 8192]).unwrap();
        a.push(ms(|| { let _ = unsafe { fsync(fd) }; }));
        b.push(ms(|| { let _ = unsafe { fcntl(fd, 51) }; }));
        c.push(ms(|| { let _ = unsafe { fcntl(fd, 85) }; }));
        d.push(ms(|| { dfd.sync_all().unwrap(); }));
    }
    println!("raw fsync(dir)         {}", stats(a));
    println!("fcntl F_FULLFSYNC(dir) {}", stats(b));
    println!("fcntl F_BARRIERFSYNC   {}", stats(c));
    println!("Rust sync_all(dir)     {}", stats(d));
    let _ = fs::remove_dir_all(&dir);
}
