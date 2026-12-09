//! `handyman-cert` — generate the certificate and key the harness serves HTTPS with.
//!
//! The harness has no plaintext mode: `harness-httpd` needs a certificate and a private key before it
//! will bind, so this is the tool that makes one. It writes four PEM files into the certificate
//! directory (`<database-dir>/tls` by default — the same place the server looks):
//!
//! | file | what it is |
//! |---|---|
//! | `ca.pem` | the local CA — **the file an operator trusts** |
//! | `ca-key.pem` | the CA's private key (only this helper needs it, to sign a replacement leaf) |
//! | `cert.pem` | the server certificate, signed by the CA, valid for `localhost`/`127.0.0.1`/`::1` |
//! | `key.pem` | the server's private key (`0600`) |
//!
//! `--client <name>` mints a **client** certificate from the same CA instead (`client.pem` and
//! `client-key.pem`, `0600`): the pair an operator's `docker` context presents to the container admin
//! port, which accepts nothing else. Its extended key usage is `clientAuth`, so the server's own
//! certificate cannot be used to impersonate an operator.
//!
//! With `--ca-dir` naming a CA somewhere else, that pair is an **export**: the deployment's public
//! `ca.pem` is copied in beside it (a client cannot verify the server without it) and a
//! `HOW-TO-USE.txt` is written with the `docker context create` line, the workspace header every
//! request needs, and what the failures mean — the three files plus that text are everything a
//! machine that has never seen this checkout needs. `make client-cert OUT=<folder>` is that command.
//!
//! Trusting `ca.pem` once is what makes the browser accept `https://127.0.0.1:<port>` without a
//! warning; the last lines of the output are the two commands that do it on a Debian/Ubuntu host.

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

/// Written beside an **exported** client pair: the same instructions the helper prints, as a file the
/// operator can carry with the certificate.
const INSTRUCTIONS_FILE: &str = "HOW-TO-USE.txt";

/// Generate a certificate and key for the harness's HTTPS server.
#[derive(Parser, Debug)]
#[command(name = "handyman-cert", about = "Generate the TLS pair harness-httpd serves.", version)]
struct Args {
    /// Where to write ca.pem/ca-key.pem/cert.pem/key.pem (default: <database-dir>/tls). For
    /// `--client`, where the pair lands: a directory of its own exports a portable bundle.
    #[arg(long, env = "RDH_TLS_DIR")]
    out_dir: Option<PathBuf>,

    /// Where the CA to sign from lives, when a `--client` pair is written somewhere else (an
    /// **export**): the directory holding `ca.pem` and `ca-key.pem`. Defaults to the output
    /// directory — the deployment's own certificate directory, and the only place a client
    /// certificate can be minted from.
    #[arg(long, env = "RDH_TLS_CA_DIR")]
    ca_dir: Option<PathBuf>,

    /// The harness's database directory, when the default certificate location should follow it.
    #[arg(long, env = "RDH_DATABASE_DIR")]
    database_dir: Option<PathBuf>,

    /// A name or IP the certificate is valid for; repeat for more. Defaults to localhost, 127.0.0.1
    /// and ::1 — the names a browser uses to reach this harness.
    #[arg(long = "host", value_name = "NAME")]
    hosts: Vec<String>,

    /// How many days the **server** certificate is valid (the CA's is 10 years).
    #[arg(long, default_value_t = harness_tls::DEFAULT_LEAF_DAYS)]
    days: u32,

    /// Replace an existing pair. Without it nothing is overwritten: a key on disk is the operator's.
    #[arg(long)]
    force: bool,

    /// Replace only the **server** certificate, keeping the CA that is already in the directory.
    ///
    /// This is how a deployment is given another name to answer to: the CA is what browsers trust and
    /// what the admin port's client certificates are signed by, so minting a new one would invalidate
    /// all of them. With `--force` (and a CA present) the leaf is re-signed by the same CA.
    #[arg(long = "keep-ca")]
    keep_ca: bool,

    /// Mint a **client** certificate for this name instead (the admin Docker port's mutual TLS):
    /// `client.pem` and `client-key.pem`, signed by the CA already in the directory.
    #[arg(long, value_name = "NAME")]
    client: Option<String>,

    /// How many days a **client** certificate is valid.
    #[arg(long, default_value_t = harness_tls::DEFAULT_CLIENT_DAYS)]
    client_days: u32,

    /// The host an **exported** bundle's instructions point a `docker` client at: the container admin
    /// port's address as a client reaches it. Defaults to the `make run` deployment's.
    #[arg(long = "admin-host", default_value = "127.0.0.1")]
    admin_host: String,

    /// The container admin port's number, for an exported bundle's instructions (default: 2376, the
    /// Makefile's `DOCKER_PORT`).
    #[arg(long = "admin-port", default_value_t = 2376)]
    admin_port: u16,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let out_dir = args
        .out_dir
        .or_else(|| args.database_dir.map(|dir| dir.join("tls")))
        .unwrap_or_else(|| PathBuf::from(harness_config::DEFAULT_DATABASE_DIR).join("tls"));

    // A client certificate is minted from the CA that is already there, so it never creates one: the
    // admin surface trusts exactly one CA, and a second is a second thing to trust.
    if let Some(name) = &args.client {
        let ca_dir = args.ca_dir.clone().unwrap_or_else(|| out_dir.clone());
        let exported = match harness_tls::export_client(&ca_dir, &out_dir, name, args.client_days, args.force) {
            Ok(exported) => exported,
            Err(reason) => {
                eprintln!("handyman-cert: {reason}");
                return ExitCode::FAILURE;
            }
        };
        let client = &exported.client;
        println!("client certificate for '{name}':");
        println!("  certificate  {}", client.cert.display());
        println!("  key          {} (0600)", client.key.display());
        println!("  signed by    {}", exported.ca.display());
        println!("valid until: {}", client.not_after);
        println!("SHA-256: {}", client.fingerprint);
        // A pair written into a directory of its own is an export, and an export carries the CA (the
        // client cannot verify the server without it) and the instructions with it.
        if exported.copied {
            let path = out_dir.join(INSTRUCTIONS_FILE);
            let text = instructions(&exported, &args.admin_host, args.admin_port);
            if let Err(reason) = fs::write(&path, text) {
                eprintln!("handyman-cert: cannot write {}: {reason}", path.display());
                return ExitCode::FAILURE;
            }
            println!();
            println!("exported into {}:", out_dir.display());
            println!("  ca.pem             the deployment's CA, for the client to trust");
            println!("  client.pem         the certificate");
            println!("  client-key.pem     its private key (0600) — keep it secret");
            println!("  {INSTRUCTIONS_FILE}    what it is, the commands, and what failures mean");
        }
        println!();
        println!("The container admin port accepts a client certificate from this CA and nothing else.");
        println!("Point a docker context at it, once the deployment serves the admin port:");
        println!(
            "  docker context create harness --docker host=tcp://{}:{},ca={},cert={},key={}",
            args.admin_host,
            args.admin_port,
            exported.ca.display(),
            client.cert.display(),
            client.key.display()
        );
        return ExitCode::SUCCESS;
    }

    let generated = match if args.keep_ca {
        harness_tls::renew_server_certificate(&out_dir, &args.hosts, args.days, args.force)
    } else {
        harness_tls::generate(&out_dir, &args.hosts, args.days, args.force)
    } {
        Ok(generated) => generated,
        Err(reason) => {
            eprintln!("handyman-cert: {reason}");
            return ExitCode::FAILURE;
        }
    };

    println!("certificate directory: {}", out_dir.display());
    println!("  server certificate  {}", generated.cert.display());
    println!("  server key          {} (0600)", generated.key.display());
    println!("  local CA            {}", generated.ca.display());
    println!("  CA key              {} (0600)", generated.ca_key.display());
    println!();
    println!("valid for: {}", generated.hosts.join(", "));
    println!("valid until: {}", generated.not_after);
    println!("SHA-256: {}", generated.fingerprint);
    println!();
    println!("The harness reads `{}` and `{}`", generated.cert.display(), generated.key.display());
    println!("(override with --tls-cert/--tls-key, or RDH_TLS_CERT/RDH_TLS_KEY).");
    println!();
    println!("To trust it, so the browser stops warning (once per host):");
    println!("  sudo cp {} /usr/local/share/ca-certificates/handyman-harness.crt", generated.ca.display());
    println!("  sudo update-ca-certificates");
    println!("Chromium and Firefox keep their own stores: import the same file there as a CA.");
    ExitCode::SUCCESS
}

/// What an exported bundle's `HOW-TO-USE.txt` says.
///
/// The file names are **relative**, and that is deliberate: the bundle is meant to be copied to the
/// machine that runs the `docker` client, so anything absolute would be wrong the moment it moves. The
/// admin port's address is the one fact the helper cannot read off a certificate, which is why it is an
/// argument (`--admin-host`/`--admin-port`, the Makefile's `ADMIN_HOST`/`DOCKER_PORT`).
fn instructions(exported: &harness_tls::ClientExport, host: &str, port: u16) -> String {
    let client = &exported.client;
    format!(
        r#"handyman-harness — the docker client bundle for its container admin port
=======================================================================

WHAT THIS IS
------------
The container admin port of a handyman-harness deployment, as a `docker` client sees it. The port is
mutual TLS: presenting these files *is* the authorization — the harness stores no password or token for
it, and it answers nothing at all before the handshake completes.

  ca.pem           the deployment's CA. Public: this is the file the client is told to trust, and it is
                   what lets the client verify the server it is talking to.
  client.pem       the client certificate, signed by that CA. Its extended key usage is clientAuth, so
                   the deployment's own server certificate cannot be used in its place.
  client-key.pem   its private key, mode 0600. This is the secret: whoever has it has full container
                   control of the deployment. Keep it on the machine that needs it, and delete it when
                   that machine no longer does.

  minted for       {}
  valid until      {}
  certificate      SHA-256 {}
  admin port       tcp://{}:{}

USING IT
--------
The commands below use the file names as they are, so run them from **this** directory — which is also
what makes the bundle safe to copy anywhere:

  docker context create harness \
    --docker host=tcp://{}:{},ca=ca.pem,cert=client.pem,key=client-key.pem
  docker --context harness version

This port always acts in the deployment's **reserved admin workspace** — one internal workspace the
harness creates for it — so nothing has to be configured and no header is read. A *workspace* is reached
through its own container socket, which is what a command in that workspace and the agent's tools use:

  docker --host unix://<database-dir>/runtime/containers/<key>/docker.sock ps

`docker context create` reads those three files and copies them into the client's own store
(`~/.docker/contexts/tls/…`), so once the context exists it works from any directory — and it keeps
working if this folder is deleted afterwards. Keep the private key if the context will be made again.

The same request made without the CLI, which is the shortest way to see whether the certificate works at
all:

  curl --cacert ca.pem --cert client.pem --key client-key.pem https://{}:{}/_ping

WHAT THE PORT CAN DO
--------------------
Everything the operator may: /_ping and /version, images (list, inspect, pull, push, tag, remove,
prune), /build, containers (create, start, stop, kill, restart, wait, logs, inspect, exec, attach,
remove), volumes, and read-only /networks. An image pulled here is stored in the harness's database and
is visible to every container-enabled workspace whose allow list names it.

WHAT FAILURES MEAN
------------------
  * A handshake failure (`certificate required`, `unknown CA`, `bad certificate`): this deployment is
    not serving the admin port, or it serves one whose CA is not this one. `GET /api/container-admin`
    on the harness's own front-end port says whether the admin port is served, and with which paths.
  * A `404` naming a path: the admin port answered, so the certificate is fine — the request did not
    carry the workspace header.
  * A hostname that does not verify: the deployment's certificate is valid for the names it was minted
    with (`handyman-cert --host NAME`; by default localhost, 127.0.0.1 and ::1). Use one of those, or
    mint the deployment's pair with the name the clients will use.
  * `docker context create` refuses to make the same context twice: `docker context rm harness` first,
    or create it under another name.
"#,
        client.name,
        client.not_after,
        client.fingerprint,
        host,
        port,
        host,
        port,
        host,
        port,
    )
}
