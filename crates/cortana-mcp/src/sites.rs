use std::net::Ipv4Addr;

use reqwest::Url;
use rmcp::model::ContentBlock;

/// Resolves a `url` argument using Playwright's scheme and loopback defaults.
pub(crate) fn from_argument(value: &str) -> Option<String> {
    let has_scheme = value.split_once("://").is_some_and(|(scheme, _)| {
        let mut bytes = scheme.bytes();
        bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    }) || ["about:", "data:", "blob:", "javascript:"]
        .iter()
        .any(|scheme| value.starts_with(scheme));
    if has_scheme {
        return from_url(value);
    }
    let scheme = if ["localhost", "127.0.0.1", "0.0.0.0", "[::1]"]
        .iter()
        .any(|host| value.starts_with(host))
    {
        "http"
    } else {
        "https"
    };
    from_url(&format!("{scheme}://{value}"))
}

/// The normalized host and optional non-default port of an HTTP(S) URL.
pub(crate) fn from_url(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    if host.is_empty() {
        return None;
    }
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

/// Whether a normalized `site` is covered by a normalized `approved` site.
pub(crate) fn matches(site: &str, approved: &str) -> bool {
    if site == approved {
        return true;
    }
    // Bracketed IPv6 hosts can only match exactly, including the port.
    if site.starts_with('[') || approved.starts_with('[') {
        return false;
    }
    let (host, port) = site.split_once(':').unwrap_or((site, ""));
    let (approved_host, approved_port) = approved.split_once(':').unwrap_or((approved, ""));
    port == approved_port
        && host
            .strip_suffix(approved_host)
            .is_some_and(|before| before.ends_with('.'))
        && host.parse::<Ipv4Addr>().is_err()
        && approved_host.parse::<Ipv4Addr>().is_err()
}

/// The URL in the last `### Page` section of the server's raw text content.
pub(crate) fn page_url(blocks: &[ContentBlock]) -> Option<&str> {
    let lines = blocks.iter().filter_map(|block| match block {
        ContentBlock::Text(text) => Some(text.text.lines()),
        _ => None,
    });
    let mut in_page = false;
    let mut url = None;
    for line in lines.flatten() {
        if let Some(heading) = line.strip_prefix("### ") {
            in_page = heading == "Page";
            if in_page {
                url = None;
            }
        } else if in_page && url.is_none() {
            url = line.strip_prefix("- Page URL: ");
        }
    }
    url
}

#[cfg(test)]
#[path = "sites_tests.rs"]
mod tests;
