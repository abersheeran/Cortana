use super::*;

#[test]
fn the_address_is_found_among_other_words() {
    for text in [
        "here: http://127.0.0.1:5/callback?code=c&state=s thanks",
        "地址：http://127.0.0.1:5/callback?code=c&state=s。",
        "httpx http:nothing http://127.0.0.1:5/callback?code=c&state=s",
    ] {
        let found = find_address(text, "http").unwrap();
        assert_eq!(param(&found, "state").as_deref(), Some("s"), "{text}");
        assert_eq!(param(&found, "code").as_deref(), Some("c"), "{text}");
    }
    let https = "回调是https://example.com/oauth?code=c&state=s";
    assert!(find_address(https, "http").is_none());
    assert_eq!(
        find_address(https, "https").unwrap().as_str(),
        "https://example.com/oauth?code=c&state=s"
    );
    assert!(find_address("https://example.com/no-query", "https").is_none());
    assert!(find_address("no address at all", "http").is_none());
}

#[test]
fn pages_escape_server_text() {
    assert_eq!(
        escape("<b>\"a\" & b</b>"),
        "&lt;b&gt;&quot;a&quot; &amp; b&lt;/b&gt;"
    );
}

#[tokio::test]
async fn the_default_callback_listens_on_a_random_loopback_port() {
    let (redirect, listener) = callback_address(None).await.unwrap();
    let port = listener.unwrap().local_addr().unwrap().port();
    assert_eq!(
        redirect.as_str(),
        format!("http://127.0.0.1:{port}/callback")
    );
}

#[tokio::test]
async fn a_configured_redirect_is_listened_on_only_when_it_is_a_free_loopback_port() {
    let (redirect, listener) = callback_address(Some("https://example.com/oauth"))
        .await
        .unwrap();
    assert_eq!(redirect.as_str(), "https://example.com/oauth");
    assert!(listener.is_none());

    let taken = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let configured = format!("http://localhost:{port}/done");
    let (_, listener) = callback_address(Some(&configured)).await.unwrap();
    assert!(listener.is_none());
    drop(taken);
    let (redirect, listener) = callback_address(Some(&configured)).await.unwrap();
    assert_eq!(redirect.as_str(), configured);
    assert_eq!(listener.unwrap().local_addr().unwrap().port(), port);

    assert!(
        callback_address(Some("not a url"))
            .await
            .unwrap_err()
            .starts_with("redirect_uri: not a valid URL (")
    );
}

#[tokio::test]
async fn the_listener_reads_only_get_targets() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    for (request, expected) in [
        (
            "GET /callback?code=c&state=s HTTP/1.1\r\nHost: x\r\n\r\n",
            Some("/callback?code=c&state=s"),
        ),
        ("POST /callback HTTP/1.1\r\n\r\n", None),
        ("GET http://evil/ HTTP/1.1\r\n\r\n", None),
    ] {
        let mut client = TcpStream::connect(address).await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_eq!(request_target(&mut stream).await.as_deref(), expected);
    }
}
