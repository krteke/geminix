//! Loopback-only HTTP/1.1 client backed by `hyper` (no TLS, no proxies, no redirects).
//! Supports dual-stack loopback (`127.0.0.1`, `::1`, `localhost`) and terminates reads by
//! Content-Length or chunked EOF via `hyper` (Chrome's CDP HTTP server keeps connections open
//! even when `Connection: close` is sent).

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, Uri, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;
use tokio::net::TcpStream;

/// Upper bound for local HTTP response bodies (16 MiB).
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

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
    if matches!(host, "127.0.0.1" | "::1" | "[::1]") || host.eq_ignore_ascii_case("localhost") {
        Ok(())
    } else {
        Err(LocalHttpError::NonLoopback(host.to_owned()))
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn connect_loopback(
    host: Option<&str>,
    port: u16,
) -> Result<(TcpStream, String), LocalHttpError> {
    match host {
        Some("127.0.0.1") => {
            let stream = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
            Ok((stream, format!("127.0.0.1:{port}")))
        }
        Some("::1" | "[::1]") => {
            let stream = TcpStream::connect(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await?;
            Ok((stream, format!("[::1]:{port}")))
        }
        Some(other) => {
            match TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await {
                Ok(stream) => Ok((stream, format!("{other}:{port}"))),
                Err(v4_err) => {
                    match TcpStream::connect(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await {
                        Ok(stream) => Ok((stream, format!("{other}:{port}"))),
                        Err(_) => Err(v4_err.into()),
                    }
                }
            }
        }
        None => match TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await {
            Ok(stream) => Ok((stream, format!("127.0.0.1:{port}"))),
            Err(v4_err) => {
                match TcpStream::connect(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await {
                    Ok(stream) => Ok((stream, format!("[::1]:{port}"))),
                    Err(_) => Err(v4_err.into()),
                }
            }
        },
    }
}

fn map_hyper_error(err: hyper::Error) -> LocalHttpError {
    if err.is_incomplete_message() || err.is_closed() || err.is_canceled() {
        return LocalHttpError::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            err.to_string(),
        ));
    }
    if let Some(source) = std::error::Error::source(&err)
        && let Some(io_err) = source.downcast_ref::<io::Error>()
    {
        return LocalHttpError::Io(io::Error::new(io_err.kind(), err.to_string()));
    }
    LocalHttpError::Protocol(err.to_string())
}

fn map_body_error(err: Box<dyn std::error::Error + Send + Sync>) -> LocalHttpError {
    if let Some(hyper_err) = err.downcast_ref::<hyper::Error>() {
        if hyper_err.is_incomplete_message() || hyper_err.is_closed() || hyper_err.is_canceled() {
            return LocalHttpError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                hyper_err.to_string(),
            ));
        }
        if let Some(source) = std::error::Error::source(hyper_err)
            && let Some(io_err) = source.downcast_ref::<io::Error>()
        {
            return LocalHttpError::Io(io::Error::new(io_err.kind(), hyper_err.to_string()));
        }
    }
    LocalHttpError::Protocol(err.to_string())
}

async fn request_raw_inner(
    host: Option<&str>,
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<LocalHttpResponse, LocalHttpError> {
    if let Some(h) = host {
        validate_loopback_host(h)?;
    }
    let method = Method::from_bytes(method.as_bytes())
        .map_err(|e| LocalHttpError::Protocol(format!("invalid HTTP method '{method}': {e}")))?;
    if !path.starts_with('/') {
        return Err(LocalHttpError::Protocol(format!(
            "request path must start with '/': {path}"
        )));
    }
    let uri: Uri = path
        .parse()
        .map_err(|e| LocalHttpError::Protocol(format!("invalid HTTP path '{path}': {e}")))?;
    if uri.scheme().is_some() || uri.authority().is_some() {
        return Err(LocalHttpError::Protocol(format!(
            "request path must be origin-form: {path}"
        )));
    }

    let timeout_ms = timeout.as_millis() as u64;
    let fut = async move {
        let (stream, host_header) = connect_loopback(host, port).await?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(map_hyper_error)?;
        let _conn_guard = AbortOnDrop(tokio::spawn(async move {
            let _ = conn.await;
        }));

        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, host_header)
            .header(header::CONNECTION, "close")
            .header(header::ACCEPT, "application/json");
        let payload = match body {
            Some(text) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Full::new(Bytes::copy_from_slice(text.as_bytes()))
            }
            None => Full::new(Bytes::new()),
        };
        let req = builder
            .body(payload)
            .map_err(|e| LocalHttpError::Protocol(e.to_string()))?;

        let resp = sender.send_request(req).await.map_err(map_hyper_error)?;
        let status = resp.status().as_u16();
        let collected = Limited::new(resp.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(map_body_error)?;
        Ok(LocalHttpResponse {
            status,
            body: String::from_utf8_lossy(&collected.to_bytes()).into_owned(),
        })
    };

    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| LocalHttpError::Timeout(timeout_ms))?
}

pub async fn request_raw(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<LocalHttpResponse, LocalHttpError> {
    request_raw_inner(None, port, method, path, body, timeout).await
}

pub async fn request_raw_host(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<LocalHttpResponse, LocalHttpError> {
    request_raw_inner(Some(host), port, method, path, body, timeout).await
}

async fn request_json<T: DeserializeOwned>(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let resp = request_raw(port, method, path, body, timeout).await?;
    if !(200..300).contains(&resp.status) {
        return Err(LocalHttpError::HttpStatus {
            status: resp.status,
            body: resp.body,
        });
    }
    Ok(serde_json::from_str(&resp.body)?)
}

pub async fn get_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    request_json(port, "GET", path, None, timeout).await
}

pub async fn post_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    payload: &Value,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    let encoded = serde_json::to_string(payload)?;
    request_json(port, "POST", path, Some(&encoded), timeout).await
}

pub async fn put_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    request_json(port, "PUT", path, None, timeout).await
}

pub async fn delete_json<T: DeserializeOwned>(
    port: u16,
    path: &str,
    timeout: Duration,
) -> Result<T, LocalHttpError> {
    request_json(port, "DELETE", path, None, timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn validate_loopback_host_accepts_ipv4_ipv6_and_localhost() {
        for ok in ["127.0.0.1", "::1", "[::1]", "localhost", "LOCALHOST"] {
            assert!(validate_loopback_host(ok).is_ok(), "should allow {ok}");
        }
        for bad in ["0.0.0.0", "::", "[::]", "127.0.0.2", "example.com", ""] {
            assert!(validate_loopback_host(bad).is_err(), "should reject {bad}");
        }
    }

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

    #[tokio::test]
    async fn chunked_response_decodes_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = stream.read(&mut req_buf).await;
            let resp = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Transfer-Encoding: chunked\r\n",
                "Content-Type: application/json\r\n\r\n",
                "6\r\n{\"ok\":\r\n",
                "5\r\ntrue}\r\n",
                "0\r\n\r\n",
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let val: Value = get_json(port, "/chunked", Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(val["ok"], true);
        server.abort();
    }

    #[tokio::test]
    async fn dual_stack_client_reaches_ipv6_loopback_listener() {
        let Ok(listener) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await else {
            // Skip cleanly on hosts with IPv6 loopback disabled.
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let n = stream.read(&mut req_buf).await.unwrap();
            let req = String::from_utf8_lossy(&req_buf[..n]);
            assert!(
                req.to_ascii_lowercase()
                    .contains(&format!("host: [::1]:{port}")),
                "expected IPv6 Host header, got: {req}"
            );
            let body = r#"{"ipv6":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let val: Value = get_json(port, "/health", Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(val["ipv6"], true);
        server.abort();
    }

    #[tokio::test]
    async fn rejects_non_origin_form_paths_and_remote_hosts() {
        let err = request_raw_host(
            "example.com",
            3006,
            "GET",
            "/health",
            None,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LocalHttpError::NonLoopback(_)));

        let err = request_raw(
            3006,
            "GET",
            "http://example.com/x",
            None,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LocalHttpError::Protocol(_)));
    }
}
