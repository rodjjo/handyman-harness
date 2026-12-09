//! The **Dockerfile engine** behind the legacy `POST /build` (`specs/feature-sandboxed-containers.md`
//! §6.6, P5): a build context in, an image in the store out.
//!
//! ## How a build runs, and why this way
//!
//! Option A has **no daemon and no BuildKit**: the harness is the thing that runs containers, so the
//! builder is a *client of its own manager*. A build is therefore:
//!
//! 1. the base image is looked up in the store (a build never pulls: the sentence says to rather than
//!    starting a network fetch behind the operator's back);
//! 2. a **container** is created from it — lazily, at the first instruction that needs a filesystem —
//!    whose overlay **upper** directory is exactly "what this build changed";
//! 3. `RUN` is an `exec` into that container (the same `harness-container-exec` every other container
//!    join uses, with the namespaces and the confinement that come with it), `COPY`/`ADD` write into
//!    the upper, and the metadata instructions change the configuration being built;
//! 4. the build **commits** by tarring the upper into a layer (whiteouts and opaque directories
//!    included, which is what makes a deletion in a `RUN` mean something), merging the configuration,
//!    writing the manifest and pointing the requested tags at the result.
//!
//! The container is removed whatever happens, and the layer is written by the store's own
//! `BlobWriter`/`put_blob_from_reader`, so a built image is an image like any pulled or loaded one.
//!
//! ## What this build refuses (each by name, never ignored)
//!
//! A custom `# escape=` directive (only the default is read); a base image that is not already in the
//! store (a build never pulls); and any instruction the parser does not know, which it carries as
//! [`dockerfile::Instruction::Unsupported`] and the build refuses with the line it was on. A `RUN` in
//! an image with no `/bin/sh` is refused by the same rule: the shell form has no shell to use.
//!
//! Multi-stage files (a second `FROM`), `COPY --from`, `--chown`, remote `ADD` of an `http`/`https`
//! URL, `HEALTHCHECK`/`ONBUILD`/`STOPSIGNAL`/`MAINTAINER` and `.dockerignore` patterns are all
//! implemented: the stage machine is in `build.rs`, the context walk in `copy.rs`, the download in
//! `fetch.rs` and the exclusion rules in `dockerignore.rs`.

pub mod buildkit;
pub mod dockerfile;
mod dockerignore;

mod build;
pub mod cache;
mod config;
mod copy;
mod fetch;
mod layer;
mod stage;

pub use build::build;
pub use config::{commit_container, CommitRequest};
pub use fetch::fetch_url_to;

use std::collections::BTreeMap;
use std::path::PathBuf;

use harness_docker_images::{ImageDocument, ImageRef};

/// What a build asks for: the extracted context, the Dockerfile inside it, the tags and the arguments.
#[derive(Debug, Clone)]
pub struct BuildRequest {
    /// The directory the context tar was extracted into.
    pub context: PathBuf,
    /// The Dockerfile's path **inside** the context (Docker's `dockerfile=` query).
    pub dockerfile: String,
    /// The tags to point at the result (`t=`), in the order the client gave them.
    pub tags: Vec<ImageRef>,
    /// `--build-arg` values.
    pub build_args: BTreeMap<String, String>,
    /// `--no-cache`: neither read the build cache nor write to it.
    pub no_cache: bool,
    /// `--cache-from`: images whose recorded stages seed the cache before this build runs. The legacy
    /// client uses them to reuse work a **pulled** image already carries.
    pub cache_from: Vec<ImageRef>,
}

/// What a build produced, and the lines a client prints as it goes.
#[derive(Debug, Clone)]
pub struct BuildReport {
    /// The image in the catalogue, read back after its tags were written.
    pub image: ImageDocument,
    /// The tags that were written.
    pub refs: Vec<ImageRef>,
    /// The progress lines, in the order they happened.
    pub steps: Vec<String>,
    /// How many layers the image has (the base's plus what the build committed).
    pub layers: usize,
}

/// The label a built image carries its **stage cache keys** in: `<chain key>=<layer digest>`, separated by
/// `;`. It is what `--cache-from=<image>` reads, and it travels with the image (the layer it names is part
/// of the manifest, so a `docker save`/`load` carries both).
pub const STAGE_CACHE_LABEL: &str = "io.harness.build.stage-cache";

/// The largest file `ADD <url>` will fetch.
///
/// Docker has no ceiling; this deployment needs one, because a Dockerfile is a document a workspace
/// writes and a build that streams an endless response would fill the operator's disk. A file over it is a
/// sentence naming the number, never a half-written file left in the image.
pub const ADD_SIZE_CEILING: u64 = 1024 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use crate::config::parse_go_duration;
    use crate::fetch::{remote_url, url_file_name};

    /// A one-request HTTP server: it answers `body` to the first request and stops.
    ///
    /// A test that fetched from the internet would be a test that fails when the network does, and this
    /// slice is about the *rules* around a fetch (the name, the mode, the time, the ceiling), not about
    /// anybody's web server.
    fn a_server(status: &'static str, body: Vec<u8>, last_modified: Option<&'static str>) -> String {
        a_server_that(status, body, last_modified, true)
    }

    /// The same, with the `content-length` header under the test's control: without it the body is read
    /// until the connection closes, which is the path a **streaming** ceiling has to catch.
    fn a_server_that(status: &'static str, body: Vec<u8>, last_modified: Option<&'static str>, announce_length: bool) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
        let address = listener.local_addr().expect("the address");
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let mut answer = format!("HTTP/1.1 {status}\r\nconnection: close\r\n");
            if announce_length {
                answer.push_str(&format!("content-length: {}\r\n", body.len()));
            }
            if let Some(when) = last_modified {
                answer.push_str(&format!("last-modified: {when}\r\n"));
            }
            answer.push_str("\r\n");
            let _ = stream.write_all(answer.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        });
        format!("http://{address}")
    }

    #[test]
    fn a_go_duration_is_read_the_way_docker_reads_it() {
        assert_eq!(parse_go_duration("30s").expect("30s"), 30_000_000_000);
        assert_eq!(parse_go_duration("1m30s").expect("1m30s"), 90_000_000_000);
        assert_eq!(parse_go_duration("500ms").expect("500ms"), 500_000_000);
        assert_eq!(parse_go_duration("2h").expect("2h"), 7_200_000_000_000);
        assert_eq!(parse_go_duration("1.5s").expect("1.5s"), 1_500_000_000);
        // A bare number is refused, exactly as Go's own parser refuses it: `--interval=30` did not say
        // thirty of anything.
        let refused = parse_go_duration("30").expect_err("no unit");
        assert!(refused.contains("no unit"), "{refused}");
        assert!(parse_go_duration("soon").is_err());
        assert!(parse_go_duration("").is_err());
        assert!(parse_go_duration("10x").is_err(), "an unknown unit is a refusal, not a guess");
    }

    #[test]
    fn a_url_names_its_file_and_only_http_is_a_url() {
        let name = |url: &str| url_file_name(&url::Url::parse(url).expect("a URL")).expect("a name");
        assert_eq!(name("http://host/foo/bar.txt"), "bar.txt");
        assert_eq!(name("http://host/foo/"), "foo", "Go's path.Base, which is what Docker names it with");
        assert_eq!(name("http://host/a/b.txt?token=1#frag"), "b.txt", "the query and the fragment are not a name");
        // A URL with nothing to name the file after is refused rather than invented.
        for empty in ["http://host", "http://host/", "http://host/.."] {
            assert!(
                url_file_name(&url::Url::parse(empty).expect("a URL")).is_err(),
                "'{empty}' names no file"
            );
        }
        // Only `http`/`https` are fetched; everything else is not a URL this build reaches for.
        assert!(remote_url("https://example.com/a.txt").is_some());
        assert!(remote_url("http://example.com/a.txt").is_some());
        assert!(remote_url("ftp://example.com/a.txt").is_none());
        assert!(remote_url("file:///etc/passwd").is_none());
        assert!(remote_url("./local.txt").is_none());
    }

    #[test]
    fn a_fetched_url_lands_as_a_600_file_with_the_servers_time() {
        let root = harness_docker_testkit::scratch("harness-docker-build-", "fetch");
        let url = a_server("200 OK", b"hello from the server".to_vec(), Some("Wed, 21 Oct 2015 07:28:00 GMT"));
        let destination = root.join("fetched").join("greeting.txt");
        fetch_url_to(&url::Url::parse(&url).expect("a URL"), &destination, ADD_SIZE_CEILING).expect("the fetch");
        assert_eq!(fs::read(&destination).expect("the file"), b"hello from the server");
        {
            use std::os::unix::fs::MetadataExt as _;
            assert_eq!(fs::metadata(&destination).expect("the metadata").mode() & 0o777, 0o600, "Docker's 600");
        }
        let modified = fs::metadata(&destination).expect("the metadata").modified().expect("an mtime");
        let expected = chrono::DateTime::parse_from_rfc2822("Wed, 21 Oct 2015 07:28:00 GMT")
            .expect("the header")
            .with_timezone(&chrono::Utc);
        assert_eq!(modified, std::time::SystemTime::from(expected), "the Last-Modified header sets the mtime");
    }

    #[test]
    fn a_fetch_over_the_ceiling_is_a_sentence_and_leaves_no_file() {
        let root = harness_docker_testkit::scratch("harness-docker-build-", "fetch-ceiling");
        let url = a_server("200 OK", b"far too much".to_vec(), None);
        let destination = root.join("big.bin");
        let refused = fetch_url_to(&url::Url::parse(&url).expect("a URL"), &destination, 4).expect_err("over the ceiling");
        assert!(refused.contains("larger than"), "the announced length is refused with the ceiling named: {refused}");
        assert!(!destination.exists(), "a refused fetch leaves nothing half-written in the image");

        // A server that says how big the file is is refused **before** anything is written; one that does
        // not say is caught by the streaming ceiling, and the half-written file goes with it.
        let url = a_server_that("200 OK", b"far too much".to_vec(), None, true);
        let destination = root.join("big2.bin");
        let refused = fetch_url_to(&url::Url::parse(&url).expect("a URL"), &destination, 4).expect_err("named size");
        assert!(refused.contains("larger than"), "the announced length is refused with the ceiling named: {refused}");
        assert!(!destination.exists());
        let url = a_server_that("200 OK", b"far too much".to_vec(), None, false);
        let destination = root.join("big3.bin");
        let refused = fetch_url_to(&url::Url::parse(&url).expect("a URL"), &destination, 4).expect_err("streamed size");
        assert!(refused.contains("larger than"), "{refused}");
        assert!(!destination.exists(), "the streamed ceiling removed the file it had begun");
    }

    /// The TLS path, over the real internet: `ignore`d because a test suite must not need the network, and
    /// run by hand (`cargo test -p harness-docker-build --lib -- --ignored`) to prove the provider this
    /// crate installs is the one ureq uses.
    #[test]
    #[ignore = "needs the network"]
    fn an_https_url_is_fetched_through_the_workspaces_tls_provider() {
        let root = harness_docker_testkit::scratch("harness-docker-build-", "fetch-https");
        let destination = root.join("example.html");
        fetch_url_to(
            &url::Url::parse("https://example.com/").expect("a URL"),
            &destination,
            ADD_SIZE_CEILING,
        )
        .expect("an https fetch");
        let body = fs::read_to_string(&destination).expect("the body");
        assert!(body.contains("Example Domain"), "{body}");
    }

    #[test]
    fn a_fetch_that_is_not_a_success_names_the_status() {
        let root = harness_docker_testkit::scratch("harness-docker-build-", "fetch-404");
        let url = a_server("404 Not Found", b"".to_vec(), None);
        let refused = fetch_url_to(&url::Url::parse(&url).expect("a URL"), &root.join("gone.txt"), ADD_SIZE_CEILING)
            .expect_err("a 404");
        assert!(refused.contains("404"), "{refused}");
        assert!(refused.contains(&url), "the sentence names what it was fetching: {refused}");
    }
}
