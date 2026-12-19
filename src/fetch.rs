use std::net::SocketAddr;

use http_body_util::{BodyExt, Empty};
use hyper::body::Buf;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpStream, ToSocketAddrs};

/// Custom error type for fetch operations.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Hyper HTTP client/server error: {0}")]
    Hyper(#[from] hyper::Error),
    #[error("HTTP library error: {0}")]
    Http(#[from] axum::http::Error), // Errors from constructing HTTP requests/responses.
    #[error("HTTP request failed with status {status}: {body}")]
    UnexpectedStatus {
        status: axum::http::StatusCode,
        body: String,
    },
    #[error("Serde JSON deserialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

/// Asynchronously fetches and deserializes JSON data from a given address and path.
///
/// # Type Parameters
/// * `T`: A type that can be resolved into one or more `SocketAddr`s.
/// * `F`: The type to deserialize the JSON response into. Must implement `serde::de::DeserializeOwned`.
///
/// # Arguments
/// * `addrs`: The address(es) to connect to (e.g., "localhost:8080" or a `SocketAddr`).
/// * `path`: The HTTP path to request (e.g., "/info").
///
/// # Returns
/// A `Result` containing a tuple of the deserialized data (`F`) and the `SocketAddr` it connected to,
/// or a `Error` if any step fails.
pub(crate) async fn fetch<T, F>(addrs: T, path: &str) -> Result<(F, SocketAddr), Error>
where
    T: ToSocketAddrs, // Ensures `addrs` can be converted to socket addresses.
    F: serde::de::DeserializeOwned, // Ensures `F` can be created from deserialized data.
{
    // Establish a TCP connection to the first resolved address.
    let stream = TcpStream::connect(addrs).await?;
    // Get the peer's socket address after successful connection.
    let connected_addr = stream.peer_addr()?;

    // Perform an HTTP/1 handshake over the TCP stream.
    // `TokioIo` adapts the Tokio `TcpStream` for Hyper.
    // `sender` is used to send requests, `conn` represents the connection itself.
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;

    // Spawn a background task to drive the connection.
    // This task polls the connection for events (like incoming data or connection close)
    // and ensures the HTTP protocol is correctly handled.
    // If this task is not spawned, the `sender.send_request` call might hang.
    tokio::spawn(async move {
        if let Err(err) = conn.await {
            // Background connection errors are reported to the caller via the returned Result.
            log::warn!("HTTP connection failed: {}", err);
        }
    });

    // Construct the origin-form request target (RFC 9112 Section 3.2.1).
    let request_target: std::borrow::Cow<'_, str> = if path.is_empty() {
        std::borrow::Cow::Borrowed("/")
    } else if path.starts_with('/') {
        std::borrow::Cow::Borrowed(path)
    } else {
        std::borrow::Cow::Owned(format!("/{path}"))
    };

    // Build the HTTP GET request.
    let req = hyper::Request::builder()
        .uri(request_target.as_ref())
        .header(hyper::header::HOST, connected_addr.to_string())
        .body(Empty::<hyper::body::Bytes>::new())?;

    // Send the request using the sender obtained from the handshake.
    let res = sender.send_request(req).await?;
    let status = res.status();

    // Collect the entire response body.
    // `res.collect()` consumes the body and returns a future that resolves to the aggregated body.
    let body_bytes = res.collect().await?.to_bytes();

    // OSCQuery returns 204 No Content for invalid or unsupported attribute queries,
    // and 204 carries no JSON body to deserialize.
    if !status.is_success() || status == axum::http::StatusCode::NO_CONTENT {
        return Err(Error::UnexpectedStatus {
            status,
            body: String::from_utf8_lossy(&body_bytes).into_owned(),
        });
    }

    // Deserialize the response body from JSON.
    // `body.reader()` provides a `BufRead` interface over the buffered body data.
    let data: F = serde_json::from_reader(body_bytes.reader())?;

    Ok((data, connected_addr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse, routing::get, Json, Router};
    use tokio::net::TcpListener;

    async fn spawn_test_server() -> SocketAddr {
        let app = Router::new()
            .route(
                "/",
                get(|uri: axum::http::Uri| async move {
                    Json(serde_json::json!({ "uri": uri.to_string() }))
                }),
            )
            .route(
                "/ok",
                get(|uri: axum::http::Uri| async move {
                    Json(serde_json::json!({ "ok": true, "uri": uri.to_string() }))
                }),
            )
            .route(
                "/missing",
                get(|| async { (StatusCode::NOT_FOUND, "OSC Path not found").into_response() }),
            )
            .route(
                "/no-content",
                get(|| async { StatusCode::NO_CONTENT.into_response() }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn fetch_returns_unexpected_status_for_non_success_response() {
        let addr = spawn_test_server().await;

        let err = fetch::<_, serde_json::Value>(addr, "/missing")
            .await
            .unwrap_err();

        match err {
            Error::UnexpectedStatus { status, body } => {
                assert_eq!(status, StatusCode::NOT_FOUND);
                assert_eq!(body, "OSC Path not found");
            }
            other => panic!("expected UnexpectedStatus, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fetch_returns_unexpected_status_for_no_content_response() {
        let addr = spawn_test_server().await;

        let err = fetch::<_, serde_json::Value>(addr, "/no-content")
            .await
            .unwrap_err();

        match err {
            Error::UnexpectedStatus { status, body } => {
                assert_eq!(status, StatusCode::NO_CONTENT);
                assert!(body.is_empty());
            }
            other => panic!("expected UnexpectedStatus, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fetch_deserializes_success_response() {
        let addr = spawn_test_server().await;

        let (value, peer) = fetch::<_, serde_json::Value>(addr, "/ok").await.unwrap();

        assert_eq!(peer, addr);
        assert_eq!(value, serde_json::json!({ "ok": true, "uri": "/ok" }));
    }

    #[tokio::test]
    async fn fetch_normalizes_empty_and_relative_paths_to_origin_form() {
        let addr = spawn_test_server().await;

        let (root_val, _) = fetch::<_, serde_json::Value>(addr, "").await.unwrap();
        assert_eq!(root_val, serde_json::json!({ "uri": "/" }));

        let (rel_val, _) = fetch::<_, serde_json::Value>(addr, "ok").await.unwrap();
        assert_eq!(rel_val, serde_json::json!({ "ok": true, "uri": "/ok" }));
    }
}
