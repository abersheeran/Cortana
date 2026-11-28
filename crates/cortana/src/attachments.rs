//! Local attachment storage and transient vision context for owner messages.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cortana_channel_telegram::{IncomingAttachment, MediaKind};
use cortana_core::{BoxError, EntryKind, Hook, Image, LlmRequest, Message, RunContext, TapeEntry};
use cortana_files::shown_path;
use cortana_topic::context_window;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(super) const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;
pub(super) const MAX_INLINE_BYTES: usize = 20 * 1024 * 1024;
pub(super) const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_OWNER_IMAGES: usize = 6;
pub(super) const MAX_INLINE_BASE64: usize = MAX_INLINE_BYTES.div_ceil(3) * 4;
pub(super) const EVENT: &str = "user_attachments";
pub(super) const FILES_DIR: &str = "attachments";
const IMAGES_DIR: &str = "message-images";
const FILE_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const IMAGE_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_FILES: usize = 200;
const MAX_IMAGES: usize = 100;

/// Attachment metadata returned to Desktop, with a local path when available.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct PublicAttachment {
    name: String,
    kind: String,
    mime_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    is_image: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// Tape metadata includes a private image filename for transient hydration.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Attachment {
    #[serde(flatten)]
    pub(super) info: PublicAttachment,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_file: Option<String>,
}

/// A file explicitly supplied by the Desktop owner.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum DesktopAttachmentInput {
    Path {
        path: PathBuf,
    },
    Inline {
        name: Option<String>,
        mime_type: Option<String>,
        data_base64: String,
    },
}

#[derive(Clone)]
pub(super) struct AttachmentStore {
    dir: PathBuf,
}

impl AttachmentStore {
    pub(super) fn new(data_dir: &Path) -> Result<Self, BoxError> {
        let dir = if data_dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            data_dir
        };
        let store = Self {
            dir: std::path::absolute(dir)?,
        };
        for (name, age, count) in [
            (FILES_DIR, FILE_AGE, MAX_FILES),
            (IMAGES_DIR, IMAGE_AGE, MAX_IMAGES),
        ] {
            let dir = store.dir.join(name);
            match open_directory(&dir) {
                Ok(file) => {
                    if let Err(error) = file.lock().and_then(|()| private_permissions(&file, 0o700))
                    {
                        tracing::warn!(%error, "Could not lock the attachment directory");
                    } else {
                        prune(&dir, SystemTime::now(), age, count);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => tracing::warn!(%error, "Could not open the attachment directory"),
            }
        }
        Ok(store)
    }

    pub(super) async fn desktop(
        &self,
        inputs: Vec<DesktopAttachmentInput>,
    ) -> Result<Vec<Attachment>, BoxError> {
        if inputs.len() > MAX_ATTACHMENTS_PER_MESSAGE {
            return Err("最多可发送 10 个附件。".into());
        }
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let prepared = inputs
                .into_iter()
                .map(Prepared::from_input)
                .collect::<Result<Vec<_>, _>>()?;
            prepared
                .into_iter()
                .map(|input| match input {
                    Prepared::Local { path, file } => store.local(&path, file),
                    Prepared::Inline {
                        name,
                        mime_type,
                        bytes,
                    } => store.save("file", name.as_deref(), mime_type.as_deref(), &bytes),
                })
                .collect()
        })
        .await?
    }

    pub(super) async fn telegram(
        &self,
        attachment: &IncomingAttachment,
        bytes: Vec<u8>,
    ) -> Result<Attachment, BoxError> {
        let (kind, fallback_mime) = telegram_type(attachment.kind);
        let name = attachment.file_name.clone();
        let mime = attachment.mime_type.clone();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.save(
                kind,
                name.as_deref(),
                mime.as_deref().or(fallback_mime),
                &bytes,
            )
        })
        .await?
    }

    fn local(&self, path: &Path, mut file: File) -> Result<Attachment, BoxError> {
        let size = file.metadata()?.len();
        let name = file_name(path);
        let declared = mime_for_name(&name);
        let mut bytes = Vec::new();
        (&mut file).take(12).read_to_end(&mut bytes)?;
        let mime = image_mime(&bytes);
        if mime.is_some() && size <= MAX_IMAGE_BYTES as u64 {
            file.take((MAX_IMAGE_BYTES + 1 - bytes.len()) as u64)
                .read_to_end(&mut bytes)?;
        }
        let mut attachment = Attachment::new(name, "file", mime.unwrap_or(declared), size);
        attachment.info.path = Some(path.to_string_lossy().into_owned());
        self.copy_image(&mut attachment, mime, &bytes);
        Ok(attachment)
    }

    fn save(
        &self,
        kind: &str,
        name: Option<&str>,
        mime: Option<&str>,
        bytes: &[u8],
    ) -> Result<Attachment, BoxError> {
        let image = image_mime(bytes);
        let mime = image
            .or_else(|| mime.filter(|mime| valid_mime(mime)))
            .or_else(|| name.map(mime_for_name))
            .unwrap_or("application/octet-stream");
        let mut name = name.map(safe_name).unwrap_or_default();
        if name.is_empty() {
            name = default_name(kind, mime);
        }
        let path = save_private(&self.dir.join(FILES_DIR), &name, bytes, FILE_AGE, MAX_FILES)?;
        let mut attachment = Attachment::new(name, kind, mime, bytes.len() as u64);
        attachment.info.path = Some(path.to_string_lossy().into_owned());
        self.copy_image(&mut attachment, image, bytes);
        Ok(attachment)
    }

    fn copy_image(&self, attachment: &mut Attachment, mime: Option<&str>, bytes: &[u8]) {
        let Some(mime) = mime else {
            if image_extension(&attachment.info.mime_type).is_some() {
                attachment.info.note = Some("Image signature was not recognized.".into());
            }
            return;
        };
        if bytes.len() > MAX_IMAGE_BYTES
            || attachment
                .info
                .size
                .is_some_and(|size| size > MAX_IMAGE_BYTES as u64)
        {
            attachment.info.note = Some("Image exceeds the 10 MiB vision limit.".into());
            return;
        }
        attachment.info.is_image = true;
        let name = default_name("image", mime);
        match save_private(
            &self.dir.join(IMAGES_DIR),
            &name,
            bytes,
            IMAGE_AGE,
            MAX_IMAGES,
        ) {
            Ok(path) => attachment.image_file = Some(file_name(&path)),
            Err(error) => {
                tracing::warn!(%error, "Could not store the owner image");
                attachment.info.note = Some("Could not save a vision copy.".into());
            }
        }
    }
}

enum Prepared {
    Local {
        path: PathBuf,
        file: File,
    },
    Inline {
        name: Option<String>,
        mime_type: Option<String>,
        bytes: Vec<u8>,
    },
}

impl Prepared {
    fn from_input(input: DesktopAttachmentInput) -> Result<Self, BoxError> {
        Ok(match input {
            DesktopAttachmentInput::Path { path } => {
                if !path.is_absolute() {
                    return Err("附件路径必须是绝对路径。".into());
                }
                let file = path
                    .canonicalize()
                    .and_then(|resolved| open_regular(&resolved))
                    .map_err(|error| format!("无法读取附件 {}（{error}）。", shown_path(&path)))?;
                Self::Local { path, file }
            }
            DesktopAttachmentInput::Inline {
                name,
                mime_type,
                data_base64,
            } => {
                if data_base64.len() > MAX_INLINE_BASE64 {
                    return Err("剪贴板附件不能超过 20 MiB。".into());
                }
                let bytes = STANDARD
                    .decode(data_base64)
                    .map_err(|_| "附件的 Base64 数据无效。")?;
                if bytes.len() > MAX_INLINE_BYTES {
                    return Err("剪贴板附件不能超过 20 MiB。".into());
                }
                Self::Inline {
                    name,
                    mime_type,
                    bytes,
                }
            }
        })
    }
}

impl Attachment {
    fn new(name: String, kind: &str, mime_type: &str, size: u64) -> Self {
        Self {
            info: PublicAttachment {
                name,
                kind: kind.into(),
                mime_type: mime_type.into(),
                size: Some(size),
                path: None,
                is_image: false,
                note: None,
            },
            image_file: None,
        }
    }

    pub(super) fn failed(attachment: &IncomingAttachment, note: String) -> Self {
        let (kind, fallback) = telegram_type(attachment.kind);
        let mime = attachment
            .mime_type
            .as_deref()
            .filter(|mime| valid_mime(mime))
            .or(fallback)
            .unwrap_or("application/octet-stream");
        let name = attachment
            .file_name
            .as_deref()
            .map(safe_name)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| default_name(kind, mime));
        let mut result = Self::new(name, kind, mime, 0);
        result.info.size = attachment.file_size;
        result.info.note = Some(note);
        result
    }
}

/// Prepare the text stored on tape and available to routing and the model.
pub(super) fn model_text(caption: &str, attachments: &[Attachment]) -> String {
    let mut text = caption.to_owned();
    if attachments.is_empty() {
        return text;
    }
    if !text.trim().is_empty() {
        text.push_str("\n\n");
    } else {
        text.clear();
    }
    text.push_str("[Attached files]");
    for Attachment { info, image_file } in attachments {
        let _ = write!(
            text,
            "\n- {} ({}, {}",
            shown_path(Path::new(&info.name)),
            info.kind,
            info.mime_type
        );
        if let Some(size) = info.size {
            let _ = write!(text, ", {size} bytes");
        }
        text.push(')');
        if let Some(path) = &info.path {
            let _ = write!(text, " — {}", shown_path(Path::new(path)));
        }
        if image_file.is_some() {
            text.push_str(" [image attached]");
        }
        if let Some(note) = &info.note {
            let _ = write!(text, " [{note}]");
        }
    }
    text
}

/// Record owner-facing attachment metadata against the corresponding user entry.
pub(super) async fn record(
    run: &RunContext,
    user_entry_id: u64,
    message_id: &str,
    caption: &str,
    attachments: &[Attachment],
) -> Result<(), BoxError> {
    run.tape
        .append(
            EntryKind::Event {
                name: EVENT.into(),
                data: json!({ "user_entry_id": user_entry_id, "message_id": message_id,
            "caption": caption, "attachments": attachments }),
            },
            json!({"run_id": run.run_id}),
        )
        .await?;
    Ok(())
}

pub(super) fn public_items(data: &Value) -> Vec<PublicAttachment> {
    data["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| serde_json::from_value(item.clone()).ok())
        .collect()
}

#[async_trait]
impl Hook for AttachmentStore {
    async fn before_llm_call(
        &self,
        run: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        let entries = run.tape.entries().await?;
        let candidates = image_candidates(&entries, &request.messages);
        if candidates.is_empty() {
            return Ok(None);
        }
        let dir = self.dir.join(IMAGES_DIR);
        let loaded = tokio::task::spawn_blocking(move || {
            let Ok(_directory) = open_directory(&dir) else {
                return Vec::new();
            };
            candidates
                .into_iter()
                .filter_map(|(index, file)| {
                    load_image(&dir.join(file)).ok().map(|image| (index, image))
                })
                .take(MAX_OWNER_IMAGES)
                .collect::<Vec<_>>()
        })
        .await?;
        for (index, image) in loaded {
            request.user_images.entry(index).or_default().push(image);
        }
        Ok(None)
    }
}

fn image_candidates(entries: &[TapeEntry], messages: &[Message]) -> Vec<(usize, String)> {
    let window = context_window(entries);
    let entries = &entries[window.replay_start..];
    // The handoff precedes the replayed tail and later entries, whose user order is unchanged.
    let users = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| matches!(message, Message::User(_)).then_some(index))
        .skip(usize::from(window.has_handoff_message));
    let indices: HashMap<_, _> = entries
        .iter()
        .filter_map(|entry| {
            matches!(entry.kind, EntryKind::Message(Message::User(_))).then_some(entry.id)
        })
        .zip(users)
        .collect();
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for entry in entries.iter().rev() {
        let EntryKind::Event { name, data } = &entry.kind else {
            continue;
        };
        if name != EVENT {
            continue;
        }
        let Some(id) = data["user_entry_id"].as_u64().filter(|id| seen.insert(*id)) else {
            continue;
        };
        let Some(&index) = indices.get(&id) else {
            continue;
        };
        for item in data["attachments"].as_array().into_iter().flatten() {
            if let Some(file) = item["image_file"]
                .as_str()
                .filter(|file| safe_image_file(file))
            {
                candidates.push((index, file.into()));
            }
        }
    }
    candidates
}

fn safe_image_file(file: &str) -> bool {
    let mut components = Path::new(file).components();
    matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !file.contains(['/', '\\', '\0'])
        && !file.starts_with('.')
}

fn load_image(path: &Path) -> io::Result<Image> {
    let file = open_regular(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > MAX_IMAGE_BYTES as u64
        || expired(metadata.modified()?, SystemTime::now(), IMAGE_AGE)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "image expired or too large",
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    let mime_type = image_mime(&bytes)
        .filter(|_| bytes.len() <= MAX_IMAGE_BYTES)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid image"))?;
    Ok(Image {
        mime_type: mime_type.into(),
        data: STANDARD.encode(bytes),
    })
}

pub(super) fn open_regular(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

fn open_directory(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn private_permissions(file: &File, mode: u32) -> io::Result<()> {
    if file.metadata()?.permissions().mode() & 0o7777 != mode {
        file.set_permissions(Permissions::from_mode(mode))?;
    }
    Ok(())
}

fn save_private(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    age: Duration,
    count: usize,
) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir)?;
    let directory = open_directory(dir)?;
    directory.lock()?;
    private_permissions(&directory, 0o700)?;
    let now = SystemTime::now();
    let millis = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let sha12 = Sha256::digest(bytes)[..6]
        .iter()
        .fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        });
    loop {
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "{millis:013}-{}-{sequence:06}-{sha12}-{name}",
            std::process::id()
        );
        let final_path = dir.join(&name);
        match fs::symlink_metadata(&final_path) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let pending = dir.join(format!(".tmp-{name}"));
        let mut file = match File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&pending)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let written = (|| {
            private_permissions(&file, 0o600)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&pending, &final_path)
        })();
        if let Err(error) = written {
            let _ = fs::remove_file(pending);
            return Err(error);
        }
        prune(dir, now, age, count);
        return Ok(final_path);
    }
}

fn prune(dir: &Path, now: SystemTime, max_age: Duration, max_files: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut remaining = Vec::new();
    for entry in entries.flatten() {
        if let Ok(metadata) = entry.metadata()
            && metadata.is_file()
            && let Ok(at) = metadata.modified()
        {
            if (expired(at, now, max_age)
                || entry.file_name().to_string_lossy().starts_with(".tmp-"))
                && fs::remove_file(entry.path()).is_ok()
            {
                continue;
            }
            remaining.push((at, entry.path()));
        }
    }
    remaining.sort_unstable();
    let mut excess = remaining.len().saturating_sub(max_files);
    for (_, path) in remaining {
        if excess == 0 {
            break;
        }
        if fs::remove_file(path).is_ok() {
            excess -= 1;
        }
    }
}

fn expired(at: SystemTime, now: SystemTime, age: Duration) -> bool {
    now.duration_since(at).is_ok_and(|elapsed| elapsed > age)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or("file".into(), |name| name.to_string_lossy().into_owned())
}

fn safe_name(raw: &str) -> String {
    let mut name = String::new();
    for ch in raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
    {
        if ch.is_control() {
            continue;
        }
        if name.len() + ch.len_utf8() > 160 {
            break;
        }
        name.push(ch);
    }
    if matches!(name.as_str(), "." | "..") {
        name.clear();
    }
    name
}

fn default_name(kind: &str, mime: &str) -> String {
    let extension = image_extension(mime).or(match mime {
        "audio/mpeg" => Some("mp3"),
        "audio/ogg" => Some("ogg"),
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        _ => None,
    });
    extension.map_or_else(|| kind.to_owned(), |ext| format!("{kind}.{ext}"))
}

fn valid_mime(mime: &str) -> bool {
    mime.len() <= 128
        && mime.split_once('/').is_some_and(|(kind, subtype)| {
            [kind, subtype].into_iter().all(|word| {
                !word.is_empty()
                    && word
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b".+-_".contains(&byte))
            })
        })
}

fn telegram_type(kind: MediaKind) -> (&'static str, Option<&'static str>) {
    match kind {
        MediaKind::Photo => ("photo", Some("image/jpeg")),
        MediaKind::Animation => ("animation", Some("video/mp4")),
        MediaKind::Document => ("document", None),
        MediaKind::Video => ("video", Some("video/mp4")),
        MediaKind::VideoNote => ("video note", Some("video/mp4")),
        MediaKind::Audio => ("audio", Some("audio/mpeg")),
        MediaKind::Voice => ("voice", Some("audio/ogg")),
        MediaKind::Sticker => ("sticker", None),
    }
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    Some(match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "image/webp",
        _ => return None,
    })
}

fn image_extension(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

pub(super) fn mime_for_name(name: &str) -> &'static str {
    match Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "ogg" | "opus" => "audio/ogg",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "txt" | "md" | "log" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::symlink, sync::Arc};

    use cortana_core::{AssistantMessage, Context, InMemoryTapeStore, LastAnchor, Tape, ToolCall};
    use cortana_topic::CompactContext;

    use super::*;
    use crate::test_support::Temp;

    fn png(marker: u8) -> Vec<u8> {
        [b"\x89PNG\r\n\x1a\n".as_slice(), &[marker]].concat()
    }

    #[tokio::test]
    async fn hydrates_only_recent_owner_images_and_tracks_message_indices_after_an_anchor() {
        let dir = Temp::new();
        let files = AttachmentStore::new(&dir.0).unwrap();
        let make = |marker| files.save("file", None, None, &png(marker)).unwrap();
        let run = RunContext {
            run_id: "test".into(),
            step: 1,
            state: Arc::default(),
            tape: Tape::new("desktop", Arc::new(InMemoryTapeStore::default())),
        };
        let write = |caption: &'static str| {
            run.tape.append(
                EntryKind::Message(Message::User(caption.into())),
                Value::Null,
            )
        };
        let old = write("pre-anchor").await.unwrap();
        record(&run, old.id, "old", "pre-anchor", &[make(0)])
            .await
            .unwrap();
        run.tape
            .handoff("checkpoint", json!("summary"))
            .await
            .unwrap();
        let early = write("early").await.unwrap();
        record(&run, early.id, "earlier", "early", &[make(1), make(2)])
            .await
            .unwrap();
        run.tape
            .append(
                EntryKind::Message(Message::Assistant(AssistantMessage {
                    tool_calls: vec![ToolCall {
                        id: "tool".into(),
                        name: "lookup".into(),
                        arguments: json!({}),
                    }],
                    ..Default::default()
                })),
                Value::Null,
            )
            .await
            .unwrap();
        let late = write("late").await.unwrap();
        let newest = (3..=8).map(make).collect::<Vec<_>>();
        let broken = dir
            .0
            .join(IMAGES_DIR)
            .join(newest[1].image_file.as_ref().unwrap());
        fs::remove_file(&broken).unwrap();
        symlink(
            dir.0
                .join(IMAGES_DIR)
                .join(newest[0].image_file.as_ref().unwrap()),
            &broken,
        )
        .unwrap();
        record(&run, late.id, "newest", "late", &newest)
            .await
            .unwrap();
        let entries = run.tape.entries().await.unwrap();
        let mut request = LlmRequest {
            messages: LastAnchor.messages(&entries),
            ..Default::default()
        };
        assert!(
            matches!(&request.messages[0], Message::User(text) if text.starts_with("[handoff: checkpoint]"))
        );
        assert!(matches!(&request.messages[3], Message::Tool(_)));
        files.before_llm_call(&run, &mut request).await.unwrap();
        let encoded = |index| {
            request.user_images[&index]
                .iter()
                .map(|image| image.data.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            request.user_images.keys().copied().collect::<Vec<_>>(),
            [1, 4]
        );
        assert_eq!(encoded(1), [STANDARD.encode(png(1))]);
        assert_eq!(
            encoded(4),
            [3, 5, 6, 7, 8].map(|marker| STANDARD.encode(png(marker)))
        );
        assert!(
            !serde_json::to_string(&entries)
                .unwrap()
                .contains(&STANDARD.encode(png(3)))
        );
    }

    async fn check_tail_images(tail_has_image: bool, before_tail_has_image: bool) {
        let dir = Temp::new();
        let files = AttachmentStore::new(&dir.0).unwrap();
        let run = RunContext {
            run_id: "tail-images".into(),
            step: 1,
            state: Arc::default(),
            tape: Tape::new("desktop", Arc::new(InMemoryTapeStore::default())),
        };
        let user = |caption: &'static str| {
            run.tape.append(
                EntryKind::Message(Message::User(caption.into())),
                Value::Null,
            )
        };
        let image = |marker| files.save("file", None, None, &png(marker)).unwrap();
        let before = user("Before the tail").await.unwrap();
        if before_tail_has_image {
            record(&run, before.id, "before", "Before the tail", &[image(0)])
                .await
                .unwrap();
        }
        let tail = user("Retained user").await.unwrap();
        if tail_has_image {
            record(&run, tail.id, "tail", "Retained user", &[image(1)])
                .await
                .unwrap();
        }
        run.tape
            .append(
                EntryKind::Message(Message::Assistant(AssistantMessage {
                    tool_calls: vec![ToolCall {
                        id: "missing".into(),
                        name: "lookup".into(),
                        arguments: json!({}),
                    }],
                    ..Default::default()
                })),
                Value::Null,
            )
            .await
            .unwrap();
        run.tape.handoff("compact", json!({
            "v": 2,
            "pinned": {
                "goal": "Review attachments", "goal_source": "desktop#1",
                "directives": [], "facts": [], "next_directive_id": 1, "next_fact_id": 1
            },
            "progress": {"completed": [], "ruled_out": [], "open_questions": [], "next_step": ""},
            "coverage": {
                "generation": 1, "tape": "desktop", "covered_from_id": 1,
                "covered_through_id": tail.id - 1, "tail_from_id": tail.id,
                "omitted_entries": tail.id - 1, "omitted_images": usize::from(before_tail_has_image)
            }
        })).await.unwrap();
        let post = user("Post-anchor user").await.unwrap();
        record(&run, post.id, "post", "Post-anchor user", &[image(2)])
            .await
            .unwrap();

        let entries = run.tape.entries().await.unwrap();
        let mut request = LlmRequest {
            messages: CompactContext.messages(&entries),
            ..Default::default()
        };
        assert_eq!(request.messages[1], Message::User("Retained user".into()));
        assert!(matches!(&request.messages[3], Message::Tool(result) if result.is_error));
        assert_eq!(
            request.messages[4],
            Message::User("Post-anchor user".into())
        );
        files.before_llm_call(&run, &mut request).await.unwrap();
        let expected = if tail_has_image { vec![1, 4] } else { vec![4] };
        assert_eq!(
            request.user_images.keys().copied().collect::<Vec<_>>(),
            expected
        );
        assert_eq!(request.user_images[&4][0].data, STANDARD.encode(png(2)));
        if tail_has_image {
            assert_eq!(request.user_images[&1][0].data, STANDARD.encode(png(1)));
        }
    }

    #[tokio::test]
    async fn images_bind_to_tail_and_post_anchor_user_messages() {
        check_tail_images(true, false).await;
    }

    #[tokio::test]
    async fn imageless_tail_user_does_not_shift_the_post_anchor_image() {
        check_tail_images(false, false).await;
    }

    #[tokio::test]
    async fn image_before_tail_start_stays_out_of_the_request() {
        check_tail_images(true, true).await;
    }

    #[test]
    fn prunes_old_copies_and_enforces_private_permissions_and_name() {
        let dir = Temp::new();
        let store = AttachmentStore::new(&dir.0).unwrap();
        let file = store
            .save("file", Some("../unsafe\r\n.png"), None, &png(1))
            .unwrap();
        let path = Path::new(file.info.path.as_deref().unwrap());
        assert_eq!(file.info.name, "unsafe.png");
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-unsafe.png")
        );
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let image = dir.0.join(IMAGES_DIR).join(file.image_file.unwrap());
        File::options()
            .write(true)
            .open(&image)
            .unwrap()
            .set_modified(SystemTime::now() - IMAGE_AGE - Duration::from_secs(30))
            .unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - FILE_AGE - Duration::from_secs(30))
            .unwrap();
        assert!(load_image(&image).is_err());
        for index in 0..MAX_FILES + 5 {
            fs::write(dir.0.join(FILES_DIR).join(format!("kept-{index}")), b"file").unwrap();
        }
        AttachmentStore::new(&dir.0).unwrap();
        assert!(!image.exists());
        assert!(!path.exists());
        assert_eq!(
            fs::read_dir(dir.0.join(FILES_DIR)).unwrap().count(),
            MAX_FILES
        );
    }
}
