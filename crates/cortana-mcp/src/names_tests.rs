use super::*;

const LONG: &str = "list_repository_collaborators_with_permissions_and_pending_invitations.v2";

#[test]
fn accepts_valid_names() {
    let longest = "a".repeat(32);
    for name in [
        "github",
        "a",
        "home-assistant",
        "notes_2",
        "_private",
        "x-",
        longest.as_str(),
    ] {
        let parsed = name.parse::<ServerName>().unwrap();
        assert_eq!(parsed.to_string(), name);
        assert_eq!(parsed.as_ref(), name);
    }
}

#[test]
fn rejects_each_kind_of_invalid_name() {
    let parse = |name: &str| name.parse::<ServerName>();
    assert_eq!(parse(""), Err(NameError::Empty));
    assert_eq!(parse(&"a".repeat(33)), Err(NameError::TooLong));
    assert_eq!(parse("my server"), Err(NameError::InvalidCharacter(' ')));
    assert_eq!(parse("mcp.weather"), Err(NameError::InvalidCharacter('.')));
    assert_eq!(parse("notes@home"), Err(NameError::InvalidCharacter('@')));
    assert_eq!(parse("café"), Err(NameError::InvalidCharacter('é')));
    assert_eq!(parse("a__b"), Err(NameError::DoubleUnderscore));
    assert_eq!(parse("___"), Err(NameError::DoubleUnderscore));
    assert_eq!(parse("github_"), Err(NameError::TrailingUnderscore));
}

#[test]
fn counts_length_in_characters() {
    assert_eq!(
        "é".repeat(32).parse::<ServerName>(),
        Err(NameError::InvalidCharacter('é'))
    );
    assert_eq!(
        "é".repeat(33).parse::<ServerName>(),
        Err(NameError::TooLong)
    );
}

#[test]
fn deserializes_through_validation() {
    let name = serde_json::from_str::<ServerName>(r#""github""#).unwrap();
    assert_eq!(name.as_ref(), "github");

    let error = serde_json::from_str::<ServerName>(r#""a__b""#)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains(r#"server name contains "__": "a__b""#),
        "{error}"
    );
}

#[test]
fn name_errors_explain_the_rule() {
    assert_eq!(
        NameError::InvalidCharacter(' ').to_string(),
        "invalid character ' ' in server name (use A-Z, a-z, 0-9, '_', '-')"
    );
    assert_eq!(
        NameError::TooLong.to_string(),
        "server name longer than 32 characters"
    );
    let _: &dyn Error = &NameError::Empty;
}

#[test]
fn tool_id_sanitizes_the_tool_name() {
    assert_eq!(tool_id("github", "create_issue"), "github__create_issue");
    assert_eq!(
        tool_id("weather", "mcp.weather/get"),
        "weather__mcp_weather_get"
    );
    assert_eq!(tool_id("srv", "get-forecast_v2"), "srv__get-forecast_v2");
    assert_eq!(tool_id("srv", "天气"), "srv____");
}

#[test]
fn tool_id_keeps_exactly_64_characters() {
    let tool = "t".repeat(64 - "srv__".len());
    let id = tool_id("srv", &tool);
    assert_eq!(id.len(), 64);
    assert_eq!(id, format!("srv__{tool}"));
}

#[test]
fn tool_id_cuts_long_names_with_a_stable_hash() {
    let id = tool_id("github", LONG);
    assert_eq!(
        id,
        "github__list_repository_collaborators_with_permissions_an_e10828"
    );
    assert_eq!(id.len(), 64);
    assert_eq!(tool_id("github", LONG), id);

    // Same sanitized prefix, different original names: the suffix tells them apart.
    let other = tool_id("github", &LONG.replace('.', "/"));
    assert_eq!(
        other,
        "github__list_repository_collaborators_with_permissions_an_d9b285"
    );

    let longest = "s".repeat(32);
    let tool = "x".repeat(200);
    assert_eq!(tool_id(&longest, &tool).len(), 64);
}

#[test]
fn hashed_id_always_adds_the_suffix() {
    let dotted = hashed_id("srv", "a.b");
    assert_eq!(dotted.len(), "srv__a_b_".len() + 6);
    assert!(dotted.starts_with("srv__a_b_"), "{dotted}");
    assert_ne!(dotted, tool_id("srv", "a_b"));
    assert_ne!(hashed_id("srv", "a/b"), dotted);
    assert_eq!(hashed_id("github", LONG), tool_id("github", LONG));
}

#[test]
fn split_id_uses_the_first_separator() {
    assert_eq!(
        split_id("github__create_issue"),
        Some(("github", "create_issue"))
    );
    assert_eq!(split_id("srv__a__b"), Some(("srv", "a__b")));
    assert_eq!(split_id("srv___private"), Some(("srv", "_private")));
    assert_eq!(split_id(&tool_id("srv", "a__b")), Some(("srv", "a__b")));
    assert_eq!(split_id("create_issue"), None);
    assert_eq!(split_id("__create_issue"), None);
    assert_eq!(split_id("srv__"), None);
}

#[test]
fn resource_key_joins_with_at() {
    let key = resource_key("notes", "notes://weekly/{week}");
    assert_eq!(key, "notes@notes://weekly/{week}");
    assert_eq!(
        key.split_once('@'),
        Some(("notes", "notes://weekly/{week}"))
    );
}

#[test]
fn hash64_matches_fnv1a_vectors() {
    assert_eq!(hash64(""), "cbf29ce484222325");
    assert_eq!(hash64("a"), "af63dc4c8601ec8c");
    assert_eq!(hash64("foobar"), "85944171f73967e8");
}
