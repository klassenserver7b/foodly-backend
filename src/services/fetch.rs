//! SSRF-guarded download of foreign pages and images for the URL import
//! (Foodly-FE #477).
//!
//! Only `http`/`https`. Every hop (the first URL and each redirect target) is
//! checked before it is requested: IP literals directly, host names after DNS
//! resolution. The client's own resolver filters the same way, so a name that
//! resolves differently on the second lookup (DNS rebinding) still cannot
//! reach a private address. Redirects are followed by hand (max.
//! [`MAX_REDIRECTS`]), the whole download has one deadline, and the body is
//! read in chunks so an oversized response is cut off at the limit.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::{Url, header};

/// Redirects followed per download; one more fails with [`FetchError::Failed`].
pub const MAX_REDIRECTS: usize = 5;
/// Deadline for the whole download: DNS, every hop and the body.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a download failed; mapped to the `IMPORT_*` error codes by the handler.
#[derive(Debug, PartialEq, Eq)]
pub enum FetchError {
    /// Not an absolute `http`/`https` URL (also a redirect to one).
    InvalidUrl,
    /// The target (or a redirect target) is a private, loopback, link-local
    /// or otherwise non-public address.
    Blocked,
    /// No answer, a non-2xx status, too many redirects or the deadline passed.
    Failed,
    /// The body is larger than allowed.
    TooLarge,
    /// The response is not of the expected kind (`Content-Type`).
    WrongType,
}

/// A downloaded body with the final URL (after redirects).
pub struct Fetched {
    /// The address after redirects.
    pub url: Url,
    /// The raw `Content-Type` header (may be empty).
    pub content_type: String,
    pub body: Vec<u8>,
}

/// What the import may fetch: the addresses exempt from the private-address
/// block (empty in production; tests allow their local server).
#[derive(Clone, Debug, Default)]
pub struct FetchPolicy {
    pub allowed_private: Arc<[IpAddr]>,
}

impl FetchPolicy {
    /// Reads `IMPORT_ALLOW_PRIVATE_IPS` (comma-separated IPs). Unset or empty:
    /// every non-public address is blocked.
    #[must_use]
    pub fn from_env() -> Self {
        let allowed: Vec<IpAddr> = std::env::var("IMPORT_ALLOW_PRIVATE_IPS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .map(canonical)
            .collect();
        Self {
            allowed_private: allowed.into(),
        }
    }

    fn permits(&self, ip: IpAddr) -> bool {
        is_public(ip) || self.allowed_private.contains(&canonical(ip))
    }
}

/// IPv4-mapped/-compatible IPv6 addresses are judged by their IPv4 part.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    }
}

/// `true` for globally routable unicast addresses only.
#[must_use]
pub fn is_public(ip: IpAddr) -> bool {
    match canonical(ip) {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        // 100.64.0.0/10 carrier-grade NAT, 192.0.0.0/24 protocol assignments,
        // 198.18.0.0/15 benchmarking, 240.0.0.0/4 reserved
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && ip.octets()[2] == 0)
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    let first = seg[0];
    let o = ip.octets();
    // Forms that embed an IPv4 address are judged by it: NAT64 64:ff9b::/96,
    // IPv4-translated ::ffff:0:0/96, and 6to4 2002::/16 (bits 16–47).
    if seg[..6] == [0x64, 0xff9b, 0, 0, 0, 0] || seg[..6] == [0, 0, 0, 0, 0xffff, 0] {
        return is_public_v4(Ipv4Addr::new(o[12], o[13], o[14], o[15]));
    }
    if first == 0x2002 {
        return is_public_v4(Ipv4Addr::new(o[2], o[3], o[4], o[5]));
    }
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (first & 0xfe00) == 0xfc00 // unique local fc00::/7
        || (first & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (first & 0xffc0) == 0xfec0 // site-local (deprecated) fec0::/10
        || first == 0x2001 && seg[1] == 0x0db8 // documentation
        || first == 0x2001 && seg[1] == 0 // Teredo 2001::/32
        || seg[..3] == [0x64, 0xff9b, 1] // local-use NAT64 64:ff9b:1::/48
        || seg[..4] == [0x100, 0, 0, 0] // discard 100::/64
        || seg[..6] == [0, 0, 0, 0, 0, 0]) // IPv4-compatible, ::/96
}

/// Parses `input` as an absolute `http`/`https` URL with a host.
///
/// # Errors
///
/// [`FetchError::InvalidUrl`] for anything else.
pub fn parse_url(input: &str) -> Result<Url, FetchError> {
    let url = Url::parse(input.trim()).map_err(|_| FetchError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(FetchError::InvalidUrl);
    }
    Ok(url)
}

/// Resolves the URL's host and rejects it if any address is not permitted.
async fn check_target(url: &Url, policy: &FetchPolicy) -> Result<(), FetchError> {
    let host = url.host_str().ok_or(FetchError::InvalidUrl)?;
    let port = url.port_or_known_default().ok_or(FetchError::InvalidUrl)?;
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<IpAddr> = match literal.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| FetchError::Failed)?
            .map(|a| a.ip())
            .collect(),
    };
    if addrs.is_empty() {
        return Err(FetchError::Failed);
    }
    if addrs.iter().all(|ip| policy.permits(*ip)) {
        Ok(())
    } else {
        Err(FetchError::Blocked)
    }
}

/// The client's resolver: only permitted addresses ever reach `connect`.
struct GuardedResolver(FetchPolicy);

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.0.clone();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|a| policy.permits(a.ip()))
                .collect();
            if addrs.is_empty() {
                return Err("address not permitted for import".into());
            }
            let addrs: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

fn client(policy: &FetchPolicy) -> Result<reqwest::Client, FetchError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(Arc::new(GuardedResolver(policy.clone())))
        .connect_timeout(FETCH_TIMEOUT)
        .user_agent(concat!(
            "Foodly/",
            env!("CARGO_PKG_VERSION"),
            " (recipe import)"
        ))
        .build()
        .map_err(|_| FetchError::Failed)
}

/// Downloads `input` under the import rules.
///
/// `accept` decides on the (lower-cased, parameter-free) `Content-Type`
/// before the body is read; `max_bytes` caps the body.
///
/// # Errors
///
/// See [`FetchError`].
pub async fn fetch(
    input: &str,
    policy: &FetchPolicy,
    max_bytes: usize,
    accept: fn(&str) -> bool,
) -> Result<Fetched, FetchError> {
    let url = parse_url(input)?;
    tokio::time::timeout(FETCH_TIMEOUT, fetch_inner(url, policy, max_bytes, accept))
        .await
        .map_err(|_| FetchError::Failed)?
}

async fn fetch_inner(
    mut url: Url,
    policy: &FetchPolicy,
    max_bytes: usize,
    accept: fn(&str) -> bool,
) -> Result<Fetched, FetchError> {
    let client = client(policy)?;
    let mut redirects = 0;
    let mut response = loop {
        check_target(&url, policy).await?;
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| FetchError::Failed)?;
        if !response.status().is_redirection() {
            break response;
        }
        redirects += 1;
        if redirects > MAX_REDIRECTS {
            return Err(FetchError::Failed);
        }
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or(FetchError::Failed)?;
        let next = url.join(location).map_err(|_| FetchError::InvalidUrl)?;
        url = parse_url(next.as_str())?;
    };

    if !response.status().is_success() {
        return Err(FetchError::Failed);
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !accept(&mime) {
        return Err(FetchError::WrongType);
    }
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(FetchError::TooLarge);
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| FetchError::Failed)? {
        if body.len() + chunk.len() > max_bytes {
            return Err(FetchError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Fetched {
        url,
        content_type,
        body,
    })
}

/// Decodes an HTML body: UTF-8 unless the `Content-Type` header or (without
/// a charset in the header) a `<meta charset>` in the first 2 KiB names a
/// Latin-1 charset (also used for windows-1252, which differs only in
/// 0x80–0x9F).
#[must_use]
pub fn decode_html(content_type: &str, body: &[u8]) -> String {
    let names_latin1 = |text: &str| {
        ["iso-8859-1", "latin1", "windows-1252", "cp1252"]
            .iter()
            .any(|cs| {
                text.contains(&format!("charset={cs}"))
                    || text.contains(&format!("charset=\"{cs}"))
                    || text.contains(&format!("charset='{cs}"))
            })
    };
    let header = content_type.to_ascii_lowercase();
    let latin1 = if header.contains("charset=") {
        names_latin1(&header)
    } else {
        let head = String::from_utf8_lossy(&body[..body.len().min(2048)]).to_ascii_lowercase();
        names_latin1(&head)
    };
    if latin1 {
        body.iter().map(|&b| char::from(b)).collect()
    } else {
        String::from_utf8_lossy(body).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn test_blocks_non_public_addresses() {
        for blocked in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a00:1",
            "::ffff:0:7f00:1",
            "2002:7f00:1::",
            "2002:a9fe:a9fe::1",
            "2001:0:4136:e378::1",
            "64:ff9b:1::1",
            "100::1",
        ] {
            assert!(!is_public(ip(blocked)), "{blocked} must be blocked");
        }
        for public in [
            "93.184.216.34",
            "1.1.1.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
            "2002:101:101::1",
        ] {
            assert!(is_public(ip(public)), "{public} must be allowed");
        }
    }

    #[test]
    fn test_allowlist_exempts_only_listed_addresses() {
        let policy = FetchPolicy {
            allowed_private: vec![ip("127.0.0.1")].into(),
        };
        assert!(policy.permits(ip("127.0.0.1")));
        assert!(policy.permits(ip("::ffff:127.0.0.1")));
        assert!(!policy.permits(ip("10.0.0.1")));
    }

    #[test]
    fn test_parse_url_accepts_http_and_https_only() {
        assert!(parse_url(" https://example.com/r ").is_ok());
        assert!(parse_url("http://example.com").is_ok());
        for bad in [
            "ftp://example.com",
            "file:///etc/passwd",
            "example.com",
            "",
            "data:text/html,x",
        ] {
            assert_eq!(parse_url(bad).unwrap_err(), FetchError::InvalidUrl, "{bad}");
        }
    }

    #[test]
    fn test_decode_html_latin1() {
        assert_eq!(
            decode_html("text/html; charset=ISO-8859-1", &[0x4b, 0xe4, 0x73, 0x65]),
            "Käse"
        );
        assert_eq!(decode_html("text/html", "Käse".as_bytes()), "Käse");
        let meta = b"<meta charset=\"ISO-8859-1\"><p>K\xe4se";
        assert!(decode_html("text/html", meta).ends_with("Käse"));
        // The header wins over the page.
        let utf8 = "<meta charset=latin1>Käse".as_bytes();
        assert!(decode_html("text/html; charset=utf-8", utf8).ends_with("Käse"));
    }
}
