//! The anonymous, address-pinned HTTP transport (`web-fetch-http`).
//!
//! Everything in this file exists to make one sentence true: **the socket only ever connects to
//! an address this process validated**. The order is:
//!
//! 1. resolve the hostname itself (never the client's own resolver), and keep the addresses;
//! 2. refuse the whole fetch if *any* of them is not global public unicast
//!    ([`crate::url_guard`]);
//! 3. build a client whose DNS resolver returns exactly that address set — and **fails closed**
//!    for any name it was not given, so the transport cannot be steered into re-resolving a name
//!    later (the DNS-rebinding TOCTOU the spec's §3.2 describes);
//! 4. follow redirects ourselves, same-origin only, re-resolving and re-validating each hop;
//! 5. read the body under a byte cap, decode it with the charset the response declared, and
//!    convert HTML to Markdown.
//!
//! The request is anonymous by construction: a fresh client per hop carries only the
//! `User-Agent` and `Accept` this crate sets, and `redirect::Policy::none()` means the client can
//! never follow a hop we did not inspect.
//!
//! The one optional lookup is the NAT64/DNS64 prefix (RFC 7050): on an IPv6-only network a
//! *synthesized* address can embed a private IPv4 destination, so the transport asks the
//! `ipv4only.arpa` sentinel which prefix this network translates through and judges embedded
//! IPv4 addresses against the same table. It is best-effort and cached; failure just means the
//! well-known prefix (`64:ff9b::/96`) is the only one recognized.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{header, redirect, Client, Url};
use tokio::sync::Mutex;

use crate::fetch::{FetchError, Fetched, WebFetcher};
use crate::html;
use crate::limits::{FetchLimits, ACCEPT_HEADER};

/// The DNS64 sentinel host (RFC 7050): resolving it reveals the network's NAT64 prefix.
const NAT64_DISCOVERY_HOST: &str = "ipv4only.arpa";

/// How long the optional NAT64 discovery may take before it is abandoned.
const NAT64_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(700);

/// The two IPv4 addresses the `ipv4only.arpa` AAAA answer embeds (RFC 7050 §3).
const IPV4ONLY_EMBEDDED: [Ipv4Addr; 2] = [Ipv4Addr::new(192, 0, 0, 170), Ipv4Addr::new(192, 0, 0, 171)];

/// The pinned HTTP transport.
///
/// Cheap to clone (the NAT64 cache is shared), so a handler can own one for the lifetime of a
/// future without lifetime plumbing.
#[derive(Clone)]
pub struct HttpWebFetcher {
    limits: FetchLimits,
    /// `None` until the (optional) NAT64 prefix has been discovered; `Some(None)` means the
    /// network has no discoverable prefix.
    nat64: Arc<Mutex<Option<Option<Ipv6Addr>>>>,
}

impl HttpWebFetcher {
    /// A transport over the deployment's bounds.
    pub fn new(limits: FetchLimits) -> Self {
        HttpWebFetcher { limits, nat64: Arc::new(Mutex::new(None)) }
    }

    /// The deployment's bounds.
    pub fn limits(&self) -> &FetchLimits {
        &self.limits
    }

    /// Fetch `url`, following same-origin redirects within the deployment's budget.
    async fn fetch_inner(&self, url: Url) -> Result<Fetched, FetchError> {
        let nat64 = self.nat64_prefix().await;
        let initial = url.clone();
        let mut current = url;
        let mut hops = 0usize;
        loop {
            let (host, addresses) = self.resolve(&current, nat64).await?;
            let client = self.pinned_client(&host, &addresses)?;
            let response = client
                .get(current.clone())
                .header(header::ACCEPT, ACCEPT_HEADER)
                .send()
                .await
                .map_err(|err| transport_error(err, self.limits.timeout))?;

            if !response.status().is_redirection() {
                return self.read_body(response, current).await;
            }
            let Some(location) = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
            else {
                // A 3xx with no `Location` is not a redirect; it is a response like any other.
                return self.read_body(response, current).await;
            };
            current = redirect_target(&initial, &current, &location, hops, &self.limits)?;
            hops += 1;
        }
    }

    /// Resolve `url`'s host and refuse the fetch unless every address is public.
    async fn resolve(&self, url: &Url, nat64: Option<Ipv6Addr>) -> Result<(String, Vec<SocketAddr>), FetchError> {
        let host = url
            .host_str()
            .ok_or_else(|| FetchError::Transport { message: "URL has no host".to_string() })?
            .to_string();
        let port = url.port_or_known_default().unwrap_or(443);
        // `host_str` keeps the brackets of an IPv6 literal (`[::1]`), and a bracketed string
        // parses as no IP at all — it would go to the resolver as a bogus *name*, which both
        // breaks legitimate IPv6-literal fetches and hid the address policy behind a DNS error.
        let bare = host.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')).unwrap_or(host.as_str());
        let addresses: Vec<SocketAddr> = match bare.parse::<IpAddr>() {
            // An IP literal skips DNS entirely, but is judged by the same table.
            Ok(literal) => vec![SocketAddr::new(literal, port)],
            Err(_) => tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|err| FetchError::Transport { message: err.to_string() })?
                .collect(),
        };
        if addresses.is_empty() {
            return Err(FetchError::NoAddresses { host });
        }
        let resolved: Vec<IpAddr> = addresses.iter().map(SocketAddr::ip).collect();
        crate::url_guard::validate_addresses_with_prefix(&resolved, nat64).map_err(FetchError::Blocked)?;
        Ok((host, addresses))
    }

    /// A client whose resolver returns only `addresses`, for `host` alone.
    fn pinned_client(&self, host: &str, addresses: &[SocketAddr]) -> Result<Client, FetchError> {
        let mut pinned: HashMap<String, Vec<SocketAddr>> = HashMap::new();
        pinned.insert(host.to_ascii_lowercase(), addresses.to_vec());
        // An IPv6 literal may reach the resolver with or without its brackets; pin both
        // spellings so neither fails closed by accident.
        if let Some(bare) = host.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            pinned.insert(bare.to_ascii_lowercase(), addresses.to_vec());
        }
        Client::builder()
            // Redirects are ours, never the client's: a hop must be inspected and re-validated.
            .redirect(redirect::Policy::none())
            .timeout(self.limits.timeout)
            .user_agent(self.limits.user_agent.clone())
            .dns_resolver(Arc::new(PinnedResolver { pinned }))
            .build()
            .map_err(|err| FetchError::Transport { message: err.to_string() })
    }

    /// Read, cap and decode the body, converting HTML to Markdown.
    async fn read_body(&self, mut response: reqwest::Response, final_url: Url) -> Result<Fetched, FetchError> {
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .filter(|value| !value.trim().is_empty())
            .ok_or(FetchError::MissingContentType)?;
        let kind = classify_content_type(&content_type);
        if kind == BodyKind::Unsupported {
            return Err(FetchError::UnsupportedContentType { content_type: essence_of(&content_type).to_string() });
        }

        let (bytes, mut truncated) = read_capped(&mut response, self.limits.max_response_bytes).await?;
        let mut body = decode_body(&bytes, charset_of(&content_type).as_deref())?;
        if body.chars().count() > self.limits.max_body_chars {
            body = body.chars().take(self.limits.max_body_chars).collect();
            truncated = true;
        }

        let mut omitted = false;
        let body = match kind {
            BodyKind::Html => {
                let markdown = html::to_markdown(&body, self.limits.max_nesting_depth);
                omitted = markdown == html::OMISSION;
                markdown
            }
            BodyKind::Text | BodyKind::Unsupported => body,
        };
        Ok(Fetched { status, final_url, body, truncated, omitted })
    }

    /// The network's NAT64 prefix, discovered once (see the module docs).
    async fn nat64_prefix(&self) -> Option<Ipv6Addr> {
        let mut cached = self.nat64.lock().await;
        if let Some(prefix) = *cached {
            return prefix;
        }
        let discovered = discover_nat64_prefix().await;
        *cached = Some(discovered);
        discovered
    }
}

impl WebFetcher for HttpWebFetcher {
    fn fetch(&self, url: Url) -> Pin<Box<dyn Future<Output = Result<Fetched, FetchError>> + Send>> {
        let this = self.clone();
        Box::pin(async move { this.fetch_inner(url).await })
    }
}

/// A resolver that can only answer with addresses the guard already approved.
///
/// The fail-closed `None` arm is the point: if the transport ever asks for a name this client was
/// not built for, the connection fails instead of being resolved by the system.
struct PinnedResolver {
    pinned: HashMap<String, Vec<SocketAddr>>,
}

impl Resolve for PinnedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let key = name.as_str().to_ascii_lowercase();
        let addresses = self.pinned.get(&key).cloned();
        Box::pin(async move {
            match addresses {
                Some(addresses) => Ok(Box::new(addresses.into_iter()) as Addrs),
                None => Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("no validated address for {key}"),
                )) as Box<dyn std::error::Error + Send + Sync>),
            }
        })
    }
}

/// What kind of body a `Content-Type` describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyKind {
    /// `text/html` and `application/xhtml+xml`: sanitized and converted to Markdown.
    Html,
    /// Text-ish bodies passed through verbatim.
    Text,
    /// Anything else (images, audio, video, PDF, archives) is refused.
    Unsupported,
}

/// Classify a `Content-Type` header (parameters ignored, case-insensitive).
pub fn classify_content_type(content_type: &str) -> BodyKind {
    // Media types are case-insensitive, and a server may shout them (`TEXT/HTML`).
    let essence = essence_of(content_type).to_ascii_lowercase();
    match essence.as_str() {
        "text/html" | "application/xhtml+xml" => BodyKind::Html,
        "application/json" | "application/xml" => BodyKind::Text,
        other if other.starts_with("text/") => BodyKind::Text,
        other if other.ends_with("+json") || other.ends_with("+xml") => BodyKind::Text,
        _ => BodyKind::Unsupported,
    }
}

/// The bare media type of a `Content-Type`: lowercased, parameters stripped.
pub fn essence_of(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or("").trim()
}

/// The `charset` parameter of a `Content-Type`, if it declares one.
pub fn charset_of(content_type: &str) -> Option<String> {
    for parameter in content_type.split(';').skip(1) {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("charset") {
            let value = value.trim().trim_matches('"').trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Decode a body with the declared charset (UTF-8 when none is declared).
///
/// An unknown or invalid charset label is an error rather than a lossy guess: a page that
/// declares a decoder this harness does not have would otherwise enter the model's context as
/// mojibake.
pub fn decode_body(bytes: &[u8], charset: Option<&str>) -> Result<String, FetchError> {
    match charset {
        None => Ok(encoding_rs::UTF_8.decode(bytes).0.into_owned()),
        Some(label) => match encoding_rs::Encoding::for_label(label.as_bytes()) {
            Some(encoding) => Ok(encoding.decode(bytes).0.into_owned()),
            None => Err(FetchError::UnsupportedCharset { charset: label.to_string() }),
        },
    }
}

/// Read a response body, stopping at `max_bytes`. The flag says whether it was cut.
///
/// The decision per chunk is [`chunk_budget`], so the byte cap itself is a tested rule rather than
/// a detail of this loop: a body may be *exactly* the cap (that is not a truncation — nothing was
/// lost), and a body that crosses it keeps the bytes up to the cap and not one more.
async fn read_capped(response: &mut reqwest::Response, max_bytes: usize) -> Result<(Vec<u8>, bool), FetchError> {
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| FetchError::Transport { message: err.to_string() })? {
        let (take, exhausted) = chunk_budget(bytes.len(), chunk.len(), max_bytes);
        bytes.extend_from_slice(&chunk[..take]);
        if exhausted {
            return Ok((bytes, true));
        }
    }
    Ok((bytes, false))
}

/// How many bytes of an incoming chunk to keep, and whether the budget is exhausted.
///
/// `have` bytes are already collected, `incoming` have just arrived, and `max` is the cap. A chunk
/// that lands exactly on the cap is kept whole and is *not* a truncation: the reader cannot yet
/// know whether more follows, and the next chunk (if any) reports the cut.
fn chunk_budget(have: usize, incoming: usize, max: usize) -> (usize, bool) {
    if have.saturating_add(incoming) > max {
        (max.saturating_sub(have), true)
    } else {
        (incoming, false)
    }
}

/// Decide the next hop of a redirect, or why the hop is refused (spec §3.4).
///
/// Three rules, in order: the hop budget, the target's own validity (scheme and credentials), and
/// the same-origin test against the **initial** URL — a redirect may change a path or a query,
/// never the origin, because a new origin must be fetched explicitly so it gets its own DNS
/// resolution and address validation (and its own fresh call by the model).
///
/// Pure on purpose: the rule is the security-relevant part, and this way it is tested without a
/// network.
fn redirect_target(initial: &Url, current: &Url, location: &str, hops: usize, limits: &FetchLimits) -> Result<Url, FetchError> {
    if hops >= limits.max_redirects {
        return Err(FetchError::TooManyRedirects { max: limits.max_redirects });
    }
    let target = current
        .join(location)
        .map_err(|_| FetchError::Transport { message: format!("invalid redirect location {location:?}") })?;
    // The hop's own URL must be clean: an http(s) scheme and no embedded credentials.
    crate::url_guard::validate_url(target.as_str(), limits.max_url_chars).map_err(FetchError::Blocked)?;
    if !crate::url_guard::same_origin(initial, &target) {
        return Err(FetchError::CrossOriginRedirect { from: initial.clone(), to: target });
    }
    Ok(target)
}

/// Map a reqwest failure onto the model-facing error.
///
/// A TLS/certificate failure is called what it is — the model (and the operator reading the
/// transcript) can tell "your certificate is expired" from "the host is unreachable", and only the
/// first one is worth retrying later. Everything else keeps the transport's own message, which is
/// where the useful detail lives.
fn transport_error(err: reqwest::Error, timeout: Duration) -> FetchError {
    if err.is_timeout() {
        return FetchError::Timeout { millis: timeout.as_millis() as u64 };
    }
    FetchError::Transport { message: classify_transport_message(&err.to_string()) }
}

/// Name a TLS failure for what it is, and leave every other transport message alone.
fn classify_transport_message(message: &str) -> String {
    let lowered = message.to_ascii_lowercase();
    let tls = ["certificate", "tls", "handshake", "ssl"].iter().any(|needle| lowered.contains(needle));
    if tls {
        format!("SSL/TLS handshake failed: {message}")
    } else {
        message.to_string()
    }
}

/// Ask DNS64 for this network's NAT64 prefix (RFC 7050). Best-effort: any failure is `None`.
async fn discover_nat64_prefix() -> Option<Ipv6Addr> {
    let lookup = tokio::time::timeout(NAT64_DISCOVERY_TIMEOUT, tokio::net::lookup_host((NAT64_DISCOVERY_HOST, 80)))
        .await
        .ok()?
        .ok()?;
    for address in lookup {
        let IpAddr::V6(v6) = address.ip() else {
            continue;
        };
        let embedded = Ipv4Addr::from((u128::from(v6) & 0xffff_ffff) as u32);
        if !IPV4ONLY_EMBEDDED.contains(&embedded) {
            continue;
        }
        let prefix = Ipv6Addr::from(u128::from(v6) & !0xffff_ffffu128);
        if prefix != crate::url_guard::NAT64_WELL_KNOWN_PREFIX {
            return Some(prefix);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types_are_classified_by_essence() {
        assert_eq!(classify_content_type("text/html"), BodyKind::Html);
        assert_eq!(classify_content_type("text/html; charset=utf-8"), BodyKind::Html);
        assert_eq!(classify_content_type("TEXT/HTML;CHARSET=UTF-8"), BodyKind::Html);
        assert_eq!(classify_content_type("  application/xhtml+xml "), BodyKind::Html);

        assert_eq!(classify_content_type("text/plain"), BodyKind::Text);
        assert_eq!(classify_content_type("text/markdown"), BodyKind::Text);
        assert_eq!(classify_content_type("text/csv; charset=iso-8859-1"), BodyKind::Text);
        assert_eq!(classify_content_type("application/json"), BodyKind::Text);
        assert_eq!(classify_content_type("application/ld+json"), BodyKind::Text);
        assert_eq!(classify_content_type("application/xml"), BodyKind::Text);
        assert_eq!(classify_content_type("application/rss+xml"), BodyKind::Text);

        // The spec's rejection list.
        assert_eq!(classify_content_type("application/pdf"), BodyKind::Unsupported);
        assert_eq!(classify_content_type("image/png"), BodyKind::Unsupported);
        assert_eq!(classify_content_type("audio/mpeg"), BodyKind::Unsupported);
        assert_eq!(classify_content_type("video/mp4"), BodyKind::Unsupported);
        assert_eq!(classify_content_type("application/octet-stream"), BodyKind::Unsupported);
        assert_eq!(classify_content_type(""), BodyKind::Unsupported);
    }

    #[test]
    fn the_charset_parameter_is_read_from_the_header() {
        assert_eq!(charset_of("text/html; charset=utf-8").as_deref(), Some("utf-8"));
        assert_eq!(charset_of("text/html;charset=ISO-8859-1").as_deref(), Some("ISO-8859-1"));
        assert_eq!(charset_of("text/html; charset=\"utf-8\"; boundary=x").as_deref(), Some("utf-8"));
        assert_eq!(charset_of("text/html").as_deref(), None);
        assert_eq!(charset_of("text/html; charset=").as_deref(), None);
        assert_eq!(charset_of("text/html; foo=bar").as_deref(), None);
    }

    #[test]
    fn bodies_decode_with_the_declared_charset_and_refuse_unknown_ones() {
        assert_eq!(decode_body(b"hello", None).unwrap(), "hello");
        assert_eq!(decode_body("héllo".as_bytes(), Some("utf-8")).unwrap(), "héllo");
        // Latin-1: 0xE9 is 'é'.
        assert_eq!(decode_body(&[b'h', 0xE9, b'l'], Some("iso-8859-1")).unwrap(), "hél");
        assert_eq!(decode_body(&[b'h', 0xE9, b'l'], Some("latin1")).unwrap(), "hél");
        assert_eq!(
            decode_body(b"x", Some("klingon-9")),
            Err(FetchError::UnsupportedCharset { charset: "klingon-9".into() }),
            "an unknown charset is an error, never a lossy guess"
        );
    }

    #[test]
    fn a_pinned_resolver_only_answers_for_the_host_it_was_built_for() {
        // Driving the resolver directly is the cheapest way to pin the fail-closed arm: the
        // transport must never fall back to the system resolver for an unpinned name.
        let mut pinned = HashMap::new();
        pinned.insert("example.com".to_string(), vec!["93.184.216.34:443".parse().unwrap()]);
        let resolver = PinnedResolver { pinned };
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let resolved = runtime.block_on(async { resolver.resolve("example.com".parse().unwrap()).await });
        let addresses: Vec<SocketAddr> = resolved.expect("pinned").collect();
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0].to_string(), "93.184.216.34:443");

        let blocked = runtime.block_on(async { resolver.resolve("evil.example".parse().unwrap()).await });
        let Err(error) = blocked else {
            panic!("an unpinned name must not resolve");
        };
        assert!(error.to_string().contains("no validated address"));
    }

    #[test]
    fn a_redirect_is_followed_only_within_the_origin_and_only_so_far() {
        let limits = FetchLimits::default();
        let initial = Url::parse("https://a.com/docs").unwrap();

        // A path change (and a relative one) is the same origin: followed.
        let current = Url::parse("https://a.com/docs").unwrap();
        assert_eq!(
            redirect_target(&initial, &current, "/docs/", 0, &limits).unwrap().as_str(),
            "https://a.com/docs/"
        );
        assert_eq!(
            redirect_target(&initial, &current, "guide.html", 0, &limits).unwrap().as_str(),
            "https://a.com/guide.html",
            "a relative Location resolves against the URL that answered (standard URL resolution)"
        );
        assert_eq!(
            redirect_target(&initial, &current, "https://a.com:443/other", 0, &limits).unwrap().as_str(),
            "https://a.com/other",
            "the default port is the same origin"
        );

        // Everything else is a different origin, and refused with the sentence the model acts on.
        for target in ["https://b.com/docs", "http://a.com/docs", "https://a.com:8443/docs", "https://sub.a.com/docs"] {
            let error = redirect_target(&initial, &current, target, 0, &limits).expect_err(target);
            match error {
                FetchError::CrossOriginRedirect { from, to } => {
                    assert_eq!(from.as_str(), "https://a.com/docs");
                    assert_eq!(to.as_str(), target);
                }
                other => panic!("{target}: {other:?}"),
            }
        }

        // The hop budget is the deployment's, and it is checked before the target is even read.
        assert!(redirect_target(&initial, &current, "/x", limits.max_redirects - 1, &limits).is_ok());
        assert_eq!(
            redirect_target(&initial, &current, "/x", limits.max_redirects, &limits),
            Err(FetchError::TooManyRedirects { max: limits.max_redirects }),
            "the last permitted hop is followed; the next one is refused"
        );
        let tight = FetchLimits { max_redirects: 0, ..Default::default() };
        assert_eq!(redirect_target(&initial, &current, "/x", 0, &tight), Err(FetchError::TooManyRedirects { max: 0 }));

        // A hop that is not a fetchable URL is a policy refusal, not a redirect: a page must not
        // be able to steer the harness at another scheme or at credentials.
        for bad in ["file:///etc/passwd", "ftp://a.com/x", "https://user:pw@a.com/x"] {
            assert!(matches!(redirect_target(&initial, &current, bad, 0, &limits), Err(FetchError::Blocked(_))), "{bad}");
        }
        // A Location that is not a URL at all is a transport-level problem.
        assert!(matches!(
            redirect_target(&initial, &current, "http://[", 0, &limits),
            Err(FetchError::Transport { .. })
        ));
    }

    #[test]
    fn the_byte_cap_keeps_exactly_the_budget_and_flags_what_it_dropped() {
        // The spec's `maxResponseBytes`: reading stops at the cap and the result says it was cut —
        // a 5 MB body must never become a 6 MB one in the model's context.
        assert_eq!(chunk_budget(0, 10, 100), (10, false));
        assert_eq!(chunk_budget(0, 100, 100), (100, false), "landing exactly on the cap is not a truncation");
        assert_eq!(chunk_budget(90, 10, 100), (10, false));
        assert_eq!(chunk_budget(90, 11, 100), (10, true), "one byte over: keep the budget, drop the rest");
        assert_eq!(chunk_budget(0, 10, 0), (0, true), "a zero cap reads nothing");
        assert_eq!(chunk_budget(100, 1, 100), (0, true), "already at the cap");
        // Saturating, so a nonsensical pair cannot wrap around into a huge read.
        assert_eq!(chunk_budget(usize::MAX, 1, 10), (0, true));
    }

    #[test]
    fn a_tls_failure_is_named_as_one() {
        // The spec's vocabulary for the certificate case, and the transport's own words for
        // everything else — a model deciding whether to retry needs to tell them apart.
        assert_eq!(
            classify_transport_message("error trying to connect: invalid peer certificate: Expired"),
            "SSL/TLS handshake failed: error trying to connect: invalid peer certificate: Expired"
        );
        assert!(classify_transport_message("TLS handshake failed").starts_with("SSL/TLS handshake failed: "));
        assert_eq!(
            classify_transport_message("error sending request: connection refused"),
            "error sending request: connection refused"
        );
        let named = FetchError::Transport { message: classify_transport_message("certificate has expired") };
        assert!(named.message().starts_with("web request failed: SSL/TLS handshake failed: "));
    }

    #[test]
    fn a_transport_failure_reads_as_a_timeout_when_it_was_one() {
        // Building the error by hand is not possible for reqwest::Error, so this pins the
        // classification rule the read path uses: only `is_timeout` becomes the timeout sentence,
        // everything else stays a transport failure with the underlying message.
        let timeout = Duration::from_millis(30_000);
        assert_eq!(FetchError::Timeout { millis: timeout.as_millis() as u64 }.message(), "fetch timed out after 30000ms");
        let other = FetchError::Transport { message: "connection refused".into() };
        assert_eq!(other.message(), "web request failed: connection refused");
    }

    #[test]
    fn every_error_variant_has_a_sentence_the_model_can_act_on() {
        use crate::url_guard::UrlRejection;
        let cases = [
            (FetchError::Blocked(UrlRejection::NotPublic { address: "127.0.0.1".parse().unwrap(), category: "loopback" }), "destination IP is not a public address"),
            (FetchError::NoAddresses { host: "nope.invalid".into() }, "hostname \"nope.invalid\" resolved to no addresses"),
            (FetchError::UnsupportedContentType { content_type: "application/pdf".into() }, "unsupported content type \"application/pdf\" (only html and text bodies are supported)"),
            (FetchError::MissingContentType, "response missing Content-Type header"),
            (FetchError::UnsupportedCharset { charset: "x".into() }, "unsupported charset \"x\""),
            (FetchError::TooManyRedirects { max: 5 }, "maximum redirect limit of 5 exceeded"),
            (
                FetchError::CrossOriginRedirect {
                    from: Url::parse("https://a.com").unwrap(),
                    to: Url::parse("https://b.com").unwrap(),
                },
                "cross-origin redirect from https://a.com/ to https://b.com/ blocked. Call web_fetch directly with the new URL.",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.message(), expected);
        }
    }
}
