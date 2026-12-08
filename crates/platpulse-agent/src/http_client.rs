//! The Agent's process-wide HTTP client (issue #244).
//!
//! Every Agent→Server request that is not part of the Report delivery spool
//! goes through one `reqwest::Client`, so that Client owns a single connection
//! pool and a keep-alive connection survives across Collection ticks. Before
//! #244 the Server time exchange built a Client per tick: the pool was dropped
//! with the Client, so nginx saw one upstream connection per request.
//!
//! The client disables redirects and sets conservative connect/request ceiling
//! timeouts; callers with tighter budgets (such as `time_exchange`) override the
//! timeout on the `RequestBuilder`.
//!
//! # Why a process-wide client rather than an injected one
//!
//! AGENTS.md asks for dependencies to be injected through explicit
//! constructors, and `exchange_server_time` does take `&reqwest::Client` so the
//! seam exists. Its production caller, however, sits at the bottom of the
//! Collection call chain (`cli::run` → `collect_and_persist_*` → the exchange),
//! and issue #244 sanctions the process-wide `OnceLock` as the alternative to
//! threading one client through every layer. Injecting at a real composition
//! root is the better shape if that chain ever grows one.

use std::sync::OnceLock;
use std::time::Duration;

use thiserror::Error;

pub(crate) const AGENT_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const AGENT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const MAX_AGENT_RESPONSE_BYTES: usize = 1024 * 1024;

/// The shared client could not be built (TLS backend initialization).
#[derive(Debug, Error)]
#[error("failed to build the shared Agent HTTP client: {0}")]
pub struct SharedClientError(String);

#[derive(Debug, Error)]
pub(crate) enum BoundedBodyError {
    #[error("response body exceeds {max_bytes} bytes")]
    TooLarge { max_bytes: usize },
    #[error(transparent)]
    Read(#[from] reqwest::Error),
}

pub(crate) fn build_agent_http_client(
    timeout: Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(format!("platpulse-agent/{}", crate::VERSION))
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(AGENT_HTTP_CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
}

pub(crate) async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedBodyError> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(BoundedBodyError::TooLarge { max_bytes });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BoundedBodyError::TooLarge { max_bytes });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Built lazily on first use and kept for the life of the process.
static SHARED_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

fn build_shared_client() -> Result<reqwest::Client, String> {
    build_agent_http_client(AGENT_HTTP_TIMEOUT).map_err(|error| error.to_string())
}

/// The one `reqwest::Client` behind the Agent's non-report Server requests.
///
/// The build error is cached alongside the client: a TLS backend that fails to
/// initialize will fail the same way on every retry, and re-attempting it keeps
/// no state worth keeping.
pub fn shared_client() -> Result<&'static reqwest::Client, SharedClientError> {
    SHARED_CLIENT
        .get_or_init(build_shared_client)
        .as_ref()
        .map_err(|message| SharedClientError(message.clone()))
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;

    #[test]
    fn shared_client_is_one_process_wide_instance() {
        let first = shared_client().expect("the shared client builds");
        let second = shared_client().expect("the shared client builds");
        assert!(ptr::eq(first, second));
    }

    #[tokio::test]
    async fn shared_client_keeps_its_user_agent_and_reuses_one_connection() {
        let server =
            crate::http_test_support::KeepAliveServer::start("{\"ok\":true}".to_owned()).await;
        for _ in 0..3 {
            let response = shared_client()
                .expect("the shared client builds")
                .get(server.url("/probe"))
                .send()
                .await
                .expect("the probe request succeeds");
            assert_eq!(response.status(), reqwest::StatusCode::OK);
        }
        assert_eq!(server.request_count(), 3);
        assert_eq!(server.connection_count(), 1);
        assert_eq!(
            server.user_agents(),
            vec![format!("platpulse-agent/{}", crate::VERSION); 3]
        );
    }

    #[tokio::test]
    async fn shared_client_does_not_follow_redirects_and_read_bounded_body_caps_size() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_task = Arc::clone(&target_hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let target_hits = Arc::clone(&target_hits_task);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /redirect ") {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if req.starts_with("GET /target ") {
                        target_hits.fetch_add(1, Ordering::SeqCst);
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .await;
                    } else if req.starts_with("GET /oversized ") {
                        let payload = "x".repeat(64);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let client = shared_client().unwrap();
        let redirect_resp = client
            .get(format!("http://{addr}/redirect"))
            .send()
            .await
            .unwrap();
        assert_eq!(redirect_resp.status(), reqwest::StatusCode::FOUND);
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);

        let big_resp = client
            .get(format!("http://{addr}/oversized"))
            .send()
            .await
            .unwrap();
        let err = read_bounded_body(big_resp, 16).await.unwrap_err();
        assert!(matches!(err, BoundedBodyError::TooLarge { max_bytes: 16 }));

        let timed_client = build_agent_http_client(std::time::Duration::from_millis(50)).unwrap();
        let stalled_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_addr = stalled_listener.local_addr().unwrap();
        let stalled_task = tokio::spawn(async move {
            let (_stream, _) = stalled_listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        });
        let timeout_err = timed_client
            .get(format!("http://{stalled_addr}/slow"))
            .send()
            .await
            .unwrap_err();
        assert!(timeout_err.is_timeout());

        stalled_task.abort();
        server.abort();
    }
}
