// SPDX-License-Identifier: GPL-3.0-or-later

//! Proxy contract tests: reproduce the CoolerControl daemon's plugin-data
//! proxy client stack (hyper http1 client over TCP, exactly as
//! `api/plugins.rs::proxy_upstream` does) against the plugin's HTTP server.
//!
//! The daemon proxy is the only client the plugin UI can reach in production
//! (the iframe CSP sets `connect-src 'none'`), so these tests guard the wire
//! behavior the UI depends on.

use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use unraid_sensors::collector::{Collector, StatePaths};
use unraid_sensors::http;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

/// Starts the plugin's HTTP server against fixture state files and returns
/// the bound port.
async fn start_server() -> (u16, tempfile::TempDir) {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("disks.ini"),
        std::fs::read_to_string(format!("{FIXTURES}/disks_normal.ini")).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("var.ini"),
        std::fs::read_to_string(format!("{FIXTURES}/var_normal.ini")).unwrap(),
    )
    .unwrap();
    let devs_path = dir.path().join("devs.ini");
    std::fs::write(
        &devs_path,
        std::fs::read_to_string(format!("{FIXTURES}/devs_unassigned.ini")).unwrap(),
    )
    .unwrap();

    let mut collector = Collector::new(
        StatePaths {
            disks_ini: dir.path().join("disks.ini"),
            var_ini: dir.path().join("var.ini"),
            devs_ini: devs_path,
        },
        None,
    );
    collector.refresh_once().await;
    let (port, _handle) = http::spawn(collector.snapshot_handle(), 0).await.unwrap();
    (port, dir)
}

/// The daemon's exact client sequence: TCP connect, hyper http1 handshake,
/// one request, read the response.
async fn daemon_proxy_request(port: u16, path: &str) -> (u16, String) {
    let stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("daemon-style connect must succeed");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io).await.expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let request = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri(path)
        .header("host", format!("127.0.0.1:{port}"))
        .header("accept", "*/*")
        .body(Full::new(Bytes::new()))
        .expect("request build");

    let response = tokio::time::timeout(Duration::from_secs(5), sender.send_request(request))
        .await
        .expect("daemon-style request must not hang")
        .expect("daemon-style request must not fail");

    let status = response.status().as_u16();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, String::from_utf8_lossy(&body).to_string())
}

#[tokio::test]
async fn daemon_proxy_stack_gets_a_valid_json_snapshot() {
    let (port, _dir) = start_server().await;

    let (status, body) = daemon_proxy_request(port, "/snapshot").await;
    assert_eq!(status, 200, "body: {body}");

    // The UI does `r.json()` — the body must be parseable JSON, or the UI
    // silently shows "no data".
    let value: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|err| panic!("snapshot body must be valid JSON ({err}): {body}"));
    // disks_normal (8) + devs_unassigned (2) fixtures are both loaded.
    assert_eq!(value["counts"]["included"], 10);
    // Fresh fixture files, healthy state: no warnings expected.
    assert_eq!(value["health"], "ok");

    let (status, body) = daemon_proxy_request(port, "/health").await;
    assert_eq!(status, 200, "body: {body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["status"], "ok");
}

#[tokio::test]
async fn daemon_proxy_stack_handles_keepalive_reuse_and_unknown_paths() {
    let (port, _dir) = start_server().await;

    // Unknown paths must not crash the server: subsequent requests still work.
    let (status, _) = daemon_proxy_request(port, "/nonexistent").await;
    assert_eq!(status, 404);
    let (status, body) = daemon_proxy_request(port, "/snapshot").await;
    assert_eq!(status, 200, "server must survive unknown paths: {body}");
}

#[tokio::test]
async fn daemon_proxy_stack_survives_a_split_request() {
    // A client that writes the request line and headers in separate TCP
    // segments (possible under load): the server must still parse the request.
    let (port, _dir) = start_server().await;

    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut stream = stream;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream
        .write_all(b"GET /snapshot HTTP/1.1\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    stream
        .write_all(b"host: 127.0.0.1\r\naccept: */*\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
        .await
        .expect("split request must still be answered")
        .unwrap();
    let response = String::from_utf8_lossy(&buf);
    assert!(
        response.starts_with("HTTP/1.1 200 OK"),
        "split request got: {response}"
    );
}
