#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Kills the child on drop so a failing test never leaks a process.
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the server, sends `signum` once it logs `listening`, and checks the graceful exit.
fn shuts_down_on(signum: &str, name: &str) {
    shuts_down_with(signum, name, None, || {});
}

/// As `shuts_down_on`, with the webhook variable set to `webhook` if given. `before_signal` runs once the
/// server has logged `listening`.
fn shuts_down_with(signum: &str, name: &str, webhook: Option<&str>, before_signal: impl FnOnce()) {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sous"));
    cmd.env("SOUS_DATABASE", dir.path().join("sous.db"))
        .env("SOUS_ADDR", "127.0.0.1:0")
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .env_remove("APP_TIMEZONE")
        .stdout(Stdio::piped());
    match webhook {
        Some(url) => cmd.env("SOUS_TRMNL_WEBHOOK_URL", url),
        None => cmd.env_remove("SOUS_TRMNL_WEBHOOK_URL"),
    };
    let mut child = Guard(cmd.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();

    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut rest = String::new();
        let mut listening = false;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if listening {
                rest.push_str(&line);
                rest.push('\n');
            } else if line.contains("listening") {
                listening = true;
                tx.send(()).unwrap();
            }
        }
        rest
    });
    rx.recv_timeout(Duration::from_secs(30))
        .expect("server did not log `listening` within 30 s");
    before_signal();

    let pid = child.0.id().to_string();
    let sent = Command::new("kill").args([signum, &pid]).status().unwrap();
    assert!(sent.success());

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "server did not exit within 5 s");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "exit status: {status}");
    assert_eq!(status.code(), Some(0));

    let output = reader.join().unwrap();
    assert!(output.contains("shutting down"), "output: {output}");
    assert!(output.contains(name), "output: {output}");
    assert!(output.contains("stopped"), "output: {output}");
}

#[test]
fn sigterm_shuts_down_gracefully_with_status_0() {
    shuts_down_on("-TERM", "SIGTERM");
}

#[test]
fn sigint_shuts_down_gracefully_with_status_0() {
    shuts_down_on("-INT", "SIGINT");
}

/// A webhook server that reads the request and never answers.
#[test]
fn sigterm_while_a_send_waits_for_an_answer_exits_with_status_0() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let (arrived_tx, arrived_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let mut request = Vec::new();
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "connection closed before the request was complete");
            request.extend_from_slice(&buf[..n]);
        }
        arrived_tx.send(()).unwrap();
        // Hold the connection open, without an answer, until the test is done.
        let _ = done_rx.recv();
    });
    shuts_down_with("-TERM", "SIGTERM", Some(&url), || {
        arrived_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the webhook request did not arrive");
    });
    drop(done_tx);
    server.join().unwrap();
}
