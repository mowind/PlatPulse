//! Shared outbound HTTP client builder and streaming bounded body reader.
//!
//! Server-owned outbound clients (Telegram, PlatScan, external Geo) never
//! follow redirects automatically and abort streaming responses before buffering
//! past their configured byte limit.

use std::time::Duration;

/// Build an outbound HTTP client with a fixed request timeout and automatic
/// redirects disabled.
pub(crate) fn client_builder(timeout: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
}

/// Failure while reading a bounded HTTP response body.
#[derive(Debug)]
pub(crate) enum BoundedBodyError {
    TooLarge,
    Timeout,
    #[allow(dead_code)]
    Read(reqwest::Error),
}

/// Read an HTTP response body chunk by chunk without buffering more than
/// `max_bytes`.
pub(crate) async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedBodyError> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(BoundedBodyError::TooLarge);
    }
    let initial_cap = response
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map(|len| len.min(max_bytes).min(16 * 1024))
        .unwrap_or(0);
    let mut body = Vec::with_capacity(initial_cap);
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            BoundedBodyError::Timeout
        } else {
            BoundedBodyError::Read(error)
        }
    })? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BoundedBodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn start_server(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn client_builder_does_not_follow_redirects() {
        let target_hits = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&target_hits);
        let app = axum::Router::new()
            .route(
                "/start",
                axum::routing::get(|| async {
                    axum::response::Response::builder()
                        .status(axum::http::StatusCode::FOUND)
                        .header(axum::http::header::LOCATION, "/secret-target")
                        .body(axum::body::Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/secret-target",
                axum::routing::get(move || {
                    let hits = Arc::clone(&hits);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "leaked"
                    }
                }),
            );
        let (base_url, handle) = start_server(app).await;
        let client = client_builder(Duration::from_secs(5)).build().unwrap();
        let response = client
            .get(format!("{base_url}/start"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
        handle.abort();
    }

    #[tokio::test]
    async fn read_bounded_body_enforces_exact_bound_and_content_length() {
        let app = axum::Router::new()
            .route("/exact", axum::routing::get(|| async { "abcd" }))
            .route("/over", axum::routing::get(|| async { "abcde" }));
        let (base_url, handle) = start_server(app).await;
        let client = client_builder(Duration::from_secs(5)).build().unwrap();

        let ok_resp = client
            .get(format!("{base_url}/exact"))
            .send()
            .await
            .unwrap();
        let bytes = read_bounded_body(ok_resp, 4).await.unwrap();
        assert_eq!(bytes, b"abcd");

        let over_resp = client.get(format!("{base_url}/over")).send().await.unwrap();
        assert!(matches!(
            read_bounded_body(over_resp, 4).await,
            Err(BoundedBodyError::TooLarge)
        ));
        handle.abort();
    }

    #[tokio::test]
    async fn read_bounded_body_aborts_streaming_chunked_response_early() {
        let app = axum::Router::new().route(
            "/stream",
            axum::routing::get(|| async move {
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, Infallible>>(4);
                tokio::spawn(async move {
                    // Send 3 * 4 KiB = 12 KiB (> 8 KiB limit), then hold the stream open.
                    // A streaming bounded reader rejects as soon as the limit is crossed
                    // instead of waiting for the rest of the response.
                    for _ in 0..3 {
                        if tx.send(Ok(vec![b'x'; 4096])).await.is_err() {
                            return;
                        }
                    }
                    std::future::pending::<()>().await;
                    drop(tx);
                });
                axum::body::Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx))
            }),
        );
        let (base_url, handle) = start_server(app).await;
        let client = client_builder(Duration::from_secs(5)).build().unwrap();
        let response = client
            .get(format!("{base_url}/stream"))
            .send()
            .await
            .unwrap();
        assert!(response.content_length().is_none());
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            read_bounded_body(response, 8 * 1024),
        )
        .await
        .expect("bounded reader must return as soon as limit is exceeded")
        .unwrap_err();
        assert!(matches!(err, BoundedBodyError::TooLarge));
        handle.abort();
    }
}
