//! End-to-end tests: a socat pseudo-terminal stands in for a serial device, and a
//! real HTTP client drives the bridge the way boardlab will.
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use futures::StreamExt;
use nyaterm_serial_bridge::{BridgeBind, BridgeHost, PresenceEntry};
use nyaterm_transport::serial_hub::SerialHub;

/// Two ptys joined by socat: the hub opens `device`, and the test drives `board`
/// as if it were the board's other end. The child is killed when the guard drops.
struct Bench {
    device: PathBuf,
    board: PathBuf,
    child: std::process::Child,
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// socat is a test-only tool; the test is skipped (with a note) when it is absent,
/// so a machine without it does not fail the crate's suite.
fn bench() -> Option<Bench> {
    let dir = std::env::temp_dir().join(format!(
        "nyaterm-bridge-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let device = dir.join("device");
    let board = dir.join("board");
    let child = std::process::Command::new("socat")
        .args([
            format!("pty,raw,echo=0,link={}", device.display()),
            format!("pty,raw,echo=0,link={}", board.display()),
        ])
        .spawn()
        .ok()?;
    let bench = Bench {
        device,
        board,
        child,
    };
    for _ in 0..300 {
        if bench.device.exists() && bench.board.exists() {
            return Some(bench);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

fn read_board_line(board: &mut std::fs::File, needle: &str) -> String {
    let mut text = String::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut buffer = [0_u8; 256];
    while std::time::Instant::now() < deadline && !text.contains(needle) {
        match board.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => text.push_str(&String::from_utf8_lossy(&buffer[..read])),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(_) => break,
        }
    }
    text
}

#[test]
fn streams_output_history_and_input_over_http() {
    let Some(bench) = bench() else {
        eprintln!("skipped: socat is not installed");
        return;
    };
    let device = bench.device.to_string_lossy().to_string();
    let mut board = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&bench.board)
        .expect("open the board end");

    let hub = SerialHub::default();
    let host = BridgeHost::new();
    let endpoint = host
        .start(
            hub,
            BridgeBind {
                addr: "127.0.0.1".parse().unwrap(),
                port: 0,
                token: "secret".into(),
                host_title: "bench".into(),
                aliases: [(device.clone(), "bench-a".to_string())]
                    .into_iter()
                    .collect(),
                log_dir: None,
                upnp_enabled: false,
            },
        )
        .expect("bridge starts");
    let base = format!("http://{}", endpoint.addr);

    // Health is plain JSON.
    let health: serde_json::Value = ureq_json(&format!("{base}/v1/health"), "secret");
    assert_eq!(health["ok"], true);
    assert_eq!(health["service"], "nyaterm-serial-bridge");

    // The console is a newline-delimited JSON stream; a blocking reader on a
    // stream ends only when the body does, so a small async runtime drives it.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let text = runtime.block_on(async {
        let response = reqwest::Client::new()
            .get(format!(
                "{base}/v1/ports/{}/console?history=1",
                encode(&device)
            ))
            .bearer_auth("secret")
            .send()
            .await
            .expect("console opens");
        assert_eq!(response.status(), 200);
        // The board prints a line once the stream is up.
        board.write_all(b"boot line 1\r\n").unwrap();
        board.flush().unwrap();
        let mut text = String::new();
        let mut stream = response.bytes_stream();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && !text.contains("boot line 1") {
            match tokio::time::timeout(Duration::from_secs(1), stream.next()).await {
                Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
                _ => break,
            }
        }
        text
    });
    assert!(
        text.contains("\"t\":\"hello\""),
        "stream starts with hello: {text}"
    );
    let output: String = text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|frame| frame["t"] == "o")
        .filter_map(|frame| frame["d"].as_str().and_then(decode))
        .collect();
    assert!(
        output.contains("boot line 1"),
        "live output arrives: {output:?}"
    );

    // Input: a POST typed on the console reaches the board.
    let payload = serde_json::json!({ "t": "i", "d": base64_line(b"ls\r") }).to_string();
    let status = ureq_post(
        &format!("{base}/v1/ports/{}/input", encode(&device)),
        "secret",
        "boardlab: alice",
        &payload,
    );
    assert_eq!(status, 204);
    let typed = read_board_line(&mut board, "ls");
    assert!(
        typed.contains("ls"),
        "the board sees typed input: {typed:?}"
    );

    // Presence is visible to the desktop while the remote types: one entry per
    // identity, its flag saying it is typing now.
    let presence: std::collections::HashMap<String, Vec<PresenceEntry>> = host.presence();
    let entries = presence.get(&device).cloned().unwrap_or_default();
    // The console GET above carried no identity, so it is one anonymous watcher;
    // the typing client is one entry of its own, its flag saying it is typing now.
    let alice: Vec<_> = entries
        .iter()
        .filter(|entry| entry.label == "boardlab: alice")
        .collect();
    assert_eq!(alice.len(), 1, "one identity is one entry: {presence:?}");
    assert!(
        alice[0].typing,
        "the entry says it is typing now: {presence:?}"
    );
    // A heartbeat that only reads says so: the same identity stays one entry and
    // is no longer a writer, rather than staying "typing" while it only watches.
    assert_eq!(
        ureq_put_presence(
            &format!("{base}/v1/ports/{}/presence", encode(&device)),
            "secret",
            "boardlab: alice",
            "{}",
        ),
        200
    );
    let presence: std::collections::HashMap<String, Vec<PresenceEntry>> = host.presence();
    let alice: Vec<_> = presence
        .get(&device)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.label == "boardlab: alice")
        .collect();
    assert_eq!(alice.len(), 1, "still one entry per identity: {presence:?}");
    assert!(!alice[0].typing, "a watching heartbeat is not typing");

    // A wrong token is refused.
    assert_eq!(ureq_status(&format!("{base}/v1/health"), "nope"), 401);

    host.stop();
    assert!(!host.is_running());
}

/// The percent-encoded form of a port id (`/` and `%` escaped; a device path
/// travels as one segment).
fn encode(port: &str) -> String {
    port.replace('%', "%25").replace('/', "%2F")
}

/// A short request (health, input, a refusal). The blocking client's timeout is
/// fine here; only the console stream needs no total timeout.
fn ureq_status(url: &str, token: &str) -> u16 {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("client");
    client
        .get(url)
        .bearer_auth(token)
        .send()
        .expect("request")
        .status()
        .as_u16()
}

fn ureq_json(url: &str, token: &str) -> serde_json::Value {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("client");
    client
        .get(url)
        .bearer_auth(token)
        .send()
        .expect("request")
        .json()
        .expect("json")
}

fn ureq_post(url: &str, token: &str, presence: &str, body: &str) -> u16 {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("client");
    client
        .post(url)
        .bearer_auth(token)
        .header("X-Nyaterm-Presence", presence)
        .body(body.to_string())
        .send()
        .expect("post")
        .status()
        .as_u16()
}

fn ureq_put_presence(url: &str, token: &str, presence: &str, body: &str) -> u16 {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("client");
    client
        .put(url)
        .bearer_auth(token)
        .header("X-Nyaterm-Presence", presence)
        .body(body.to_string())
        .send()
        .expect("put")
        .status()
        .as_u16()
}

fn base64_line(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn decode(encoded: &str) -> Option<String> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}
