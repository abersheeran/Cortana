use super::*;

#[test]
fn star_matches_any_run() {
    assert!(matches("*", ""));
    assert!(matches("*", "anything"));
    assert!(matches("delete_*", "delete_"));
    assert!(matches("delete_*", "delete_issue"));
    assert!(!matches("delete_*", "undelete_issue"));
    assert!(matches("*_workflow*", "run_workflow"));
    assert!(matches("*_workflow*", "list_workflow_runs"));
    assert!(!matches("*_workflow*", "workflow"));
    assert!(matches("**", "a"));
}

#[test]
fn question_mark_matches_one_character() {
    assert!(matches("get_?", "get_a"));
    assert!(!matches("get_?", "get_"));
    assert!(!matches("get_?", "get_ab"));
    assert!(matches("??", "天气"));
    assert!(!matches("?", ""));
}

#[test]
fn matches_whole_string_case_sensitively() {
    assert!(matches("list", "list"));
    assert!(!matches("list", "list_issues"));
    assert!(!matches("list", "my_list"));
    assert!(!matches("List", "list"));
    assert!(!matches("x", ""));
    assert!(!matches("", "x"));
}

#[test]
fn empty_pattern_matches_empty_text() {
    assert!(matches("", ""));
}

#[test]
fn matches_resource_patterns() {
    assert!(matches(
        "resource:notes://*",
        "resource:notes://weekly/2026-W47"
    ));
    assert!(!matches("resource:notes://*", "resource:files://notes"));
}

#[test]
fn other_characters_are_literal() {
    assert!(matches("[a]", "[a]"));
    assert!(!matches("[ab]", "a"));
    assert!(matches("{week}", "{week}"));
    assert!(!matches("{a,b}", "a"));
    assert!(matches("(x)", "(x)"));
    assert!(matches("a.b", "a.b"));
    assert!(!matches("a.b", "axb"));
    assert!(matches(r"a\*", r"a\b"));
}

#[test]
fn backtracks_past_early_candidates() {
    assert!(matches("a*b*c", "aXbYbZc"));
    assert!(matches("a*b", "aXbYb"));
    assert!(matches("*ab", "aab"));
    assert!(matches("*a*b", "xaybab"));
    assert!(matches("a*?c", "abcc"));
    assert!(!matches("a*b", "aXbYc"));
    assert!(!matches("a*b*c", "aXbYbZ"));
    assert!(!matches("*a?", "ba"));
}
