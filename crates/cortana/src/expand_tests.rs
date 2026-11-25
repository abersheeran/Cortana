use super::*;

fn env(name: &str) -> Option<String> {
    match name {
        "HOME" => Some("/home/owner".into()),
        "TOKEN" => Some("t0k".into()),
        "EMPTY" => Some(String::new()),
        "NESTED" => Some("${TOKEN}".into()),
        "CJK" => Some("密钥🙂".into()),
        _ => None,
    }
}

fn run(text: &str) -> Result<String, String> {
    expand(text, &env)
}

#[test]
fn substitutes_set_variables_anywhere_in_the_text() {
    assert_eq!(run("${HOME}").unwrap(), "/home/owner");
    assert_eq!(
        run("Bearer ${TOKEN} at ${HOME}/x").unwrap(),
        "Bearer t0k at /home/owner/x"
    );
    assert_eq!(run("${EMPTY}").unwrap(), "");
    assert_eq!(run("plain text").unwrap(), "plain text");
    assert_eq!(run("").unwrap(), "");
}

#[test]
fn defaults_apply_when_a_variable_is_unset_or_empty() {
    assert_eq!(run("${MISSING:-fallback}").unwrap(), "fallback");
    assert_eq!(run("${EMPTY:-fallback}").unwrap(), "fallback");
    assert_eq!(run("${TOKEN:-fallback}").unwrap(), "t0k");
    assert_eq!(run("a${MISSING:-}b").unwrap(), "ab");
    assert_eq!(
        run("${MISSING:-http://localhost:8123}/api").unwrap(),
        "http://localhost:8123/api"
    );
}

#[test]
fn an_unset_variable_without_a_default_is_an_error() {
    assert_eq!(
        run("x ${GITHUB_TOKEN} y").unwrap_err(),
        "variable GITHUB_TOKEN is not set"
    );
}

#[test]
fn dollars_outside_a_reference_are_literal() {
    assert_eq!(run("$$").unwrap(), "$");
    assert_eq!(run("$${TOKEN}").unwrap(), "${TOKEN}");
    assert_eq!(run("cost $5 and $").unwrap(), "cost $5 and $");
    assert_eq!(run("$TOKEN").unwrap(), "$TOKEN");
    assert_eq!(run("$$$").unwrap(), "$$");
}

#[test]
fn malformed_references_are_errors_that_do_not_echo_the_text() {
    assert_eq!(
        run("ab${TOKEN").unwrap_err(),
        "unterminated ${ at character 3"
    );
    assert_eq!(run("${").unwrap_err(), "unterminated ${ at character 1");
    assert_eq!(
        run("${}").unwrap_err(),
        "empty variable name at character 1"
    );
    assert_eq!(
        run("${:-default}").unwrap_err(),
        "empty variable name at character 1"
    );
    let error = run("x${sk-secret}").unwrap_err();
    assert_eq!(
        error,
        "invalid variable name at character 2 (use A-Z, a-z, 0-9, and _)"
    );
    assert!(!error.contains("secret"));
    assert!(run("${A B}").is_err());
    assert!(run("${A.B}").is_err());
}

#[test]
fn substituted_text_is_not_expanded_again() {
    assert_eq!(run("${NESTED}").unwrap(), "${TOKEN}");
    assert_eq!(run("${MISSING:-${TOKEN}").unwrap(), "${TOKEN");
    assert_eq!(run("${MISSING:-$$}").unwrap(), "$$");
}

#[test]
fn multibyte_text_and_values_stay_intact() {
    assert_eq!(run("令牌：${CJK}，完").unwrap(), "令牌：密钥🙂，完");
    assert_eq!(run("🙂$🙂$$").unwrap(), "🙂$🙂$");
    assert_eq!(run("${MISSING:-默认值}").unwrap(), "默认值");
    assert_eq!(
        run("令牌${CJK").unwrap_err(),
        "unterminated ${ at character 3"
    );
    assert!(run("${变量}").is_err());
}
