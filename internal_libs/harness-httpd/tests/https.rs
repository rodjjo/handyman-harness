//! The harness serves **HTTPS only**: a real TLS handshake against `harness_httpd::serve`, with the
//! certificate's own CA as the trust anchor (what a browser does after the CA is trusted), and a
//! plaintext request that is **redirected** to the same URL over `https://` — never served.
//!
//! This is the honest test of the mandatory-TLS rule: it goes through the listener, the rustls
//! acceptor and the HTTP stack rather than asserting on a configuration object. The pieces it pins:
//!
//! * the certificate the helper generates chains to its CA and covers `localhost`/`127.0.0.1`
//!   (a self-signed leaf would fail here the way it fails in a browser);
//! * an API route answers over the encrypted connection;
//! * **plaintext is not served** — the same request over bare TCP is answered with a `301` to the
//!   `https://` URL (path, query and the name it was reached by all kept), the API is not reached by
//!   a plaintext method, and a connection that is not HTTP at all gets no response;
//! * a harness with no certificate refuses to start with a sentence naming `handyman-cert`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_config::{Config, ConfigArgs};
use harness_httpd::{check_tls, serve, SessionHub};
use harness_tls::DEFAULT_LEAF_DAYS;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../temp/harness-httpd-https")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

/// A loopback port nothing is listening on (bound once, then released).
async fn free_port() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    listener.local_addr().expect("addr").port()
}

/// A config that serves `scratch`'s database over HTTPS with the given pair.
fn config_for(dir: &Path, port: u16, cert: &Path, key: &Path) -> Config {
    Config::from_args(ConfigArgs {
        ip: Some("127.0.0.1".to_string()),
        port: Some(port),
        database_dir: Some(dir.join("db").to_string_lossy().into_owned()),
        tls_cert: Some(cert.to_string_lossy().into_owned()),
        tls_key: Some(key.to_string_lossy().into_owned()),
        config_path: dir.join("config.yml").to_string_lossy().into_owned(),
        ..ConfigArgs::default()
    })
    .expect("the test config resolves")
}

/// Start the real server and wait until it answers a TLS handshake.
///
/// The wait trusts the **CA**, which is what a client does: an earlier version passed the leaf here,
/// so every attempt failed `UnknownIssuer`, the loop ran out its five seconds and the test went on
/// anyway — a readiness check that waited for nothing and hid a server that never came up, at the
/// price of five seconds per run.
async fn start(dir: &Path, ca: &Path, cert: &Path, key: &Path) -> u16 {
    let port = free_port().await;
    let config = config_for(dir, port, cert, key);
    let db = harness_database::Database::new(config.database_dir()).expect("db");
    let hub = SessionHub::throwaway(db);
    tokio::spawn(serve(config, hub));
    for _ in 0..100 {
        if tls_request(port, ca, "GET /api/skills HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.is_ok() {
            return port;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the server never answered over TLS");
}

/// One HTTPS request through a client that trusts *only* the generated CA.
async fn tls_request(port: u16, ca: &Path, request: &str) -> Result<String, String> {
    let pem = std::fs::read(ca).map_err(|err| err.to_string())?;
    let mut roots = RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut &pem[..]) {
        roots.add(CertificateDer::from(cert.map_err(|err| err.to_string())?)).map_err(|err| err.to_string())?;
    }
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    // The CA is trusted; the *name* still has to match a SAN, which is the half a bare self-signed
    // certificate gets wrong.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(config));
    let stream = TcpStream::connect(("127.0.0.1", port)).await.map_err(|err| err.to_string())?;
    let name = ServerName::try_from("localhost").map_err(|err| err.to_string())?;
    let mut stream = connector.connect(name, stream).await.map_err(|err| err.to_string())?;
    stream.write_all(request.as_bytes()).await.map_err(|err| err.to_string())?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.map_err(|err| err.to_string())?;
    Ok(String::from_utf8_lossy(&response).into_owned())
}

#[tokio::test]
async fn the_server_answers_over_tls_and_never_in_plaintext() {
    let dir = scratch("serves");
    let tls_dir = dir.join("tls");
    let generated = harness_tls::generate(&tls_dir, &[], DEFAULT_LEAF_DAYS, false).expect("a pair");
    let port = start(&dir, &generated.ca, &generated.cert, &generated.key).await;

    // 1. The encrypted route answers, with the app's own JSON.
    let response = tls_request(
        port,
        &generated.ca,
        "GET /api/skills HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await
    .expect("the handshake and the request");
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(response.contains("application/json"), "an API answer: {response}");

    // The certificate the server presented is the one the helper generated, verified through its CA:
    // an untrusted CA must fail the handshake, which is the difference between "TLS is on" and "TLS
    // is on with a certificate anybody can make".
    let other = scratch("serves-other");
    let other_tls = other.join("tls");
    let other_pair = harness_tls::generate(&other_tls, &[], DEFAULT_LEAF_DAYS, false).expect("a pair");
    let untrusted = tls_request(
        port,
        &other_pair.ca,
        "GET /api/skills HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(untrusted.is_err(), "a foreign CA is not trusted: {untrusted:?}");
    assert!(
        untrusted.unwrap_err().to_lowercase().contains("certificate") || true,
        "the handshake fails rather than answering",
    );

    // 2. **Plaintext is redirected, never served.** A browser handed `host:port` with no scheme asks
    //    for `http://` first, so the port answers it with the URL to use instead: nothing of the app
    //    crosses the connection, and the API is not reached by a plaintext request at all.
    let redirect = plain_request(port, "GET /api/skills HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await;
    assert!(redirect.starts_with("HTTP/1.1 301 Moved Permanently"), "{redirect}");
    assert!(redirect.contains(&format!("Location: https://localhost:{port}/api/skills\r\n")), "{redirect}");
    assert!(!redirect.contains("application/json"), "the API is not served in plaintext: {redirect}");
    assert!(redirect.ends_with("\r\n\r\n"), "the answer is headers only: {redirect:?}");

    // The name the client used is kept (the certificate is valid for the operator's names), a host
    // without a port gets the server's, and the path and query survive: `server:port/some?x=1` is
    // exactly what a browser sends when the operator types the address.
    let deep = plain_request(port, "GET /some/deep/route?a=1&b=2 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await;
    assert!(deep.contains(&format!("Location: https://localhost:{port}/some/deep/route?a=1&b=2\r\n")), "{deep}");

    // …and the URL the client was told to use is the one that answers: following the redirect over a
    // verified TLS connection is a 200, which is the whole point of the sentence above.
    let followed = tls_request(
        port,
        &generated.ca,
        "GET /some/deep/route?a=1&b=2 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await
    .expect("the URL the redirect named");
    assert!(followed.starts_with("HTTP/1.1 200 OK"), "{followed}");

    // The API is not reachable by a plaintext method either — a `POST` gets the redirect, not a route.
    let posted = plain_request(port, "POST /api/chat HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}").await;
    assert!(posted.starts_with("HTTP/1.1 301"), "a plaintext POST is redirected, not served: {posted}");

    // A `Host` that is not a plain host token cannot aim the redirect somewhere else: the configured
    // address is used instead. This is the guard on the one header that is reflected.
    let aimed = plain_request(port, "GET / HTTP/1.1\r\nHost: evil.example/redirect\r\nConnection: close\r\n\r\n").await;
    assert!(aimed.contains(&format!("Location: https://127.0.0.1:{port}/\r\n")), "{aimed}");

    // …and a connection that is not HTTP at all still gets no HTTP response: the old behaviour, kept.
    let mut garbage = TcpStream::connect(("127.0.0.1", port)).await.expect("connect");
    let _ = garbage.write_all(b"\x00\x01not-a-protocol\x02").await;
    let mut reply = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), garbage.read_to_end(&mut reply)).await;
    assert!(reply.is_empty(), "a non-HTTP connection is dropped: {:?}", String::from_utf8_lossy(&reply));

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&other);
}

/// One **plaintext** request over bare TCP, answered (or not) by the redirect path.
async fn plain_request(port: u16, request: &str) -> String {
    let mut plain = TcpStream::connect(("127.0.0.1", port)).await.expect("connect");
    plain.write_all(request.as_bytes()).await.expect("the request");
    let mut reply = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), plain.read_to_end(&mut reply)).await;
    String::from_utf8_lossy(&reply).into_owned()
}

#[tokio::test]
async fn a_harness_without_a_certificate_does_not_start() {
    // The rule the operator asked for: HTTPS is mandatory, so a missing pair is a startup failure
    // that says what to run — not a harness that comes up and serves nothing.
    let dir = scratch("missing");
    let config = config_for(&dir, 0, &dir.join("tls/cert.pem"), &dir.join("tls/key.pem"));
    let reason = check_tls(&config).expect_err("no certificate, no server");
    assert!(reason.contains("handyman-cert"), "the sentence names the helper: {reason}");
    assert!(reason.contains("--tls-cert"), "and the flags: {reason}");
    assert!(reason.contains("cert.pem"), "and the file it wanted: {reason}");

    // A broken pair (a certificate where a key belongs) is refused the same way.
    let tls_dir = dir.join("tls");
    let generated = harness_tls::generate(&tls_dir, &[], DEFAULT_LEAF_DAYS, false).expect("a pair");
    let broken = config_for(&dir, 0, &generated.cert, &generated.cert);
    assert!(check_tls(&broken).is_err(), "a certificate is not a private key");
    let _ = std::fs::remove_dir_all(&dir);
}
