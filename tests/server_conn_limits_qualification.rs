//! Connection admission control and the first-frame idle timeout: connections beyond
//! `ServerConfig::max_connections` are closed at accept time, a connection that never
//! delivers its first complete `LINS\x01` frame is closed after `handshake_timeout`,
//! and an established session may idle between requests without being timed out.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use lin::crc::hardware_crc32c;
use lin::{ClientOpts, Db, LinServer, ServerClient, ServerConfig, ServerHandle};

fn start(cfg: ServerConfig) -> (ServerHandle, String) {
    let handle = LinServer::start(Db::empty(), cfg).unwrap();
    let addr = handle.local_addr().to_string();
    (handle, addr)
}

fn wait_until(mut cond: impl FnMut() -> bool, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cond()
}

/// Block in `read` until the peer closes the connection; returns elapsed time.
/// Panics if the connection stays open past `budget`.
fn wait_for_close(s: &mut TcpStream, budget: Duration) -> Duration {
    s.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    let t0 = Instant::now();
    let mut buf = [0u8; 8];
    loop {
        assert!(t0.elapsed() <= budget, "connection still open after {budget:?}");
        match s.read(&mut buf) {
            Ok(0) => return t0.elapsed(),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) if e.kind() == ErrorKind::ConnectionReset => return t0.elapsed(),
            Err(e) => panic!("unexpected read error: {e}"),
        }
    }
}

/// Write one well-formed `LINS\x01` PING frame (empty payload + LCRC trailer).
fn write_ping(s: &mut TcpStream) {
    let mut frame = Vec::new();
    frame.extend_from_slice(b"LINS\x01");
    frame.push(0x06); // OP_PING
    frame.extend_from_slice(&0u32.to_le_bytes());
    let crc = hardware_crc32c(&frame);
    frame.extend_from_slice(b"LCRC");
    frame.extend_from_slice(&crc.to_le_bytes());
    s.write_all(&frame).unwrap();
    s.flush().unwrap();
}

/// Read one frame and return its payload.
fn read_frame(s: &mut TcpStream) -> Vec<u8> {
    let mut hdr = [0u8; 10];
    s.read_exact(&mut hdr).unwrap();
    assert_eq!(&hdr[..5], b"LINS\x01");
    let len = u32::from_le_bytes(hdr[6..10].try_into().unwrap()) as usize;
    let mut tail = vec![0u8; len + 8];
    s.read_exact(&mut tail).unwrap();
    assert_eq!(&tail[len..len + 4], b"LCRC");
    tail.truncate(len);
    tail
}

#[test]
fn connections_beyond_max_are_closed() {
    let cfg = ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        max_connections: 2,
        handshake_timeout: Duration::from_secs(30),
        ..Default::default()
    };
    let (handle, addr) = start(cfg);

    // Two silent connections occupy both slots.
    let s1 = TcpStream::connect(&addr).unwrap();
    let s2 = TcpStream::connect(&addr).unwrap();
    assert!(
        wait_until(|| handle.active_connections() == 2, Duration::from_secs(5)),
        "accepted connections were not counted"
    );

    // The next connection succeeds at TCP level but is closed by the server immediately.
    let mut s3 = TcpStream::connect(&addr).unwrap();
    let elapsed = wait_for_close(&mut s3, Duration::from_secs(5));
    assert!(
        elapsed < Duration::from_secs(2),
        "over-limit connection was not closed promptly ({elapsed:?})"
    );
    assert_eq!(handle.active_connections(), 2);

    // Freeing a slot admits new clients again.
    drop(s1);
    assert!(
        wait_until(|| handle.active_connections() == 1, Duration::from_secs(5)),
        "closed connection slot was not released"
    );
    let client = ServerClient::connect(&addr, ClientOpts::default()).unwrap();
    client.ping().unwrap();

    drop(s2);
    handle.shutdown().unwrap();
}

#[test]
fn silent_connection_is_closed_after_handshake_timeout() {
    let cfg = ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        handshake_timeout: Duration::from_millis(500),
        ..Default::default()
    };
    let (handle, addr) = start(cfg);

    // A connection that never sends a single byte must not hold its thread forever.
    let mut silent = TcpStream::connect(&addr).unwrap();
    let elapsed = wait_for_close(&mut silent, Duration::from_secs(15));
    assert!(
        elapsed >= Duration::from_millis(400),
        "silent connection closed too early ({elapsed:?})"
    );

    // A dribbler stuck mid-header is bounded by the same deadline.
    let mut dribbler = TcpStream::connect(&addr).unwrap();
    dribbler.write_all(b"LINS\x01").unwrap();
    let t0 = Instant::now();
    wait_for_close(&mut dribbler, Duration::from_secs(15));
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "mid-header dribbler was not closed"
    );

    // The server itself is unaffected and keeps serving well-behaved clients.
    let client = ServerClient::connect(&addr, ClientOpts::default()).unwrap();
    client.ping().unwrap();

    handle.shutdown().unwrap();
}

#[test]
fn idle_after_first_frame_is_not_timed_out() {
    let cfg = ServerConfig {
        bind_addr: "127.0.0.1:0".into(),
        handshake_timeout: Duration::from_millis(500),
        ..Default::default()
    };
    let (handle, addr) = start(cfg);

    let mut s = TcpStream::connect(&addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write_ping(&mut s);
    let resp = read_frame(&mut s);
    assert_eq!(resp[0], 0, "first ping was not answered: {resp:?}");

    // Idle for 3x the handshake timeout: the deadline applies to the first frame only,
    // so a long-lived session waiting between requests must survive.
    std::thread::sleep(Duration::from_millis(1500));
    write_ping(&mut s);
    let resp = read_frame(&mut s);
    assert_eq!(resp[0], 0, "ping after idle was not answered: {resp:?}");

    handle.shutdown().unwrap();
}
