//! AuthCoordinator: the ephemeral loopback HTTP server OAuth-style plugins
//! redirect through, plus "open the browser".
//!
//! The flow (see the architecture diagram): a source configured with
//! `oauth_loopback = true` gets a loopback listener bound at task start;
//! its `PluginContext.loopback.port` carries the *bound* port so
//! `redirect_uri` is real from the first URL the plugin builds. When the
//! provider redirects, the coordinator parses the request, hands the full
//! path+query to the supervisor (routed by instance), which forwards it to
//! the plugin as `ControlMsg::AuthAnswer(Redirect(..))`.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use one_place_sdk::LoopbackConfig;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("no pending auth session for instance {0:?}")]
    NoSession(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// One in-flight redirect capture per instance.
#[derive(Default)]
pub struct AuthCoordinator {
    sessions: Mutex<HashMap<String, oneshot::Receiver<String>>>,
}

const AUTH_TIMEOUT: Duration = Duration::from_secs(600);

impl AuthCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind the loopback listener for an instance and return its resolved
    /// config (with the real port) if this session should be open.
    pub async fn open(&self, instance: &str, config: &LoopbackConfig) -> Result<LoopbackConfig> {
        let listener = TcpListener::bind(("127.0.0.1", config.port.unwrap_or(0))).await?;
        let port = listener.local_addr()?.port();
        let resolved = LoopbackConfig {
            port: Some(port),
            redirect_path: config.redirect_path.clone(),
        };

        let (tx, rx) = oneshot::channel();
        self.sessions
            .lock()
            .expect("auth coordinator poisoned")
            .insert(instance.to_owned(), rx);

        let redirect_path = config.redirect_path.clone();
        let instance = instance.to_owned();
        tokio::spawn(async move {
            // Accept in a small loop: providers may preconnect, so skip
            // non-matching requests until one hits the redirect path or
            // the window closes.
            let _deadline = tokio::time::timeout(AUTH_TIMEOUT, async {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        return;
                    };
                    let request = match read_request(socket).await {
                        Ok(request) => request,
                        Err(_) => continue,
                    };
                    let (path, target) = match request {
                        Some(found) => found,
                        None => continue, // favicon etc.
                    };
                    if !path.starts_with(&redirect_path) {
                        continue;
                    }
                    let _ = tx.send(target);
                    return;
                }
            })
            .await;
            tracing::debug!(instance, "auth loopback window closed");
        });

        Ok(resolved)
    }

    /// The pending redirect for an instance, if a session is open. The
    /// receiver completes with the full request target (path + query).
    pub fn take_pending(&self, instance: &str) -> Result<oneshot::Receiver<String>> {
        self.sessions
            .lock()
            .expect("auth coordinator poisoned")
            .remove(instance)
            .ok_or_else(|| Error::NoSession(instance.to_owned()))
    }

    /// Whether an option table asks for a loopback OAuth flow.
    pub fn wants_loopback(options: &one_place_sdk::Options) -> bool {
        options
            .get("oauth_loopback")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }
}

/// Read one HTTP request; `Ok(None)` means a well-formed request whose
/// path did not parse (keep-alive noise) — skip it.
async fn read_request(
    mut socket: tokio::net::TcpStream,
) -> std::io::Result<Option<(String, String)>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 64 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let request_line = text.lines().next().unwrap_or_default();
    // "GET /callback?code=x&state=y HTTP/1.1"
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if !method.eq_ignore_ascii_case("GET") || target.is_empty() {
        return Ok(None);
    }
    let path = target.split('?').next().unwrap_or_default().to_owned();

    let response = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/html; charset=utf-8\r\n",
        "Connection: close\r\n",
        "Content-Length: 60\r\n\r\n",
        "<html><body><p>You can return to One Place.</p></body></html>"
    );
    socket.write_all(response.as_bytes()).await.ok();
    socket.shutdown().await.ok();
    Ok(Some((path, target.to_owned())))
}

/// Open a URL in the user's browser. Best effort; failures are logged.
pub fn open_browser(url: &str) {
    let result = open(url);
    if let Err(e) = result {
        tracing::warn!(url, error = %e, "failed to open browser");
    }
}

#[cfg(target_os = "macos")]
fn open(url: &str) -> std::io::Result<()> {
    std::process::Command::new("open")
        .arg(url)
        .spawn()
        .map(|_| ())
}

#[cfg(target_os = "linux")]
fn open(url: &str) -> std::io::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .spawn()
        .map(|_| ())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn open(url: &str) -> std::io::Result<()> {
    std::process::Command::new("cmd")
        .args(["/C", "start", url])
        .spawn()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loopback_capture_roundtrip() {
        let coordinator = AuthCoordinator::new();
        let resolved = coordinator
            .open("mail", &LoopbackConfig::default())
            .await
            .unwrap();
        let rx = coordinator.take_pending("mail").unwrap();
        let port = resolved.port.unwrap();

        // A stray request first (favicon): skipped.
        let stray = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        write_http(stray, "GET /favicon.ico HTTP/1.1\r\nHost: x\r\n\r\n").await;

        // The real redirect.
        let s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        write_http(
            s,
            "GET /callback?code=abc&state=opaque HTTP/1.1\r\nHost: x\r\n\r\n",
        )
        .await;

        let target = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("capture within deadline")
            .expect("sender alive");
        assert_eq!(target, "/callback?code=abc&state=opaque");
        assert!(matches!(
            coordinator.take_pending("mail"),
            Err(Error::NoSession(_))
        ));
    }

    async fn write_http(mut socket: tokio::net::TcpStream, text: &str) {
        use tokio::io::AsyncWriteExt;
        socket.write_all(text.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    }
}
