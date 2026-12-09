//! Remote `ADD <url>`: the fetch itself (a **blocking** client, a 0600 file, the server's
//! `Last-Modified` time and a streaming size ceiling) plus the file name the URL's path gives it.
//!
//! Child of the crate root; the context walk that calls it lives in `copy` and the engine in `build`.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::Duration;

/// The URL an `ADD` source names, when it names one.
///
/// Only `http` and `https` are remote here. Everything else that looks like a scheme (`ftp://`,
/// `git://`, `file://`) is **not** a URL this build fetches: `ADD` would otherwise hand a scheme to a
/// client that does something the Dockerfile never said, and a `file://` in particular would read the
/// operator's own disk.
pub(crate) fn remote_url(source: &str) -> Option<url::Url> {
    let url = url::Url::parse(source).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// The name a fetched URL's path gives its file, as Go's `path.Base` (which is what Docker names it with)
/// would read it: the last non-empty segment. A URL with no such segment — `http://host`, `http://host/` —
/// has no name to give, and Docker refuses it rather than inventing one.
pub(crate) fn url_file_name(url: &url::Url) -> Result<String, String> {
    match url.path().rsplit('/').find(|segment| !segment.is_empty()) {
        Some(name) if name != "." && name != ".." => Ok(name.to_string()),
        _ => Err(format!(
            "the URL '{url}' names no file: its path is '{}', and `ADD` takes the file's name from the \
             URL's last path segment (`ADD http://host/name /dest/` names the file `name`)",
            url.path()
        )),
    }
}

/// Fetch `url` into `destination`, with Docker's rules for `ADD <url>`: the bytes are written **as they
/// arrive**, the file is `0600`, its `mtime` comes from `Last-Modified` when the server sent one, and a
/// body over `ceiling` bytes is refused with a sentence — the file is removed, so a refused fetch leaves
/// nothing half-written in the image. The response is never unpacked, whatever it holds.
///
/// This is a **blocking** client on purpose: the build engine is synchronous (it drives the helper and
/// commits layers), and the one place it is called from — the API's `/build` handler — already runs the
/// build on a blocking thread.
pub fn fetch_url_to(url: &url::Url, destination: &Path, ceiling: u64) -> Result<(), String> {
    use std::io::{Read as _, Write as _};
    // **One TLS provider for the process.** ureq is built without one so that it cannot drag `ring` in
    // beside this workspace's `aws-lc-rs`; the first fetch installs the workspace's own, and a second call
    // finds it already installed (the error is "already installed", not a failure).
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // A runtime-free client on purpose: the engine is called from the API's blocking thread **and** from
    // the `image_build` tool on a tokio worker, and a client that owns a runtime panics when it is dropped
    // inside an async context (measured with `reqwest::blocking`, which is why this is not that).
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(300)))
        .build()
        .new_agent();
    let mut response = match agent.get(url.as_str()).call() {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(code)) => return Err(format!("'{url}' answered HTTP {code}")),
        Err(err) => return Err(format!("cannot fetch '{url}': {err}")),
    };
    if !response.status().is_success() {
        return Err(format!(
            "'{url}' answered {} {}",
            response.status().as_u16(),
            response.status().canonical_reason().unwrap_or("")
        ));
    }
    // A server that says how big the file is gets refused before a byte is written.
    let announced = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if let Some(length) = announced {
        if length > ceiling {
            return Err(over_ceiling(url, ceiling));
        }
    }
    let mtime = response
        .headers()
        .get("last-modified")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| chrono::DateTime::parse_from_rfc2822(value).ok())
        .map(|time| std::time::SystemTime::from(time.with_timezone(&chrono::Utc)));
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("cannot create '{}': {err}", parent.display()))?;
    }
    // The body is read **as it arrives** and held to the ceiling on the way, so a server that lies about
    // its length still cannot fill the operator's disk. The file is 0600, which is what Docker gives a
    // file it fetched from a URL.
    let mut body = response.body_mut().with_config().limit(ceiling + 1).reader();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(destination)
        .map_err(|err| format!("cannot write '{}': {err}", destination.display()))?;
    let mut written: u64 = 0;
    let mut buffer = [0u8; 64 * 1024];
    let mut refused: Option<String> = None;
    loop {
        let read = match body.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) => {
                refused = Some(format!("'{url}' stopped part-way through: {err}"));
                break;
            }
        };
        written += read as u64;
        if written > ceiling {
            refused = Some(over_ceiling(url, ceiling));
            break;
        }
        if let Err(err) = file.write_all(&buffer[..read]) {
            refused = Some(format!("cannot write '{}': {err}", destination.display()));
            break;
        }
    }
    if let Some(refusal) = refused {
        drop(file);
        let _ = fs::remove_file(destination);
        return Err(refusal);
    }
    file.flush().map_err(|err| format!("cannot write '{}': {err}", destination.display()))?;
    if let Some(mtime) = mtime {
        let times = std::fs::FileTimes::new().set_modified(mtime);
        file.set_times(times).map_err(|err| format!("cannot set the fetched file's time: {err}"))?;
    }
    Ok(())
}

/// The sentence a fetch over the ceiling gets: the number, and what it was fetching.
pub(crate) fn over_ceiling(url: &url::Url, ceiling: u64) -> String {
    format!(
        "'{url}' is larger than the {} MiB this build fetches from a URL",
        ceiling / (1024 * 1024)
    )
}
