use std::net::Ipv4Addr;

use reqwest::Url;
use rmcp::model::ContentBlock;

/// The site of a `url` argument, resolved with Playwright's defaults.
pub(crate) fn from_argument(value: &str) -> Option<String> {
    site(&resolve_url(value)?)
}

/// Resolves a `url` argument using Playwright's scheme and loopback defaults.
pub(crate) fn resolve_url(value: &str) -> Option<Url> {
    let has_scheme = value.split_once("://").is_some_and(|(scheme, _)| {
        let mut bytes = scheme.bytes();
        bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    }) || ["about:", "data:", "blob:", "javascript:"]
        .iter()
        .any(|scheme| value.starts_with(scheme));
    if has_scheme {
        return Url::parse(value).ok();
    }
    let scheme = if ["localhost", "127.0.0.1", "0.0.0.0", "[::1]"]
        .iter()
        .any(|host| value.starts_with(host))
    {
        "http"
    } else {
        "https"
    };
    Url::parse(&format!("{scheme}://{value}")).ok()
}

/// The normalized URL for an argument, including Playwright's default scheme.
pub(crate) fn normalize_argument_url(value: &str) -> Option<String> {
    resolve_url(value).map(String::from)
}

/// The normalized form of an absolute URL reported by the browser.
pub(crate) fn normalize_url(value: &str) -> Option<String> {
    Url::parse(value).ok().map(String::from)
}

/// The normalized host and optional non-default port of an HTTP(S) URL.
pub(crate) fn from_url(value: &str) -> Option<String> {
    site(&Url::parse(value).ok()?)
}

fn site(url: &Url) -> Option<String> {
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

/// Pairs each raw line with its text outside Markdown code fences.
pub(crate) fn report_lines<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> impl Iterator<Item = (&'a str, Option<&'a str>)> {
    let mut fence = None;
    lines.map(move |line| {
        let text = line.trim_end_matches(['\r', '\n']);
        let code = text.trim_start_matches(' ');
        let in_code = fence.is_some();
        if text.len() - code.len() <= 3
            && let Some(marker @ (b'`' | b'~')) = code.bytes().next()
        {
            let length = code.bytes().take_while(|&byte| byte == marker).count();
            if length >= 3 {
                if !in_code {
                    if marker != b'`' || !code[length..].contains('`') {
                        fence = Some((marker, length));
                    }
                } else if fence.is_some_and(|(open, width)| {
                    marker == open && length >= width && code[length..].trim().is_empty()
                }) {
                    fence = None;
                }
            }
        }
        (line, (!in_code && fence.is_none()).then_some(text))
    })
}

/// The URL in the last unfenced `### Page` section of the server's text content.
pub(crate) fn page_url(blocks: &[ContentBlock]) -> Option<&str> {
    let lines = blocks
        .iter()
        .filter_map(ContentBlock::as_text)
        .flat_map(|text| text.text.lines());
    let mut in_page = false;
    let mut url = None;
    for line in report_lines(lines).filter_map(|(_, text)| text) {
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
