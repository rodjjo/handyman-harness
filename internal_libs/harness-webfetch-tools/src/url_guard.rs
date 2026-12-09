//! URL validation and the SSRF address policy — everything that is decided *before* a socket
//! exists.
//!
//! Two layers, both here so they can be tested without a network:
//!
//! 1. **Syntactic**: an absolute `http`/`https` URL, at most [`crate::limits::FetchLimits::max_url_chars`]
//!    characters, with no embedded `user:password@` (credentials in a URL are a leak and a
//!    redirect trick).
//! 2. **Address**: every IP the hostname resolves to must be *global public unicast*. The
//!    forbidden ranges below are the ones an agent could otherwise use to reach the host's own
//!    services (loopback), the operator's intranet (RFC 1918, IPv6 ULA), the cloud instance
//!    metadata service (`169.254.0.0/16` — the classic credential-theft pivot), or a carrier's
//!    internal network (CGNAT). If *any* address is forbidden the whole fetch is refused, so a
//!    hostname that resolves to a public address *and* a private one cannot be used to race the
//!    check.
//!
//! NAT64/DNS64 environments synthesize IPv6 addresses that *embed* an IPv4 destination. Those
//! are unwrapped and the embedded IPv4 is judged by the same table — otherwise `64:ff9b::7f00:1`
//! would walk straight to loopback. The well-known prefix (`64:ff9b::/96`, RFC 6052) is handled
//! here; a network-specific prefix is discovered by the transport and passed in
//! ([`validate_addresses_with_prefix`]).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use reqwest::Url;

/// Why a URL (or the address it resolves to) was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlRejection {
    /// No `url` argument at all.
    Missing,
    /// The argument was empty or whitespace.
    Empty,
    /// Longer than the deployment's ceiling.
    TooLong { max: usize },
    /// Not a URL that could be parsed.
    Invalid { input: String },
    /// A scheme other than `http`/`https`.
    UnsupportedScheme { scheme: String },
    /// A `user:password@` component.
    Credentials,
    /// An address in a range the harness refuses to reach.
    NotPublic { address: IpAddr, category: &'static str },
    /// The hostname resolved to nothing.
    NoAddresses { host: String },
}

impl UrlRejection {
    /// The sentence the model reads. Each one distinguishes *what* was wrong, because the model
    /// is expected to correct course (use another URL) rather than retry blindly.
    pub fn message(&self) -> String {
        match self {
            UrlRejection::Missing => "url must be a non-empty string".to_string(),
            UrlRejection::Empty => "url must be a non-empty string".to_string(),
            UrlRejection::TooLong { max } => format!("URL exceeds the maximum length of {max}"),
            UrlRejection::Invalid { input } => format!("invalid URL: {input}"),
            UrlRejection::UnsupportedScheme { scheme } => {
                format!("unsupported URL scheme \"{scheme}\" (only http and https are allowed)")
            }
            UrlRejection::Credentials => "credentials in URLs are not allowed".to_string(),
            UrlRejection::NotPublic { .. } => "destination IP is not a public address".to_string(),
            UrlRejection::NoAddresses { host } => format!("hostname \"{host}\" resolved to no addresses"),
        }
    }

    /// The transport-policy sentence, when the refusal came from an address rather than the URL
    /// text. Kept separate so an operator's logs can say *which* range was hit while the model
    /// gets the same non-enumerating sentence (an attacker must not learn the network layout).
    pub fn detail(&self) -> Option<String> {
        match self {
            UrlRejection::NotPublic { address, category } => Some(format!("{address} is {category}")),
            _ => None,
        }
    }
}

impl std::fmt::Display for UrlRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for UrlRejection {}

/// Parse and validate a model-supplied URL.
///
/// `max_chars` is the deployment's ceiling ([`crate::limits::FetchLimits::max_url_chars`]).
pub fn validate_url(raw: &str, max_chars: usize) -> Result<Url, UrlRejection> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UrlRejection::Empty);
    }
    if trimmed.chars().count() > max_chars {
        return Err(UrlRejection::TooLong { max: max_chars });
    }
    let url = Url::parse(trimmed).map_err(|_| UrlRejection::Invalid { input: trimmed.to_string() })?;
    match url.scheme() {
        "http" | "https" => {}
        other => return Err(UrlRejection::UnsupportedScheme { scheme: other.to_string() }),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(UrlRejection::Credentials);
    }
    if url.host_str().is_none() {
        return Err(UrlRejection::Invalid { input: trimmed.to_string() });
    }
    Ok(url)
}

/// Whether two URLs share an origin: scheme, hostname and port must all match.
///
/// This is the redirect policy's whole rule (spec §3.4). `Url::port_or_known_default` is what
/// makes `http://a.com` and `http://a.com:80` the same origin, and `https://a.com` a different
/// one.
pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

/// The forbidden range an address falls in, or `None` when it is global public unicast.
///
/// IPv4-mapped IPv6 (`::ffff:0:0/96`) and the well-known NAT64 prefix (`64:ff9b::/96`) are
/// unwrapped so their embedded IPv4 is judged — an attacker must not be able to reach loopback
/// by writing it as an IPv6 address.
pub fn address_category(address: IpAddr) -> Option<&'static str> {
    address_category_with_prefix(address, None)
}

/// [`address_category`], with a network-discovered NAT64 prefix (the first 96 bits of the
/// synthesized range) applied as well.
pub fn address_category_with_prefix(address: IpAddr, nat64_prefix: Option<Ipv6Addr>) -> Option<&'static str> {
    match address {
        IpAddr::V4(v4) => category_v4(v4),
        IpAddr::V6(v6) => {
            // IPv4-mapped: the address *is* an IPv4 destination behind an IPv6 spelling.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return category_v4(v4).map(|category| match category {
                    // Keep the v4 verdict, but say how it was reached: the log line is what an
                    // operator reads when a fetch is refused.
                    other => other,
                });
            }
            if let Some(v4) = embedded_nat64(v6, NAT64_WELL_KNOWN_PREFIX) {
                return category_v4(v4);
            }
            if let Some(prefix) = nat64_prefix {
                if let Some(v4) = embedded_nat64(v6, prefix) {
                    return category_v4(v4);
                }
            }
            category_v6(v6)
        }
    }
}

/// The well-known NAT64 prefix, `64:ff9b::/96` (RFC 6052 §2.1).
pub const NAT64_WELL_KNOWN_PREFIX: Ipv6Addr = Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0);

/// If `address` sits under `prefix`/96, the IPv4 address it embeds.
pub fn embedded_nat64(address: Ipv6Addr, prefix: Ipv6Addr) -> Option<Ipv4Addr> {
    let (a, p) = (u128::from(address), u128::from(prefix));
    if a >> 32 != p >> 32 {
        return None;
    }
    let embedded = (a & 0xffff_ffff) as u32;
    Some(Ipv4Addr::from(embedded))
}

/// Refuse the fetch when **any** resolved address is forbidden.
pub fn validate_addresses(addresses: &[IpAddr]) -> Result<(), UrlRejection> {
    validate_addresses_with_prefix(addresses, None)
}

/// [`validate_addresses`] with a discovered NAT64 prefix.
pub fn validate_addresses_with_prefix(addresses: &[IpAddr], nat64_prefix: Option<Ipv6Addr>) -> Result<(), UrlRejection> {
    for address in addresses {
        if let Some(category) = address_category_with_prefix(*address, nat64_prefix) {
            return Err(UrlRejection::NotPublic { address: *address, category });
        }
    }
    Ok(())
}

/// The forbidden IPv4 ranges. `None` means the address is public.
fn category_v4(v4: Ipv4Addr) -> Option<&'static str> {
    const RANGES: &[([u8; 4], u32, &str)] = &[
        ([0, 0, 0, 0], 8, "in the \"this network\" range (0.0.0.0/8)"),
        ([10, 0, 0, 0], 8, "in the private range (RFC 1918)"),
        ([100, 64, 0, 0], 10, "in the carrier-grade NAT (CGNAT) range (RFC 6598)"),
        ([127, 0, 0, 0], 8, "loopback"),
        ([169, 254, 0, 0], 16, "in the link-local range (cloud metadata)"),
        ([172, 16, 0, 0], 12, "in the private range (RFC 1918)"),
        ([192, 0, 0, 0], 24, "in the IETF protocol-assignment range"),
        ([192, 0, 2, 0], 24, "in a documentation range"),
        ([192, 168, 0, 0], 16, "in the private range (RFC 1918)"),
        ([198, 18, 0, 0], 15, "in the benchmarking range"),
        ([198, 51, 100, 0], 24, "in a documentation range"),
        ([203, 0, 113, 0], 24, "in a documentation range"),
        ([224, 0, 0, 0], 4, "in the multicast range"),
        ([240, 0, 0, 0], 4, "in the reserved range"),
    ];
    let value = u32::from(v4);
    RANGES.iter().find(|(base, bits, _)| in_u32(value, u32::from(Ipv4Addr::from(*base)), *bits)).map(|(_, _, name)| *name)
}

/// The forbidden IPv6 ranges (IPv4-mapped and NAT64 forms are unwrapped before this runs).
fn category_v6(v6: Ipv6Addr) -> Option<&'static str> {
    if v6.is_unspecified() {
        return Some("the unspecified address");
    }
    if v6.is_loopback() {
        return Some("loopback");
    }
    const RANGES: &[([u16; 8], u32, &str)] = &[
        ([0x2001, 0x0db8, 0, 0, 0, 0, 0, 0], 32, "in a documentation range"),
        ([0xfc00, 0, 0, 0, 0, 0, 0, 0], 7, "in the unique-local range (RFC 4193)"),
        ([0xfe80, 0, 0, 0, 0, 0, 0, 0], 10, "in the link-local range"),
        ([0xff00, 0, 0, 0, 0, 0, 0, 0], 8, "in the multicast range"),
    ];
    let value = u128::from(v6);
    RANGES.iter().find(|(base, bits, _)| in_u128(value, u128::from(Ipv6Addr::from(*base)), *bits)).map(|(_, _, name)| *name)
}

/// Whether the top `bits` bits of `value` match `base`.
fn in_u32(value: u32, base: u32, bits: u32) -> bool {
    if bits == 0 {
        return true;
    }
    let mask = u32::MAX << (32 - bits);
    value & mask == base & mask
}

/// Whether the top `bits` bits of `value` match `base`.
fn in_u128(value: u128, base: u128, bits: u32) -> bool {
    if bits == 0 {
        return true;
    }
    let mask = u128::MAX << (128 - bits);
    value & mask == base & mask
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(raw: &str) -> Url {
        validate_url(raw, 2_048).expect("valid")
    }

    #[test]
    fn a_url_is_absolute_http_or_https_without_credentials() {
        assert_eq!(ok("https://docs.example.com/api?x=1#frag").scheme(), "https");
        assert_eq!(ok("  http://example.com  ").host_str(), Some("example.com"));

        assert_eq!(validate_url("", 2_048), Err(UrlRejection::Empty));
        assert_eq!(validate_url("   ", 2_048), Err(UrlRejection::Empty));
        assert_eq!(validate_url("file:///etc/passwd", 2_048), Err(UrlRejection::UnsupportedScheme { scheme: "file".into() }));
        assert_eq!(
            validate_url("ftp://example.com", 2_048),
            Err(UrlRejection::UnsupportedScheme { scheme: "ftp".into() })
        );
        assert_eq!(validate_url("http://user:pw@example.com", 2_048), Err(UrlRejection::Credentials));
        assert_eq!(validate_url("http://user@example.com", 2_048), Err(UrlRejection::Credentials));
        assert!(matches!(validate_url("not a url", 2_048), Err(UrlRejection::Invalid { .. })));
        assert_eq!(
            validate_url("https://example.com", 10),
            Err(UrlRejection::TooLong { max: 10 }),
            "the ceiling counts characters, not bytes"
        );
        // Multi-byte characters count once each.
        assert!(validate_url("https://example.com/ünïcödé", 30).is_ok());
    }

    #[test]
    fn the_messages_are_the_ones_the_model_acts_on() {
        assert_eq!(UrlRejection::Missing.message(), "url must be a non-empty string");
        assert_eq!(UrlRejection::Empty.message(), "url must be a non-empty string");
        assert_eq!(UrlRejection::TooLong { max: 2_048 }.message(), "URL exceeds the maximum length of 2048");
        assert_eq!(
            UrlRejection::UnsupportedScheme { scheme: "gopher".into() }.message(),
            "unsupported URL scheme \"gopher\" (only http and https are allowed)"
        );
        assert_eq!(UrlRejection::Credentials.message(), "credentials in URLs are not allowed");
        assert_eq!(UrlRejection::Invalid { input: "x".into() }.message(), "invalid URL: x");
        assert_eq!(UrlRejection::NoAddresses { host: "nope.invalid".into() }.message(), "hostname \"nope.invalid\" resolved to no addresses");
        // The model gets one sentence; the operator's log gets the range.
        let blocked = UrlRejection::NotPublic { address: "127.0.0.1".parse().unwrap(), category: "loopback" };
        assert_eq!(blocked.message(), "destination IP is not a public address");
        assert_eq!(blocked.detail().as_deref(), Some("127.0.0.1 is loopback"));
    }

    #[test]
    fn the_origins_the_redirect_policy_compares() {
        assert!(same_origin(&ok("https://a.com/x"), &ok("https://a.com/y")));
        assert!(same_origin(&ok("https://a.com"), &ok("https://a.com:443/")), "the default port is the same origin");
        assert!(!same_origin(&ok("https://a.com"), &ok("http://a.com")), "a scheme change is a new origin");
        assert!(!same_origin(&ok("https://a.com"), &ok("https://a.com:8443")));
        assert!(!same_origin(&ok("https://a.com"), &ok("https://b.com")));
        assert!(!same_origin(&ok("https://a.com"), &ok("https://sub.a.com")));
    }

    #[test]
    fn private_and_local_addresses_are_refused() {
        // The table from the spec's §3.1, one representative per row.
        let forbidden = [
            ("127.0.0.1", "loopback"),
            ("127.9.9.9", "loopback"),
            ("10.0.0.1", "RFC 1918"),
            ("172.16.0.1", "RFC 1918"),
            ("172.31.255.255", "RFC 1918"),
            ("192.168.1.1", "RFC 1918"),
            ("169.254.169.254", "metadata"),
            ("100.64.0.1", "CGNAT"),
            ("0.0.0.0", "this network"),
            ("224.0.0.1", "multicast"),
            ("240.0.0.1", "reserved"),
            ("255.255.255.255", "reserved"),
            ("192.0.2.5", "documentation"),
            ("198.18.0.1", "benchmarking"),
            ("::1", "loopback"),
            ("::", "unspecified"),
            ("fe80::1", "link-local"),
            ("fc00::1", "unique-local"),
            ("fd12:3456::1", "unique-local"),
            ("ff02::1", "multicast"),
            ("2001:db8::1", "documentation"),
        ];
        for (text, expectation) in forbidden {
            let address: IpAddr = text.parse().unwrap();
            let category = address_category(address).unwrap_or_else(|| panic!("{text} must be refused"));
            assert!(category.contains(expectation), "{text}: {category} should mention {expectation}");
            assert_eq!(
                validate_addresses(&[address]),
                Err(UrlRejection::NotPublic { address, category }),
                "{text} must be refused by the batch check"
            );
        }
    }

    #[test]
    fn public_addresses_are_allowed() {
        for text in ["1.1.1.1", "8.8.8.8", "93.184.216.34", "2606:4700:4700::1111", "2a00:1450:4001:80f::200e"] {
            let address: IpAddr = text.parse().unwrap();
            assert_eq!(address_category(address), None, "{text} is public");
            assert!(validate_addresses(&[address]).is_ok());
        }
    }

    #[test]
    fn one_forbidden_address_refuses_the_whole_host() {
        // The rebinding/round-robin trick: a name that answers with a public address *and* a
        // private one must not be reachable, whichever the client would have picked.
        let mixed: Vec<IpAddr> = vec!["93.184.216.34".parse().unwrap(), "127.0.0.1".parse().unwrap()];
        assert!(matches!(validate_addresses(&mixed), Err(UrlRejection::NotPublic { .. })));
        let reverse: Vec<IpAddr> = vec!["10.0.0.5".parse().unwrap(), "93.184.216.34".parse().unwrap()];
        assert!(matches!(validate_addresses(&reverse), Err(UrlRejection::NotPublic { .. })));
        assert!(validate_addresses(&[]).is_ok(), "an empty set is the caller's DnsFailure, not a policy refusal");
    }

    #[test]
    fn addresses_that_embed_an_ipv4_are_unwrapped_before_the_judgement() {
        // `::ffff:127.0.0.1` is loopback written as IPv6, and `64:ff9b::7f00:1` is what a NAT64
        // gateway synthesizes for it: neither may slip through as "an IPv6 address".
        for text in ["::ffff:127.0.0.1", "::ffff:10.0.0.1", "::ffff:169.254.169.254", "64:ff9b::7f00:1", "64:ff9b::a00:1"] {
            let address: IpAddr = text.parse().unwrap();
            assert!(address_category(address).is_some(), "{text} embeds a forbidden IPv4 address");
        }
        // …while a NAT64 address that embeds a *public* IPv4 is fine.
        let public: IpAddr = "64:ff9b::5db8:d822".parse().unwrap(); // 93.184.216.34
        assert_eq!(address_category(public), None);
        assert_eq!(embedded_nat64("64:ff9b::5db8:d822".parse().unwrap(), NAT64_WELL_KNOWN_PREFIX), Some("93.184.216.34".parse().unwrap()));
        assert_eq!(embedded_nat64("2606:4700::1111".parse().unwrap(), NAT64_WELL_KNOWN_PREFIX), None);
    }

    #[test]
    fn a_network_specific_nat64_prefix_is_honoured_too() {
        // A network whose DNS64 synthesizes under 2001:db8:64::/96 (the operator's own prefix,
        // discovered by the transport) must be judged by the embedded IPv4 as well.
        let prefix: Ipv6Addr = "2001:4860:abcd::".parse().unwrap();
        let loopback: IpAddr = "2001:4860:abcd::7f00:1".parse().unwrap();
        assert_eq!(address_category(loopback), None, "without the prefix it looks like an ordinary IPv6 address");
        assert!(address_category_with_prefix(loopback, Some(prefix)).is_some());
        assert!(matches!(
            validate_addresses_with_prefix(&[loopback], Some(prefix)),
            Err(UrlRejection::NotPublic { .. })
        ));
        let public: IpAddr = "2001:4860:abcd::5db8:d822".parse().unwrap();
        assert_eq!(address_category_with_prefix(public, Some(prefix)), None);
    }
}
