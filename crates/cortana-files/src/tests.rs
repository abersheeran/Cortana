#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::{
    fs::{self, File},
    io::Write,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use cortana_core::{EntryKind, InMemoryTapeStore, ToolCall};
#[cfg(unix)]
use std::fs::Permissions;
use tokio::{sync::Notify, time::timeout};

use super::*;

#[path = "images_tests.rs"]
mod image_tests;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("cortana-files-{}-{next}", std::process::id()));
        fs::create_dir(&path).unwrap();
        #[cfg(unix)]
        let path = path.canonicalize().unwrap();
        Self(path)
    }

    fn write(&self, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Default)]
struct Owner {
    allow: bool,
    asked: Mutex<Vec<PathBuf>>,
}

#[async_trait]
impl Approver for Owner {
    async fn authorize(&self, _: &RunContext, request: &ApprovalRequest<'_>) -> Authorization {
        self.asked.lock().unwrap().push(request.display_path.into());
        if self.allow {
            Authorization::allow("owner")
        } else {
            Authorization::Deny(Some("Use a public example.".into()))
        }
    }
}

struct AllowAll;

#[async_trait]
impl Approver for AllowAll {
    async fn authorize(&self, _: &RunContext, _: &ApprovalRequest<'_>) -> Authorization {
        Authorization::allow("allow_all")
    }
}

struct AllowReads;

#[async_trait]
impl Approver for AllowReads {
    async fn authorize(&self, _: &RunContext, request: &ApprovalRequest<'_>) -> Authorization {
        if matches!(request.action, FileAction::Read { .. }) {
            Authorization::allow("auto")
        } else {
            Authorization::Deny(Some("Use a public example.".into()))
        }
    }
}

struct Fixture {
    dir: Temp,
    config: FilesConfig,
    owner: Arc<Owner>,
    allow_all: bool,
    use_owner: bool,
    tape: Tape,
}

#[test]
fn file_tools_describe_themselves_as_fallbacks() {
    let specs = Fixture::new()
        .files()
        .tools()
        .into_iter()
        .map(|tool| tool.spec())
        .collect::<Vec<_>>();
    for spec in &specs {
        assert!(
            spec.description
                .starts_with("Fallback tool (lowest priority)")
        );
        assert!(spec.description.contains("when no dedicated tool applies"));
        assert!(spec.description.contains("Never use it for memory"));
        assert!(spec.description.contains("script"));
    }
    let [read, write, edit] = specs.as_slice() else {
        panic!("expected three file tools");
    };
    assert_eq!(read.name, "file_read");
    assert!(
        read.description
            .contains("Only this tool attaches local images for vision")
    );
    assert!(read.description.contains("large files or many files"));
    assert_eq!(write.name, "file_write");
    assert!(
        write
            .description
            .contains("Use file_edit for small targeted changes")
    );
    assert_eq!(edit.name, "file_edit");
    assert!(
        edit.description
            .contains("context to match once or set replace_all")
    );
    for spec in [write, edit] {
        assert!(
            spec.description
                .contains("the selected Code Agent in a background task")
        );
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = Temp::new();
        let config = FilesConfig {
            home: Some(dir.0.clone()),
            images_dir: dir.0.join("file-images"),
            ..Default::default()
        };
        let tape = Tape::new("files-test", Arc::new(InMemoryTapeStore::default()));
        Self {
            dir,
            config,
            owner: Arc::new(Owner::default()),
            allow_all: false,
            use_owner: false,
            tape,
        }
    }

    fn files(&self) -> Files {
        let authorizer: Arc<dyn Approver> = if self.allow_all {
            Arc::new(AllowAll)
        } else if self.use_owner {
            self.owner.clone()
        } else {
            Arc::new(AllowReads)
        };
        Files::new(self.config.clone(), authorizer)
    }

    async fn call(&self, tool: &str, args: Value) -> Result<String, ToolError> {
        invoke(&self.files(), &self.tape, tool, "call-1", args).await
    }

    async fn read(&self, path: &Path) -> Result<String, ToolError> {
        self.call("file_read", json!({"path": path})).await
    }

    async fn write(&self, path: &Path, content: &str) -> Result<String, ToolError> {
        self.call("file_write", json!({"path": path, "content": content}))
            .await
    }

    async fn edit(
        &self,
        path: &Path,
        old: &str,
        new: &str,
        all: bool,
    ) -> Result<String, ToolError> {
        self.call(
            "file_edit",
            json!({"path": path, "old_text": old, "new_text": new, "replace_all": all}),
        )
        .await
    }

    async fn events(&self, event: &str) -> Vec<Value> {
        self.tape
            .entries()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.kind {
                EntryKind::Event { name, data } if name == event => Some(data),
                _ => None,
            })
            .collect()
    }
}

fn run_context(tape: &Tape) -> RunContext {
    RunContext {
        run_id: "run-test".into(),
        tape: tape.clone(),
        state: Arc::new(Default::default()),
        step: 1,
    }
}

async fn invoke(
    files: &Files,
    tape: &Tape,
    name: &str,
    id: &str,
    args: Value,
) -> Result<String, ToolError> {
    let tool = files
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == name)
        .unwrap();
    let ctx = ToolContext {
        call: ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args.clone(),
        },
        run: run_context(tape),
    };
    tool.call(&ctx, args).await
}

#[tokio::test]
async fn pages_text_and_expands_home() {
    let test = Fixture::new();
    let path = test.dir.write("text", "first\r\n第二行\n\nlast");
    let first = test
        .call("file_read", json!({"path": "~/text", "limit": 2}))
        .await
        .unwrap();
    assert_eq!(
        first,
        format!(
            "Path: {}\nLines: 1-2\n1\tfirst\n2\t第二行\n[Continue with offset=3.]",
            path.display()
        )
    );
    let last = test
        .call("file_read", json!({"path": path, "offset": 3}))
        .await
        .unwrap();
    assert!(last.ends_with("Lines: 3-4\n3\t\n4\tlast"));
    assert!(
        test.call("file_read", json!({"path": "~"}))
            .await
            .unwrap()
            .contains("1\ttext (")
    );
    assert_eq!(
        test.events("file").await[0],
        json!({
            "call_id": "call-1", "action": "read", "path": "~/text", "basis": "auto",
            "is_error": false, "kind": "text", "bytes": 22, "lines": 2,
        })
    );
}

#[tokio::test]
async fn rejects_offsets_past_eof_and_does_not_add_a_line_after_lf() {
    let test = Fixture::new();
    let empty = test.dir.write("empty", "");
    assert!(
        test.read(&empty)
            .await
            .unwrap()
            .ends_with("Lines: (empty file)")
    );
    for path in [empty, test.dir.write("one", "foo\n")] {
        let error = test
            .call("file_read", json!({"path": path, "offset": 2}))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Line 2 is past the end of the file.");
    }
}

#[tokio::test]
async fn clamps_line_count_and_skips_large_prefixes() {
    let test = Fixture::new();
    let path = test.dir.0.join("many-lines");
    let mut file = File::create(&path).unwrap();
    let block = "0123456789abcdef\n".repeat(4_096);
    for _ in 0..128 {
        file.write_all(block.as_bytes()).unwrap();
    }
    file.write_all("最后一行\n".as_bytes()).unwrap();
    let first = test
        .call("file_read", json!({"path": path, "limit": 8_000}))
        .await
        .unwrap();
    assert!(first.ends_with("2000\t0123456789abcdef\n[Continue with offset=2001.]"));
    let last = test
        .call("file_read", json!({"path": path, "offset": 524_289}))
        .await
        .unwrap();
    assert!(last.ends_with("524289\t最后一行"));
}

#[tokio::test]
async fn clips_whole_scalars_and_continues_at_the_right_line() {
    let test = Fixture::new();
    // The probe ends mid-scalar and the long line spans many streaming reads.
    let long = format!("{}{}\r\nnext", "a".repeat(8_191), "猫".repeat(400_000));
    let path = test.dir.write("long", &long);
    let page = test.read(&path).await.unwrap();
    let line = page.lines().nth(2).unwrap().strip_prefix("1\t").unwrap();
    assert_eq!(line.chars().count(), 50_000);
    assert!(line.ends_with('猫'));
    assert!(page.ends_with(
        "[Line 1 exceeded 50000 characters and was clipped.]\n[Continue with offset=2.]"
    ));
    let rest = test
        .call("file_read", json!({"path": path, "offset": 2}))
        .await
        .unwrap();
    assert!(rest.ends_with("2\tnext"));

    let path = test
        .dir
        .write("spread", format!("{}\r\nhello\n", "🌿".repeat(49_999)));
    let page = test.read(&path).await.unwrap();
    assert!(page.contains("Lines: 1-1\n"));
    assert!(page.ends_with("[Continue with offset=2.]"));
    assert!(!page.contains("was clipped"));
    let exact = test
        .dir
        .write("exact", format!("{}\r\nhello", "🌿".repeat(50_000)));
    let page = test.read(&exact).await.unwrap();
    assert!(!page.contains("was clipped"));
    assert!(page.ends_with("[Continue with offset=2.]"));
}

#[tokio::test]
async fn distinguishes_binary_content_from_invalid_text_after_the_probe() {
    let test = Fixture::new();
    for contents in [b"abc\0def".as_slice(), b"\xff\xff", b"\xf0\x9f\x8c"] {
        let path = test.dir.write("content.png", contents);
        let result = test.read(&path).await.unwrap();
        assert!(result.contains(&format!("Binary file ({} bytes). Only UTF-8 text files and PNG, JPEG, WebP, GIF images can be viewed directly.", contents.len())));
    }
    for (bad, expected) in [
        (b'\0', "contains a NUL byte"),
        (0xff, "contains invalid UTF-8"),
    ] {
        let mut contents = vec![b'a'; 8 * 1_024];
        contents.extend([b'\n', b'b', bad, b'\n']);
        let path = test.dir.write("invalid", contents);
        let error = test
            .call("file_read", json!({"path": path, "offset": 2}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(&format!("Line 2 {expected}")));
    }
    let mut contents = vec![b'x'; 60_000];
    contents.push(0xff);
    let path = test.dir.write("long-invalid-tail", contents);
    assert!(
        test.read(&path)
            .await
            .unwrap_err()
            .to_string()
            .contains("Line 1 contains invalid UTF-8")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn lists_sorted_entries_without_following_links_and_clamps_directory_pages() {
    let test = Fixture::new();
    let path = test.dir.0.join("listing");
    let empty = path.join("folder");
    fs::create_dir_all(&empty).unwrap();
    test.dir.write("listing/z-text", "12345");
    symlink("missing", path.join("link")).unwrap();
    let first = test
        .call("file_read", json!({"path": path, "limit": 2}))
        .await
        .unwrap();
    assert!(
        first.ends_with(
            "Entries: 1-2 of 3\n1\tfolder/\n2\tlink (symlink)\n[Continue with offset=3.]"
        )
    );
    let rest = test
        .call("file_read", json!({"path": path, "offset": 3}))
        .await
        .unwrap();
    assert!(rest.ends_with("3\tz-text (5 bytes)"));
    assert!(
        test.read(&empty)
            .await
            .unwrap()
            .ends_with("Entries: (empty directory)")
    );
    assert!(
        test.call("file_read", json!({"path": path, "offset": 4}))
            .await
            .is_err()
    );
    for index in 0..201 {
        test.dir.write(&format!("listing/entry-{index:03}"), "");
    }
    let page = test
        .call("file_read", json!({"path": path, "limit": 300}))
        .await
        .unwrap();
    assert!(page.contains("Entries: 1-200 of 204"));
    assert!(page.ends_with("[Continue with offset=201.]"));
}

#[cfg(unix)]
fn fifo(path: &Path) {
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: c_path is terminated and lives through the call.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_fifos_without_blocking_read_write_or_edit() {
    let mut test = Fixture::new();
    test.allow_all = true;
    let path = test.dir.0.join("fifo");
    fifo(&path);
    let (read, write, edit) = timeout(Duration::from_secs(2), async {
        tokio::join!(
            test.read(&path),
            test.write(&path, "change"),
            test.edit(&path, "a", "b", false)
        )
    })
    .await
    .unwrap();
    for result in [read, write, edit] {
        assert!(result.unwrap_err().to_string().contains("regular file"));
    }
}

#[tokio::test]
async fn validates_schema_parameters_and_paths_before_approval_or_audit() {
    let mut test = Fixture::new();
    test.use_owner = true;
    test.config.home = None;
    let path = test.dir.0.join("file");
    for tool in test.files().tools() {
        let schema = tool.spec().parameters;
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"][0], "path");
    }
    for value in [
        json!([path]),
        json!({}),
        json!({"path": ""}),
        json!({"path": "relative"}),
        json!({"path": "/bad\0name"}),
        json!({"path": "~otheruser/file"}),
        json!({"path": path, "offset": 0}),
        json!({"path": path, "offset": 1.5}),
        json!({"path": path, "limit": 0}),
        json!({"path": path, "limit": null}),
        json!({"path": path, "unknown": true}),
    ] {
        assert!(test.call("file_read", value).await.is_err());
    }
    let no_home = test
        .call("file_read", json!({"path": "~/file"}))
        .await
        .unwrap_err();
    assert!(no_home.to_string().contains("HOME is unavailable"));
    test.config.home = Some(PathBuf::from("relative/home"));
    let relative_home = test
        .call("file_read", json!({"path": "~/file"}))
        .await
        .unwrap_err();
    assert!(relative_home.to_string().contains("HOME is unavailable"));
    test.config.home = None;
    for (old, new, expected) in [
        ("", "new", "old_text must be nonempty"),
        ("same", "same", "new_text must differ"),
    ] {
        assert!(
            test.edit(&path, old, new, false)
                .await
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
    }
    assert!(
        test.write(&path, &"猫".repeat(MAX_BYTES / 3 + 1))
            .await
            .unwrap_err()
            .to_string()
            .contains("10 MiB")
    );
    assert!(test.owner.asked.lock().unwrap().is_empty());
    assert!(test.events("file").await.is_empty());
    assert!(!path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn writes_through_existing_links_and_preserves_permissions() {
    let mut test = Fixture::new();
    test.allow_all = true;
    let baseline = test.dir.write("baseline", "");
    let path = test.dir.0.join("deep/parents/new");
    let result = test.write(&path, "你好\nworld\n").await.unwrap();
    assert!(result.ends_with("Created 13 bytes, 2 lines."));
    assert_eq!(fs::read_to_string(&path).unwrap(), "你好\nworld\n");
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        fs::metadata(&baseline).unwrap().permissions().mode() & 0o777
    );
    fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
    let link = test.dir.0.join("link");
    symlink(&path, &link).unwrap();
    let result = test.write(&link, "changed").await.unwrap();
    assert!(result.ends_with("Overwrote 7 bytes, 1 lines."));
    assert_eq!(fs::read_to_string(&path).unwrap(), "changed");
    assert_eq!(fs::read_link(&link).unwrap(), path);
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(test.events("file").await[1]["basis"], "allow_all");
    assert!(test.owner.asked.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_to_replace_directories_or_dangling_links_and_removes_failed_temps() {
    let mut test = Fixture::new();
    test.allow_all = true;
    let dir = test.dir.0.join("directory");
    fs::create_dir(&dir).unwrap();
    let missing = test.dir.0.join("missing");
    let dangling = test.dir.0.join("dangling");
    symlink(&missing, &dangling).unwrap();
    assert!(test.write(&dir, "no").await.is_err());
    assert!(test.write(&dangling, "no").await.is_err());
    assert_eq!(fs::read_link(dangling).unwrap(), missing);
    assert!(!missing.exists());
    assert!(dir.is_dir());
    assert!(disk::replace(&dir, b"no", None, true).is_err());
    assert_eq!(fs::read_dir(&test.dir.0).unwrap().count(), 2);
}

#[tokio::test]
async fn edits_unique_and_all_matches_and_audits_without_text() {
    let mut test = Fixture::new();
    test.use_owner = true;
    test.owner = Arc::new(Owner {
        allow: true,
        ..Default::default()
    });
    let path = test.dir.write("note", "短语 and 短语\nunique");
    #[cfg(unix)]
    fs::set_permissions(&path, Permissions::from_mode(0o741)).unwrap();
    test.edit(&path, "unique", "new text", false).await.unwrap();
    let result = test.edit(&path, "短语", "句子", true).await.unwrap();
    assert!(result.contains("Replaced 2 occurrence(s)"));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "句子 and 句子\nnew text"
    );
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o741
    );
    let events = test.events("file").await;
    assert_eq!(
        events[1],
        json!({
            "call_id": "call-1", "action": "edit", "path": path, "basis": "owner",
            "is_error": false, "kind": "text", "bytes": 26, "lines": 2, "replacements": 2,
        })
    );
    assert!(!events[0].to_string().contains("new text"));
    assert_eq!(test.owner.asked.lock().unwrap()[0], path);
}

#[tokio::test]
async fn rejects_absent_multiple_and_overlapping_matches_and_checks_edit_sizes() {
    let mut test = Fixture::new();
    test.allow_all = true;
    let path = test.dir.write("note", "猫猫猫 a a");
    for (old, expected) in [
        ("absent", "was not found"),
        ("a", "more than once"),
        ("猫猫", "more than once"),
    ] {
        assert!(
            test.edit(&path, old, "changed", false)
                .await
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "猫猫猫 a a");
    }
    test.edit(&path, "猫猫", "new", true).await.unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "new猫 a a");

    let invalid = test.dir.write("invalid", b"old\xff");
    assert!(
        test.edit(&invalid, "old", "new", false)
            .await
            .unwrap_err()
            .to_string()
            .contains("not valid UTF-8")
    );
    let big = test.dir.write("big", "");
    File::options()
        .write(true)
        .open(&big)
        .unwrap()
        .set_len(MAX_BYTES as u64 + 1)
        .unwrap();
    assert!(
        test.edit(&big, "a", "new", false)
            .await
            .unwrap_err()
            .to_string()
            .contains("10 MiB edit limit")
    );
    let doubles = test
        .dir
        .write("large-result", "x".repeat(MAX_BYTES / 2 + 1));
    assert!(
        test.edit(&doubles, "x", "yy", true)
            .await
            .unwrap_err()
            .to_string()
            .contains("result exceeds")
    );
    assert_eq!(
        fs::metadata(doubles).unwrap().len(),
        (MAX_BYTES / 2 + 1) as u64
    );
}

#[tokio::test]
async fn concurrent_edits_from_one_handle_do_not_lose_changes() {
    let mut test = Fixture::new();
    test.allow_all = true;
    let files = test.files();
    let path = test.dir.write("note", "foo bar");
    let (a, b) = tokio::join!(
        invoke(
            &files,
            &test.tape,
            "file_edit",
            "a",
            json!({"path": path, "old_text": "foo", "new_text": "A"})
        ),
        invoke(
            &files,
            &test.tape,
            "file_edit",
            "b",
            json!({"path": path, "old_text": "bar", "new_text": "B"})
        ),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "A B");
}

#[cfg(unix)]
#[tokio::test]
async fn denial_hides_edit_existence_and_match_results_and_prevents_parent_creation() {
    let test = Fixture::new();
    let matching = test.dir.write(".env", "matching");
    let missing = test.dir.0.join(".env.missing");
    let dangling = test.dir.0.join(".env.dangling");
    symlink(&missing, &dangling).unwrap();
    for (path, old) in [
        (&matching, "matching"),
        (&matching, "non-match"),
        (&missing, "matching"),
        (&dangling, "matching"),
    ] {
        let error = test.edit(path, old, "new", false).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "File approval was denied. Use a public example."
        );
    }
    let created = test.dir.0.join("new-parent/nested/output");
    assert!(test.write(&created, "new").await.is_err());
    assert!(!test.dir.0.join("new-parent").exists());
    assert_eq!(fs::read_to_string(matching).unwrap(), "matching");
    let events = test.events("file").await;
    assert_eq!(events.len(), 5);
    for event in events {
        assert_eq!(event["basis"], "denied");
        assert_eq!(event["is_error"], true);
        assert_eq!(event.as_object().unwrap().len(), 5);
    }
}

#[tokio::test]
async fn authorizer_is_called_for_each_valid_file_operation() {
    let mut test = Fixture::new();
    test.use_owner = true;
    test.owner = Arc::new(Owner {
        allow: true,
        ..Default::default()
    });
    let path = test.dir.write("plain", "before");
    test.read(&path).await.unwrap();
    test.write(&path, "after").await.unwrap();
    test.edit(&path, "after", "again", false).await.unwrap();
    assert_eq!(*test.owner.asked.lock().unwrap(), vec![path; 3]);
    let events = test.events("file").await;
    assert_eq!(events.len(), 3);
    assert!(
        events
            .iter()
            .all(|event| event["basis"] == "owner" && event["is_error"] == false)
    );
}

#[derive(Default)]
struct Gate {
    entered: Notify,
    allow: Notify,
}

#[async_trait]
impl Approver for Gate {
    async fn authorize(&self, _run: &RunContext, _request: &ApprovalRequest<'_>) -> Authorization {
        self.entered.notify_one();
        self.allow.notified().await;
        Authorization::allow("owner")
    }
}

#[cfg(unix)]
#[tokio::test]
async fn refuses_a_link_that_changed_while_awaiting_approval() {
    let test = Fixture::new();
    let one = test.dir.write("one", "one");
    let two = test.dir.write("two", "two");
    let link = test.dir.0.join("alias");
    symlink(&one, &link).unwrap();
    let gate = Arc::new(Gate::default());
    let files = Files::new(test.config.clone(), gate.clone());
    let (result, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(
            invoke(
                &files,
                &test.tape,
                "file_write",
                "swapped",
                json!({"path": link, "content": "changed"})
            ),
            async {
                gate.entered.notified().await;
                fs::remove_file(&link).unwrap();
                symlink(&two, &link).unwrap();
                gate.allow.notify_one();
            }
        )
    })
    .await
    .unwrap();
    assert!(result.unwrap_err().to_string().contains("path changed"));
    assert_eq!(fs::read_to_string(one).unwrap(), "one");
    assert_eq!(fs::read_to_string(two).unwrap(), "two");
    let events = test.events("file").await;
    assert_eq!(events[0]["basis"], "owner");
    assert_eq!(events[0]["is_error"], true);
}

#[tokio::test]
async fn cancelled_approval_still_emits_one_audit_event() {
    let test = Fixture::new();
    let path = test.dir.0.join("new-parent/new");
    let gate = Arc::new(Gate::default());
    let files = Files::new(test.config.clone(), gate.clone());
    let tape = test.tape.clone();
    let call = tokio::spawn(async move {
        invoke(
            &files,
            &tape,
            "file_write",
            "cancelled",
            json!({"path": path, "content": "ignored"}),
        )
        .await
    });
    timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();
    assert!(test.events("file").await.is_empty());
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    let events = timeout(Duration::from_secs(2), async {
        loop {
            let events = test.events("file").await;
            if !events.is_empty() {
                break events;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        events,
        [json!({
            "call_id": "cancelled", "action": "write", "path": test.dir.0.join("new-parent/new"),
            "basis": "denied", "is_error": true, "cancelled": true,
        })]
    );
    assert!(!test.dir.0.join("new-parent").exists());
}

struct DeferredOwner(Mutex<Option<DeferredApproval>>);

#[async_trait]
impl Approver for DeferredOwner {
    async fn authorize(&self, _: &RunContext, _: &ApprovalRequest<'_>) -> Authorization {
        self.0.lock().unwrap().take().map_or_else(
            || Authorization::AlreadyPending("file-approval".into()),
            |deferred| Authorization::Pending {
                deferred,
                snapshot: None,
            },
        )
    }
}

fn deferred_files(
    test: &Fixture,
) -> (
    Files,
    oneshot::Sender<Decision>,
    oneshot::Receiver<DeferredResult>,
) {
    let (answer, decision) = oneshot::channel();
    let (result, received) = oneshot::channel();
    let owner = DeferredOwner(Mutex::new(Some(DeferredApproval {
        id: "file-approval".into(),
        decision,
        result,
    })));
    (
        Files::new(test.config.clone(), Arc::new(owner)),
        answer,
        received,
    )
}

async fn pending(files: &Files, tape: &Tape, tool: &str, args: Value) -> String {
    let output = timeout(
        Duration::from_secs(2),
        invoke(files, tape, tool, "pending", args),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.starts_with(&format!("Approval pending (file-approval) for {tool}")),
        "{output}"
    );
    output
}

#[tokio::test]
async fn deferred_write_edit_and_sensitive_read_wait_for_allow_and_audit_once_each() {
    let test = Fixture::new();
    let path = test.dir.0.join(".ssh/local-note.txt");
    for (tool, args) in [
        (
            "file_write",
            json!({"path":path, "content":"original draft"}),
        ),
        (
            "file_edit",
            json!({"path":path, "old_text":"original", "new_text":"edited"}),
        ),
        ("file_read", json!({"path":path})),
    ] {
        let (files, answer, result) = deferred_files(&test);
        let before = fs::read_to_string(&path).ok();
        let count = test.events("file").await.len();
        pending(&files, &test.tape, tool, args.clone()).await;
        let duplicate = invoke(&files, &test.tape, tool, "duplicate", args)
            .await
            .unwrap();
        assert!(duplicate.contains("Same request is already pending."));
        assert_eq!(fs::read_to_string(&path).ok(), before);
        assert_eq!(test.events("file").await.len(), count);
        answer.send(Decision::Allow).unwrap();
        let result = timeout(Duration::from_secs(2), result)
            .await
            .unwrap()
            .unwrap();
        assert!(result.approved && !result.is_error);
        assert_eq!(result.owner_note, None);
        if tool == "file_read" {
            assert!(result.output.contains("edited draft"));
        }
        let audit = test.events("file").await;
        assert_eq!(audit.len(), count + 1);
        assert_eq!(audit[count]["basis"], "owner");
        assert_eq!(audit[count]["call_id"], "pending");
        assert_eq!(audit[count]["is_error"], false);
    }
    assert_eq!(fs::read_to_string(path).unwrap(), "edited draft");
}

#[tokio::test]
async fn deferred_image_read_records_the_image_for_its_approval() {
    let test = Fixture::new();
    let png = b"\x89PNG\r\n\x1a\nfixture";
    let image = test.dir.write(".ssh/local-image.png", png);
    let (files, answer, result) = deferred_files(&test);
    pending(&files, &test.tape, "file_read", json!({"path":image})).await;
    assert!(!test.config.images_dir.exists());
    answer.send(Decision::Allow).unwrap();
    let result = result.await.unwrap();
    assert!(result.approved && !result.is_error && result.output.contains("[image image/png"));
    let recorded = test.events("file_image").await;
    assert_eq!(recorded.len(), 1);
    let data = &recorded[0];
    assert_eq!(data["approval_id"], "file-approval");
    assert_eq!(data["call_id"], "pending");
    assert_eq!(
        fs::read(test.config.images_dir.join(data["file"].as_str().unwrap())).unwrap(),
        png
    );
}

#[cfg(unix)]
#[tokio::test]
async fn deferred_mutation_rechecks_symlinks_and_reports_an_execution_error() {
    let test = Fixture::new();
    let original = test.dir.write("original.txt", "original");
    let other = test.dir.write("other.txt", "other");
    let alias = test.dir.0.join("alias.txt");
    symlink(&original, &alias).unwrap();
    let (files, answer, result) = deferred_files(&test);
    pending(
        &files,
        &test.tape,
        "file_write",
        json!({"path":alias, "content":"new"}),
    )
    .await;
    fs::remove_file(&alias).unwrap();
    symlink(&other, &alias).unwrap();
    answer.send(Decision::Allow).unwrap();
    let result = result.await.unwrap();
    assert!(result.approved && result.is_error && result.output.contains("path changed"));
    assert_eq!(fs::read_to_string(original).unwrap(), "original");
    assert_eq!(fs::read_to_string(other).unwrap(), "other");
    let event = &test.events("file").await[0];
    assert_eq!(event["basis"], "owner");
    assert_eq!(event["is_error"], true);
}

#[tokio::test]
async fn deferred_file_denial_and_cancellation_audit_once_without_writing() {
    let test = Fixture::new();
    let path = test.dir.0.join("new/file.txt");
    for (index, denied) in [true, false].into_iter().enumerate() {
        let (files, answer, result) = deferred_files(&test);
        pending(
            &files,
            &test.tape,
            "file_write",
            json!({"path":path, "content":"held"}),
        )
        .await;
        if denied {
            answer
                .send(Decision::Deny(Some("Keep the original".into())))
                .unwrap();
            let result = result.await.unwrap();
            assert!(!result.approved && result.is_error);
            assert_eq!(result.owner_note.as_deref(), Some("Keep the original"));
            assert_eq!(result.output, "File approval was denied. Keep the original");
        } else {
            drop(answer);
            assert!(result.await.is_err());
        }
        let events = timeout(Duration::from_secs(2), async {
            loop {
                let events = test.events("file").await;
                if events.len() > index {
                    break events;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(events.len(), index + 1);
        assert_eq!(events[index]["basis"], "denied");
        assert_eq!(
            events[index]["interrupted"].as_bool(),
            (!denied).then_some(true)
        );
        assert!(!path.parent().unwrap().exists());
    }
}

#[tokio::test]
async fn a_changed_text_snapshot_cannot_authorize_a_mutation() {
    struct SnapshotAuthorizer;

    #[async_trait]
    impl Approver for SnapshotAuthorizer {
        async fn authorize(&self, _: &RunContext, request: &ApprovalRequest<'_>) -> Authorization {
            let snapshot = FileSnapshot::read(request.resolved_path).unwrap();
            fs::write(request.resolved_path, "concurrent change").unwrap();
            Authorization::Allow {
                basis: "auto",
                snapshot: Some(snapshot),
            }
        }
    }

    let test = Fixture::new();
    let path = test.dir.write("config.toml", "before");
    let files = Files::new(test.config.clone(), Arc::new(SnapshotAuthorizer));
    let error = invoke(
        &files,
        &test.tape,
        "file_write",
        "stale",
        json!({"path": path, "content": "after"}),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("contents changed"));
    assert_eq!(fs::read_to_string(path).unwrap(), "concurrent change");
}
