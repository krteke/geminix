//! Minimal pure-Rust loopback-only HTTP/1.1 client (no TLS, no external HTTP crates).
//! Properly terminates reads by Content-Length or chunked EOF rather than waiting for peer close
//! (Chrome's CDP HTTP server keeps HTTP/1.1 connections open even with `Connection: close`).
use std::io;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Error)]
pub enum LocalHttpError {
    #[error("non-loopback host is forbidden: {0}")]
    NonLoopback(String),
    #[error("connection/io error: {0}")]
    Io(#[from] io::Error),
    #[error("request timed out after {0} ms")]
    Timeout(u64),
    #[error("malformed HTTP response: {0}")]
    Protocol(String),
    #[error("HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct LocalHttpResponse {
    pub status: u16,
    pub body: String,
}

pub fn validate_loopback_host(host: &str) -> Result<(), LocalHttpError> {
    if matches!(host, "127.0.0.1" | "localhost") {
        Ok(())
    } else {
        Err(LocalHttpError::NonLoopback(host.to_owned()))
    }
}

pub async fn request_raw(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<LocalHttpResponse, LocalHttpError> {
    let timeout_ms = timeout.as_millis() as u64;
    let fut = async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let mut raw_req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n"
        );
        if let Some(body) = body {
            raw_req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ));
        } else {
            raw_req.push_str("\r\n");
        }
        stream.write_all(raw_req.as_bytes()).await?;
        stream.flush().await?;

        read_http_response(&mut stream).await
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| LocalHttpError::Timeout(timeout_ms))?
}

async fn read_http_response(stream: &mut TcpStream) -> Result<LocalHttpResponse, LocalHttpError> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];

    // 1. Read until end of HTTP headers (\r\n\r\n).
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before HTTP headers completed",
            )
            .into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err(LocalHttpError::Protocol(
                "HTTP headers exceed 64 KiB".into(),
            ));
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| LocalHttpError::Protocol("missing HTTP status code".into()))?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in head.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            if lower == "content-length" {
                content_length = val.trim().parse::<usize>().ok();
            } else if lower == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }

    let body_start = header_end + 4;
    if let Some(len) = content_length {
        let target = body_start.saturating_add(len);
        while buf.len() < target {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before HTTP body completed",
                )
                .into());
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        return Ok(LocalHttpResponse {
            status,
            body: String::from_utf8_lossy(&buf[body_start..target]).into_owned(),
        });
    }

    if is_chunked {
        loop {
            if let Ok(Some(decoded)) = try_decode_chunked(&buf[body_start..]) {
                return Ok(LocalHttpResponse {
                    status,
                    body: decoded,
                });
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = try_decode_chunked(&buf[body_start..])?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunked response")
        })?;
        return Ok(LocalHttpResponse { status, body });
    }

    // Fallback: read until peer closes connection.
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(LocalHttpResponse {
        status,
        body: String::from_utf8_lossy(&buf[body_start..]).into_owned(),
    })
}

pub async fn get_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let resp = request_raw(port, "GET", path, None, timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

pub async fn post_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    payload: &Value,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let encoded = serde_json::to_string(payload)?;
    let resp = request_raw(port, "POST", path, Some(&encoded), timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

pub async fn put_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let resp = request_raw(port, "PUT", path, None, timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

pub async fn delete_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let resp = request_raw(port, "DELETE", path, None, timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

fn try_decode_chunked(mut input: &[u8]) -> Result<Option<String>, LocalHttpError> {
    let mut out = Vec::new();
    while let Some(pos) = input.windows(2).position(|w| w == b"\r\n") {
        let size_str = std::str::from_utf8(&input[..pos])
            .map_err(|_| LocalHttpError::Protocol("invalid chunk size UTF-8".into()))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| LocalHttpError::Protocol(format!("invalid chunk size '{size_str}'")))?;
        input = &input[pos + 2..];
        if size == 0 {
            if input.starts_with(b"\r\n") || input.windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(Some(String::from_utf8_lossy(&out).into_owned()));
            }
            return Ok(None);
        }
        if input.len() < size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn content_length_response_does_not_wait_for_keepalive_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = stream.read(&mut req_buf).await;
            let body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            // Deliberately keep socket open like Chrome's CDP HTTP server.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let val: Value = get_json(port, "/json/version", Duration::from_millis(500))
            .await
            .unwrap();
        assert_eq!(val["ok"], true);
        server.abort();
    }
}
