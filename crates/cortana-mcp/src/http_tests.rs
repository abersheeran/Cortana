use super::*;

fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn endpoints_must_be_http_urls() {
    assert!(endpoint("https://mcp.example.com/mcp").is_ok());
    assert!(endpoint("http://127.0.0.1:8123/api/mcp").is_ok());
    assert_eq!(
        endpoint("ws://example.com/mcp").unwrap_err(),
        "url: must be http or https, not ws"
    );
    assert!(
        endpoint("not a url")
            .unwrap_err()
            .starts_with("url: not a valid URL (")
    );
}

#[test]
fn loopback_names_and_addresses_are_recognized() {
    let loopback = |url: &str| is_loopback(&Url::parse(url).unwrap());
    assert!(loopback("http://localhost:8000/mcp"));
    assert!(loopback("http://LOCALHOST/mcp"));
    assert!(loopback("http://127.0.0.1:8000/mcp"));
    assert!(loopback("http://[::1]:8000/mcp"));
    assert!(!loopback("http://10.0.0.2/mcp"));
    assert!(!loopback("https://mcp.example.com/mcp"));
}

#[test]
fn headers_are_sent_as_configured_and_marked_sensitive() {
    let map = header_map(&headers(&[
        ("Authorization", "Bearer secret-token"),
        ("X-Api-Key", "k"),
    ]))
    .unwrap();
    let authorization = &map[&AUTHORIZATION];
    assert_eq!(authorization, "Bearer secret-token");
    assert!(authorization.is_sensitive());
    assert_eq!(map[&HeaderName::from_static("x-api-key")], "k");
}

#[test]
fn header_errors_name_the_header_but_not_its_value() {
    for reserved in ["Accept", "mcp-session-id", "Last-Event-ID"] {
        assert_eq!(
            header_map(&headers(&[(reserved, "x")])).unwrap_err(),
            format!("headers.{reserved}: is set by the MCP transport and cannot be configured")
        );
    }
    let error = header_map(&headers(&[("X-Key", "secret\nvalue")])).unwrap_err();
    assert_eq!(error, "headers.X-Key: is not a valid header value");
    assert_eq!(
        header_map(&headers(&[("Bad Name", "x")])).unwrap_err(),
        "headers: \"Bad Name\" is not a valid header name"
    );
}

#[test]
fn authorization_is_found_in_any_case() {
    assert!(sets_authorization(&headers(&[("authorization", "x")])));
    assert!(sets_authorization(&headers(&[("AUTHORIZATION", "x")])));
    assert!(!sets_authorization(&headers(&[("X-Authorization", "x")])));
}
