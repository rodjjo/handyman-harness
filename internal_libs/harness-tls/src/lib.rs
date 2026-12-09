//! TLS for the harness's own server: the certificate helper, and loading the pair the server serves.
//!
//! The harness **only** speaks HTTPS (`harness-httpd` binds a TLS listener, a plaintext request is
//! answered with a redirect to the same URL over `https://`, and nothing is served in plaintext), so
//! it needs a certificate and a private key before it can start. This crate owns
//! both halves of that:
//!
//! * [`generate`] — the certificate helper's engine: a small local **CA** plus a **server
//!   certificate** the CA signs, with subject-alternative names for `127.0.0.1`, `localhost` and
//!   `::1`. The CA is what an operator trusts once (`ca.pem`), which is why the browser then accepts
//!   the server without a warning; trusting a bare self-signed leaf is the thing that does *not*
//!   work reliably across browsers, so the helper does the slightly bigger thing properly.
//! * [`server_config`] — parse `cert.pem` + `key.pem` and build the rustls configuration the server
//!   presents. A missing, unreadable, mismatched or expired pair is refused with a sentence an
//!   operator can act on ([`missing_help`], [`mismatch_help`]).
//!
//! Nothing here is a secret store: the key is a plain PEM file the operator owns, written `0600`, and
//! the only thing that ever reads it is the server process.

use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};

/// The server certificate the harness serves, inside the certificate directory.
pub const DEFAULT_CERT_FILE: &str = "cert.pem";
/// The server certificate's private key.
pub const DEFAULT_KEY_FILE: &str = "key.pem";
/// The local CA that signed the server certificate — the file an operator trusts.
pub const DEFAULT_CA_FILE: &str = "ca.pem";
/// The CA's private key. Only the helper needs it (to sign a new server certificate later).
pub const DEFAULT_CA_KEY_FILE: &str = "ca-key.pem";

/// The names a generated certificate is valid for, unless the operator names others.
pub const DEFAULT_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// How long a generated server certificate is valid. 825 days is the longest a browser accepts for a
/// server certificate it did not see a CA for (Apple's rule, the strictest of the major ones), so it
/// is the sane maximum for a leaf.
pub const DEFAULT_LEAF_DAYS: u32 = 825;
/// How long the local CA is valid. Long, because re-trusting a CA is the manual step.
pub const DEFAULT_CA_DAYS: u32 = 3650;

/// The client certificate an operator presents to the **admin** surface (`client.pem`).
pub const DEFAULT_CLIENT_CERT_FILE: &str = "client.pem";
/// Its private key (`client-key.pem`).
pub const DEFAULT_CLIENT_KEY_FILE: &str = "client-key.pem";

/// How many days a **client** certificate lives, when the caller does not say. A year: long enough that
/// an operator's `docker` context keeps working, short enough that a certificate on a laptop that moved
/// on expires rather than never.
pub const DEFAULT_CLIENT_DAYS: u32 = 365;

/// What [`generate`] wrote, for the helper to report.
#[derive(Debug, Clone)]
pub struct Generated {
    /// The server certificate (`cert.pem`).
    pub cert: PathBuf,
    /// The server's private key (`key.pem`).
    pub key: PathBuf,
    /// The CA that signed it (`ca.pem`) — the file to trust.
    pub ca: PathBuf,
    /// The CA's private key (`ca-key.pem`).
    pub ca_key: PathBuf,
    /// The names the certificate is valid for.
    pub hosts: Vec<String>,
    /// The SHA-256 fingerprint of the server certificate, `AA:BB:…`.
    pub fingerprint: String,
    /// The last day the server certificate is valid (`YYYY-MM-DD`).
    pub not_after: String,
}

/// A client certificate an operator's `docker` context presents, signed by the deployment's own CA.
#[derive(Debug, Clone)]
pub struct ClientCertificate {
    /// The certificate (`client.pem`).
    pub cert: PathBuf,
    /// Its private key (`client-key.pem`), `0600`.
    pub key: PathBuf,
    /// The CA it was signed by, which the admin surface checks it against.
    pub ca: PathBuf,
    /// The name it was minted for.
    pub name: String,
    /// Its SHA-256 fingerprint, `AA:BB:…` — what the front end shows so an operator can match the
    /// certificate they hold to the one the harness minted.
    pub fingerprint: String,
    /// The last day it is valid (`YYYY-MM-DD`).
    pub not_after: String,
}

/// A client certificate **exported** for an operator: the pair, and the CA it is checked against.
#[derive(Debug, Clone)]
pub struct ClientExport {
    /// The client certificate and key (`client.pem`, `client-key.pem`).
    pub client: ClientCertificate,
    /// The CA a `docker` client is told to trust: `<out_dir>/ca.pem` when this call copied it there, the
    /// deployment's own `ca_dir/ca.pem` when the pair was minted beside it.
    pub ca: PathBuf,
    /// Whether this call copied the CA into `out_dir`. `false` for an in-place mint, where the CA is
    /// already the same file.
    pub copied: bool,
}

/// Mint a **client** certificate for `name` from the CA already in `dir`.
///
/// The admin surface is mutual TLS: full container control must not be reachable by anything that
/// cannot present a certificate this CA signed, and the certificate *is* the authorization — nothing
/// has to be stored or compared to check it. A client certificate is a leaf like the server's with one
/// difference that matters: its extended key usage is `clientAuth`, so a copy of the server's own
/// certificate cannot be used to impersonate an operator (and vice versa).
///
/// Refuses when the CA is missing rather than minting a second one: two CAs is two things to trust.
pub fn generate_client(dir: &Path, name: &str, days: u32, force: bool) -> Result<ClientCertificate, String> {
    generate_client_into(dir, dir, name, days, force)
}

/// [`generate_client`], with the CA it signs from and the directory it writes to named separately.
///
/// The deployment mints the admin port's client pair into `<db>/docker-admin` while the CA stays where
/// the server's own pair is (`<db>/tls`, or wherever `--tls-cert` points): one authority, two places it
/// is used, and no copy of the CA's **private** key — which only signing needs — left in the directory
/// an operator hands to a `docker` client.
pub fn generate_client_into(
    ca_dir: &Path,
    out_dir: &Path,
    name: &str,
    days: u32,
    force: bool,
) -> Result<ClientCertificate, String> {
    let ca_path = ca_dir.join(DEFAULT_CA_FILE);
    let ca_key_path = ca_dir.join(DEFAULT_CA_KEY_FILE);
    let cert_path = out_dir.join(DEFAULT_CLIENT_CERT_FILE);
    let key_path = out_dir.join(DEFAULT_CLIENT_KEY_FILE);
    if !force && (cert_path.exists() || key_path.exists()) {
        return Err(format!(
            "{} already exists: pass --force to replace this client certificate",
            if cert_path.exists() { cert_path.display().to_string() } else { key_path.display().to_string() }
        ));
    }
    if !ca_path.exists() || !ca_key_path.exists() {
        return Err(format!(
            "no certificate authority in {} ({} is missing): generate the server's pair first — the admin surface trusts \
             exactly one CA, and minting a second would be a second thing to trust",
            ca_dir.display(),
            ca_path.display()
        ));
    }
    fs::create_dir_all(out_dir).map_err(|err| format!("cannot create {}: {err}", out_dir.display()))?;
    let ca_pem = fs::read_to_string(&ca_path).map_err(|err| format!("cannot read {}: {err}", ca_path.display()))?;
    let ca_key_pem =
        fs::read_to_string(&ca_key_path).map_err(|err| format!("cannot read {}: {err}", ca_key_path.display()))?;
    let mut ca_params = CertificateParams::from_ca_cert_pem(&ca_pem)
        .map_err(|err| format!("{} is not a usable CA certificate: {err}", ca_path.display()))?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key = KeyPair::from_pem(&ca_key_pem).map_err(|err| format!("{} is not a usable CA key: {err}", ca_key_path.display()))?;
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|err| format!("cannot load the CA certificate: {err}"))?;

    let now = time::OffsetDateTime::now_utc();
    let mut params = CertificateParams::new(Vec::<String>::new())
        .map_err(|err| format!("cannot build the client certificate's parameters: {err}"))?;
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    // The one difference from the server's leaf, and it is the point: this certificate is for a client.
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    params.use_authority_key_identifier_extension = true;
    params.not_before = now - time::Duration::hours(1);
    params.not_after = now + time::Duration::days(i64::from(days.max(1)));
    let key = KeyPair::generate().map_err(|err| format!("cannot generate the client key: {err}"))?;
    let cert = params
        .signed_by(&key, &ca_cert, &ca_key)
        .map_err(|err| format!("cannot sign the client certificate: {err}"))?;

    write(&cert_path, cert.pem().as_bytes(), 0o600)?;
    write(&key_path, key.serialize_pem().as_bytes(), 0o600)?;
    let fingerprint = digest_of(&cert_path)?;
    let not_after = (now + time::Duration::days(i64::from(days.max(1)))).date().to_string();
    harness_log::info(
        "harness-tls",
        format!("minted a client certificate for '{name}' in {}", out_dir.display()),
    );
    Ok(ClientCertificate {
        cert: cert_path,
        key: key_path,
        ca: ca_path,
        name: name.to_string(),
        fingerprint,
        not_after,
    })
}

/// Mint a client certificate **into a directory of its own**: [`generate_client_into`], plus the
/// deployment's **public** CA beside it.
///
/// This is what makes the pair portable. A `docker` client verifies the admin port against the CA that
/// signed the *server's* certificate, so a bundle without it cannot connect at all — and the CA's
/// **private** key, the one file whose loss would let anyone mint client certificates of their own,
/// stays where it was. A directory that already holds a `ca.pem` is refused without `force` rather than
/// mixed with a new pair: a stale CA beside a fresh certificate is a handshake that fails for a reason
/// nobody would guess.
pub fn export_client(ca_dir: &Path, out_dir: &Path, name: &str, days: u32, force: bool) -> Result<ClientExport, String> {
    // Minting where the CA already is (the helper's default) needs no copy: same file, same place.
    if is_same_directory(ca_dir, out_dir) {
        let client = generate_client_into(ca_dir, out_dir, name, days, force)?;
        return Ok(ClientExport {
            ca: client.ca.clone(),
            client,
            copied: false,
        });
    }
    let ca_copy = out_dir.join(DEFAULT_CA_FILE);
    if !force && ca_copy.exists() {
        return Err(format!(
            "{} already exists: pass --force to replace this client certificate",
            ca_copy.display()
        ));
    }
    let client = generate_client_into(ca_dir, out_dir, name, days, force)?;
    let pem = fs::read(&client.ca).map_err(|err| format!("cannot read {}: {err}", client.ca.display()))?;
    write(&ca_copy, &pem, 0o644)?;
    Ok(ClientExport {
        ca: ca_copy,
        client,
        copied: true,
    })
}

/// Whether two paths name the same directory. [`fs::canonicalize`] where both exist (so
/// `temp/harness-db/tls` and an absolute spelling of it are one directory), the paths themselves when
/// one does not — a directory that is not there cannot be the one holding the CA.
fn is_same_directory(one: &Path, other: &Path) -> bool {
    match (fs::canonicalize(one), fs::canonicalize(other)) {
        (Ok(one), Ok(other)) => one == other,
        _ => one == other,
    }
}

/// Generate a CA and a server certificate into `dir`.
///
/// `hosts` become the certificate's subject-alternative names: an entry that parses as an IP address
/// becomes an `iPAddress` SAN, anything else a `dNSName`. Nothing is overwritten unless `force` is
/// set: a private key that is already on disk is the operator's, and silently replacing it turns a
/// working browser trust into a broken one.
pub fn generate(dir: &Path, hosts: &[String], leaf_days: u32, force: bool) -> Result<Generated, String> {
    let hosts: Vec<String> = if hosts.is_empty() {
        DEFAULT_HOSTS.iter().map(|host| (*host).to_string()).collect()
    } else {
        hosts.to_vec()
    };
    let cert_path = dir.join(DEFAULT_CERT_FILE);
    let key_path = dir.join(DEFAULT_KEY_FILE);
    let ca_path = dir.join(DEFAULT_CA_FILE);
    let ca_key_path = dir.join(DEFAULT_CA_KEY_FILE);
    if !force {
        for existing in [&cert_path, &key_path, &ca_path, &ca_key_path] {
            if existing.exists() {
                return Err(format!(
                    "{} already exists: pass --force to replace this certificate (the old files are \
                     not backed up, and a browser that already trusts the old CA would have to trust \
                     the new one too)",
                    existing.display(),
                ));
            }
        }
    }
    fs::create_dir_all(dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    restrict(dir, 0o700)?;

    let now = time::OffsetDateTime::now_utc();

    // The CA: a certificate that may sign others, and nothing else (no server use of its own).
    let mut ca_params = CertificateParams::new(Vec::<String>::new())
        .map_err(|err| format!("cannot build the CA's parameters: {err}"))?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "handyman-harness local CA");
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    ca_params.not_before = now - time::Duration::hours(1);
    ca_params.not_after = now + time::Duration::days(i64::from(DEFAULT_CA_DAYS));
    let ca_key = KeyPair::generate().map_err(|err| format!("cannot generate the CA key: {err}"))?;
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|err| format!("cannot sign the CA certificate: {err}"))?;

    write(&ca_path, ca_cert.pem().as_bytes(), 0o644)?;
    write(&ca_key_path, ca_key.serialize_pem().as_bytes(), 0o600)?;

    write_server_leaf(now, dir, hosts, leaf_days, &ca_cert, &ca_key)
}

/// Write the **server's leaf** (`cert.pem`/`key.pem`) for `hosts`, signed by a CA that already exists.
fn write_server_leaf(
    now: time::OffsetDateTime,
    dir: &Path,
    hosts: Vec<String>,
    leaf_days: u32,
    ca_cert: &Certificate,
    ca_key: &KeyPair,
) -> Result<Generated, String> {
    let cert_path = dir.join(DEFAULT_CERT_FILE);
    let key_path = dir.join(DEFAULT_KEY_FILE);
    // The server certificate: signed by the CA, valid for the hosts, and usable only as a server.
    let mut params = CertificateParams::new(hosts.clone())
        .map_err(|err| format!("cannot build the certificate's parameters: {err}"))?;
    params
        .distinguished_name
        .push(DnType::CommonName, hosts.first().cloned().unwrap_or_else(|| "handyman-harness".to_string()));
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    params.not_before = now - time::Duration::hours(1);
    params.not_after = now + time::Duration::days(i64::from(leaf_days.max(1)));
    let key = KeyPair::generate().map_err(|err| format!("cannot generate the server key: {err}"))?;
    let cert = params
        .signed_by(&key, ca_cert, ca_key)
        .map_err(|err| format!("cannot sign the server certificate: {err}"))?;

    write(&cert_path, cert.pem().as_bytes(), 0o644)?;
    write(&key_path, key.serialize_pem().as_bytes(), 0o600)?;

    let fingerprint = digest_of(&cert_path)?;
    let not_after = (now + time::Duration::days(i64::from(leaf_days.max(1)))).date().to_string();
    Ok(Generated {
        cert: cert_path,
        key: key_path,
        ca: dir.join(DEFAULT_CA_FILE),
        ca_key: dir.join(DEFAULT_CA_KEY_FILE),
        hosts,
        fingerprint,
        not_after,
    })
}

/// Renew the server's certificate for `hosts` **from the CA that is already there**.
///
/// Adding a name a deployment answers to must not replace its CA: `ca.pem` is what every browser has
/// been told to trust and what the admin port's client certificates are signed by, so minting a new one
/// invalidates every one of them. (`--force` on [`generate`] does exactly that, which is right for a
/// first deployment and wrong for this.) This keeps `ca.pem`/`ca-key.pem` byte for byte and replaces
/// only the leaf, so a browser that trusted this deployment and an operator's `docker` context go on
/// working with the new name.
///
/// A CA that is not there is a refusal rather than an invitation to invent a second authority: use
/// [`generate`] for the first pair.
pub fn renew_server_certificate(dir: &Path, hosts: &[String], leaf_days: u32, force: bool) -> Result<Generated, String> {
    let ca_path = dir.join(DEFAULT_CA_FILE);
    let ca_key_path = dir.join(DEFAULT_CA_KEY_FILE);
    if !ca_path.exists() || !ca_key_path.exists() {
        return Err(format!(
            "no certificate authority in {} ({} is missing): mint the deployment's pair first — a server certificate is \
             signed by that CA, and a second authority would be a second thing to trust",
            dir.display(),
            if ca_path.exists() { ca_key_path.display().to_string() } else { ca_path.display().to_string() },
        ));
    }
    let cert_path = dir.join(DEFAULT_CERT_FILE);
    let key_path = dir.join(DEFAULT_KEY_FILE);
    if !force && (cert_path.exists() || key_path.exists()) {
        return Err(format!(
            "{} already exists: pass --force to replace the server certificate (the CA is kept)",
            if cert_path.exists() { cert_path.display().to_string() } else { key_path.display().to_string() },
        ));
    }
    let hosts: Vec<String> = if hosts.is_empty() {
        DEFAULT_HOSTS.iter().map(|host| (*host).to_string()).collect()
    } else {
        hosts.to_vec()
    };
    fs::create_dir_all(dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    restrict(dir, 0o700)?;
    let ca_pem = fs::read_to_string(&ca_path).map_err(|err| format!("cannot read {}: {err}", ca_path.display()))?;
    let ca_key_pem =
        fs::read_to_string(&ca_key_path).map_err(|err| format!("cannot read {}: {err}", ca_key_path.display()))?;
    let mut ca_params = CertificateParams::from_ca_cert_pem(&ca_pem)
        .map_err(|err| format!("{} is not a usable CA certificate: {err}", ca_path.display()))?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_key =
        KeyPair::from_pem(&ca_key_pem).map_err(|err| format!("{} is not a usable CA key: {err}", ca_key_path.display()))?;
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|err| format!("cannot load the CA certificate: {err}"))?;
    write_server_leaf(time::OffsetDateTime::now_utc(), dir, hosts, leaf_days, &ca_cert, &ca_key)
}

/// The rustls configuration the server presents: the certificate chain in `cert` and the key in
/// `key`, or a sentence saying which file is wrong and how to make one.
pub fn server_config(cert: &Path, key: &Path) -> Result<rustls::ServerConfig, String> {
    let where_ = format!("{} and {}", cert.display(), key.display());
    let (chain, key) = load_pair(cert, key)?;
    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|err| format!("{where_} are not a matching certificate/key pair: {err}"))?;
    // h2 first: a browser that speaks HTTP/2 gets it, and everything else falls back to HTTP/1.1
    // (which is also what the WebSocket upgrades need).
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

/// The server configuration the **admin** surface presents: the harness's own certificate, and a
/// **client certificate required** from anything that connects.
///
/// This is the whole authorization of the Docker admin port. Full container control is not something to
/// protect with a header or a password: a connection that cannot present a certificate signed by `ca`
/// never completes a handshake, so it never reaches the router, and there is no secret to store, rotate
/// or leak. The operator holds `client-key.pem`; the harness holds only the CA it is checked against.
pub fn server_config_requiring_client(cert: &Path, key: &Path, ca: &Path) -> Result<rustls::ServerConfig, String> {
    let where_ = format!("{} and {}", cert.display(), key.display());
    let (chain, key) = load_pair(cert, key)?;
    let verifier = client_verifier(ca)?;
    let mut config = rustls::ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)
        .map_err(|err| format!("{where_} are not a matching certificate/key pair: {err}"))?;
    // HTTP/1.1 only, and deliberately: the Docker client speaks HTTP/1.1 for everything it does,
    // including the hijacked streams that carry a container's stdio — the one protocol detail that
    // would be lost by preferring h2.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// A client-certificate verifier that trusts exactly one CA.
pub fn client_verifier(ca: &Path) -> Result<Arc<dyn rustls::server::danger::ClientCertVerifier>, String> {
    let file = fs::File::open(ca).map_err(|err| format!("cannot read the CA {}: {err}", ca.display()))?;
    let mut roots = rustls::RootCertStore::empty();
    let mut added = 0;
    for certificate in rustls_pemfile::certs(&mut BufReader::new(file)) {
        let certificate = certificate.map_err(|err| format!("{} is not a PEM certificate: {err}", ca.display()))?;
        roots
            .add(certificate)
            .map_err(|err| format!("{} is not a usable CA certificate: {err}", ca.display()))?;
        added += 1;
    }
    if added == 0 {
        return Err(format!(
            "{} holds no CA certificate: the admin surface checks every client against it, so it must hold the CA that \
             signed the operator's client certificate",
            ca.display()
        ));
    }
    rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
        .build()
        .map_err(|err| format!("the CA in {} cannot verify clients: {err}", ca.display()))
}

/// Load the PEM certificate chain and private key, without building a configuration.
pub fn load_pair(cert: &Path, key: &Path) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), String> {
    let cert_file = fs::File::open(cert).map_err(|err| missing_help(cert, key, &err.to_string()))?;
    let chain: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut BufReader::new(cert_file))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("{} is not a PEM certificate: {err}", cert.display()))?;
    if chain.is_empty() {
        return Err(format!(
            "{} holds no PEM certificate: it should start with \"-----BEGIN CERTIFICATE-----\"",
            cert.display(),
        ));
    }
    let key_file = fs::File::open(key).map_err(|err| missing_help(cert, key, &err.to_string()))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_file))
        .map_err(|err| format!("{} is not a PEM private key: {err}", key.display()))?
        .ok_or_else(|| {
            format!(
                "{} holds no PEM private key: it should start with \"-----BEGIN PRIVATE KEY-----\" \
                 (or \"-----BEGIN RSA PRIVATE KEY-----\")",
                key.display(),
            )
        })?;
    Ok((chain, key))
}

/// Whether the server could start with this pair (the startup check, before anything binds).
pub fn check(cert: &Path, key: &Path) -> Result<(), String> {
    server_config(cert, key).map(|_| ())
}

/// The sentence an operator gets when the certificate or key is not there.
pub fn missing_help(cert: &Path, key: &Path, why: &str) -> String {
    format!(
        "the HTTPS server needs a certificate and a key: {why} (certificate {}, key {}). \
         Generate a local pair with `handyman-cert` (it writes where this harness looks by default, \
         and prints the CA file to trust), or point --tls-cert/--tls-key (RDH_TLS_CERT/RDH_TLS_KEY) \
         at an existing PEM pair.",
        cert.display(),
        key.display(),
    )
}

/// The `AA:BB:…` SHA-256 fingerprint of a PEM certificate.
pub fn fingerprint(cert: &Path) -> Result<String, String> {
    digest_of(cert)
}

fn digest_of(cert: &Path) -> Result<String, String> {
    let pem = fs::read(cert).map_err(|err| format!("cannot read {}: {err}", cert.display()))?;
    let der = rustls_pemfile::certs(&mut BufReader::new(&pem[..]))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("{} is not a PEM certificate: {err}", cert.display()))?
        .into_iter()
        .next()
        .ok_or_else(|| format!("{} holds no PEM certificate", cert.display()))?;
    let digest = Sha256::digest(&der);
    Ok(digest
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":"))
}

/// Write a file, owner-only where the content is a secret.
fn write(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    fs::write(path, bytes).map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    restrict(path, mode)
}

/// Tighten a path's permissions (a private key must not be world-readable).
fn restrict(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|err| format!("cannot restrict {}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../temp/harness-tls")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn renewing_the_server_certificate_keeps_the_ca_that_signed_it() {
        // The deployment's first pair, and a client certificate minted from its CA — the operator's
        // `docker` context, in miniature.
        let dir = scratch("renew");
        let first = generate(&dir, &[], DEFAULT_LEAF_DAYS, false).expect("the first pair");
        let ca_before = fs::read(&first.ca).expect("the CA");
        let ca_key_before = fs::read(&first.ca_key).expect("the CA key");
        let client = generate_client(&dir, "operator", DEFAULT_CLIENT_DAYS, false).expect("a client certificate");

        // The deployment is given another name to answer to.
        let hosts = vec!["localhost".to_string(), "127.0.0.1".to_string(), "harness.local".to_string()];
        let renewed = renew_server_certificate(&dir, &hosts, DEFAULT_LEAF_DAYS, true).expect("the pair is renewed");

        // The CA is untouched — byte for byte — which is the whole point: a browser that trusted it and
        // the client certificate signed by it both go on working.
        assert_eq!(fs::read(&renewed.ca).unwrap(), ca_before, "the CA is not replaced");
        assert_eq!(fs::read(&renewed.ca_key).unwrap(), ca_key_before, "nor is its key");
        assert_eq!(renewed.hosts, hosts);
        // …and the leaf really is new, and the new name really is in it (read out of the PEM's DER,
        // which is where a browser reads the SANs from).
        assert_ne!(renewed.fingerprint, first.fingerprint, "the server certificate is a new one");
        let pem = fs::read(&renewed.cert).unwrap();
        let der = rustls_pemfile::certs(&mut BufReader::new(&pem[..]))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            der[0].windows(b"harness.local".len()).any(|window| window == b"harness.local"),
            "the added name is in the certificate"
        );
        // It still loads as a server configuration, and the client certificate still verifies against
        // the CA the deployment kept.
        server_config(&renewed.cert, &renewed.key).expect("the renewed pair loads");
        client_verifier(&renewed.ca).expect("the CA still verifies clients");

        // A directory with no CA refuses rather than inventing a second authority, and an existing leaf
        // is not replaced without `--force`.
        let empty = scratch("renew-without-a-ca");
        let refused = renew_server_certificate(&empty, &[], DEFAULT_LEAF_DAYS, true).unwrap_err();
        assert!(refused.contains("no certificate authority"), "{refused}");
        let refused = renew_server_certificate(&dir, &hosts, DEFAULT_LEAF_DAYS, false).unwrap_err();
        assert!(refused.contains("--force") && refused.contains("the CA is kept"), "{refused}");
        assert_eq!(fs::read(&dir.join(DEFAULT_CERT_FILE)).unwrap(), fs::read(&renewed.cert).unwrap());
    }

    #[test]
    fn a_generated_pair_loads_and_carries_the_names_a_browser_checks() {
        let dir = scratch("generate");
        let generated = generate(&dir, &[], DEFAULT_LEAF_DAYS, false).expect("the pair is generated");
        assert!(generated.cert.is_file() && generated.key.is_file(), "both files exist");
        assert!(generated.ca.is_file() && generated.ca_key.is_file(), "and the CA's");
        assert_eq!(generated.hosts, DEFAULT_HOSTS.to_vec());
        assert_eq!(generated.fingerprint.matches(':').count(), 31, "a SHA-256 fingerprint: {}", generated.fingerprint);

        // The pair is a pair: rustls builds a server configuration from it.
        let config = server_config(&generated.cert, &generated.key).expect("the pair loads");
        assert_eq!(config.alpn_protocols, vec![b"h2".to_vec(), b"http/1.1".to_vec()]);
        // …and the certificate really is the one the fingerprint names.
        assert_eq!(fingerprint(&generated.cert).unwrap(), generated.fingerprint);

        // The SANs are what makes `https://127.0.0.1:PORT` verify at all. Read them straight out of
        // the DER (a `dNSName` is the ASCII name; an `iPAddress` is the four raw octets) — the full
        // proof is the TLS handshake in `harness-httpd`'s `tests/https.rs`, which validates the chain
        // and the name the way a browser does.
        let pem = fs::read(&generated.cert).unwrap();
        let der = rustls_pemfile::certs(&mut BufReader::new(&pem[..]))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(der[0].windows("localhost".len()).any(|w| w == b"localhost"), "a dNSName SAN");
        assert!(
            der[0].windows(4).any(|w| w == [127, 0, 0, 1]),
            "an iPAddress SAN for 127.0.0.1",
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_keys_are_owner_only_and_the_certificates_are_not() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("modes");
        let generated = generate(&dir, &["127.0.0.1".to_string()], 30, false).expect("generated");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&generated.key), 0o600, "the server key is the operator's alone");
        assert_eq!(mode(&generated.ca_key), 0o600, "and so is the CA's");
        assert_eq!(mode(&generated.cert), 0o644, "the certificate is public");
        assert_eq!(mode(&generated.ca), 0o644);
        assert_eq!(mode(&dir), 0o700, "the directory holding them is closed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_existing_pair_is_never_replaced_without_force() {
        let dir = scratch("no-clobber");
        let first = generate(&dir, &[], 30, false).expect("generated");
        let before = fs::read(&first.key).unwrap();
        let refused = generate(&dir, &[], 30, false).expect_err("refused");
        assert!(refused.contains("already exists"), "{refused}");
        assert!(refused.contains("--force"), "the sentence says how to proceed: {refused}");
        assert_eq!(fs::read(&first.key).unwrap(), before, "the old key is untouched");

        // `--force` replaces it, and the new pair is a pair too.
        let second = generate(&dir, &[], 30, true).expect("replaced");
        assert_ne!(fs::read(&second.key).unwrap(), before);
        server_config(&second.cert, &second.key).expect("the replacement loads");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_wrong_pair_is_refused_with_a_sentence() {
        let dir = scratch("refusals");
        let missing = dir.join("nope.pem");
        let err = server_config(&missing, &missing).expect_err("nothing to load");
        assert!(err.contains("handyman-cert"), "the sentence names the helper: {err}");
        assert!(err.contains("--tls-cert"), "and the flags: {err}");

        let generated = generate(&dir, &[], 30, false).expect("generated");
        // A certificate is not a key, and the other way round.
        let wrong = server_config(&generated.cert, &generated.cert).expect_err("not a key");
        assert!(wrong.contains("private key"), "{wrong}");
        let wrong = server_config(&generated.key, &generated.key).expect_err("not a certificate");
        assert!(wrong.contains("certificate"), "{wrong}");

        // Two *different* pairs do not match: the handshake would fail, so loading does.
        let other = scratch("refusals-other");
        let other_pair = generate(&other, &[], 30, false).expect("generated");
        let mismatch = server_config(&generated.cert, &other_pair.key).expect_err("mismatched");
        assert!(mismatch.contains("matching"), "{mismatch}");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn a_client_certificate_is_minted_from_one_ca_into_another_directory() {
        // What the container admin port does (`specs/feature-sandboxed-containers.md` §6.1): the CA
        // stays where the server's pair is, and the client pair an operator hands to a `docker` client
        // is written elsewhere. The point of the split is the CA's **private** key: it signs, it never
        // travels, so it must not appear in the directory the client pair lands in.
        let ca_dir = scratch("client-split-ca");
        let out_dir = ca_dir.join("docker-admin");
        let generated = generate(&ca_dir, &[], 30, false).expect("the CA and server pair");

        let client = generate_client_into(&ca_dir, &out_dir, "docker-admin", 30, false).expect("a client pair");
        assert_eq!(client.cert, out_dir.join(DEFAULT_CLIENT_CERT_FILE));
        assert_eq!(client.key, out_dir.join(DEFAULT_CLIENT_KEY_FILE));
        assert_eq!(client.ca, generated.ca, "the client trusts the CA the server was signed by");
        assert!(client.cert.is_file() && client.key.is_file(), "the pair is on disk");
        assert!(
            !out_dir.join(DEFAULT_CA_KEY_FILE).exists(),
            "the CA's private key is not copied into the client's directory"
        );
        assert!(fingerprint(&client.cert).is_ok(), "the certificate reads back");

        // Force replaces it; without force the operator's file is kept, which is the safe direction
        // for a pair a client may already be using.
        let again = generate_client_into(&ca_dir, &out_dir, "docker-admin", 30, false).expect_err("not replaced");
        assert!(again.contains("already exists"), "{again}");
        generate_client_into(&ca_dir, &out_dir, "docker-admin", 30, true).expect("--force replaces it");

        // A directory with no CA is refused rather than minting a second authority — the same rule the
        // single-directory helper has always had.
        let no_ca = scratch("client-split-no-ca");
        let err = generate_client_into(&no_ca, &no_ca, "docker-admin", 30, false).expect_err("no CA");
        assert!(err.contains("no certificate authority"), "{err}");
        assert!(
            err.contains(&no_ca.join(DEFAULT_CA_FILE).display().to_string()),
            "the sentence names the file it looked for: {err}"
        );
        let _ = fs::remove_dir_all(&ca_dir);
        let _ = fs::remove_dir_all(&no_ca);
    }
}
