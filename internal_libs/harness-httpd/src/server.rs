//! Binding the listener, serving TLS, and answering the plaintext door.
//!
//! Split out of `lib.rs` so the crate root is a facade: this module owns one question — *how a
//! connection becomes a request* — and the router (in `lib.rs`) owns *what answers it*. Nothing here
//! knows about sessions, routes or the front end.
//!
//! Two doors on one port, and neither of them plaintext: a TLS client is served as always, and a
//! client that asked for `http://` is answered with a `301` to the same URL over `https://` (see
//! [`redirect_plaintext`]), so an operator who types `host:port` lands on the app rather than on a
//! connection reset.

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use harness_database::Database;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use crate::{router, HttpdTask, SessionHub};

/// Whether the server can serve at all: the certificate and key must load.
///
/// Called at startup (before anything binds) so a harness with no certificate fails immediately with
/// a sentence naming `handyman-cert`, instead of coming up and serving nothing.
pub fn check_tls(config: &harness_config::Config) -> Result<(), String> {
    harness_tls::check(config.tls_cert_path(), config.tls_key_path())
}

/// Bind the config's address and serve HTTPS until the listener drops.
///
/// **Nothing is ever served in plaintext, and a plaintext request is told where the HTTPS is.** The
/// pair is loaded before anything binds; a missing, unreadable or mismatched certificate/key is an
/// error the caller sees (and the task's first await yields it), never a silent fall back to HTTP.
/// The one port answers both protocols by looking at the first byte ([`TLS_HANDSHAKE_RECORD`]): a TLS
/// client is served as before, and a client that asked for `http://` gets a `301` to the same URL over
/// `https://` — which is what a browser handed `host:port` with no scheme sends first, so the front
/// end is reachable by the name an operator types rather than by a URL they have to remember.
pub fn serve(config: harness_config::Config, hub: SessionHub) -> HttpdTask {
    // Loaded here, not inside the future: a caller that awaits the task gets the reason on its first
    // poll, and the log carries it even when the task is only spawned.
    let tls = match harness_tls::server_config(config.tls_cert_path(), config.tls_key_path()) {
        Ok(tls) => Arc::new(tls),
        Err(reason) => {
            harness_log::error("harness-httpd", format!("HTTPS is not configured: {reason}"));
            return Box::pin(async move {
                Err(Box::<dyn Error + Send + Sync>::from(reason))
            });
        }
    };
    let router = router(hub.clone());
    let addr = config.addr();
    Box::pin(async move {
        // Warm the provider model registry in the background so the first page
        // load gets the model list from cache instead of a provider round-trip.
        {
            let hub = hub.clone();
            tokio::spawn(async move { hub.warm_provider_models().await });
        }
        let listener = match TcpListener::bind(&addr).await {
            Ok(listener) => listener,
            Err(err) => {
                harness_log::error("harness-httpd", format!("failed to bind https://{addr}: {err}"));
                return Err(std::convert::From::from(err));
            }
        };
        harness_log::info("harness-httpd", format!("listening on https://{addr}"));
        let acceptor = TlsAcceptor::from(tls);
        let port = config.port();
        let https = config.url();
        loop {
            // The listener's lifetime is the task's: when it is dropped (shutdown), `accept` fails
            // and the loop ends, which is what the plain `axum::serve` did before TLS.
            let (stream, _peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(err) => {
                    harness_log::debug("harness-httpd", format!("listener closed: {err}"));
                    break;
                }
            };
            let acceptor = acceptor.clone();
            let router = router.clone();
            let https = https.clone();
            tokio::spawn(async move {
                // **Which protocol this is, read from the first byte.** A TLS client begins with a
                // `ClientHello` record; anything else on this port is a client that asked for plain
                // HTTP, and it is answered with the URL it should have used instead of being dropped
                // in silence (`redirect_plaintext`). The byte is only *peeked*, so the handshake that
                // follows it is untouched.
                let mut first = [0u8; 1];
                match tokio::time::timeout(SNIFF_TIMEOUT, stream.peek(&mut first)).await {
                    Ok(Ok(1)) if first[0] != TLS_HANDSHAKE_RECORD => {
                        redirect_plaintext(stream, &https, port).await;
                        return;
                    }
                    Ok(Ok(1)) => {}
                    Ok(_) => {
                        harness_log::debug("harness-httpd", "a connection ended before it spoke");
                        return;
                    }
                    Err(_) => {
                        harness_log::debug("harness-httpd", "a connection that said nothing was dropped");
                        return;
                    }
                }
                // A connection that never completes a handshake (a port scanner, a client whose first
                // byte only looked like TLS) is dropped here; everything that does is served over the
                // decrypted stream, with WebSocket upgrades (the event stream and the viewer) handled
                // by the same builder.
                let Ok(stream) = acceptor.accept(stream).await else {
                    harness_log::debug("harness-httpd", "a connection did not complete its TLS handshake");
                    return;
                };
                let io = hyper_util::rt::TokioIo::new(stream);
                let service = hyper_util::service::TowerToHyperService::new(router);
                if let Err(err) = hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                    .serve_connection_with_upgrades(io, service)
                    .await
                {
                    harness_log::debug("harness-httpd", format!("a connection ended: {err}"));
                }
            });
        }
        harness_log::debug("harness-httpd", "server task ended (listener dropped)");
        Ok(())
    })
}

/// The first byte of a **TLS handshake**: a `ClientHello` record's content type.
///
/// It is how the one port tells its two clients apart, and it is stable across every TLS version a
/// browser will offer (`0x16` is "handshake" in SSLv3 through TLS 1.3).
const TLS_HANDSHAKE_RECORD: u8 = 0x16;

/// How long a connection may stay silent before it is dropped, and how long a plaintext client has to
/// send its request head. The same shape as a handshake that never completes: a port scanner must not
/// hold a slot, and neither must a socket that connected and said nothing.
const SNIFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The most of a plaintext request we read before answering: a request line and headers, never a body.
const HEAD_LIMIT: usize = 8 * 1024;

/// Whether the "redirected a plaintext request" line has been logged once for this process.
static REDIRECT_LOGGED: AtomicBool = AtomicBool::new(false);

/// Answer a **plaintext** request with the HTTPS URL it should have used, then close.
///
/// This is the front end's other door: an operator who types `host:port` gets `http://` from the
/// browser, and the answer is the same URL over `https://` (`301`), not a connection reset and not —
/// ever — the application. The body is empty and the connection closes, so nothing is served in
/// plaintext and nothing is downgraded.
///
/// The `Host` the client sent is kept in the `Location` when it is a plain host token, because the
/// certificate is valid for the operator's names and a redirect to an address the browser cannot
/// verify is a worse answer than the one being asked for; a `Host` that is not a plain token (or is
/// missing) falls back to the configured address, so the header can never aim the redirect elsewhere.
/// A connection that is not HTTP at all gets no response, exactly as before.
async fn redirect_plaintext(mut stream: tokio::net::TcpStream, https: &str, port: u16) {
    let head = read_head(&mut stream).await;
    let Some(request) = plain_request(&head) else {
        harness_log::debug("harness-httpd", "a plaintext connection that is not HTTP was dropped");
        return;
    };
    let location = match request.host.as_deref() {
        Some(host) => format!("https://{}{}", with_port(host, port), request.target),
        // No usable `Host`: the address the server was configured with is the one it can promise.
        None => format!("{https}{}", request.target),
    };
    let response = format!(
        "HTTP/1.1 301 Moved Permanently\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
    // Said out loud the first time, and only then: an operator who reaches the port without a scheme
    // should see the harness explain itself once, not once per request.
    if !REDIRECT_LOGGED.swap(true, Ordering::Relaxed) {
        harness_log::info(
            "harness-httpd",
            format!("a plaintext request was redirected to {location} (the server is HTTPS-only)"),
        );
    } else {
        harness_log::debug("harness-httpd", format!("redirected a plaintext request to {location}"));
    }
}

/// Read a plaintext client's request head, bounded: until the blank line, or [`HEAD_LIMIT`], or the
/// client stops talking, or what has arrived **cannot be HTTP** — whichever comes first. A body is
/// never read, because the answer is a redirect that does not depend on one.
async fn read_head(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut head = Vec::with_capacity(512);
    let mut buffer = [0u8; 512];
    loop {
        match tokio::time::timeout(SNIFF_TIMEOUT, stream.read(&mut buffer)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(read)) => {
                head.extend_from_slice(&buffer[..read]);
                if head.windows(4).any(|window| window == b"\r\n\r\n")
                    || head.len() >= HEAD_LIMIT
                    || !could_be_http(&head)
                {
                    break;
                }
            }
        }
    }
    head
}

/// Whether what has arrived could still be the beginning of an HTTP request.
///
/// A request line starts with an uppercase method, and a head carries no control byte but `CR`, `LF`
/// and tab. Anything else — a port scanner, an SSH banner, a binary protocol — is dropped now instead
/// of holding the connection open until [`SNIFF_TIMEOUT`] for a blank line that is not coming.
fn could_be_http(head: &[u8]) -> bool {
    match head.first() {
        Some(first) => {
            first.is_ascii_uppercase()
                && head
                    .iter()
                    .all(|byte| byte.is_ascii_graphic() || *byte >= 0x80 || matches!(*byte, b' ' | b'\r' | b'\n' | b'\t'))
        }
        None => true,
    }
}

/// What a plaintext request tells us: where it was going, and by what name.
struct PlainRequest {
    target: String,
    host: Option<String>,
}

/// Parse the request line and the `Host`, or `None` when this is not an HTTP request we answer.
///
/// Only the two things the redirect needs are read, and each is checked: a target must be an absolute
/// path (a request line cannot contain a fragment or a space), and a `Host` must be a plain host token
/// ([`plain_host`]) — so nothing a client sends can become a `Location` of its choosing.
fn plain_request(head: &[u8]) -> Option<PlainRequest> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let (Some(method), Some(target), Some(version)) = (request_line.next(), request_line.next(), request_line.next()) else {
        return None;
    };
    if method.is_empty() || !target.starts_with('/') || !version.starts_with("HTTP/") {
        return None;
    }
    let host = lines
        .take_while(|line| !line.is_empty())
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("host").then(|| value.trim().to_string())
        })
        .filter(|host| plain_host(host));
    Some(PlainRequest { target: target.to_string(), host })
}

/// Whether a `Host` header is a bare host (optionally with a port), and nothing else.
///
/// This is the whole guard on the reflected value: no scheme, no path, no credentials, no whitespace,
/// no control byte — so a crafted header cannot turn the redirect into a header injection or aim it
/// at another origin.
fn plain_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']' | '_'))
}

/// A host for a `Location`, with the server's port when the host did not name one.
///
/// An IPv6 literal is `[::1]` or `[::1]:port`, so the port test is on what follows the bracket.
fn with_port(host: &str, port: u16) -> String {
    let named_port = match host.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map(|(_, after)| after.starts_with(':')).unwrap_or(false),
        None => host.contains(':'),
    };
    if named_port {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

/// Bind a default address and serve a throwaway hub over a temporary database.
///
/// Keeps the lightweight standalone server working (used by tests that only
/// check the offline static bundle). The real app drives the sessions through a
/// [`SessionHub`] it owns, via [`serve`].
pub async fn run(config: harness_config::Config) -> Result<(), Box<dyn Error + Send + Sync>> {
    // The standalone server only serves the offline static bundle (tests check
    // it), so a throwaway database under the OS temp dir is all it needs.
    let db = Database::new(std::env::temp_dir().join("harness-standalone-db")).expect("temp db");
    serve(config, SessionHub::throwaway(db)).await
}
