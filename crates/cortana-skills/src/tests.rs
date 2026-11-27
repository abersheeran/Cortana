use std::{
    collections::VecDeque,
    fs::{self, Permissions},
    os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixListener,
    },
    sync::Mutex as StdMutex,
};

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, Delta, LlmRequest, LlmResponse, Message, RunContext, RunOptions, Tool,
    ToolCall, ToolContext,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("cs-{:016x}", rand::random::<u64>()));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn config(&self) -> SkillsConfig {
        SkillsConfig {
            dir: self.0.join("skills"),
            records: self.0.join("skills.json"),
            git: self.0.join("fake-git"),
        }
    }

    fn manager(&self, model: Arc<Script>) -> Skills {
        Skills::open(self.config(), model).unwrap()
    }

    fn source(&self, location: &str, name: &str, description: &str, body: &str) -> PathBuf {
        let dir = self.0.join(location);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(SKILL_FILE),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
        )
        .unwrap();
        dir
    }

    fn staging(&self) -> PathBuf {
        self.config().dir.join(".staging")
    }

    fn assert_clean(&self) {
        assert!(self.staging().read_dir().unwrap().next().is_none());
        assert!(
            !self
                .0
                .read_dir()
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        );
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Default)]
struct Script {
    replies: StdMutex<VecDeque<Result<&'static str, &'static str>>>,
    requests: StdMutex<Vec<LlmRequest>>,
    wait_at: Option<usize>,
    started: Notify,
    release: Notify,
}

impl Script {
    fn replying(
        replies: impl IntoIterator<Item = Result<&'static str, &'static str>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            replies: StdMutex::new(replies.into_iter().collect()),
            ..Default::default()
        })
    }
}

#[async_trait]
impl Model for Script {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let index = {
            let mut requests = self.requests.lock().unwrap();
            let index = requests.len();
            requests.push(request.clone());
            index
        };
        if self.wait_at == Some(index) {
            self.started.notify_one();
            self.release.notified().await;
        }
        let content = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(r#"{"findings":[]}"#))?;
        Ok(LlmResponse {
            message: AssistantMessage {
                content: content.into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }
}

async fn install(skills: &Skills, path: &Path) -> Result<InstallReport, BoxError> {
    skills.install(path.to_str().unwrap(), None, None).await
}

fn context() -> RunContext {
    RunContext {
        run_id: "test".into(),
        tape: Agent::builder(Arc::new(Script::default()))
            .build()
            .tape("test"),
        state: Arc::default(),
        step: 1,
    }
}

async fn reader(skills: &Skills) -> Arc<dyn Tool> {
    let tools = skills.tool_source().tools(&context()).await.unwrap();
    let [tool] = &tools[..] else {
        panic!("expected one skill tool");
    };
    assert_eq!(tool.spec().name, "skill");
    assert_eq!(tool.spec().parameters["additionalProperties"], false);
    tool.clone()
}

async fn read(tool: &dyn Tool, arguments: Value) -> Result<String, BoxError> {
    tool.call(
        &ToolContext {
            run: context(),
            call: ToolCall {
                id: "read".into(),
                name: "skill".into(),
                arguments: arguments.clone(),
            },
        },
        arguments,
    )
    .await
}

#[test]
fn parses_frontmatter_scalars_without_reading_nested_fields() {
    use frontmatter::parse;
    let fixtures = [
        (
            "name: pdf-2\ndescription: Format # ignore\n  PDF files",
            "Format PDF files",
        ),
        (
            "name: 'pdf-2'\ndescription: 'It''s for # PDF' # comment",
            "It's for # PDF",
        ),
        (
            r#"name: "pdf-2"
description: "Format \"PDF\" \u6587\u4ef6 \x21""#,
            "Format \"PDF\" 文件 !",
        ),
        (
            "name: |- # comment\n  pdf-2\ndescription: >+\n  Format\n  PDF files\n\n  # part of scalar",
            "Format PDF files # part of scalar",
        ),
        (
            "name: >-\n  pdf-2\ndescription: |2-\n  Format\n\n  PDF files",
            "Format PDF files",
        ),
        (
            "metadata:\n  name: other\n  description: nested\nname: pdf-2\ndescription: PDF files",
            "PDF files",
        ),
        ("  name: pdf-2\n  description: PDF files", "PDF files"),
    ];
    for (fields, description) in fixtures {
        let text = format!("---\n{fields}\n---\nname: from the body");
        assert_eq!(
            parse(&text).unwrap(),
            ("pdf-2".into(), description.into()),
            "{text}"
        );
    }
    assert!(parse("---\r\nname: test\r\ndescription: Test\r\n---\r\n").is_ok());
}

#[test]
fn rejects_invalid_names_and_descriptions() {
    for name in [
        "",
        "-name",
        "name-",
        "na--me",
        "Camel",
        "n_ame",
        "中文",
        "\" name\"",
        &"a".repeat(65),
    ] {
        let error = frontmatter::parse(&format!("---\nname: {name}\ndescription: test\n---\n"))
            .unwrap_err();
        assert!(error.to_string().contains("name"), "{name:?}: {error}");
    }
    for description in ["", "    ", &"文".repeat(1025)] {
        let error = frontmatter::parse(&format!(
            "---\nname: test\ndescription: {description}\n---\n"
        ))
        .unwrap_err();
        assert!(error.to_string().contains("description"));
    }
    for text in [
        "name: test",
        "---\nname: test",
        "---\nname: test\ndescription: 'unclosed\n---",
        "---\nname: test\nname: other\ndescription: test\n---",
    ] {
        assert!(frontmatter::parse(text).is_err(), "{text}");
    }
}

#[test]
fn parses_local_and_https_sources_and_rejects_ambiguous_paths() {
    use Source::{Git, Local};
    let home = Path::new("/home/owner");
    for (source, path) in [
        ("~/my skill", "/home/owner/my skill"),
        ("/tmp/skill", "/tmp/skill"),
    ] {
        assert!(
            matches!(Source::parse(source, None, Some(home)).unwrap(), Local(dir) if dir == Path::new(path))
        );
    }
    assert!(Source::parse("~/skill", None, None).is_err());
    assert!(Source::parse("/tmp/skill", Some("dir"), Some(home)).is_err());

    for (source, arg, url, reference, path) in [
        (
            "https://github.com/acme/tools/tree/release/skills/pdf%20tools/?q=1#x",
            None,
            "https://github.com/acme/tools",
            Some("release"),
            Some("skills/pdf tools"),
        ),
        (
            "https://github.com/acme/tools/blob/v1/skills/pdf/SKILL.md#L3",
            None,
            "https://github.com/acme/tools",
            Some("v1"),
            Some("skills/pdf"),
        ),
        (
            "https://github.com/acme/tools/blob/012abc/SKILL.md/",
            None,
            "https://github.com/acme/tools",
            Some("012abc"),
            None,
        ),
        (
            "https://github.com/acme/tools/tree/main/",
            Some("skills/pdf"),
            "https://github.com/acme/tools",
            Some("main"),
            Some("skills/pdf"),
        ),
        (
            "https://github.com/acme/tools.git/#readme",
            None,
            "https://github.com/acme/tools.git",
            None,
            None,
        ),
        (
            "https://git.example.org/team/tools.git/?ignored",
            Some("one/two"),
            "https://git.example.org/team/tools.git",
            None,
            Some("one/two"),
        ),
    ] {
        let Git(source) = Source::parse(source, arg, None).unwrap() else {
            panic!("expected Git source");
        };
        assert_eq!(
            (
                source.url.as_str(),
                source.git_ref.as_deref(),
                source.subpath.as_deref()
            ),
            (url, reference, path)
        );
    }
    for (source, arg) in [
        ("http://example.org/a", None),
        ("ssh://host/repo", None),
        ("file:///tmp/repo", None),
        ("git@github.com:owner/repo", None),
        ("skills/pdf", None),
        ("https://user:secret@example.org/repo", None),
        ("https://@example.org/repo", None),
        ("https:///example.org/repo", None),
        ("https://github.com/acme/tools/tree/main/a//b", None),
        ("https://github.com/acme/tools/tree/main/%2e%2e", None),
        (
            "https://github.com/acme/tools/tree/main/skills",
            Some("another"),
        ),
        (
            "https://github.com/acme/tools/blob/v1/SKILL.md",
            Some("another"),
        ),
        ("https://github.com/acme/tools/blob/v1/README.md", None),
        ("https://github.com/acme/tools/tree/foo%2Fbar", None),
        ("https://example.org/repo", Some("../other")),
        ("https://example.org/repo", Some("/other")),
    ] {
        assert!(
            Source::parse(source, arg, Some(home)).is_err(),
            "{source} {arg:?}"
        );
    }
}

#[tokio::test]
async fn fetches_https_with_isolated_git_and_records_the_commit() {
    let temp = Temp::new();
    let git = temp.config().git;
    fs::write(&git, r#"#!/bin/sh
set -eu
test "$GIT_TERMINAL_PROMPT" = 0
test "$GIT_ALLOW_PROTOCOL" = https
test "$1" = --git-dir=.git
test "$2" = --work-tree=.
test "$3" = -c
test "$4" = protocol.allow=never
test "$5" = -c
test "$6" = protocol.https.allow=always
shift 6
while [ "$1" = -c ]; do shift 2; done
case "$1" in
    init) test "$2" = --template=; mkdir .git ;;
    fetch)
        test -d .git
        test "$2 $3 $4 $5 $6" = '--depth 1 --no-tags --no-recurse-submodules --'
        case "$7" in
            https://github.com/owner/fail) printf 'missing ref\n' >&2; exit 2 ;;
            https://github.com/owner/repo) test "$8" = release ;;
            https://git.example.org/repo) test "$8" = HEAD ;;
            *) exit 3 ;;
        esac
        touch .git/fetched
        ;;
    checkout)
        test -f .git/fetched
        test "$(cat .git/info/attributes)" = '* -filter'
        test "$2 $3" = '--detach FETCH_HEAD'
        mkdir -p 'examples/pdf files/.git'
        printf 'never copied' > 'examples/pdf files/.git/config'
        printf '%s\n' '---' 'name: demo' 'description: Handle PDF' '---' 'PDF instructions' > 'examples/pdf files/SKILL.md'
        ln -s 'pdf files' examples/link
        touch .git/checked-out
        ;;
    rev-parse)
        test -f .git/checked-out
        test "$2" = HEAD
        printf '0123456789abcdef0123456789abcdef01234567\n'
        ;;
    *) exit 4 ;;
esac
"#).unwrap();
    fs::set_permissions(&git, Permissions::from_mode(0o755)).unwrap();
    let model = Arc::new(Script::default());
    let skills = temp.manager(model.clone());
    let report = skills
        .install(
            "https://github.com/owner/repo/tree/release/examples/pdf%20files/",
            None,
            None,
        )
        .await
        .unwrap()
        .record;
    assert_eq!(
        report.commit.as_deref(),
        Some("0123456789abcdef0123456789abcdef01234567")
    );
    assert_eq!(report.git_ref.as_deref(), Some("release"));
    assert_eq!(report.subpath.as_deref(), Some("examples/pdf files"));
    assert!(!temp.config().dir.join("demo/.git").exists());
    let report = skills
        .install(
            "https://git.example.org/repo",
            Some("examples/pdf files"),
            None,
        )
        .await
        .unwrap()
        .record;
    assert_eq!(report.git_ref, None);
    let error = skills
        .install("https://github.com/owner/fail/tree/branch/dir", None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("missing ref") && error.contains("含 / 的分支名"),
        "{error}"
    );
    let error = skills
        .install("https://git.example.org/repo", Some("examples/link"), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("examples/link"));
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    temp.assert_clean();
}

#[tokio::test]
async fn suggests_valid_skills_and_rejects_special_files_and_over_limit_sources() {
    let temp = Temp::new();
    let model = Arc::new(Script::default());
    let skills = temp.manager(model.clone());
    temp.source("collection/a/b/c/four", "four", "Depth four", "");
    temp.source("collection/a/b/c/d/five", "five", "Too deep", "");
    temp.source("collection/.git/hidden", "hidden", "Unlisted", "");
    let error = install(&skills, &temp.0.join("collection"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("a/b/c/four") && !error.contains("five") && !error.contains("hidden"),
        "{error}"
    );
    let source = temp.source("source", "test", "Test", "");
    symlink(temp.0.join("collection"), source.join("symlink")).unwrap();
    assert!(
        install(&skills, &source)
            .await
            .unwrap_err()
            .to_string()
            .contains("symlink")
    );
    fs::remove_file(source.join("symlink")).unwrap();
    let socket = UnixListener::bind(source.join("socket")).unwrap();
    assert!(
        install(&skills, &source)
            .await
            .unwrap_err()
            .to_string()
            .contains("socket")
    );
    drop(socket);
    fs::remove_file(source.join("socket")).unwrap();

    fs::write(source.join("large.txt"), "a".repeat(2_000_000)).unwrap();
    assert!(
        install(&skills, &source)
            .await
            .unwrap_err()
            .to_string()
            .contains("2,000,000")
    );
    fs::remove_file(source.join("large.txt")).unwrap();
    fs::File::create(source.join("big.bin"))
        .unwrap()
        .set_len(20 * 1024 * 1024 + 1)
        .unwrap();
    assert!(
        install(&skills, &source)
            .await
            .unwrap_err()
            .to_string()
            .contains("20 MiB")
    );
    fs::remove_file(source.join("big.bin")).unwrap();
    for i in 0..500 {
        fs::write(source.join(format!("file-{i}")), "").unwrap();
    }
    assert!(
        install(&skills, &source)
            .await
            .unwrap_err()
            .to_string()
            .contains("500")
    );
    assert!(skills.list().await.unwrap().installed.is_empty());
    assert!(model.requests.lock().unwrap().is_empty());
    assert!(!temp.config().records.exists());
    temp.assert_clean();
}

#[tokio::test]
async fn review_batches_cover_text_once_and_keep_manifest_and_context() {
    let temp = Temp::new();
    let model = Arc::new(Script::default());
    let skills = temp.manager(model.clone());
    let source = temp.source("source", "test", "Test", &"甲".repeat(24_000));
    fs::write(
        source.join("0-first.txt"),
        "before long line\n".to_owned() + &"界".repeat(70_000) + "\nafter long line\n",
    )
    .unwrap();
    fs::write(source.join("empty.txt"), "").unwrap();
    fs::write(source.join("image.bin"), b"\x00image").unwrap();
    let report = install(&skills, &source).await.unwrap();
    assert_eq!(report.record.review, Review::Passed);
    assert_eq!(report.unreviewed, ["image.bin"]);
    assert!(report.record.enabled);

    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        assert!(request.tools.is_empty());
        let [Message::User(input)] = &request.messages[..] else {
            panic!("expected a review batch");
        };
        let data: Value = serde_json::from_str(input.lines().nth(1).unwrap()).unwrap();
        assert_eq!(data["name"], "test");
        assert_eq!(data["description"], "Test");
        assert_eq!(data["source"], source.to_str().unwrap());
        assert_eq!(data["files"].as_array().unwrap().len(), 4);
        assert_eq!(data["files"][0]["path"], "SKILL.md");
        assert_eq!(
            data["files"][3],
            json!({"path":"image.bin","size":6,"type":"binary","executable":false})
        );
        if index == 0 {
            assert!(
                input.find("FOR REVIEW \"SKILL.md\"").unwrap()
                    < input.find("FOR REVIEW \"0-first.txt\"").unwrap()
            );
            assert!(!input.contains("ALREADY REVIEWED"));
        } else {
            assert!(input.contains("ALREADY REVIEWED, CONTEXT ONLY \"SKILL.md\""));
            assert!(input.matches('甲').count() < 20_000);
        }
        let content = input.split("<<< FOR REVIEW").skip(1).collect::<String>();
        assert!(content.matches('界').count() <= 60_000);
    }
    let all = requests
        .iter()
        .map(|request| match &request.messages[0] {
            Message::User(input) => input.as_str(),
            _ => unreachable!(),
        })
        .collect::<Vec<_>>()
        .join("");
    assert_eq!(all.matches('界').count(), 70_000);
    assert!(all.contains("2 | 界") && all.contains("3 | after long line"));
    assert!(all.contains("FOR REVIEW \"empty.txt\" (empty file)"));
}

const FINDINGS: &str =
    r#"{"findings":[{"file":"SKILL.md","line":5,"risk":"风险","detail":"需要确认"}]}"#;

#[tokio::test]
async fn retries_invalid_reviews_and_enables_flagged_or_failed_records_only_on_request() {
    let temp = Temp::new();
    let model = Script::replying([
        Ok(r#"{"findings":[{"file":"SKILL.md","line":0,"risk":"r","detail":"d"}]}"#),
        Ok(concat!(
            "\x60\x60\x60json\n",
            r#"{"findings":[{"file":"SKILL.md","line":5,"risk":"风险","detail":"需要确认"},{"file":"SKILL.md","line":5,"risk":"风险","detail":"重复"}]}"#,
            "\n\x60\x60\x60"
        )),
        Ok("[]"),
        Ok(r#"{"findings":[["SKILL.md",5,"risk","detail"]]}"#),
        Err("provider unavailable"),
    ]);
    let skills = temp.manager(model.clone());
    let flagged = temp.source("source-flagged", "flagged", "Test", "Flag it");
    let failed = temp.source("source-failed", "failed", "Test", "Fail it");
    let offline = temp.source("source-offline", "offline", "Test", "No response");

    let report = install(&skills, &flagged).await.unwrap().record;
    assert!(
        matches!(report.review, Review::Flagged { findings } if findings.len() == 1 && findings[0].line == Some(5))
    );
    assert!(!report.enabled && !report.owner_enabled);
    let report = install(&skills, &failed).await.unwrap().record;
    assert!(matches!(report.review, Review::Failed { error, .. } if error.contains("连续两次")));
    assert!(!report.enabled);
    let report = install(&skills, &offline).await.unwrap().record;
    assert!(
        matches!(report.review, Review::Failed { error, .. } if error.contains("provider unavailable"))
    );
    assert!(
        skills
            .tool_source()
            .tools(&context())
            .await
            .unwrap()
            .is_empty()
    );
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        for index in [1, 3] {
            assert_eq!(requests[index - 1].messages, requests[index].messages);
            assert!(requests[index].system.contains("The answer was invalid"));
        }
    }
    for name in ["failed", "flagged"] {
        assert_eq!(skills.enable(name).await.unwrap(), EnableResult::Enabled);
        assert_eq!(
            skills.enable(name).await.unwrap(),
            EnableResult::AlreadyEnabled
        );
    }
    assert_eq!(
        skills.enable("unknown").await.unwrap(),
        EnableResult::Unknown
    );
    fs::write(temp.config().dir.join("offline/SKILL.md"), "changed").unwrap();
    assert_eq!(
        skills.enable("offline").await.unwrap(),
        EnableResult::ReinstallRequired
    );
    let list = skills.list().await.unwrap();
    assert!(
        list.installed[..2]
            .iter()
            .all(|(record, status)| record.enabled
                && record.owner_enabled
                && *status == FileStatus::Matched)
    );
    assert!(skills.remove("flagged").await.unwrap());
    assert!(!skills.remove("flagged").await.unwrap());
    assert!(!temp.config().dir.join("flagged").exists());
    assert!(skills.remove("../other").await.is_err());
    assert!(skills.remove(".staging").await.is_err());
    temp.assert_clean();
}

#[tokio::test]
async fn finds_executable_and_archive_binaries_without_the_reviewers_help() {
    let temp = Temp::new();
    let skills = temp.manager(Arc::new(Script::default()));
    let source = temp.source("source", "binary", "Test", "");
    let mut tar = vec![0; 262];
    tar[257..].copy_from_slice(b"ustar");
    let fixtures: &[(&str, &[u8])] = &[
        ("macho", b"\xfe\xed\xfa\xcf"),
        ("fat", b"\xca\xfe\xba\xbf"),
        ("elf", b"\x7fELF\0"),
        ("windows", b"MZ\0"),
        ("library.DYLIB", b"\0"),
        ("executable", b"\0"),
        ("zip-by-magic", b"PK\x03\x04\0"),
        ("bundle.whl", b"\0"),
        ("gzip", b"\x1f\x8b"),
        ("bzip2", b"BZh9\0"),
        ("xz", b"\xfd7zXZ\0"),
        ("sevenzip", b"7z\xbc\xaf\x27\x1c"),
        ("tar-by-offset", &tar),
        ("image.png", b"\x89PNG\0"),
    ];
    for (name, bytes) in fixtures {
        fs::write(source.join(name), bytes).unwrap();
    }
    fs::set_permissions(source.join("executable"), Permissions::from_mode(0o4750)).unwrap();
    let report = install(&skills, &source).await.unwrap();
    let Review::Flagged { findings } = report.record.review else {
        panic!("expected deterministic findings");
    };
    assert_eq!(findings.len(), fixtures.len() - 1);
    assert!(
        findings
            .iter()
            .all(|finding| finding.line.is_none() && finding.detail.contains("无法"))
    );
    for (name, _) in &fixtures[..fixtures.len() - 1] {
        assert!(
            findings.iter().any(|finding| finding.file == *name),
            "{name}"
        );
    }
    assert_eq!(report.unreviewed, ["image.png"]);
    assert!(!report.record.enabled);
    assert_eq!(
        fs::metadata(temp.config().dir.join("binary/executable"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o755
    );
    assert_eq!(
        fs::metadata(temp.config().dir.join("binary/SKILL.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o644
    );
}

#[tokio::test]
async fn catalog_picks_up_other_instances_and_preserves_the_empty_request() {
    let temp = Temp::new();
    let model = Arc::new(Script::default());
    let writer = temp.manager(Arc::new(Script::default()));
    let skills = temp.manager(model.clone());
    let orphan = temp.source("skills/orphan", "orphan", "Orphan", "Never loaded");
    temp.source("skills/.hidden", "hidden", "Hidden", "Never listed");
    let agent = Agent::builder(model.clone())
        .system_prompt("Persona")
        .hook(skills.hook())
        .tool_source(skills.tool_source())
        .build();
    let run = async |tape| {
        agent
            .run(&agent.tape(tape), "Read skills", RunOptions::default())
            .await
            .unwrap()
    };
    run("before").await;
    assert_eq!(
        model.requests.lock().unwrap()[0],
        LlmRequest {
            system: "Persona".into(),
            messages: vec![Message::User("Read skills".into())],
            user_images: Default::default(),
            tools: Vec::new(),
            disable_tool_calls: false,
        }
    );
    let list = skills.list().await.unwrap();
    assert_eq!(list.unrecorded, ["orphan"]);
    assert!(list.installed.is_empty());
    let z = temp.source("z", "zeta", "Zeta description", "");
    let a = temp.source("a", "alpha", "Alpha description", "");
    install(&writer, &z).await.unwrap();
    install(&writer, &a).await.unwrap();
    fs::write(
        temp.config().dir.join("zeta/SKILL.md"),
        "untrusted new description",
    )
    .unwrap();
    run("after").await;
    {
        let requests = model.requests.lock().unwrap();
        let request = &requests[1];
        assert!(request.system.starts_with("Persona\n\n## Skills\n"));
        assert!(
            request.system.find("- alpha (").unwrap() < request.system.find("- zeta (").unwrap()
        );
        assert!(
            request.system.contains("Zeta description")
                && !request.system.contains("untrusted new description")
        );
        assert!(!request.system.contains("orphan") && !request.system.contains("hidden"));
        assert_eq!(request.tools[0].name, "skill");
    }
    let tool = reader(&skills).await;
    let error = read(&*tool, json!({"name":"orphan"}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not enabled"));
    assert!(skills.remove("orphan").await.unwrap());
    assert!(!orphan.exists());
    assert!(temp.config().dir.join(".hidden").exists());
    fs::write(temp.config().records, r#"{"version":99,"skills":[]}"#).unwrap();
    run("bad-records").await;
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests[2], requests[0]);
}

#[tokio::test]
async fn reads_pages_and_binary_metadata_then_rejects_every_changed_tree() {
    let temp = Temp::new();
    let skills = temp.manager(Arc::new(Script::default()));
    let source = temp.source("source", "paged", "Test", "Read the files");
    fs::create_dir(source.join("references")).unwrap();
    fs::write(source.join("references/lines.txt"), "short\n".repeat(2_001)).unwrap();
    fs::write(source.join("long.txt"), "文".repeat(50_001) + "\nlast line").unwrap();
    fs::write(source.join("empty.txt"), "").unwrap();
    fs::write(source.join("image.png"), b"\0PNG").unwrap();
    for i in 0..200 {
        fs::write(source.join(format!("ref-{i:03}")), "").unwrap();
    }
    let report = install(&skills, &source).await.unwrap();
    assert_eq!(report.record.digest.len(), 64);
    let tool = reader(&skills).await;
    let arguments = |extra| {
        let mut value = json!({"name":"paged"});
        value.as_object_mut().unwrap().extend(extra);
        value
    };
    let call = async |path: &str, line| {
        read(&*tool, json!({"name":"paged","path":path,"line":line})).await
    };
    let reply = read(&*tool, json!({"name":"paged"})).await.unwrap();
    assert!(reply.contains(&format!(
        "Skill directory: {}",
        temp.config().dir.join("paged").display()
    )));
    assert!(reply.contains("Read the files\n\nOther files:") && reply.contains("4 more files"));
    let reply = call("references/lines.txt", 1).await.unwrap();
    assert!(reply.contains("Lines: 1-2000") && reply.contains("Continue with line=2001"));
    assert_eq!(reply.matches("short\n").count(), 2_000);
    let reply = call("references/lines.txt", 2001).await.unwrap();
    assert!(reply.contains("Lines: 2001-2001") && !reply.contains("Continue with"));
    let reply = call("long.txt", 1).await.unwrap();
    assert_eq!(reply.matches('文').count(), 50_000);
    assert!(reply.contains("clipped") && reply.contains("Continue with line=2"));
    assert!(call("long.txt", 2).await.unwrap().contains("last line"));
    assert!(call("long.txt", 3).await.is_err());
    assert!(call("empty.txt", 1).await.unwrap().contains("(empty file)"));
    assert!(!call("SKILL.md", 2).await.unwrap().contains("Other files"));
    let reply = call("image.png", 1).await.unwrap();
    assert!(reply.contains("/paged/image.png (4 bytes)") && reply.contains("does not read binary"));
    for value in [
        json!({"path":"/etc/passwd"}),
        json!({"path":"references/../SKILL.md"}),
        json!({"path":"references/./lines.txt"}),
        json!({"path":"references//lines.txt"}),
        json!({"path":"references/"}),
        json!({"path":""}),
        json!({"path":"references"}),
        json!({"line":0}),
        json!({"line":1.5}),
        json!({"line":null}),
        json!({"extra":true}),
    ] {
        assert!(
            read(&*tool, arguments(value.as_object().unwrap().clone()))
                .await
                .is_err(),
            "{value}"
        );
    }

    let destination = temp.config().dir.join("paged");
    let verify = async |status| {
        assert_eq!(skills.list().await.unwrap().installed[0].1, status);
        let error = read(&*tool, json!({"name":"paged"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("changed or is missing") && error.contains("/skill install"),
            "{error}"
        );
    };
    fs::write(destination.join("added"), "").unwrap();
    verify(FileStatus::Changed).await;
    fs::remove_file(destination.join("added")).unwrap();
    fs::remove_file(destination.join("empty.txt")).unwrap();
    verify(FileStatus::Changed).await;
    fs::write(destination.join("empty.txt"), "").unwrap();
    fs::set_permissions(destination.join("SKILL.md"), Permissions::from_mode(0o755)).unwrap();
    verify(FileStatus::Changed).await;
    fs::set_permissions(destination.join("SKILL.md"), Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(destination.join("empty.txt")).unwrap();
    symlink(source.join("empty.txt"), destination.join("empty.txt")).unwrap();
    verify(FileStatus::Changed).await;
    fs::remove_dir_all(destination).unwrap();
    verify(FileStatus::Missing).await;
}

#[tokio::test]
async fn first_review_is_invisible_and_a_reinstall_keeps_the_old_version_until_publish() {
    let temp = Temp::new();
    let writer_model = Arc::new(Script {
        wait_at: Some(0),
        ..Default::default()
    });
    let writer = temp.manager(writer_model.clone());
    let old = temp.source("old", "test", "Old", "Old content");
    let (result, ()) = tokio::join!(install(&writer, &old), async {
        writer_model.started.notified().await;
        let watcher = temp.manager(Arc::new(Script::default()));
        assert!(!temp.config().dir.join("test").exists());
        assert!(watcher.list().await.unwrap().installed.is_empty());
        assert!(
            watcher
                .tool_source()
                .tools(&context())
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(temp.staging().read_dir().unwrap().count(), 1);
        writer_model.release.notify_one();
    });
    assert_eq!(result.unwrap().record.description, "Old");
    temp.assert_clean();

    let reviewer = Arc::new(Script {
        wait_at: Some(0),
        ..Default::default()
    });
    let reinstaller = temp.manager(reviewer.clone());
    let new = temp.source("new", "test", "New", "New content");
    let tool = reader(&writer).await;
    let (result, ()) = tokio::join!(install(&reinstaller, &new), async {
        reviewer.started.notified().await;
        assert!(
            read(&*tool, json!({"name":"test"}))
                .await
                .unwrap()
                .contains("Old content")
        );
        assert_eq!(
            writer.list().await.unwrap().installed[0].0.description,
            "Old"
        );
        reviewer.release.notify_one();
    });
    assert_eq!(result.unwrap().record.description, "New");
    assert!(
        read(&*tool, json!({"name":"test"}))
            .await
            .unwrap()
            .contains("New content")
    );
    temp.assert_clean();
}

#[tokio::test]
async fn cleans_stages_after_cancellation_and_abandoned_directories_at_open() {
    let temp = Temp::new();
    fs::create_dir_all(temp.staging().join("abandoned/checkout")).unwrap();
    let model = Arc::new(Script {
        wait_at: Some(0),
        ..Default::default()
    });
    let skills = temp.manager(model.clone());
    temp.assert_clean();
    let dir = temp.source("source", "test", "Test", "Review waiting");
    let installing = tokio::spawn(async move { install(&skills, &dir).await });
    model.started.notified().await;
    assert_eq!(temp.staging().read_dir().unwrap().count(), 1);
    installing.abort();
    assert!(installing.await.unwrap_err().is_cancelled());
    assert!(!temp.config().records.exists());
    temp.assert_clean();
}

#[tokio::test]
async fn a_failed_reinstall_replaces_the_old_record_with_a_disabled_version() {
    let temp = Temp::new();
    let model = Script::replying([Ok(r#"{"findings":[]}"#), Ok(FINDINGS)]);
    let skills = temp.manager(model);
    let source = temp.source("source", "test", "Original", "Original body");
    install(&skills, &source).await.unwrap();
    let tool = reader(&skills).await;
    let source = temp.source("source", "test", "Replacement", "Replacement body");
    let report = install(&skills, &source).await.unwrap().record;
    assert!(!report.enabled);
    assert!(matches!(report.review, Review::Flagged { .. }));
    assert!(
        skills
            .tool_source()
            .tools(&context())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(read(&*tool, json!({"name":"test"})).await.is_err());
    assert_eq!(skills.enable("test").await.unwrap(), EnableResult::Enabled);
    assert!(
        read(&*tool, json!({"name":"test"}))
            .await
            .unwrap()
            .contains("Replacement body")
    );
    temp.assert_clean();
}

#[tokio::test]
async fn independent_skill_managers_serialize_edits_to_the_same_records_file() {
    let temp = Temp::new();
    let first_source = temp.source("source-one", "one", "First skill", "Read this.");
    let second_source = temp.source("source-two", "two", "Second skill", "Read this.");
    let first = temp.manager(Script::replying([Ok(r#"{"findings":[]}"#)]));
    let mut other = temp.config();
    other.dir = temp.0.join("another-skills-root");
    let second = Skills::open(other, Script::replying([Ok(r#"{"findings":[]}"#)])).unwrap();
    let path = temp.0.join("skills.json.lock");

    // Independent roots have different staging locks. This lock still fences publication.
    let held = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .unwrap();
    held.lock().unwrap();
    let first_task = {
        let first = first.clone();
        tokio::spawn(async move {
            first
                .install(first_source.to_str().unwrap(), None, None)
                .await
        })
    };
    let second_task = {
        let second = second.clone();
        tokio::spawn(async move {
            second
                .install(second_source.to_str().unwrap(), None, None)
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!first_task.is_finished() && !second_task.is_finished());
    assert!(!temp.config().records.exists());
    drop(held);

    first_task.await.unwrap().unwrap();
    second_task.await.unwrap().unwrap();
    let list = first.list().await.unwrap();
    assert_eq!(
        list.installed
            .iter()
            .map(|(record, _)| record.name.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    assert!(path.exists());
}
