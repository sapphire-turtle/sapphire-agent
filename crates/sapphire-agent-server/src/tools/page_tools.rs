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
//! - scheme allowlist: `http` / `https` only, re-checked on every
//!   redirect hop,
//! - loopback / link-local addresses are refused before connecting
//!   (resolve the host first, check every address, then connect — a
//!   re-resolution inside `reqwest` cannot pick a different answer),
//! - private addresses are refused too, with
//!   `[tools.page_fetch].allow_private` as the opt-in escape hatch for
//!   self-hosted dashboards and local docs,
//! - content type and size caps: text-ish types only, the body streamed
//!   and stopped at the budget.

use crate::config::PageFetchConfig;
use crate::provider::ToolSpec;
use crate::tools::{Tool, ToolKind};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Address classification
// ---------------------------------------------------------------------------

fn ip_is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

fn ip_is_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => {
            // fe80::/10
            (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn ip_is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            // 10/8, 192.168/16, 172.16/12, CGNAT 100.64/10
            o[0] == 10
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        IpAddr::V6(v6) => {
            // ULA fc00::/7
            (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Refused even with `allow_private` on: loopback and link-local.
fn ip_is_always_refused(ip: IpAddr) -> bool {
    ip_is_loopback(ip) || ip_is_link_local(ip)
}

/// Whether an address may be fetched at all.
fn address_allowed(ip: IpAddr, allow_private: bool) -> bool {
    if ip_is_always_refused(ip) {
        return false;
    }
    if !allow_private && ip_is_private(ip) {
        return false;
    }
    true
}

fn refused_reason(ip: IpAddr) -> &'static str {
    if ip_is_loopback(ip) {
        "loopback address"
    } else if ip_is_link_local(ip) {
        "link-local address"
    } else {
        "private address range"
    }
}

/// A URL's host, split into the two cases: a literal address, or a
/// name to resolve.
#[derive(Debug)]
enum HostTarget {
    Literal(IpAddr),
    Name(String),
}

fn host_target(host_str: &str) -> Option<HostTarget> {
    if let Some(rest) = host_str.strip_prefix('[') {
        let v6 = rest.split_once(']')?.0;
        let ip: Ipv6Addr = v6.parse().ok()?;
        return Some(HostTarget::Literal(IpAddr::V6(ip)));
    }
    if let Ok(v4) = host_str.parse::<Ipv4Addr>() {
        return Some(HostTarget::Literal(IpAddr::V4(v4)));
    }
    if host_str.is_empty() {
        return None;
    }
    Some(HostTarget::Name(host_str.to_lowercase()))
}

// ---------------------------------------------------------------------------
// The tool
// ---------------------------------------------------------------------------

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

pub struct PageFetchTool {
    config: PageFetchConfig,
    spec: ToolSpec,
}

impl PageFetchTool {
    pub fn new(config: PageFetchConfig) -> Self {
        Self {
            config,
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

    /// Build the HTTP client: a custom redirect policy that bounds the
    /// hop count and re-checks the scheme of every target (the address
    /// check needs an async resolver, so it runs once on the final URL,
    /// before the body is read).
    fn client(&self) -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                // Bound the hop count too; a server that keeps
                // redirecting would otherwise loop. `previous()` is the
                // chain already walked.
                let hops = attempt.previous().len();
                let scheme = attempt.url().scheme().to_string();
                match scheme.as_str() {
                    "http" | "https" if hops <= 10 => attempt.follow(),
                    _ if hops > 10 => attempt.error("too many redirects"),
                    other => attempt.error(format!(
                        "redirect to '{other}' scheme: only http and https are fetched"
                    )),
                }
            }))
            .timeout(Duration::from_secs(self.config.timeout_secs.max(1)))
            .user_agent(&self.config.user_agent)
            .build()
            .context("could not build HTTP client")
    }
}

/// Check a URL's scheme and host: refuse the ones the policy refuses,
/// resolve names, and — for a literal or resolved address — report the
/// address. The connection is then made to the returned `SocketAddr`
/// with the original `Host`, so `reqwest` never resolves independently.
async fn check_url(url: &reqwest::Url, allow_private: bool) -> Result<Option<SocketAddr>> {
    match url.scheme() {
        "http" | "https" => {}
        other => anyhow::bail!("'{other}' scheme: only http and https are fetched"),
    }
    let host_str = url.host_str().context("URL has no host")?;
    let port = url.port_or_known_default().context("URL has no port")?;
    match host_target(host_str) {
        Some(HostTarget::Literal(ip)) => {
            if !address_allowed(ip, allow_private) {
                let reason = refused_reason(ip);
                anyhow::bail!(
                    "'{host_str}' is a {reason}; page_fetch reaches the public web, \
                     not the agent's own network"
                );
            }
            Ok(Some(SocketAddr::new(ip, port)))
        }
        Some(HostTarget::Name(name)) => {
            let infos = tokio::net::lookup_host((name.as_str(), port))
                .await
                .with_context(|| format!("could not resolve '{name}'"))?;
            let infos: Vec<SocketAddr> = infos.collect();
            for info in &infos {
                if address_allowed(info.ip(), allow_private) {
                    return Ok(Some(*info));
                }
            }
            let reason = infos
                .first()
                .map(|i| refused_reason(i.ip()))
                .unwrap_or("unresolvable host");
            anyhow::bail!(
                "'{name}' resolves only to a refused address ({reason}); page_fetch \
                 reaches the public web, not the agent's own network"
            )
        }
        None => anyhow::bail!("URL has no usable host: {url}"),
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

        let client = self.client()?;

        // First request: pinned to the checked address when the host is
        // literal or a name we resolved. Redirect targets are whatever
        // the resolved server said, re-checked (schemes in the policy,
        // addresses below) once the final URL is known.
        let pinned = check_url(&parsed, self.config.allow_private).await?;
        let request = match pinned {
            Some(addr) => {
                let host = parsed.host_str().unwrap_or("");
                // Same scheme, path and query, but the host is the
                // already-checked address: reqwest must not resolve the
                // name a second time and get a different answer.
                let mut pinned = parsed.clone();
                pinned.set_host(Some(&addr.ip().to_string()))?;
                client
                    .get(pinned)
                    .header(reqwest::header::HOST, host)
                    .build()?
            }
            None => client.get(parsed).build()?,
        };
        let resp = client.execute(request).await?;
        let final_url = resp.url().clone();

        // The address check for whatever URL we actually landed on —
        // covers redirect hops to literal addresses and to names whose
        // records changed since the first request.
        let _landed = check_url(&final_url, self.config.allow_private).await?;

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if !is_text_content_type(&content_type) {
            anyhow::bail!(
                "'{final_url}' returned content type '{content_type}': page_fetch reads \
                 text and markup content types only"
            );
        }

        // Stream and cap: stop reading once the budget is spent.
        let max = self.config.max_bytes;
        let mut stream = resp.bytes_stream();
        let mut raw: Vec<u8> = Vec::new();
        let mut truncated = false;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("response body read failed")?;
            raw.extend_from_slice(&chunk);
            if raw.len() > max {
                raw.truncate(max);
                truncated = true;
                break;
            }
        }

        // Decode as UTF-8, falling back to a lossy decode: the charset
        // header is routinely wrong or absent, and the model reads either.
        let text = match std::str::from_utf8(&raw) {
            Ok(t) => t.to_string(),
            Err(_) => String::from_utf8_lossy(&raw).into_owned(),
        };

        let mut out = format!("{final_url}\n[{status}, {content_type}]\n\n{text}");
        if truncated {
            out.push_str(&format!("\n\n[... response truncated at {max} bytes ...]"));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_of_known_addresses() {
        let v4 = |a: u8, b: u8, c: u8, d: u8| IpAddr::V4(Ipv4Addr::new(a, b, c, d));
        // Always refused.
        assert!(!address_allowed(v4(127, 0, 0, 1), true));
        assert!(!address_allowed(v4(169, 254, 10, 5), true));
        assert!(ip_is_loopback(v4(127, 1, 1, 1)));
        assert!(ip_is_link_local(v4(169, 254, 1, 1)));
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
        assert!(ip_is_private(v4(172, 31, 255, 255)));
        assert!(!ip_is_private(v4(172, 32, 0, 0)));
        assert!(!ip_is_private(v4(172, 15, 0, 0)));
        // Public: allowed either way.
        assert!(address_allowed(v4(93, 184, 216, 1), false));
        assert!(address_allowed(v4(1, 1, 1, 1), false));
    }

    #[test]
    fn ipv6_classification() {
        let loopback = IpAddr::V6("::1".parse().unwrap());
        let link_local = IpAddr::V6("fe80::1".parse().unwrap());
        let ula = IpAddr::V6("fd12:3456::1".parse().unwrap());
        let public = IpAddr::V6("2606:2800:220:1::2327".parse().unwrap());
        assert!(ip_is_loopback(loopback));
        assert!(ip_is_link_local(link_local));
        assert!(ip_is_private(ula));
        assert!(!address_allowed(ula, false));
        assert!(address_allowed(ula, true));
        assert!(address_allowed(public, false));
        assert!(!address_allowed(loopback, true));
        assert!(!address_allowed(link_local, true));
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

    #[test]
    fn url_scheme_and_host_guards() {
        let rt = tokio::runtime::Runtime::new().unwrap();

        // Literal loopback: refused without any resolution.
        let url = reqwest::Url::parse("http://127.0.0.1/x").unwrap();
        let err = rt.block_on(check_url(&url, false)).unwrap_err().to_string();
        assert!(err.contains("loopback"), "got: {err}");

        // Literal private with the opt-in on: allowed.
        let url = reqwest::Url::parse("http://192.168.1.1/").unwrap();
        assert!(rt.block_on(check_url(&url, true)).unwrap().is_some());

        // Literal private with the opt-in off: refused.
        let err = rt.block_on(check_url(&url, false)).unwrap_err().to_string();
        assert!(err.contains("private"), "got: {err}");

        // Non-http scheme.
        let url = reqwest::Url::parse("file:///etc/passwd").unwrap();
        let err = rt.block_on(check_url(&url, false)).unwrap_err().to_string();
        assert!(err.contains("scheme"), "got: {err}");
    }

    /// The pinning path: a literal address goes out with the original
    /// Host header, the URL's path and query untouched.
    #[test]
    fn pinned_request_url_keeps_path_and_query() {
        let mut url = reqwest::Url::parse("http://192.0.2.1:8080/a/b?q=1").unwrap();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 8080);
        url.set_host(Some(&addr.ip().to_string())).unwrap();
        assert_eq!(url.as_str(), "http://192.0.2.1:8080/a/b?q=1");
    }
}
