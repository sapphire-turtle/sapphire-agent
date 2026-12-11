//! `page_fetch` — fetch a URL's page content with only read permission.
//!
//! The `curl` alternative from issue #266: with read permission alone the
//! agent could search (`web_search`) but not fetch a page it had found,
//! because fetching an arbitrary URL meant `curl` through `shell`. This
//! tool gives that route back without a shell grant: it is ungrouped
//! (like `web_search`, reachable by any permission profile) and its kind
//! is `ToolKind::Fetch`, which the permission policy already treats as
//! safe — under ACP session modes it never needs approval.
//!
//! The guards that keep "ungrouped fetch" from becoming "SSRF / curl
//! replacement" all live here, because the tool is not behind any group:
//!
//! - scheme allowlist: `http` / `https` only, and no userinfo in the URL
//!   (`http://public.example@127.0.0.1/` reads as the address, not the
//!   name in front of it);
//! - **redirects are followed manually** (`Policy::none()`): every hop's
//!   URL is resolved and address-checked *before* the next request is
//!   sent, so a redirect cannot deliver a GET to `127.0.0.1` or
//!   `169.254.169.254` and only be caught afterwards. At most
//!   [`MAX_REDIRECTS`] hops.
//! - **connect pinning** — the checked address is passed to
//!   `ClientBuilder::resolve()`, so the socket goes to the address the
//!   check approved even if DNS re-resolves differently on connect; the
//!   request URL keeps its original host, so SNI and the certificate's
//!   name checks are the ones a browser does (rewriting the URL to the
//!   IP would make rustls verify against an IP literal and send no SNI).
//! - address classes refused ([`address_class`]): loopback, link-local,
//!   unspecified (`0.0.0.0` / `::`, which reaches localhost on Linux),
//!   IPv4-mapped IPv6 (normalised first), `0.0.0.0/8`, multicast,
//!   broadcast, and — unless `[tools.page_fetch].allow_private` opts in —
//!   RFC1918 / CGNAT / ULA. Loopback and link-local stay refused either
//!   way: nothing legitimate on the web serves from the agent's own
//!   machine.
//! - content type and size caps: text-ish types only, the body streamed
//!   and stopped at the budget.
//!
//! ## Permission posture
//!
//! `ToolKind::Fetch` is ungrouped and approval-free, so the tool is an
//! arbitrary GET from the agent's network. The mitigations are the
//! address gates above, `outbound_tools = false` in a session profile
//! hides it like `web_search`, and the content-type allowlist keeps it
//! from dumping binaries. It is deliberately the same posture
//! `web_search` has: untrusted input — a page's text, or a prompt-
//! injected URL — can reach out, but only to public web addresses, never
//! to the agent's own network or a link-local metadata service.

use crate::config::PageFetchConfig;
use crate::provider::ToolSpec;
use crate::tools::{Tool, ToolKind};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

/// Most redirect hops one fetch may walk. A server that keeps redirecting
/// would otherwise loop; `reqwest`'s own default is 10.
const MAX_REDIRECTS: usize = 5;

/// The marker appended to a truncated body, which names the budget it
/// hit. Its full length is reserved out of `max_bytes` — opening and
/// tail alike — so the returned body never exceeds the budget it
/// reports.
const TRUNCATION_MARKER: &str = "\n[... response truncated at";

/// The marker's tail, once the budget number goes in.
const TRUNCATION_TAIL: &str = " bytes ...]";

/// The redirect guard: `hop` requests have been sent and this one asks
/// for another. Past the bound the walk ends; otherwise it is the URL to
/// fetch next. Pure, so the cap is testable without a reachable server.
fn redirect_or_continue(next: &reqwest::Url, hop: usize) -> Result<reqwest::Url> {
    if hop >= MAX_REDIRECTS {
        anyhow::bail!("too many redirects (>{MAX_REDIRECTS}), last target {next}");
    }
    Ok(next.clone())
}

/// What stands in the way of connecting to an address, if anything:
/// `None` means "a host on the public internet, fine to fetch".
///
/// Order matters: the always-refused classes are checked before the
/// private one, so `allow_private` never re-admits loopback. 6to4
/// (`2002::/16`), Teredo and NAT64 (`64:ff9b::/96`) carry a routable
/// destination and are deliberately not listed.
fn address_class(ip: IpAddr) -> Option<&'static str> {
    // Normalised here, not left to the callers: an embedded IPv4 is
    // classified as the v4 address it carries whatever path reaches the
    // classifier. Idempotent, so the callers that normalise first are
    // unaffected.
    let ip = normalise(ip);
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback() {
                Some("loopback address")
            } else if v4.is_link_local() {
                Some("link-local address")
            } else if v4.is_unspecified() {
                Some("unspecified address")
            } else if v4.is_broadcast() {
                Some("broadcast address")
            } else if o[0] == 0 {
                // 0.0.0.0/8 — "this network on this host".
                Some("this-network address")
            } else if v4.is_multicast() {
                Some("multicast address")
            } else if o[0] == 10
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 100 && (64..=127).contains(&o[1]))
            {
                // RFC1918, CGNAT 100.64/10.
                Some("private address range")
            } else {
                None
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                Some("loopback address")
            } else if v6.is_unicast_link_local() || (v6.segments()[0] & 0xffc0) == 0xfec0 {
                // fe80::/10, plus the deprecated site-local fec0::/10.
                Some("link-local address")
            } else if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                // ULA fc00::/7 — covers fd00:: too, not only fc00::.
                Some("private address range")
            } else if v6.is_unspecified() {
                Some("unspecified address")
            } else if v6.is_multicast() {
                Some("multicast address")
            } else {
                None
            }
        }
    }
}

/// Whether an address may be fetched at all. Loopback, link-local,
/// unspecified, multicast, broadcast and this-network are refused even
/// with `allow_private`; private ranges (RFC1918 / CGNAT / ULA) are
/// refused unless the host opts in.
fn address_allowed(ip: IpAddr, allow_private: bool) -> bool {
    match address_class(ip) {
        None => true,
        Some("private address range") => allow_private,
        Some(_) => false,
    }
}

/// An IPv6 literal carrying an embedded IPv4 address, folded onto that
/// address: a mapped address (`::ffff:0:0/96`, via `to_ipv4_mapped`)
/// and the deprecated compatibility form (`::a.b.c.d`) are both
/// classified as the IPv4 address they carry, so `::ffff:127.0.0.1` is
/// refused as loopback rather than passing as an IPv6 address that is
/// none of the refused v6 classes. Idempotent, and applied inside
/// [`address_class`] so no caller has to remember it.
fn normalise(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            // The deprecated compatibility form `::a.b.c.d`: the v4
            // address is the low 32 bits — segments 6 (high half) and 7
            // (low half). The prefix matches `::1` too, whose segment 6
            // is zero and segment 7 is 1 — reading as `0.0.0.1`, which
            // would fold loopback onto "this-network". So the fold
            // requires a non-zero high half: `::127.0.0.1` has
            // segment 6 = 0x7f00 and folds; `::1` has segment 6 = 0
            // and keeps its v6 loopback class.
            let seg = v6.segments();
            let compat = seg[..6].iter().all(|&s| s == 0) && seg[6] != 0;
            if compat {
                let v4 = Ipv4Addr::from((u32::from(seg[6]) << 16) | u32::from(seg[7]));
                return IpAddr::V4(v4);
            }
            IpAddr::V6(v6)
        }
        other => other,
    }
}

/// A URL's host, split into the two cases: a literal address, or a
/// name to resolve.
#[derive(Debug)]
enum HostTarget {
    Literal(IpAddr),
    Name(String),
}

/// Parse a URL's host. Bracketed literals are accepted as-is; a bare
/// host that parses as an IPv4 or IPv6 literal is normalised through
/// [`IpAddr`], which maps an IPv4-mapped IPv6 form onto its IPv4
/// address. `url.host_str()` brackets IPv6 hosts, so the bracketed
/// branch is the one a URL actually takes.
fn host_target(host_str: &str) -> Option<HostTarget> {
    if let Some(rest) = host_str.strip_prefix('[') {
        let v6 = rest.split_once(']')?.0;
        let ip: Ipv6Addr = v6.parse().ok()?;
        return Some(HostTarget::Literal(normalise(IpAddr::V6(ip))));
    }
    if let Ok(v4) = host_str.parse::<Ipv4Addr>() {
        return Some(HostTarget::Literal(IpAddr::V4(v4)));
    }
    if host_str.contains(':')
        && let Ok(v6) = host_str.parse::<Ipv6Addr>()
    {
        return Some(HostTarget::Literal(normalise(IpAddr::V6(v6))));
    }
    if host_str.is_empty() {
        return None;
    }
    Some(HostTarget::Name(host_str.to_lowercase()))
}

/// The address to connect to for `url`, after checking it. A literal
/// host yields its (normalised) address or the refusal; a name yields
/// the first *allowed* address in the resolver's own order, so a
/// multi-answer host still connects over whichever family answers first.
async fn allowed_address(url: &reqwest::Url, allow_private: bool) -> Result<SocketAddr> {
    let host_str = url.host_str().context("URL has no host")?;
    let port = url.port_or_known_default().context("URL has no port")?;
    match host_target(host_str) {
        Some(HostTarget::Literal(ip)) => {
            if address_allowed(ip, allow_private) {
                Ok(SocketAddr::new(ip, port))
            } else {
                let reason = address_class(ip).unwrap_or("private address range");
                anyhow::bail!(
                    "'{host_str}' is a {reason}; page_fetch reaches the public web, \
                     not the agent's own network"
                )
            }
        }
        Some(HostTarget::Name(name)) => {
            let infos = tokio::net::lookup_host((name.as_str(), port))
                .await
                .with_context(|| format!("could not resolve '{name}'"))?;
            let infos: Vec<SocketAddr> = infos.collect();
            for info in &infos {
                if address_allowed(info.ip(), allow_private) {
                    return Ok(*info);
                }
            }
            let reason = infos
                .first()
                .map(|i| address_class(i.ip()).unwrap_or("private address range"))
                .unwrap_or("unresolvable host");
            anyhow::bail!(
                "'{name}' resolves only to a refused address ({reason}); page_fetch \
                 reaches the public web, not the agent's own network"
            )
        }
        None => anyhow::bail!("URL has no usable host: {url}"),
    }
}

/// Content types treated as text. Everything else (images, archives,
/// video, octet-stream) is refused once the headers arrive.
fn is_text_content_type(ct: &str) -> bool {
    let ct = ct.trim().to_ascii_lowercase();
    let ct = ct.split(';').next().unwrap_or("").trim();
    if ct.is_empty() {
        // No Content-Type: read it as text anyway; the size cap bounds it.
        return true;
    }
    ct.starts_with("text/")
        || ct.ends_with("+xml")
        || ct.ends_with("+json")
        || ct.ends_with("/xml")
        || ct.ends_with("/json")
        || matches!(
            ct,
            "application/xml"
                | "application/json"
                | "application/xhtml+xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/sql"
                | "application/csv"
        )
}

/// Whether an address may be connected to, and the refusal when it may
/// not. One seam so the redirect loop can be driven against a local
/// stub server in tests: the stub is loopback, and without this the
/// gate refuses the first hop before the loop is ever exercised.
///
/// Production uses [`RealGate`], which applies [`address_class`] and the
/// `allow_private` opt-in. Test-only gates sit beside it in the `tests`
/// module; nothing outside this file can name them.
#[async_trait]
trait AddressGate {
    /// The verdict for `url`, before its request goes out.
    ///
    /// - `Ok(Some(addr))` — connect to `addr` and send.
    /// - `Ok(None)` — admitted, but send nothing: the walk ends with the
    ///   gate's answer and no socket. This is how the opt-in half of
    ///   `a_private_url_is_refused_unless_opted_in` proves the policy
    ///   without a real connect to a LAN address.
    /// - `Err(e)` — the refusal; the walk ends with it.
    ///
    /// Gates that only answer the address policy delegate to
    /// [`Self::policy_address`], so the policy is written once.
    async fn verdict(&self, url: &reqwest::Url) -> Result<Option<SocketAddr>>;

    /// The address policy's own answer for `url`: resolve the host and
    /// return the address the walk would connect to, honouring
    /// `allow_private`. Gates that only answer the policy delegate to
    /// it, so the policy is written once.
    async fn policy_address(&self, url: &reqwest::Url, allow_private: bool) -> Result<SocketAddr> {
        allowed_address(url, allow_private).await
    }
}

/// The gate the tool ships with: classify every answer, refuse the
/// non-public classes, honour `allow_private`.
struct RealGate {
    allow_private: bool,
}

#[async_trait]
impl AddressGate for RealGate {
    async fn verdict(&self, url: &reqwest::Url) -> Result<Option<SocketAddr>> {
        Ok(Some(self.policy_address(url, self.allow_private).await?))
    }
}

pub struct PageFetchTool {
    config: PageFetchConfig,
    spec: ToolSpec,
    gate: Box<dyn AddressGate + Send + Sync>,
}

impl PageFetchTool {
    pub fn new(config: PageFetchConfig) -> Self {
        let gate: Box<dyn AddressGate + Send + Sync> = Box::new(RealGate {
            allow_private: config.allow_private,
        });
        Self::with_gate(config, gate)
    }

    fn with_gate(config: PageFetchConfig, gate: Box<dyn AddressGate + Send + Sync>) -> Self {
        Self {
            config,
            gate,
            spec: ToolSpec {
                kind: ToolKind::Fetch,
                group: None,
                name: "page_fetch".into(),
                description: "Fetch a URL over HTTP(S) and return the page's text content. \
                    The read-only alternative to running curl through the shell: text and \
                    markup content types only (HTML, plain text, JSON, XML, …); binaries \
                    are refused. Loopback, link-local and (unless the host opts in) \
                    private-range addresses are refused, so this reaches the public web, \
                    not the agent's own network. The result is capped like every other \
                    tool result."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "The http(s) URL to fetch."
                        }
                    },
                    "required": ["url"]
                }),
            },
        }
    }

    /// Fetch `url`, following redirects manually: every hop is checked,
    /// resolved and pinned *before* its request is sent. One deadline
    /// covers the whole walk — a chain of hops each getting its own
    /// would let `timeout_secs` multiply by the hop count.
    async fn fetch(&self, url: &reqwest::Url) -> Result<String> {
        let deadline = Duration::from_secs(self.config.timeout_secs.max(1));
        let walked = tokio::time::timeout(deadline, self.walk(url)).await;
        match walked {
            Ok(result) => result,
            Err(_) => anyhow::bail!(
                "page_fetch gave up after {}s (the deadline covers every redirect hop)",
                deadline.as_secs()
            ),
        }
    }

    /// One redirect hop's worth of walking: resolve, pin, send, and hand
    /// back either the body or the URL to follow next.
    async fn walk(&self, url: &reqwest::Url) -> Result<String> {
        let mut current = url.clone();
        let mut hop = 0;
        loop {
            let (status, content_type, body, next) = self.hop(&current).await?;
            match next {
                None => {
                    return Ok(format!("{current}\n[{status}, {content_type}]\n\n{body}"));
                }
                Some(next) => current = redirect_or_continue(&next, hop)?,
            }
            hop += 1;
        }
    }

    /// One request: check and pin, send, classify the response. Returns
    /// the status, the content type, the body's text (streamed, capped)
    /// and — when the response redirects — the target URL resolved
    /// against this one.
    async fn hop(&self, url: &reqwest::Url) -> Result<(u16, String, String, Option<reqwest::Url>)> {
        match url.scheme() {
            "http" | "https" => {}
            other => anyhow::bail!("'{other}' scheme: only http and https are fetched"),
        }
        if url.host_str().is_none() {
            anyhow::bail!("URL has no host: {url}");
        }
        // Reject userinfo up front: `http://public.example@127.0.0.1/`
        // reads as the address after the `@`, not the name in front of it.
        if !url.username().is_empty() || url.password().is_some() {
            anyhow::bail!("URL carries userinfo (credentials); only bare URLs are fetched");
        }

        let addr = match self.gate.verdict(url).await? {
            // Admitted, send nothing: the gate answers the policy
            // question itself — the property under test — and the walk
            // ends here with no request sent.
            None => return Ok((0, String::new(), String::new(), None)),
            Some(addr) => addr,
        };

        // Pin the checked address: the socket goes there, the URL keeps
        // its host, so SNI and the certificate's name checks are the
        // ones a browser does.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            // reqwest picks up the system proxy by default, and under a
            // proxy hyper connects to the proxy while the `resolve()`
            // override is never consulted — the address the gate checked
            // would not be the address connected to. `page_fetch` reaches
            // the public web directly, so pinning only holds without one.
            .no_proxy()
            .resolve(
                url.host_str().expect("the hop above checked the host"),
                SocketAddr::new(addr.ip(), 0),
            )
            .user_agent(&self.config.user_agent)
            .build()
            .context("could not build HTTP client")?;

        let resp = client.get(url.clone()).send().await?;
        let status = resp.status();

        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("redirect status without a usable Location header")?;
            let next = url
                .join(loc)
                .context("could not resolve the Location header")?;
            return Ok((status.as_u16(), String::new(), String::new(), Some(next)));
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if !is_text_content_type(&content_type) {
            anyhow::bail!(
                "'{url}' returned content type '{content_type}': page_fetch reads \
                 text and markup content types only"
            );
        }

        // Stream and cap: stop reading once the budget is spent. The
        // marker is appended *inside* the budget, so the returned body
        // never exceeds the `max_bytes` the marker reports.
        // A tiny `max_bytes` must not push the returned body past the
        // budget the marker reports. The reservation below is the
        // marker, a space, the digits of the budget number and its
        // tail — computed from the *floored* budget, so the floor and
        // the reservation agree by construction.
        let max = self.config.max_bytes.max(
            TRUNCATION_MARKER.len()
                + 1
                + TRUNCATION_TAIL.len()
                + TRUNCATION_MARKER.len().to_string().len()
                + TRUNCATION_TAIL.len(),
        );
        let mut stream = resp.bytes_stream();
        let mut raw: Vec<u8> = Vec::new();
        let mut truncated = false;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("response body read failed")?;
            raw.extend_from_slice(&chunk);
            if raw.len() > max {
                // Reserve the marker in full: its opening, the space,
                // the digits of the budget number, and its tail.
                let reserved = TRUNCATION_MARKER.len()
                    + 1
                    + TRUNCATION_TAIL.len()
                    + max.checked_ilog10().map_or(1, |d| d as usize + 1);
                raw.truncate(max.saturating_sub(reserved));
                truncated = true;
                break;
            }
        }

        // Decode as UTF-8, falling back to a lossy decode: the charset
        // header is routinely wrong or absent, and the model reads either.
        let mut body = match std::str::from_utf8(&raw) {
            Ok(t) => t.to_string(),
            Err(_) => String::from_utf8_lossy(&raw).into_owned(),
        };
        if truncated {
            body.push_str(&format!("{TRUNCATION_MARKER} {max}{TRUNCATION_TAIL}"));
        }
        Ok((status.as_u16(), content_type, body, None))
    }
}

#[async_trait]
impl Tool for PageFetchTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn execute(&self, input: &serde_json::Value) -> Result<String> {
        let url_str = input["url"].as_str().context("missing 'url'")?;
        let parsed = reqwest::Url::parse(url_str)
            .with_context(|| format!("could not parse URL: {url_str}"))?;
        self.fetch(&parsed).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    #[test]
    fn classification_of_known_v4_addresses() {
        // Always refused, even with the opt-in on.
        for ip in [
            v4(127, 0, 0, 1),
            v4(127, 1, 1, 1),
            v4(169, 254, 10, 5),
            v4(0, 0, 0, 0),
            v4(0, 0, 0, 1),
            v4(224, 0, 0, 1),
            v4(239, 255, 255, 255),
            v4(255, 255, 255, 255),
        ] {
            assert!(
                !address_allowed(ip, true),
                "{ip} should be refused even with allow_private"
            );
        }
        assert_eq!(address_class(v4(0, 0, 0, 1)), Some("this-network address"));
        assert_eq!(address_class(v4(224, 0, 0, 1)), Some("multicast address"));
        assert_eq!(
            address_class(v4(255, 255, 255, 255)),
            Some("broadcast address")
        );
        // Private: refused by default, allowed with the opt-in.
        for ip in [
            v4(10, 0, 0, 1),
            v4(192, 168, 1, 1),
            v4(172, 16, 0, 1),
            v4(100, 64, 0, 1),
        ] {
            assert!(!address_allowed(ip, false), "{ip} should be private");
            assert!(address_allowed(ip, true), "{ip} should pass with opt-in");
        }
        // 172.31 is the last private /16; 172.32 and 172.15 are public.
        assert_eq!(
            address_class(v4(172, 31, 255, 255)),
            Some("private address range")
        );
        assert_eq!(address_class(v4(172, 32, 0, 0)), None);
        assert_eq!(address_class(v4(172, 15, 0, 0)), None);
        // Public: allowed either way.
        assert!(address_allowed(v4(93, 184, 216, 1), false));
        assert!(address_allowed(v4(1, 1, 1, 1), false));
    }

    #[test]
    fn classification_of_known_v6_addresses() {
        let cases: &[(IpAddr, Option<&str>)] = &[
            ("::1".parse().unwrap(), Some("loopback address")),
            ("fe80::1".parse().unwrap(), Some("link-local address")),
            (
                "fd12:3456::1".parse().unwrap(),
                Some("private address range"),
            ),
            ("fc00::1".parse().unwrap(), Some("private address range")),
            ("fdff::1".parse().unwrap(), Some("private address range")),
            ("::".parse().unwrap(), Some("unspecified address")),
            ("fec0::1".parse().unwrap(), Some("link-local address")),
            ("ff02::1".parse().unwrap(), Some("multicast address")),
            ("2606:2800:220:1::2327".parse().unwrap(), None),
            ("2002:c000:0201::".parse().unwrap(), None),
        ];
        for (ip, want) in cases {
            assert_eq!(&address_class(*ip), want, "{ip}");
        }
        let ula = IpAddr::V6("fd12:3456::1".parse().unwrap());
        assert!(!address_allowed(ula, false));
        assert!(address_allowed(ula, true));
    }

    #[test]
    fn ipv4_mapped_addresses_are_normalised() {
        // A mapped literal is refused as the v4 address it carries —
        // `::ffff:127.0.0.1` is loopback, `::ffff:169.254.169.254` is
        // link-local, `::ffff:10.x` is private.
        let cases = [
            ("::ffff:127.0.0.1", "loopback address"),
            ("::ffff:169.254.169.254", "link-local address"),
            ("::ffff:10.0.0.1", "private address range"),
            ("::ffff:192.168.0.1", "private address range"),
        ];
        for (lit, want) in cases {
            let ip: IpAddr = lit.parse().unwrap();
            let n = normalise(ip);
            assert_eq!(address_class(n), Some(want), "{lit}");
            // The raw v6 form and the normalised form must agree: a
            // mapped loopback is refused with the opt-in on too, a
            // mapped private address only with it on.
            assert_eq!(
                address_allowed(ip, true),
                address_allowed(n, true),
                "{lit}: raw and normalised disagree"
            );
            assert!(!address_allowed(ip, false), "{lit}");
        }
        // A mapped public address stays public once normalised.
        let ip: IpAddr = "::ffff:93.184.216.1".parse().unwrap();
        assert!(address_allowed(normalise(ip), false));
    }

    #[test]
    fn ipv4_compatible_addresses_are_normalised() {
        // The deprecated `::a.b.c.d` form folds like the mapped one.
        let cases = [
            ("::127.0.0.1", "loopback address"),
            ("::169.254.169.254", "link-local address"),
            ("::10.0.0.1", "private address range"),
        ];
        for (lit, want) in cases {
            let ip: IpAddr = lit.parse().unwrap();
            assert_eq!(
                address_class(normalise(ip)),
                Some(want),
                "{lit} -> {}",
                address_class(normalise(ip)).unwrap_or("public")
            );
            assert!(!address_allowed(ip, false), "{lit} should be refused");
        }
        // `::1` and `::` are not folded: they keep their own v6 classes.
        assert_eq!(
            address_class(IpAddr::V6("::1".parse().unwrap())),
            Some("loopback address")
        );
        assert_eq!(
            address_class(IpAddr::V6("::".parse().unwrap())),
            Some("unspecified address")
        );
    }

    #[test]
    fn host_splitting() {
        match host_target("[::1]").unwrap() {
            HostTarget::Literal(IpAddr::V6(v6)) => assert!(v6.is_loopback()),
            other => panic!("{other:?}"),
        }
        match host_target("127.0.0.1").unwrap() {
            HostTarget::Literal(IpAddr::V4(v4)) => assert!(v4.is_loopback()),
            other => panic!("{other:?}"),
        }
        // A bare mapped literal is normalised to its IPv4 address.
        match host_target("::ffff:127.0.0.1").unwrap() {
            HostTarget::Literal(IpAddr::V4(v4)) => assert!(v4.is_loopback()),
            other => panic!("{other:?}"),
        }
        match host_target("Example.COM").unwrap() {
            HostTarget::Name(n) => assert_eq!(n, "example.com"),
            other => panic!("{other:?}"),
        }
        assert!(host_target("").is_none());
    }

    #[test]
    fn text_content_types() {
        assert!(is_text_content_type("text/html"));
        assert!(is_text_content_type("text/html; charset=utf-8"));
        assert!(is_text_content_type("application/json"));
        assert!(is_text_content_type("application/xhtml+xml"));
        assert!(is_text_content_type(""));
        assert!(!is_text_content_type("image/png"));
        assert!(!is_text_content_type("application/pdf"));
        assert!(!is_text_content_type("application/octet-stream"));
        assert!(!is_text_content_type("video/mp4"));
    }

    /// Every refused address class is caught before any connection is
    /// made: the failure is a refusal, not a socket error. No network
    /// involved — a literal host resolves to nothing.
    async fn refused(url: &str) -> String {
        let tool = PageFetchTool::new(PageFetchConfig::default());
        let parsed = reqwest::Url::parse(url).unwrap();
        tool.fetch(&parsed).await.unwrap_err().to_string()
    }

    #[tokio::test]
    async fn a_non_http_scheme_is_refused() {
        let err = refused("file:///etc/passwd").await;
        assert!(err.contains("scheme"), "got: {err}");
    }

    #[tokio::test]
    async fn userinfo_is_refused() {
        let err = refused("http://example.com@127.0.0.1/").await;
        assert!(err.contains("userinfo"), "got: {err}");
    }

    #[tokio::test]
    async fn a_literal_loopback_url_is_refused() {
        let err = refused("http://127.0.0.1:8080/x").await;
        assert!(err.contains("loopback"), "got: {err}");
    }

    #[tokio::test]
    async fn loopback_stays_refused_with_the_opt_in() {
        let tool = PageFetchTool::new(PageFetchConfig {
            allow_private: true,
            ..Default::default()
        });
        let url = reqwest::Url::parse("http://127.0.0.1:8080/x").unwrap();
        let err = tool.fetch(&url).await.unwrap_err().to_string();
        assert!(err.contains("loopback"), "got: {err}");
    }

    #[tokio::test]
    async fn unspecified_mapped_and_multicast_literals_are_refused() {
        for raw in [
            "http://0.0.0.0/x",
            "http://[::]/x",
            "http://[::ffff:127.0.0.1]/x",
            "http://[::ffff:169.254.169.254]/x",
            "http://224.0.0.1/x",
            "http://[ff02::1]/x",
        ] {
            let err = refused(raw).await;
            assert!(
                err.contains("unspecified")
                    || err.contains("loopback")
                    || err.contains("link-local")
                    || err.contains("multicast")
                    || err.contains("this-network"),
                "{raw} → {err}"
            );
        }
    }

    #[tokio::test]
    async fn a_private_url_is_refused_unless_opted_in() {
        let err = refused("http://192.168.1.1/").await;
        assert!(err.contains("private"), "got: {err}");

        // Opt-in on, through the gate seam rather than a real connect to
        // a LAN address: the address policy admits 192.168.1.1, so the
        // gate returns an address instead of refusing. The refusal path
        // and the opt-in path are both the policy's, so the seam proves
        // the same property the socket would — without a unit test
        // opening a socket to a private address.
        let tool = PageFetchTool::with_gate(
            PageFetchConfig {
                allow_private: true,
                ..Default::default()
            },
            Box::new(OptInGate {
                allow_private: true,
            }) as Box<dyn AddressGate + Send + Sync>,
        );
        let url = reqwest::Url::parse("http://192.168.1.1/").unwrap();
        // The gate admits the address and answers `None` — send nothing.
        // No connect, no socket to the LAN address: the walk ends here
        // with the gate's answer, the result carries the hop's URL and an
        // empty body, and no refusal wording. That is the property: the
        // policy's opt-in answers admit, proved without a unit test
        // opening a socket to a private address.
        let out = tool.fetch(&url).await.unwrap();
        assert!(!out.contains("private"), "got: {out}");

        // And the policy half the seam stands in for: the same gate with
        // the opt-in off refuses the literal.
        let tool = PageFetchTool::with_gate(
            PageFetchConfig::default(),
            Box::new(OptInGate {
                allow_private: false,
            }) as Box<dyn AddressGate + Send + Sync>,
        );
        let err = tool.fetch(&url).await.unwrap_err().to_string();
        assert!(err.contains("private"), "got: {err}");
    }

    /// A stub HTTP server on loopback, so the redirect loop and the
    /// pinning can be driven without the public web. Answers each
    /// request from `routes` (longest-prefix-free: first match wins) and
    /// counts requests by path, so a test can assert how many arrived.
    struct Stub {
        addr: SocketAddr,
        /// Request paths the server has answered, in order.
        seen: Arc<Mutex<Vec<String>>>,
        /// The whole request head of each request, in order — so a test
        /// can inspect headers (`Host`, user agent), not just the path.
        heads: Arc<Mutex<Vec<String>>>,
        shutdown: Arc<AtomicBool>,
        /// The accept loop, aborted on drop: the flag alone leaves the
        /// task parked in `accept()` until the next connection arrives.
        task: Option<tokio::task::JoinHandle<()>>,
    }

    impl Stub {
        /// `routes` maps a path prefix to a response body. A body
        /// starting with `redirect:` makes the response a 302 to the
        /// rest of it.
        async fn start(routes: Vec<(String, String)>) -> Stub {
            Stub::with_types(routes, vec![]).await
        }

        /// A stub that accepts the connection, reads the request head and
        /// then never answers: the walk's deadline is what ends it.
        async fn stalling() -> Stub {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            let server_stop = Arc::clone(&shutdown);
            let task = tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                while !server_stop.load(Ordering::SeqCst) {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = vec![0u8; 4096];
                    // Read the request head, then hold the socket open.
                    let _ = sock.read(&mut buf).await;
                    // The deadline test's walk gives up; the hold ends
                    // when the socket closes or the flag drops it.
                    while !server_stop.load(Ordering::SeqCst) {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    let _ = sock.shutdown().await;
                }
            });
            Stub {
                addr,
                seen: Arc::new(Mutex::new(Vec::new())),
                heads: Arc::new(Mutex::new(Vec::new())),
                shutdown,
                task: Some(task),
            }
        }

        /// `types` maps a path prefix to the `Content-Type` the response
        /// carries, for the routes that need one other than text.
        async fn with_types(routes: Vec<(String, String)>, types: Vec<(String, String)>) -> Stub {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let heads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(AtomicBool::new(false));
            let server_seen = Arc::clone(&seen);
            let server_heads = Arc::clone(&heads);
            let server_stop = Arc::clone(&shutdown);
            let task = tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                while !server_stop.load(Ordering::SeqCst) {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let mut buf = vec![0u8; 4096];
                    let n = match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => n,
                        _ => continue,
                    };
                    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let request_line = head.lines().next().unwrap_or("").to_string();
                    // The request URI is the second token of the request line.
                    let path = request_line.split(' ').nth(1).unwrap_or("/").to_string();
                    server_seen.lock().unwrap().push(path.clone());
                    server_heads.lock().unwrap().push(head.clone());

                    let body = routes
                        .iter()
                        .find(|(prefix, _)| path.starts_with(prefix.as_str()))
                        .map(|(_, body)| body.clone())
                        .unwrap_or_else(|| "stub body".to_string());

                    let (status, extra) = match body.strip_prefix("redirect:") {
                        Some(loc) => ("302 Found", format!("location: {loc}\r\n")),
                        None => ("200 OK", String::new()),
                    };
                    let content_type = types
                        .iter()
                        .find(|(prefix, _)| path.starts_with(prefix.as_str()))
                        .map(|(_, ct)| ct.clone())
                        .unwrap_or_else(|| "text/plain; charset=utf-8".to_string());
                    let head = format!(
                        "HTTP/1.1 {status}\r\n\
                         content-type: {content_type}\r\n\
                         {extra}content-length: {len}\r\n\
                         connection: close\r\n\r\n",
                        len = body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    if !body.is_empty() {
                        let _ = sock.write_all(body.as_bytes()).await;
                    }
                    let _ = sock.shutdown().await;
                }
            });
            Stub {
                addr,
                seen,
                heads,
                shutdown,
                task: Some(task),
            }
        }

        fn url(&self, path: &str) -> reqwest::Url {
            reqwest::Url::parse(&format!(
                "http://{}:{}{}",
                self.addr.ip(),
                self.addr.port(),
                path
            ))
            .unwrap()
        }

        /// The request heads, in order.
        fn request_heads(&self) -> Vec<String> {
            self.heads.lock().unwrap().clone()
        }

        fn requests(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            if let Some(task) = self.task.take() {
                task.abort();
            }
        }
    }

    /// A body larger than the budget is cut, and the marker says so
    /// without pushing the result past the budget it reports.
    #[tokio::test]
    async fn a_body_over_the_budget_is_truncated() {
        let stub = Stub::start(vec![("/".into(), "x".repeat(5000))]).await;
        let tool = PageFetchTool::with_gate(
            PageFetchConfig {
                max_bytes: 100,
                ..PageFetchConfig::default()
            },
            Box::new(OpenGate) as Box<dyn AddressGate + Send + Sync>,
        );
        let out = tool.fetch(&stub.url("/big")).await.unwrap();
        assert!(out.contains("truncated"), "no marker in: {out}");
        // The marker names the budget, and the body stays inside it:
        // the marker is appended after the two header lines, so measure
        // from there.
        // The two header lines come first, then a blank line, then the
        // body. The marker is part of the budget, so the body — marker
        // included — stays at or under `max_bytes`.
        let after_headers = out.split_once("\n\n").map(|(_, b)| b).unwrap_or("");
        let body = after_headers.strip_prefix('\n').unwrap_or(after_headers);
        assert!(
            body.len() <= 100,
            "body past the budget: {} bytes ({body:?})",
            body.len()
        );
        assert!(body.contains("truncated at 100 bytes ...]"), "got: {out}");
    }

    /// A binary content type is refused before the body is read, and the
    /// refusal goes through `fetch` rather than only the classifier.
    #[tokio::test]
    async fn a_binary_content_type_is_refused() {
        let stub = Stub::with_types(
            vec![("/bin".into(), "GIF89a....".into())],
            vec![("/bin".into(), "image/gif".into())],
        )
        .await;
        let tool = PageFetchTool::with_gate(
            PageFetchConfig::default(),
            Box::new(OpenGate) as Box<dyn AddressGate + Send + Sync>,
        );
        let err = tool.fetch(&stub.url("/bin")).await.unwrap_err().to_string();
        assert!(err.contains("image/gif"), "got: {err}");
    }

    /// A gate that lets every address through, so the loop can be driven
    /// against the loopback stub: the stub's address is loopback, which
    /// [`RealGate`] refuses, and without this the first hop never sends.
    struct OpenGate;

    #[async_trait]
    impl AddressGate for OpenGate {
        async fn verdict(&self, url: &reqwest::Url) -> Result<Option<SocketAddr>> {
            let host = url.host_str().context("stub URL has no host")?;
            let port = url
                .port_or_known_default()
                .context("stub URL has no port")?;
            let ip: IpAddr = host.parse().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
            Ok(Some(SocketAddr::new(ip, port)))
        }
    }

    /// The gate the refused-redirect test needs: the stub's own address
    /// goes through, everything else through the real gate — so the
    /// first hop reaches the server and the redirect's target does not.
    struct MixedGate {
        stub: SocketAddr,
        real: RealGate,
    }

    #[async_trait]
    impl AddressGate for MixedGate {
        async fn verdict(&self, url: &reqwest::Url) -> Result<Option<SocketAddr>> {
            let host = url.host_str().unwrap_or("");
            let port = url.port_or_known_default().unwrap_or(80);
            let ip: IpAddr = host.parse().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
            if SocketAddr::new(ip, port) == self.stub {
                return Ok(Some(self.stub));
            }
            self.real.verdict(url).await
        }
    }

    fn stub_tool() -> PageFetchTool {
        PageFetchTool::with_gate(PageFetchConfig::default(), Box::new(OpenGate))
    }

    /// The redirect loop walks a chain: each `Location` is resolved
    /// against the URL that produced it, checked, and fetched as its own
    /// request. Two redirects arrive at the stub as three requests, and
    /// the result reports the URL the body came from.
    #[tokio::test]
    async fn a_redirect_chain_is_followed_one_hop_at_a_time() {
        let stub = Stub::start(vec![
            ("/a".into(), "redirect:/b".into()),
            ("/b".into(), "redirect:/c".into()),
            ("/c".into(), "arrived".into()),
        ])
        .await;
        let tool = stub_tool();
        let out = tool.fetch(&stub.url("/a")).await.unwrap();
        assert!(out.contains("arrived"), "got: {out}");
        assert_eq!(
            stub.requests(),
            vec!["/a".to_string(), "/b".into(), "/c".into()]
        );
        assert!(out.starts_with(stub.url("/c").as_str()), "got: {out}");
    }

    /// A hop whose target is refused is checked *before* its request goes
    /// out: the stub sees the first request and nothing after it. This is
    /// the property the old implementation lacked — reqwest followed the
    /// redirect itself and the check ran on the final URL afterwards.
    #[tokio::test]
    async fn a_refused_redirect_target_is_never_requested() {
        let stub = Stub::start(vec![(
            "/start".into(),
            // Absolute URL to loopback on a closed port: the real gate
            // refuses it as loopback.
            "redirect:http://127.0.0.1:9/".into(),
        )])
        .await;
        let gate = MixedGate {
            stub: stub.addr,
            real: RealGate {
                allow_private: false,
            },
        };
        let tool = PageFetchTool::with_gate(PageFetchConfig::default(), Box::new(gate));
        let err = tool
            .fetch(&stub.url("/start"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("loopback"), "got: {err}");
        // One request arrived; the refused hop did not.
        assert_eq!(stub.requests().len(), 1, "got: {:?}", stub.requests());
    }

    /// The redirect loop bounds itself: a chain that never terminates is
    /// cut off at `MAX_REDIRECTS` — one request per hop, then the walk
    /// ends with the error rather than looping forever.
    #[tokio::test]
    async fn the_redirect_chain_is_capped() {
        let stub = Stub::start(vec![("/".into(), "redirect:/loop".into())]).await;
        let tool = stub_tool();
        let err = tool.fetch(&stub.url("/")).await.unwrap_err().to_string();
        assert!(err.contains("too many redirects"), "got: {err}");
        let requests = stub.requests();
        assert_eq!(
            requests.len(),
            MAX_REDIRECTS + 1,
            "expected {} requests, got {}: {requests:?}",
            MAX_REDIRECTS + 1,
            requests.len()
        );
    }

    /// The deadline covers the whole walk, not one hop: a stub that
    /// answers slower than the timeout ends the walk with the deadline
    /// error rather than a hop-by-hop timeout that multiplies with the
    /// hop count.
    #[tokio::test]
    async fn the_walk_deadline_covers_every_hop() {
        let stub = Stub::stalling().await;
        let tool = PageFetchTool::with_gate(
            PageFetchConfig {
                timeout_secs: 1,
                ..Default::default()
            },
            Box::new(OpenGate) as Box<dyn AddressGate + Send + Sync>,
        );
        let err = tool.fetch(&stub.url("/")).await.unwrap_err().to_string();
        assert!(err.contains("deadline"), "got: {err}");
        // The deadline bound is the walk's whole budget: a hop that
        // stalls past `timeout_secs` must not be allowed a second one.
        // (With per-hop timeouts the walk could run for N hops × the
        // deadline; the message names the walk's own bound.)
        assert!(
            err.contains("every redirect hop"),
            "the error should name the walk's deadline: {err}"
        );
    }

    /// A relative `Location` resolves against the URL that produced it —
    /// which is what makes a hop's target checkable before connecting:
    /// the resolved URL is a real URL with a real host, so the gate sees
    /// the same thing the next request will use.
    #[test]
    fn a_relative_location_resolves_against_its_source() {
        let base = reqwest::Url::parse("https://example.com/a/b?q=1").unwrap();
        assert_eq!(base.join("/c").unwrap().as_str(), "https://example.com/c");
        assert_eq!(
            base.join("d?e=2").unwrap().as_str(),
            "https://example.com/a/d?e=2"
        );
        // A hop to another host is a valid target like any other.
        assert_eq!(
            base.join("https://other.example/x").unwrap().as_str(),
            "https://other.example/x"
        );
    }

    /// `resolve()` pinning sends the socket to the checked address while
    /// the request keeps its original host: the `Host` header carries the
    /// name, not the IP. Unlike rewriting the URL's host to the address,
    /// which would make rustls verify the certificate against an IP
    /// literal and drop SNI.
    ///
    /// Driven through the tool's own `fetch`, so the builder chain under
    /// test is the production one: a regression that rewrote the URL's
    /// host to the checked address would fail here.
    #[tokio::test]
    async fn pinning_keeps_the_request_host() {
        let stub = Stub::start(vec![("/".into(), "pinned".into())]).await;
        let addr = stub.addr;
        // The gate resolves the name to the stub's address, the way a real
        // DNS answer would.
        let tool = PageFetchTool::with_gate(
            PageFetchConfig::default(),
            Box::new(PinnedGate { addr }) as Box<dyn AddressGate + Send + Sync>,
        );
        // The URL carries the stub's port: the pin keeps the URL's port
        // and replaces only the address, so the socket lands on the stub.
        let url =
            reqwest::Url::parse(&format!("http://pin.test.invalid:{}/hello", addr.port())).unwrap();
        let out = tool.fetch(&url).await.unwrap();

        // The socket went to the stub, and the request the stub saw
        // carries the name as its Host — not the address.
        let heads = stub.request_heads();
        assert_eq!(heads.len(), 1, "expected exactly one request");
        let host_line = heads[0]
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("host:"))
            .unwrap_or_else(|| panic!("no Host header in {heads:?}"));
        // The name, not `127.0.0.1:<port>`: pinning replaced the address
        // and left the URL's host alone. A non-default port is carried
        // along, as HTTP requires.
        assert_eq!(host_line, format!("host: pin.test.invalid:{}", addr.port()));
        assert!(!host_line.contains("127.0.0.1"), "got: {host_line}");
        assert!(out.contains("pinned"), "got: {out}");
    }

    /// A gate that stands in for the resolver half of the real one, with
    /// the production address policy: a private-range answer is refused
    /// or admitted by `allow_private`, everything else passes. Used where
    /// the test wants the refusal *message* without a real outbound
    /// connect to a LAN address.
    struct OptInGate {
        allow_private: bool,
    }

    #[async_trait]
    impl AddressGate for OptInGate {
        /// One method, the whole question: with the opt-in on, a
        /// private-range literal is admitted and the hop answers
        /// `None` — send nothing; the walk ends with no connect and no
        /// socket to the LAN address. With it off, the refusal message
        /// is the policy's.
        async fn verdict(&self, url: &reqwest::Url) -> Result<Option<SocketAddr>> {
            match self.policy_address(url, self.allow_private).await {
                Ok(_) => Ok(None),
                Err(e) => Err(e),
            }
        }
    }

    /// A gate that answers every name with one fixed address, standing in
    /// for a DNS answer. The port is the stub's: `hop` pins with port `0`
    /// and lets the URL's own port win, so the port here only stands in
    /// for the answer a resolver would give.
    struct PinnedGate {
        addr: SocketAddr,
    }

    #[async_trait]
    impl AddressGate for PinnedGate {
        async fn verdict(&self, _url: &reqwest::Url) -> Result<Option<SocketAddr>> {
            Ok(Some(self.addr))
        }
    }

    #[tokio::test]
    async fn a_missing_url_is_an_error() {
        let tool = PageFetchTool::new(PageFetchConfig::default());
        let err = tool
            .execute(&serde_json::json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("url"), "got: {err}");
    }
}
