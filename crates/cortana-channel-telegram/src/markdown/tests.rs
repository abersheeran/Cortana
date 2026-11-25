use super::{plain, render, split};

const TAGS: [&str; 7] = ["b", "i", "s", "code", "pre", "a", "blockquote"];

/// Check that tags are known and balanced, returning the visible UTF-16 length.
fn check(html: &str) -> usize {
    let mut open = Vec::new();
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        let end = at + rest[at..].find('>').expect("tag is closed");
        let tag = &rest[at + 1..end];
        if let Some(name) = tag.strip_prefix('/') {
            assert_eq!(open.pop(), Some(name.to_owned()), "{html}");
        } else {
            let name = tag.split(' ').next().unwrap();
            assert!(TAGS.contains(&name), "unknown tag {name} in {html}");
            open.push(name.to_owned());
        }
        rest = &rest[end + 1..];
    }
    assert!(open.is_empty(), "unclosed {open:?} in {html}");
    plain(html).encode_utf16().count()
}

#[test]
fn maps_each_element() {
    for (markdown, html) in [
        ("**bold**", "<b>bold</b>"),
        ("*italic* _too_", "<i>italic</i> <i>too</i>"),
        ("~~gone~~", "<s>gone</s>"),
        ("`a < b`", "<code>a &lt; b</code>"),
        (
            "```rust ignore\nfn x() {}\n```",
            "<pre><code class=\"language-rust\">fn x() {}</code></pre>",
        ),
        ("```\nplain\n```", "<pre>plain</pre>"),
        ("```a\"b\nx\n```", "<pre>x</pre>"),
        ("    indented", "<pre>indented</pre>"),
        (
            "[site](https://example.com/?a=1&b=\"2\")",
            "<a href=\"https://example.com/?a=1&amp;b=&quot;2&quot;\">site</a>",
        ),
        ("[mail](mailto:a@b.c)", "<a href=\"mailto:a@b.c\">mail</a>"),
        ("[notes](./notes.md)", "notes (./notes.md)"),
        (
            "<https://example.com>",
            "<a href=\"https://example.com\">https://example.com</a>",
        ),
        ("<a@b.c>", "a@b.c"),
        (
            "[`code` link](https://x.y)",
            "<a href=\"https://x.y\">code link</a>",
        ),
        (
            "[![logo](https://img/l.png)](https://x.y)",
            "<a href=\"https://x.y\">logo</a>",
        ),
        (
            "![chart](https://img/c.png)",
            "<a href=\"https://img/c.png\">chart</a>",
        ),
        (
            "![](https://img/c.png)",
            "<a href=\"https://img/c.png\">https://img/c.png</a>",
        ),
        ("![diagram](a.png)", "diagram (a.png)"),
        (
            "> quoted\n>> deeper",
            "<blockquote>quoted\n\ndeeper</blockquote>",
        ),
        ("- a\n- b", "• a\n• b"),
        ("3. a\n4. b", "3. a\n4. b"),
        ("- [ ] todo\n- [x] done", "☐ todo\n☑ done"),
        ("a\n\n---\n\nb", "a\n\n──────────\n\nb"),
        ("# Title\n\n### Sub", "<b>Title</b>\n\n<b>Sub</b>"),
        ("line one\nline two", "line one\nline two"),
        ("first\n\nsecond", "first\n\nsecond"),
        (
            "raw <b>tag</b> & <progress>",
            "raw &lt;b&gt;tag&lt;/b&gt; &amp; &lt;progress&gt;",
        ),
        ("<div>\nblock\n</div>", "&lt;div&gt;\nblock\n&lt;/div&gt;"),
        ("a < b && c > d", "a &lt; b &amp;&amp; c &gt; d"),
    ] {
        assert_eq!(render(markdown), html, "{markdown}");
    }
}

#[test]
fn renders_tables_as_lines() {
    let markdown = "| 名字 | **值** |\n|---|---|\n| 甲 | `1` |\n| 乙 | *2* |";
    assert_eq!(
        render(markdown),
        "<b>名字 | <b>值</b></b>\n甲 | <code>1</code>\n乙 | <i>2</i>"
    );
}

#[test]
fn indents_nested_lists() {
    let markdown = "\
intro

3. one
   - two
   - three
     1. four
4. five

after";
    assert_eq!(
        render(markdown),
        "intro\n\n3. one\n  • two\n  • three\n    1. four\n4. five\n\nafter"
    );
    assert_eq!(
        render("> - a\n>   - b\n>\n> c"),
        "<blockquote>• a\n  • b\n\nc</blockquote>"
    );
    assert_eq!(render("- - a\n  - b\n- c"), "•\n  • a\n  • b\n• c");
}

#[test]
fn closes_unfinished_markdown() {
    assert_eq!(
        render("```rust\nfn x() {"),
        "<pre><code class=\"language-rust\">fn x() {</code></pre>"
    );
    assert_eq!(render("**half"), "**half");
    assert_eq!(render("[t]("), "[t](");
    let sample = "# Plan\n\n**Bold *mixed* `code`** and [link](https://x.y) ~~old~~\n\n\
        > quote with **bold**\n\n1. one\n   - [ ] two\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n\
        ```rust\nlet a = \"<x>\";\n```\n\n<b>raw</b> & done";
    for (index, _) in sample.char_indices().chain([(sample.len(), ' ')]) {
        check(&render(&sample[..index]));
    }
}

#[test]
fn splits_on_visible_length() {
    for (markdown, lengths) in [
        ("a".repeat(4096), vec![4096]),
        ("a".repeat(4097), vec![4096, 1]),
        ("&".repeat(4096), vec![4096]),
        ("中".repeat(4097), vec![4096, 1]),
        (format!("{}x🙂", "🙂".repeat(2047)), vec![4095, 2]),
    ] {
        let parts = split(&render(&markdown));
        assert_eq!(
            parts.iter().map(|part| check(part)).collect::<Vec<_>>(),
            lengths
        );
        assert_eq!(parts.concat().replace("&amp;", "&"), markdown);
    }
    assert!(split("").is_empty());
}

#[test]
fn splits_after_the_last_newline() {
    let markdown = format!("{}\n\n{}", "a".repeat(3000), "b".repeat(3000));
    let parts = split(&render(&markdown));
    assert_eq!(
        parts,
        [format!("{}\n\n", "a".repeat(3000)), "b".repeat(3000)]
    );
}

#[test]
fn reopens_code_blocks_with_their_language() {
    let lines: Vec<_> = (0..300)
        .map(|line| format!("let v{line:03} = \"<{line}>\";"))
        .collect();
    let markdown = format!("```rust\n{}\n```", lines.join("\n"));
    let html = render(&markdown);
    let parts = split(&html);
    assert!(parts.len() > 1);
    for part in &parts {
        assert!(check(part) <= 4096);
        assert!(
            part.starts_with("<pre><code class=\"language-rust\">"),
            "{part}"
        );
        assert!(part.ends_with("</code></pre>"), "{part}");
    }
    for part in &parts[..parts.len() - 1] {
        assert!(part.ends_with(";\n</code></pre>"), "{part}");
    }
    assert_eq!(
        parts.iter().map(|part| plain(part)).collect::<String>(),
        plain(&html)
    );
}

#[test]
fn reopens_formatting_and_links() {
    let parts = split(&render(&format!("**{}**", "a".repeat(5000))));
    assert_eq!(
        parts,
        [
            format!("<b>{}</b>", "a".repeat(4096)),
            format!("<b>{}</b>", "a".repeat(904))
        ]
    );
    let parts = split(&render(&format!("[{}](https://x.y)", "a".repeat(5000))));
    assert_eq!(
        parts,
        [
            format!("<a href=\"https://x.y\">{}</a>", "a".repeat(4096)),
            format!("<a href=\"https://x.y\">{}</a>", "a".repeat(904)),
        ]
    );
}

#[test]
fn never_sends_empty_parts() {
    let html = format!("<b>{}</b>\n<i>x</i>", "a".repeat(4096));
    let parts = split(&html);
    assert_eq!(
        parts,
        [format!("<b>{}</b>", "a".repeat(4096)), "\n<i>x</i>".into()]
    );
    assert!(split("<b>\n\n</b>").is_empty());
}

#[test]
fn plain_text_strips_tags_and_entities() {
    assert_eq!(
        plain("<a href=\"https://x.y\">a &amp; b</a> &lt;c&gt; &quot;d&quot; &#39;e&#39;"),
        "a & b <c> \"d\" 'e'"
    );
}
