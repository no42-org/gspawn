/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! The HTTP source of the content cache, against a server on 127.0.0.1.

use gspawn::content::{FetchFailure, Http, Source};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Serves one request with `answer`, the raw bytes of an HTTP response, then keeps the
/// connection open. Returns the URL and the request the server read.
async fn serve_once(answer: impl Into<Vec<u8>>) -> (String, oneshot::Receiver<String>) {
    let answer = answer.into();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/s3cret/a.pk3", listener.local_addr().unwrap());
    let (seen, request) = oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut read = Vec::new();
        while !read.windows(4).any(|w| w == b"\r\n\r\n") {
            let mut buffer = [0u8; 1024];
            let n = socket.read(&mut buffer).await.unwrap();
            read.extend_from_slice(&buffer[..n]);
        }
        let _ = seen.send(String::from_utf8_lossy(&read).into_owned());
        socket.write_all(&answer).await.unwrap();
        socket.flush().await.unwrap();
        // Held open, so a short body reads as a stall and not as an end.
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    (url, request)
}

async fn read_all(http: &Http, url: &str) -> Result<Vec<u8>, FetchFailure> {
    let mut body = http.open(url).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = body.chunk().await? {
        bytes.extend(chunk);
    }
    Ok(bytes)
}

#[tokio::test]
async fn http_reads_a_body() {
    let (url, _) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\na small pk3").await;
    let http = Http::new().unwrap();
    assert_eq!(read_all(&http, &url).await.unwrap(), b"a small pk3");
}

#[tokio::test]
async fn http_reports_a_status() {
    let (url, _) = serve_once(b"HTTP/1.1 404 Not Found\r\nContent-Length: 6\r\n\r\ns3cret").await;
    let http = Http::new().unwrap();
    let refused = read_all(&http, &url).await.unwrap_err();
    assert_eq!(refused, FetchFailure::Status(404));
    assert_eq!(refused.to_string(), "the server answered 404");
}

#[tokio::test]
async fn http_sends_no_credential() {
    let (url, request) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
    let http = Http::new().unwrap();
    read_all(&http, &url).await.unwrap();
    let request = request.await.unwrap().to_lowercase();
    assert!(request.starts_with("get /s3cret/a.pk3 "), "{request}");
    assert!(
        !request.contains("authorization") && !request.contains("cookie"),
        "{request}"
    );
}

#[tokio::test]
async fn http_does_not_tell_a_redirect_target_the_url() {
    let (target, request) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await;
    let redirect = format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n");
    let (url, _) = serve_once(redirect).await;
    let http = Http::new().unwrap();
    read_all(&http, &url).await.unwrap();
    let request = request.await.unwrap().to_lowercase();
    assert!(!request.contains("referer"), "{request}");
}

#[tokio::test]
async fn http_stalls_after_the_limit() {
    // Eleven bytes are promised and four arrive.
    let (url, _) = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\na sm").await;
    let http = Http::with_stall(Duration::from_millis(200)).unwrap();
    assert_eq!(read_all(&http, &url).await, Err(FetchFailure::Stalled));
}

#[tokio::test]
async fn http_reports_a_refused_connection_without_the_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/s3cret/a.pk3", listener.local_addr().unwrap());
    drop(listener);
    let http = Http::new().unwrap();
    let refused = read_all(&http, &url).await.unwrap_err();
    assert_eq!(refused, FetchFailure::Download);
    assert!(!refused.to_string().contains("s3cret"));
}
