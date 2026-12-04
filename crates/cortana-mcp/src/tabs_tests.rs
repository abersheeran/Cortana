use super::*;

const A: &str = "https://a.test/";
const B: &str = "https://b.test/";
const C: &str = "https://c.test/";

fn report(block: &str, title: &str) -> Option<Vec<(String, bool)>> {
    let blocks = [ContentBlock::text(block)];
    Some(
        parse(&section(&blocks, title)?)?
            .into_iter()
            .map(|tab| (tab.url.to_owned(), tab.current))
            .collect(),
    )
}

#[test]
fn parses_last_tab_section_and_uses_the_actual_link_url() {
    let tabs = report(
        "\
### Open tabs
- 0: [old](https://old.test)
### Result
- 0: [other](https://other.test)
### Open tabs

- 0: (current) [a[title](part) ](https://evil.test)](https://example.test/wiki/Foo_(bar)) [crashed] [isolatedContext: work]
- 1: [data](data:text/plain,hello](no-scheme))
- 2: [empty]()
- 3: [extension](x-test+.1://host/path)

### Page
- Page URL: https://example.test/wiki/Foo_(bar)",
        "Open tabs",
    )
    .unwrap();
    assert_eq!(
        tabs.iter()
            .map(|(url, current)| (url.as_str(), *current))
            .collect::<Vec<_>>(),
        [
            ("https://example.test/wiki/Foo_(bar)", true),
            ("data:text/plain,hello](no-scheme)", false),
            ("", false),
            ("x-test+.1://host/path", false),
        ]
    );
}

#[test]
fn parses_empty_groups_and_rejects_partial_or_malformed_lists() {
    for text in [
        "No open tabs.",
        "No open tabs. Navigate to a URL to create one.",
    ] {
        assert_eq!(
            report(&format!("### Result\n{text}"), "Result"),
            Some(vec![])
        );
    }
    for lines in [
        "",
        "- 1: [skipped](about:blank)",
        "- 0: [valid](about:blank)\n- 2: [skipped](about:blank)",
        "- 0: [relative](/some/path)",
        "- 0: [bad](1http://example.test)",
        "- 0: [bad](é://example.test)",
        "- 0: [no closing parenthesis](https://example.test",
        "- 0: (current) [first](about:blank)\n- 1: (current) [second](about:blank)",
        "- 0: [valid](about:blank)\nunexpected text",
    ] {
        assert_eq!(
            report(&format!("### Open tabs\n{lines}"), "Open tabs"),
            None,
            "{lines}"
        );
    }
}

fn observed(state: &mut TabState, tool: &str, args: Value, error: bool, reply: &str) {
    let call = Call::new(tool, args.as_object().unwrap());
    let content = vec![ContentBlock::text(reply)];
    let result = if error {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    };
    state.observe(tool, call, &result, Some("tape"), None);
}

fn owners(state: &TabState) -> Vec<Option<&str>> {
    state
        .tabs
        .as_ref()
        .unwrap()
        .iter()
        .map(|tab| tab.owner.as_deref())
        .collect()
}

#[test]
fn new_select_and_close_track_the_correct_slots() {
    let mut state = TabState::default();
    observed(
        &mut state,
        BROWSER_TABS,
        json!({"action":"new"}),
        false,
        "### Result\n- 0: [owner](https://a.test/)\n- 1: (current) [new](about:blank)",
    );
    assert_eq!(owners(&state), [None, Some("tape")]);
    observed(
        &mut state,
        BROWSER_TABS,
        json!({"action":"new"}),
        false,
        "### Result\n- 0: [owner](https://a.test/)\n- 1: [old](about:blank)\n- 2: [new](about:blank)",
    );
    assert_eq!(owners(&state), [None, Some("tape"), Some("tape")]);

    observed(
        &mut state,
        BROWSER_TABS,
        json!({"action":"select","index":0}),
        false,
        "### Result\n- 0: (current) [owner](https://a.test/)\n- 1: [old](about:blank)\n- 2: [new](about:blank)",
    );
    assert_eq!(state.current_index, Some(0));
    observed(
        &mut state,
        BROWSER_TABS,
        json!({"action":"close"}),
        false,
        "### Result\n- 0: (current) [old](about:blank)\n- 1: [new](https://b.test/)",
    );
    assert_eq!(owners(&state), [Some("tape"), Some("tape")]);
    assert_eq!(state.tabs.as_ref().unwrap()[1].url, B);
    observed(
        &mut state,
        "browser_close",
        json!({}),
        false,
        "### Result\nClosed",
    );
    assert_eq!(state.tabs, Some(vec![]));
    assert_eq!(state.current_index, None);
}

#[test]
fn an_error_can_report_a_new_tab_before_navigation_failed() {
    for (tabs, expected) in [(None, None), (Some(vec![]), Some("tape"))] {
        let mut state = TabState {
            tabs,
            current_index: None,
        };
        observed(
            &mut state,
            BROWSER_TABS,
            json!({"action":"new","url":A}),
            true,
            "### Error\nFailed to navigate\n### Page\n- Page URL: about:blank",
        );
        assert_eq!(owners(&state), [expected]);
        assert_eq!(state.current_index, Some(0));
    }
}

#[test]
fn a_failed_new_call_cannot_claim_an_already_known_current_tab() {
    let mut state = TabState {
        tabs: Some(vec![tracked(A, None), tracked(B, Some("other"))]),
        current_index: Some(0),
    };
    observed(
        &mut state,
        BROWSER_TABS,
        json!({"action":"new"}),
        true,
        "### Error\nFailed to open\n### Open tabs\n- 0: (current) [owner](https://a.test/)\n- 1: [other](https://b.test/)",
    );
    assert_eq!(owners(&state), [None, Some("other")]);
}

#[test]
fn list_claims_only_the_tab_created_by_ensure_tab() {
    for (previous, url, expected) in [
        (None, A, None),
        (None, BLANK, Some("tape")),
        (Some(vec![]), A, Some("tape")),
        (Some(vec![tracked(BLANK, None)]), BLANK, None),
    ] {
        let mut state = TabState {
            tabs: previous,
            current_index: None,
        };
        observed(
            &mut state,
            BROWSER_TABS,
            json!({"action":"list"}),
            false,
            &format!("### Result\n- 0: (current) [tab]({url})"),
        );
        assert_eq!(owners(&state), [expected]);
    }
    let mut state = TabState::default();
    observed(
        &mut state,
        BROWSER_TABS,
        json!({"action":"list"}),
        true,
        "### Result\n- 0: (current) [invalid](about:blank)",
    );
    assert!(state.tabs.is_none());
}

#[test]
fn a_single_page_preserves_ownership_and_does_not_claim_an_inspected_tab() {
    let cases = [
        (None, None, "browser_snapshot", A, None),
        (None, None, "browser_navigate", A, Some("tape")),
        (Some(vec![]), None, "browser_click", A, Some("tape")),
        (
            Some(vec![tracked(B, Some("other"))]),
            Some(0),
            "browser_navigate",
            A,
            Some("other"),
        ),
    ];
    for (tabs, current_index, tool, url, expected) in cases {
        let mut state = TabState {
            tabs,
            current_index,
        };
        observed(
            &mut state,
            tool,
            json!({}),
            false,
            &format!("### Page\n- Page URL: {url}"),
        );
        assert_eq!(
            state.tabs.as_deref(),
            Some([tracked(url, expected)].as_slice()),
            "{tool} {url}"
        );
        assert_eq!(state.current_index, Some(0));
    }
}

fn live(urls: &[&'static str]) -> Vec<TabInfo<'static>> {
    urls.iter()
        .map(|url| TabInfo {
            url,
            current: false,
        })
        .collect()
}

#[test]
fn exact_matches_maximize_cardinality_then_protect_owner_tabs_and_minimize_movement() {
    let prev = [
        tracked(A, Some("first")),
        tracked(A, None),
        tracked(B, Some("last")),
    ];
    assert_eq!(
        reconcile(&prev, &live(&[A, B])),
        [tracked(A, None), tracked(B, Some("last"))]
    );
    let prev = [
        tracked(A, Some("first")),
        tracked(A, Some("second")),
        tracked(B, Some("last")),
    ];
    assert_eq!(
        reconcile(&prev, &live(&[A, B])),
        [tracked(A, Some("first")), tracked(B, Some("last"))]
    );
    let prev = [
        tracked(A, Some("first")),
        tracked(B, None),
        tracked(C, Some("last")),
    ];
    assert_eq!(
        reconcile(&prev, &live(&[B, C, A])),
        [tracked(B, None), tracked(C, Some("last")), tracked(A, None)]
    );
}

#[test]
fn second_pass_uses_site_and_blank_matches_only_between_exact_neighbors() {
    let url = "https://www.b.test/route#new";
    let prev = [
        tracked(A, None),
        tracked(B, Some("tape")),
        tracked(C, Some("other")),
    ];
    assert_eq!(
        reconcile(&prev, &live(&[A, url, C])),
        [
            tracked(A, None),
            tracked(url, Some("tape")),
            tracked(C, Some("other"))
        ]
    );
    assert_eq!(
        reconcile(&prev, &live(&[A, C, url])),
        [
            tracked(A, None),
            tracked(C, Some("other")),
            tracked(url, None)
        ]
    );
    let prev = [tracked(A, None), tracked(BLANK, Some("tape"))];
    assert_eq!(
        reconcile(&prev, &live(&[A, B])),
        [tracked(A, None), tracked(B, Some("tape"))]
    );
    assert_eq!(reconcile(&prev, &live(&[B])), [tracked(B, None)]);
}

#[test]
fn newly_appeared_tabs_remain_unowned_during_other_tools() {
    let mut state = TabState {
        tabs: Some(vec![tracked(A, Some("tape"))]),
        current_index: Some(0),
    };
    observed(
        &mut state,
        "browser_click",
        json!({}),
        false,
        "### Open tabs\n- 0: [dragged](https://b.test/)\n- 1: (current) [mine](https://a.test/)",
    );
    assert_eq!(owners(&state), [None, Some("tape")]);
    assert_eq!(state.current_index, Some(1));
}

#[test]
fn cleanup_spawned_blank_requires_an_entirely_owned_previous_group() {
    let blank = [tracked(BLANK, None)];
    assert!(spawned_blank(
        &[tracked(A, Some("tape"))],
        &blank,
        Some("tape")
    ));
    assert!(!spawned_blank(
        &[tracked(BLANK, Some("tape"))],
        &blank,
        Some("tape")
    ));
    assert!(!spawned_blank(
        &[tracked(A, Some("tape")), tracked(B, None)],
        &blank,
        Some("tape")
    ));
    assert!(!spawned_blank(
        &[tracked(A, Some("other"))],
        &blank,
        Some("tape")
    ));
    assert!(spawned_blank(&[tracked(A, Some("other"))], &blank, None));
}

#[test]
fn page_only_replies_preserve_other_tabs_and_use_a_unique_match_when_needed() {
    let mut state = TabState {
        tabs: Some(vec![
            tracked(A, None),
            tracked(B, Some("other")),
            tracked(C, Some("tape")),
        ]),
        current_index: None,
    };
    observed(
        &mut state,
        "browser_snapshot",
        json!({}),
        false,
        &format!("### Page\n- Page URL: {B}"),
    );
    assert_eq!(state.current_index, Some(1));
    assert_eq!(owners(&state), [None, Some("other"), Some("tape")]);
    let redirected = "https://redirected.test/";
    observed(
        &mut state,
        "browser_evaluate",
        json!({}),
        false,
        &format!("### Page\n- Page URL: {redirected}"),
    );
    assert_eq!(
        state.tabs.as_ref().unwrap()[1],
        tracked(redirected, Some("other"))
    );
    observed(
        &mut state,
        BROWSER_TABS,
        json!({"action":"new"}),
        false,
        "### Page\n- Page URL: about:blank",
    );
    assert_eq!(state.current_index, Some(3));
    assert_eq!(
        owners(&state),
        [None, Some("other"), Some("tape"), Some("tape")]
    );

    observed(
        &mut state,
        BROWSER_TABS,
        json!({"action":"select","index":0}),
        false,
        &format!("### Page\n- Page URL: {A}"),
    );
    assert_eq!(state.current_index, Some(0));
    assert!(!state.owns(CloseTarget::Current, "tape"));

    let mut ambiguous = TabState {
        tabs: Some(vec![tracked(A, None), tracked(A, Some("other"))]),
        current_index: None,
    };
    observed(
        &mut ambiguous,
        "browser_click",
        json!({}),
        false,
        &format!("### Page\n- Page URL: {A}"),
    );
    assert_eq!(ambiguous.current_index, None);
    assert_eq!(owners(&ambiguous), [None, Some("other")]);
}

#[test]
fn malformed_close_indices_do_not_resolve_to_a_tracked_current_tab() {
    let state = TabState {
        tabs: Some(vec![tracked(A, Some("tape"))]),
        current_index: Some(0),
    };
    for index in [json!(-1), json!(1.0), json!("0"), json!(true), json!([])] {
        let close = json!({"action":"close","index":index});
        let select = json!({"action":"select","index":index});
        let call = Call::new(BROWSER_TABS, close.as_object().unwrap());
        assert!(matches!(call, Call::Close(CloseTarget::Invalid)));
        assert!(!call.switches_active(state.current_index));
        assert!(!state.owns(CloseTarget::Invalid, "tape"));
        let call = Call::new(BROWSER_TABS, select.as_object().unwrap());
        assert!(matches!(call, Call::Select(None)));
        assert!(!call.switches_active(state.current_index));
    }
    assert!(state.owns(CloseTarget::Current, "tape"));
    assert!(state.owns(CloseTarget::Index(0), "tape"));
}

#[test]
fn page_only_close_removes_closed_tab_and_does_not_overwrite_remaining_owner() {
    let mut state = TabState {
        tabs: Some(vec![tracked(A, None), tracked(B, Some("tape"))]),
        current_index: Some(1),
    };
    observed(
        &mut state,
        BROWSER_TABS,
        json!({"action":"close","index":1}),
        false,
        &format!("### Page\n- Page URL: {A}"),
    );
    assert_eq!(state.tabs.as_deref(), Some(&[tracked(A, None)][..]));
    assert_eq!(state.current_index, Some(0));
    assert!(!state.owns(CloseTarget::Current, "tape"));
}
