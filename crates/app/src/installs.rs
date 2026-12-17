//! Counts installs: the first time DBForge opens, it tells the installs
//! endpoint the app's name and the operating system, nothing else, and never
//! again once the endpoint has answered. A marker file in the data folder
//! remembers that; it is not part of the preferences, so a backup restored
//! on another computer still counts that one.
//!
//! It never gets in the way: it runs off the UI thread with a short time
//! limit, and when it fails (offline, the endpoint down) nothing is shown and
//! nothing is written, so the next start tries again.
//!
//! Development builds count nothing unless `DBFORGE_INSTALLS_ENDPOINT` names
//! an endpoint to try it against.

use std::path::{Path, PathBuf};
use std::time::Duration;

use dbforge_core::Dirs;
use serde_json::json;

use crate::backend::runtime;

/// Where installs are counted.
pub const ENDPOINT: &str = "https://agent.raaw.dev/api/installs";
/// The endpoint used instead, in development builds only.
const ENDPOINT_VARIABLE: &str = "DBFORGE_INSTALLS_ENDPOINT";
/// Written once the install was counted.
const MARKER: &str = "install-counted";
/// A count that takes longer than this failed; the next start tries again.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The marker in `dirs`' data folder.
pub fn marker(dirs: &Dirs) -> PathBuf {
    dirs.data.join(MARKER)
}

/// The endpoint to count this install at: the published one in release
/// builds; in development builds only one named by `DBFORGE_INSTALLS_ENDPOINT`.
fn endpoint() -> Option<String> {
    if cfg!(debug_assertions) {
        std::env::var(ENDPOINT_VARIABLE).ok().filter(|endpoint| !endpoint.is_empty())
    } else {
        Some(ENDPOINT.to_owned())
    }
}

/// What is sent: the app and the operating system (`macos`, `linux` or `windows`).
pub fn payload() -> serde_json::Value {
    json!({ "app": "dbforge", "os": std::env::consts::OS })
}

/// At start: counts this install unless it was counted before. Returns at
/// once; the request runs on the runtime.
pub fn count_first_launch(dirs: &Dirs) {
    let Some(endpoint) = endpoint() else { return };
    let marker = marker(dirs);
    if marker.exists() {
        return;
    }
    runtime().spawn(async move {
        count(&marker, || send(&endpoint)).await;
    });
}

/// Sends the count with `send` unless `marker` says it was sent, and writes
/// the marker once it was. A failure leaves no marker, so it is tried again.
pub async fn count<F, Fut>(marker: &Path, send: F) -> bool
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    if marker.exists() {
        return false;
    }
    match send().await {
        Ok(()) => {
            if let Some(folder) = marker.parent() {
                let _ = std::fs::create_dir_all(folder);
            }
            // If the marker can't be written, the next start counts again: rare, and harmless.
            let _ = std::fs::write(marker, env!("CARGO_PKG_VERSION"));
            true
        }
        Err(_) => false,
    }
}

/// Posts the payload to `endpoint`; any answer but a success is a failure.
async fn send(endpoint: &str) -> Result<(), String> {
    dbforge_core::install_crypto();
    let client = reqwest::Client::builder()
        .user_agent(concat!("DBForge/", env!("CARGO_PKG_VERSION")))
        .timeout(TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .post(endpoint)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(payload().to_string())
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if response.status().is_success() { Ok(()) } else { Err(response.status().to_string()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn sends_only_the_app_and_the_operating_system() {
        let payload = payload();
        assert_eq!(payload["app"], "dbforge");
        assert!(["macos", "linux", "windows"].contains(&payload["os"].as_str().unwrap()));
        assert_eq!(payload.as_object().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn counts_the_first_launch_once() {
        let folder = tempfile::tempdir().unwrap();
        let marker = folder.path().join("data").join(MARKER);
        let sent = Cell::new(0);
        let send = || {
            sent.set(sent.get() + 1);
            async { Ok(()) }
        };
        assert!(count(&marker, send).await);
        assert!(marker.exists());
        assert!(!count(&marker, send).await, "a later start sends nothing");
        assert_eq!(sent.get(), 1);
    }

    #[tokio::test]
    async fn a_failed_count_is_tried_again_at_the_next_start() {
        let folder = tempfile::tempdir().unwrap();
        let marker = folder.path().join(MARKER);
        assert!(!count(&marker, || async { Err("offline".to_owned()) }).await);
        assert!(!marker.exists());
        assert!(count(&marker, || async { Ok(()) }).await);
    }

    #[tokio::test]
    async fn an_endpoint_that_does_not_answer_success_is_a_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 2048];
            let _ = socket.read(&mut request).await;
            let _ = socket.write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n").await;
        });
        let folder = tempfile::tempdir().unwrap();
        let marker = folder.path().join(MARKER);
        let endpoint = format!("http://{address}/api/installs");
        assert!(!count(&marker, || send(&endpoint)).await);
        assert!(!marker.exists());
    }
}
