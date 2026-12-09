//! `handyman-cert --client` as an operator runs it: the real helper binary, a real CA, a real export.
//!
//! An **export** is what `make client-cert OUT=<folder>` makes (`specs/feature-sandboxed-containers.md`
//! §6.1): a machine that has never seen this checkout gets the client certificate, the CA that verifies
//! the *deployment* (a client cannot connect without it), and a `HOW-TO-USE.txt` with the commands that
//! put them together — and nothing that would let the holder of the bundle mint more certificates.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Output};

/// The helper itself, built by cargo for this test.
const CERT_TOOL: &str = env!("CARGO_BIN_EXE_handyman-cert");
/// The instructions file an export also carries.
const INSTRUCTIONS: &str = "HOW-TO-USE.txt";

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../temp/harness-tls")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch");
    dir
}

fn run(args: &[&str]) -> Output {
    Command::new(CERT_TOOL).args(args).output().expect("the helper runs")
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn complaint(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_client_certificate_is_exported_with_the_ca_and_the_instructions() {
    let dir = scratch("cli-export");
    let ca_dir = dir.join("tls");
    let bundle = dir.join("bundle");
    // The deployment's own pair, which is where the CA a client certificate must be signed by comes
    // from — the helper never invents a second authority.
    harness_tls::generate(&ca_dir, &[], 30, false).expect("the server's pair and its CA");

    let output = run(&[
        "--client",
        "laptop",
        "--out-dir",
        bundle.to_str().unwrap(),
        "--ca-dir",
        ca_dir.to_str().unwrap(),
        "--admin-host",
        "harness.example",
        "--admin-port",
        "9999",
        "--client-days",
        "7",
    ]);
    assert!(output.status.success(), "the export failed: {}", complaint(&output));

    for file in ["ca.pem", "client.pem", "client-key.pem", INSTRUCTIONS] {
        assert!(bundle.join(file).is_file(), "{file} is part of the bundle");
    }
    assert!(
        !bundle.join("ca-key.pem").exists(),
        "the CA's private key is the one file that never travels: it is what mints more certificates"
    );
    assert_eq!(
        fs::read(bundle.join("ca.pem")).unwrap(),
        fs::read(ca_dir.join("ca.pem")).unwrap(),
        "the exported CA is the deployment's own, byte for byte"
    );
    assert_eq!(
        fs::metadata(bundle.join("client-key.pem")).unwrap().permissions().mode() & 0o777,
        0o600,
        "the client's private key is the operator's secret"
    );

    // The instructions are the reason the bundle is usable by someone who was not in this checkout:
    // the context line with the real address and the file names as they are, the workspace header every
    // request needs, and this certificate's own identity so it can be matched to what was minted.
    let instructions = fs::read_to_string(bundle.join(INSTRUCTIONS)).unwrap();
    assert!(
        instructions.contains("host=tcp://harness.example:9999,ca=ca.pem,cert=client.pem,key=client-key.pem"),
        "the context line names the admin port and the bundle's own files: {instructions}"
    );
    assert!(instructions.contains("docker context create harness"), "{instructions}");
    assert!(
        instructions.contains("reserved admin workspace"),
        "the instructions say which workspace the operator's port always acts in: {instructions}"
    );
    assert!(instructions.contains("https://harness.example:9999/_ping"), "{instructions}");
    assert!(instructions.contains("laptop"), "the name it was minted for: {instructions}");
    let fingerprint = harness_tls::fingerprint(&bundle.join("client.pem")).expect("the certificate reads back");
    assert!(instructions.contains(&fingerprint), "the instructions carry the fingerprint: {instructions}");
    assert!(
        instructions.contains("clientAuth"),
        "and say why the server's own certificate cannot stand in for it: {instructions}"
    );

    // What the helper printed is the same story: the paths, and where the bundle went.
    let printed = text(&output);
    assert!(printed.contains("client certificate for 'laptop'"), "{printed}");
    assert!(printed.contains(&format!("exported into {}", bundle.display())), "{printed}");
    assert!(
        printed.contains(INSTRUCTIONS),
        "the export names the file it wrote, under the directory it wrote it into: {printed}"
    );
    assert!(
        printed.contains("tcp://harness.example:9999"),
        "the printed context line is the bundle's too: {printed}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_export_is_never_replaced_without_force() {
    let dir = scratch("cli-export-no-clobber");
    let ca_dir = dir.join("tls");
    let bundle = dir.join("bundle");
    harness_tls::generate(&ca_dir, &[], 30, false).expect("the server's pair and its CA");

    let args = [
        "--client",
        "laptop",
        "--out-dir",
        bundle.to_str().unwrap(),
        "--ca-dir",
        ca_dir.to_str().unwrap(),
    ];
    assert!(run(&args).status.success(), "the first export");
    let key = fs::read(bundle.join("client-key.pem")).unwrap();

    // A pair on disk is the operator's: a second run says how to proceed instead of replacing it.
    let refused = run(&args);
    assert!(!refused.status.success(), "the second export must not silently replace a key");
    let why = complaint(&refused);
    assert!(why.contains("already exists"), "{why}");
    assert!(why.contains("--force"), "the sentence says how to proceed: {why}");
    assert_eq!(fs::read(bundle.join("client-key.pem")).unwrap(), key, "the old key is untouched");

    // And `--force` is how they proceed.
    let forced: Vec<&str> = args.iter().copied().chain(["--force"]).collect();
    assert!(run(&forced).status.success(), "the forced export");
    assert_ne!(fs::read(bundle.join("client-key.pem")).unwrap(), key, "a new key was minted");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_client_certificate_minted_beside_the_ca_is_not_an_export() {
    // The helper's own default: the pair lands where the server's does. That directory is the
    // deployment's, not a bundle, so it gets no `HOW-TO-USE.txt` and no second copy of its own CA.
    let dir = scratch("cli-in-place");
    harness_tls::generate(&dir, &[], 30, false).expect("the server's pair and its CA");
    let before = fs::read(dir.join("ca.pem")).unwrap();

    let output = run(&["--client", "operator", "--out-dir", dir.to_str().unwrap()]);
    assert!(output.status.success(), "minting in place: {}", complaint(&output));
    assert!(dir.join("client.pem").is_file() && dir.join("client-key.pem").is_file());
    assert_eq!(fs::read(dir.join("ca.pem")).unwrap(), before, "the CA is the same file, not a copy");
    assert!(!dir.join(INSTRUCTIONS).exists(), "the deployment's directory is not a bundle");
    assert!(!text(&output).contains("exported into"), "{}", text(&output));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_export_without_a_ca_is_refused_naming_the_directory() {
    let dir = scratch("cli-export-no-ca");
    let bundle = dir.join("bundle");
    let output = run(&[
        "--client",
        "laptop",
        "--out-dir",
        bundle.to_str().unwrap(),
        "--ca-dir",
        dir.to_str().unwrap(),
    ]);
    assert!(!output.status.success(), "there is nothing to sign with");
    let why = complaint(&output);
    assert!(why.contains("no certificate authority"), "{why}");
    assert!(
        why.contains(&dir.join("ca.pem").display().to_string()),
        "the sentence names the file it looked for: {why}"
    );
    assert!(
        !bundle.exists(),
        "a refused export leaves no half-bundle behind (not even the directory)"
    );
    let _ = fs::remove_dir_all(&dir);
}
