//! Everything that talks to the network: repository manifests, the S3 object
//! store that hosts mod files, and the download engines behind the progress bars.

pub mod download;
pub mod gentool;
pub mod manifests;
pub mod s3;

use once_cell::sync::Lazy;
use std::time::Duration;

use crate::config;

/// Shared client. `reqwest` pools connections internally, so one is enough.
pub static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .user_agent(format!("GenLauncher/{}", config::VERSION))
        .connect_timeout(Duration::from_secs(15))
        // No overall timeout: mod downloads run for a long time and get their
        // own stall detection instead.
        .build()
        .expect("HTTP client")
});

/// Download `url` into `path` unless it is already there. Used for mod logos;
/// failures are not worth surfacing.
pub async fn download_file_if_missing(
    url: &str,
    dir: &std::path::Path,
    file_name: &str,
) -> anyhow::Result<()> {
    let target = dir.join(file_name);
    if target.exists() {
        return Ok(());
    }
    tokio::fs::create_dir_all(dir).await?;

    let bytes = CLIENT
        .get(url)
        .timeout(Duration::from_secs(60))
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    tokio::fs::write(&target, &bytes).await?;
    Ok(())
}

/// Answers every request with `body`, on a port of its own for as long as the
/// tests run. Returns its `host:port`.
#[cfg(test)]
fn serve(body: String) -> String {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.read(&mut [0u8; 8192]);
            let length = body.len();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}");
        }
    });
    host
}
