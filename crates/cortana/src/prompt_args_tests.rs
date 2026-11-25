use cortana_mcp::{PromptArg, PromptInfo};

use super::*;

fn pair(key: &str, value: &str) -> Word {
    Word::Pair(key.to_owned(), value.to_owned())
}

fn standup() -> PromptInfo {
    let arg = |name: &str, required| PromptArg {
        name: name.to_owned(),
        description: None,
        required,
    };
    PromptInfo {
        server: "notes".to_owned(),
        name: "standup".to_owned(),
        title: None,
        description: None,
        arguments: vec![arg("team", true), arg("tone", false)],
    }
}

#[test]
fn unquoted_values_run_to_whitespace_and_keep_quotes() {
    assert_eq!(
        parse("  team=core\ttone=a\"b\"  x=  "),
        Ok(vec![
            pair("team", "core"),
            pair("tone", "a\"b\""),
            pair("x", "")
        ])
    );
    assert_eq!(parse(""), Ok(Vec::new()));
    assert_eq!(parse("url=a=b"), Ok(vec![pair("url", "a=b")]));
}

#[test]
fn quoted_values_take_three_escapes_and_keep_the_rest() {
    assert_eq!(
        parse(r#"a="two words" b="say \"hi\"\nnow" c="C:\path\\" d="""#),
        Ok(vec![
            pair("a", "two words"),
            pair("b", "say \"hi\"\nnow"),
            pair("c", "C:\\path\\"),
            pair("d", ""),
        ])
    );
    assert_eq!(parse("a=\"x\ny\""), Ok(vec![pair("a", "x\ny")]));
}

#[test]
fn quotes_must_close_and_end_the_word() {
    assert_eq!(
        parse(r#"team="core"#),
        Err("team= 的引号没有闭合。".to_owned())
    );
    assert_eq!(
        parse(r#"team="core\""#),
        Err("team= 的引号没有闭合。".to_owned())
    );
    assert_eq!(
        parse(r#"team="core"x"#),
        Err("team= 的右引号后面要有空格。".to_owned())
    );
}

#[test]
fn words_without_equals_are_kept_for_check() {
    assert_eq!(
        parse("core =x"),
        Ok(vec![
            Word::Bare("core".to_owned()),
            Word::Bare("=x".to_owned())
        ])
    );
}

#[test]
fn check_takes_known_arguments_and_lists_them_otherwise() {
    let prompt = standup();
    let arguments = check(vec![pair("team", "core"), pair("tone", "")], &prompt);
    assert_eq!(
        arguments,
        Ok(BTreeMap::from([
            ("team".to_owned(), "core".to_owned()),
            ("tone".to_owned(), String::new()),
        ]))
    );
    let names = "可用参数：team*、tone（* 表示必填）。";
    assert_eq!(
        check(vec![pair("teem", "core")], &prompt),
        Err(format!("standup 没有参数 teem。{names}"))
    );
    assert_eq!(
        check(vec![Word::Bare("core".to_owned())], &prompt),
        Err(format!("core 不是 参数=值 的写法。{names}"))
    );
    assert_eq!(
        check(vec![pair("team", "a"), pair("team", "b")], &prompt),
        Err(format!("参数 team 给了不止一次。{names}"))
    );
    let mut bare = prompt;
    bare.arguments.clear();
    assert_eq!(
        check(vec![pair("team", "core")], &bare),
        Err("standup 没有参数 team。standup 不接受参数。".to_owned())
    );
}
