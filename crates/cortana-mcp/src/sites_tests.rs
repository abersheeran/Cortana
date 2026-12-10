use super::*;

#[test]
fn urls_normalize_hosts_and_keep_non_default_ports() {
    for (url, site) in [
        ("https://WWW.X.COM./a?b#c", "x.com"),
        ("HTTP://www.www.X.COM:80/", "www.x.com"),
        ("https://user:secret@x.com:443/", "x.com"),
        ("http://x.com:443/", "x.com:443"),
        ("https://www.x.com:8443/", "x.com:8443"),
        ("http://127.0.0.1:3000/", "127.0.0.1:3000"),
        ("http://[0:0:0:0:0:0:0:1]:3000/", "[::1]:3000"),
    ] {
        assert_eq!(from_url(url).as_deref(), Some(site), "{url}");
    }
    assert_eq!(from_url("x.com/path"), None);
}

#[test]
fn arguments_get_playwrights_default_scheme() {
    for (url, site) in [
        ("www.x.com:443/path", "x.com"),
        ("x.com:80/path", "x.com:80"),
        ("localhost:80/path", "localhost"),
        ("127.0.0.1:80/path", "127.0.0.1"),
        ("0.0.0.0:80/path", "0.0.0.0"),
        ("[::1]:80/path", "[::1]"),
        ("localhost:3000/", "localhost:3000"),
        ("x.com/path/tokens://more", "x.com"),
    ] {
        assert_eq!(from_argument(url).as_deref(), Some(site), "{url}");
    }
    for url in [
        "https://",
        "x.com:bad-port",
        "ftp://x.com/page",
        "a+1-.test://x.com",
        "file:///some/path",
        "about:blank",
        "data:text/plain,test",
        "blob:https://x.com/id",
        "javascript:void(0)",
    ] {
        assert_eq!(from_argument(url), None, "{url}");
    }
}

#[test]
fn approval_matches_equal_hosts_and_subdomains_at_the_same_port() {
    for (site, approved) in [
        ("x.com", "x.com"),
        ("a.b.x.com", "x.com"),
        ("a.x.com:3000", "x.com:3000"),
        ("127.0.0.1:3000", "127.0.0.1:3000"),
        ("[::1]", "[::1]"),
    ] {
        assert!(matches(site, approved), "{site} by {approved}");
    }
    for (site, approved) in [
        ("x.com", "a.x.com"),
        ("notx.com", "x.com"),
        ("x.com.other.test", "x.com"),
        ("x.com", "x.com:3000"),
        ("a.x.com:3001", "x.com:3000"),
        ("127.0.0.1", "127.0.0.2"),
        ("127.0.0.1", "0.0.1"),
        ("a.127.0.0.1", "127.0.0.1"),
        ("[::1]:3000", "[::1]"),
        ("[::1]:3000", "[::2]:3000"),
    ] {
        assert!(!matches(site, approved), "{site} by {approved}");
    }
}

#[test]
fn page_url_uses_the_last_exact_page_section_across_text_blocks() {
    let content = [
        ContentBlock::text("### Result\n### Page\n- Page URL: https://fake.test/"),
        ContentBlock::text(
            "### Ran Playwright code\r\n### Page\r\n- Page URL: https://x.com/\r\n- Page Title: X",
        ),
        ContentBlock::text("### Snapshot\n### Page content\n- Page URL: https://other.test/"),
    ];
    assert_eq!(page_url(&content), Some("https://x.com/"));
}

#[test]
fn page_url_ignores_lines_outside_the_last_page_section() {
    for content in [
        "### Result\n- Page URL: https://fake.test/",
        "### Page \n- Page URL: https://fake.test/",
        "### Result\n### Page\n- Page URL: https://fake.test/\n### Page\n### Snapshot",
        "### Page\n### Snapshot\n- Page URL: https://fake.test/",
    ] {
        assert_eq!(page_url(&[ContentBlock::text(content)]), None, "{content}");
    }
}

#[test]
fn page_url_ignores_headings_and_urls_in_fenced_code() {
    for fence in ["```", "~~~"] {
        let fake_page =
            format!("   {fence}yaml\n### Page\n- Page URL: https://fake.test/\n{fence}");
        assert_eq!(page_url(&[ContentBlock::text(&fake_page)]), None);

        let content = [
            ContentBlock::text(format!(
                "### Page\n{fence}text\n- Page URL: https://fake.test/\n{fence}\n- Page URL: https://real.test/"
            )),
            ContentBlock::text(format!("### Snapshot\n{fake_page}")),
            ContentBlock::text(format!("{fence}text\n### Page\n{fence}")),
        ];
        assert_eq!(page_url(&content), Some("https://real.test/"));
    }
}
