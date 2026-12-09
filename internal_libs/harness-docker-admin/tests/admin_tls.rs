//! The **admin port**, served for real over mutual TLS (specs/feature-sandboxed-containers.md §6.1).
//!
//! Three connections, and the two refusals are the point:
//!
//! * the operator's client certificate, signed by the deployment's CA: `/_ping` answers `OK`;
//! * **no certificate at all**: the handshake never completes, so no request is ever parsed;
//! * a certificate from **another** CA: the same, which is what makes the CA the whole authorization
//!   rather than a header or a password anyone could copy.
//!
//! Nothing here is stubbed: real certificates are minted by `harness-tls`, a real listener runs, and the
//! clients are real TLS clients.

#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_docker_admin::api::{router, Admin, Workspaces};
use harness_docker_admin::policy::{Surface, WorkspaceView};
use harness_docker_admin::serve::serve_admin;
use harness_docker_containers::{ContainerManager, ContainerSpec, Exit, Runtime, Spawned, WorkspaceRef};
use harness_docker_images::{AllowList, ImageStore};
use rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;

/// Nothing runs: this test is about the door, not about what is behind it.
struct NoRuntime;

impl Runtime for NoRuntime {
    fn exec_stream(
        &self,
        _spec: &ContainerSpec,
        _pid: u32,
        _command: &[String],
        _tty: bool,
        _env: &[String],
    ) -> Result<harness_docker_containers::ExecProcess, String> {
        Err("no command runs in this test".to_string())
    }

    fn exec(
        &self,
        _spec: &ContainerSpec,
        _pid: u32,
        _command: &[String],
        _env: &[String],
    ) -> Result<harness_docker_containers::ExecOutput, String> {
        Err("no command runs in this test".to_string())
    }

    fn create(&self, _spec: &ContainerSpec) -> Result<(), String> {
        Ok(())
    }
    fn spawn(&self, _spec: &ContainerSpec) -> Result<Spawned, String> {
        Err("no container runs in this test".to_string())
    }
    fn signal(&self, _spec: &ContainerSpec, _pid: u32, _signal: i32) -> Result<(), String> {
        Ok(())
    }
    fn wait(&self, _spec: &ContainerSpec, _pid: u32, _timeout: Option<Duration>) -> Result<Option<Exit>, String> {
        Ok(None)
    }
    fn destroy(&self, _spec: &ContainerSpec) -> Result<(), String> {
        Ok(())
    }
}

struct OneWorkspace(WorkspaceView);

impl Workspaces for OneWorkspace {
    fn find(&self, id_or_name: &str) -> Option<WorkspaceView> {
        (id_or_name == self.0.reference.id || id_or_name == "dev").then(|| self.0.clone())
    }

    fn all(&self) -> Vec<WorkspaceView> {
        vec![self.0.clone()]
    }
}

/// The same deployment, but keeping the **reserved admin workspace** (`specs/feature-sandboxed-containers.md`
/// §6.1): a request that names none gets this one instead of the sentence that asks for the header.
struct WithReservedWorkspace(WorkspaceView);

impl Workspaces for WithReservedWorkspace {
    fn find(&self, id_or_name: &str) -> Option<WorkspaceView> {
        (id_or_name == self.0.reference.id || id_or_name == "dev" || id_or_name == "harness-admin")
            .then(|| self.0.clone())
    }

    fn all(&self) -> Vec<WorkspaceView> {
        vec![self.0.clone()]
    }

    fn admin_default(&self) -> Option<WorkspaceView> {
        Some(self.0.clone())
    }
}

fn scratch(tag: &str) -> PathBuf {
    harness_docker_testkit::tidy("harness-docker-admin-tls-");
    let dir = std::env::temp_dir().join(format!("harness-docker-admin-tls-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

/// The port, listening with a server certificate and requiring a client one from the `ca` we minted.
async fn an_admin_port(tag: &str) -> (u16, PathBuf, PathBuf, PathBuf) {
    an_admin_port_that(tag, false).await
}

/// The same, optionally with the deployment's **reserved admin workspace**: a client that sends no
/// reserved admin workspace, which is what the operator's port always acts in.
async fn an_admin_port_that(tag: &str, reserved: bool) -> (u16, PathBuf, PathBuf, PathBuf) {
    let root = scratch(tag);
    let tls_dir = root.join("tls");
    let generated = harness_tls::generate(&tls_dir, &[], harness_tls::DEFAULT_LEAF_DAYS, false).expect("the CA and server pair");
    let client = harness_tls::generate_client(&tls_dir, "operator", 30, false).expect("a client certificate");
    let config = harness_tls::server_config_requiring_client(&generated.cert, &generated.key, &generated.ca)
        .expect("a mutual-TLS configuration");

    let store = ImageStore::new(root.join("container-images"));
    let manager = Arc::new(ContainerManager::new(root.join("runtime/containers"), store, Arc::new(NoRuntime)));
    let view = WorkspaceView {
        reference: WorkspaceRef { id: "ws-1".to_string(), root: root.join("workspace") },
        enabled: true,
        image_admin: false,
        allow: AllowList::new(),
    };
    let admin = Arc::new(Admin::new(
        manager,
        if reserved {
            Arc::new(WithReservedWorkspace(view)) as Arc<dyn Workspaces>
        } else {
            Arc::new(OneWorkspace(view)) as Arc<dyn Workspaces>
        },
        Surface::Admin,
        None,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let port = listener.local_addr().expect("an address").port();
    let app = router(admin);
    tokio::spawn(async move {
        let _ = serve_admin(listener, Arc::new(config), app).await;
    });
    (port, client.cert.clone(), client.key.clone(), generated.ca.clone())
}

/// A TLS client with `client_cert`/`client_key`, trusting `ca` — or refusing to present anything when
/// the caller passes none.
fn a_client(ca: &std::path::Path, client: Option<(&std::path::Path, &std::path::Path)>) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    let file = std::fs::File::open(ca).expect("the CA");
    for certificate in rustls_pemfile::certs(&mut std::io::BufReader::new(file)) {
        roots.add(certificate.expect("a PEM certificate")).expect("a usable CA");
    }
    let builder = rustls::ClientConfig::builder().with_root_certificates(roots);
    let config = match client {
        Some((cert, key)) => {
            let certs: Vec<_> = rustls_pemfile::certs(&mut std::io::BufReader::new(std::fs::File::open(cert).expect("the client certificate")))
                .collect::<Result<Vec<_>, _>>()
                .expect("PEM certificates");
            let key = rustls_pemfile::private_key(&mut std::io::BufReader::new(std::fs::File::open(key).expect("the client key")))
                .expect("a PEM key")
                .expect("a private key");
            builder.with_client_auth_cert(certs, key).expect("a matching pair")
        }
        None => builder.with_no_client_auth(),
    };
    Arc::new(config)
}

/// One `GET /_ping` through a TLS connection, answering what the server said — or why there was no
/// answer at all (which is the refusal for a client the CA does not know).
async fn ping(port: u16, config: Arc<rustls::ClientConfig>) -> Result<(u16, String), String> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let stream = tokio::net::TcpStream::connect(("localhost", port)).await.map_err(|err| err.to_string())?;
    let connector = TlsConnector::from(config);
    let name = ServerName::try_from("localhost").expect("a server name");
    let mut stream = connector.connect(name, stream).await.map_err(|err| err.to_string())?;
    stream
        // **No header**: the operator's port always acts in its reserved workspace, which is the whole
        // point of that workspace existing. The header is refused by name (the test above).
        .write_all(b"GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .map_err(|err| err.to_string())?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.map_err(|err| err.to_string())?;
    let text = String::from_utf8_lossy(&response).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Ok((status, text))
}

#[tokio::test]
async fn the_admin_port_answers_the_operator_and_nobody_else() {
    // With its reserved workspace, which is what a real deployment creates at start-up: the operator's port
    // without one has nothing to act in and refuses (the test above pins that sentence).
    let (port, client_cert, client_key, ca) = an_admin_port_that("mutual", true).await;

    // 1. The operator's client certificate: the request reaches the router.
    let with_certificate = a_client(&ca, Some((&client_cert, &client_key)));
    let (status, text) = ping(port, with_certificate).await.expect("the operator is answered");
    assert_eq!(status, 200, "{text}");
    assert!(text.ends_with("OK"), "{text}");

    // 2. No certificate at all: the **handshake** fails, so no request is ever parsed. This is what
    //    makes "full access on a port" safe — there is nothing to guess.
    let without = a_client(&ca, None);
    let refused = ping(port, without).await.expect_err("a client with no certificate is refused");
    assert!(!refused.is_empty(), "{refused}");

    // 3. A certificate from **another** CA: the same refusal. A second deployment's operator is not this
    //    deployment's operator, however valid their own certificate is.
    let other_dir = scratch("other-ca").join("tls");
    let _other = harness_tls::generate(&other_dir, &[], harness_tls::DEFAULT_LEAF_DAYS, false).expect("another CA");
    let other_client = harness_tls::generate_client(&other_dir, "intruder", 30, false).expect("their client certificate");
    let stranger = a_client(&ca, Some((&other_client.cert, &other_client.key)));
    assert!(
        ping(port, stranger).await.is_err(),
        "a client certificate from another CA must not be accepted"
    );

    // 4. And with the operator's certificate, the API is really there: the router answered a verb, not a
    //    greeting. (`/version` needs the same header, and is answered as JSON.)
    let config = a_client(&ca, Some((&client_cert, &client_key)));
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let stream = tokio::net::TcpStream::connect(("localhost", port)).await.expect("a connection");
    let mut stream = TlsConnector::from(config)
        .connect(ServerName::try_from("localhost").expect("a name"), stream)
        .await
        .expect("the handshake");
    stream
        .write_all(b"GET /version HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("the write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("the read");
    let text = String::from_utf8_lossy(&response);
    assert!(text.contains("\"ApiVersion\""), "the Docker API answered: {text}");
}

#[tokio::test]
async fn a_deployment_without_a_reserved_workspace_refuses_instead_of_guessing() {
    // `OneWorkspace` has no reserved admin workspace, so the operator's port has nothing to act in: the
    // refusal says that rather than inventing one (requirement 11). Nothing a *client* sends can fix it.
    let (port, client_cert, client_key, ca) = an_admin_port("no-reserved").await;
    let text = an_admin_request(port, &ca, &client_cert, &client_key, None).await;
    assert!(text.starts_with("HTTP/1.1 400"), "{text}");
    assert!(text.contains("no reserved admin workspace"), "{text}");
    assert!(text.contains("{\"message\""), "the refusal is the shape the client prints: {text}");
}

#[tokio::test]
async fn the_admin_port_always_acts_in_its_reserved_workspace_and_refuses_the_header() {
    let (port, client_cert, client_key, ca) = an_admin_port_that("reserved", true).await;

    // No header at all: the reserved admin workspace is the answer, which is what lets an operator's
    // `docker` drive the admin port with nothing but the context line.
    let text = an_admin_request(port, &ca, &client_cert, &client_key, None).await;
    assert!(text.starts_with("HTTP/1.1 200"), "a header-less admin request is answered: {text}");
    assert!(text.contains("[]"), "the container list came back: {text}");

    // The `x-harness-workspace` header is **refused by name**, whatever it names: it cannot work where it
    // matters (buildx's own client never forwards a custom header), and a client that names a workspace
    // and silently gets another one is worse than a sentence. A workspace is reached through its socket.
    for wanted in ["dev", "nope"] {
        let text = an_admin_request(port, &ca, &client_cert, &client_key, Some(wanted)).await;
        assert!(text.starts_with("HTTP/1.1 400"), "{wanted}: {text}");
        assert!(text.contains("not read any more"), "{wanted}: {text}");
        assert!(text.contains(wanted), "the refusal names what was sent: {wanted}: {text}");
        assert!(text.contains("container socket"), "and the way that works: {wanted}: {text}");
    }
}

#[tokio::test]
async fn the_operator_ports_ping_is_answered_whichever_header_is_sent() {
    // Measured against a real client: `/_ping` is how a `docker` client learns which API version this
    // harness serves, and a refusal here does not print the refusal — it makes the client fall back to
    // **its own** (newer) version and report *"the harness does not implement GET /v1.54/containers/json"*
    // instead. So the operator's port answers the negotiation itself (the workspace does not matter for
    // it) and the refusal lands on the first route that really needs one. A **workspace socket** still
    // judges its own ping, because a workspace whose `containers` switch is off is refused everything.
    let (port, client_cert, client_key, ca) = an_admin_port_that("ping-header", true).await;

    for wanted in [None, Some("dev")] {
        let text =
            an_admin_request_to(port, &ca, &client_cert, &client_key, "/_ping", wanted).await;
        assert!(text.starts_with("HTTP/1.1 200"), "{wanted:?}: {text}");
        assert!(text.ends_with("OK"), "{wanted:?}: {text}");
        // `hyper` lowercases header names on the wire, which is what a client reads either way.
        assert!(text.to_lowercase().contains("api-version"), "the client can negotiate: {wanted:?}: {text}");
    }

    // And the versioned route the client goes to next is where the sentence lands.
    let text =
        an_admin_request_to(port, &ca, &client_cert, &client_key, "/v1.43/containers/json", Some("dev"))
            .await;
    assert!(text.starts_with("HTTP/1.1 400"), "{text}");
    assert!(text.contains("not read any more"), "{text}");
}

/// One `GET /containers/json` on the admin port, with an optional workspace header.
async fn an_admin_request(
    port: u16,
    ca: &Path,
    client_cert: &Path,
    client_key: &Path,
    workspace: Option<&str>,
) -> String {
    an_admin_request_to(port, ca, client_cert, client_key, "/containers/json", workspace).await
}

/// One `GET` of any path on the admin port, with an optional workspace header.
async fn an_admin_request_to(
    port: u16,
    ca: &Path,
    client_cert: &Path,
    client_key: &Path,
    path: &str,
    workspace: Option<&str>,
) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let config = a_client(ca, Some((client_cert, client_key)));
    let stream = tokio::net::TcpStream::connect(("localhost", port)).await.expect("a connection");
    let mut stream = TlsConnector::from(config)
        .connect(ServerName::try_from("localhost").expect("a name"), stream)
        .await
        .expect("the handshake");
    let header = match workspace {
        Some(name) => format!("x-harness-workspace: {name}\r\n"),
        None => String::new(),
    };
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{header}Connection: close\r\n\r\n").as_bytes())
        .await
        .expect("the write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("the read");
    String::from_utf8_lossy(&response).into_owned()
}
