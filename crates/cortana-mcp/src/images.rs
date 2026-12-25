//! Private tool-result image files and transient attachments reconstructed from the tape.

use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};
#[cfg(unix)]
use std::{fs::Permissions, os::unix::fs::PermissionsExt};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use cortana_core::{EntryKind, Image, LlmRequest, Message, RunContext, ToolContext};
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{files, gateway::Inner, render, server::unix_millis};

const EVENT: &str = "mcp_image";
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_FILES: usize = 100;

#[derive(Clone, Copy)]
struct Format {
    mime_type: &'static str,
    extension: &'static str,
}

impl Format {
    fn parse(mime_type: &str) -> Option<Self> {
        let mime = mime_type.split(';').next()?.trim().to_ascii_lowercase();
        let (mime_type, extension) = match mime.as_str() {
            "image/png" => ("image/png", "png"),
            "image/jpeg" | "image/jpg" => ("image/jpeg", "jpg"),
            "image/webp" => ("image/webp", "webp"),
            "image/gif" => ("image/gif", "gif"),
            _ => return None,
        };
        Some(Self {
            mime_type,
            extension,
        })
    }
}

enum DecodeError {
    Invalid,
    TooLarge(usize),
}

fn decode(data: &str) -> Result<Vec<u8>, DecodeError> {
    let encoded = data.bytes().filter(|byte| !byte.is_ascii_whitespace());
    let len = encoded.clone().count();
    let padding = encoded
        .clone()
        .rev()
        .take(2)
        .take_while(|&b| b == b'=')
        .count();
    let symbols = len - padding;
    // Bound the decoded size before allocating even the whitespace-stripped input.
    let size = symbols / 4 * 3 + symbols % 4 * 3 / 4;
    if size > MAX_IMAGE_BYTES {
        return Err(DecodeError::TooLarge(size));
    }

    let compact = if len == data.len() {
        Cow::Borrowed(data.as_bytes())
    } else {
        let mut compact = Vec::with_capacity(len);
        compact.extend(encoded);
        Cow::Owned(compact)
    };
    let bytes = STANDARD.decode(compact).map_err(|_| DecodeError::Invalid)?;
    if bytes.is_empty() {
        return Err(DecodeError::Invalid);
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(DecodeError::TooLarge(bytes.len()));
    }
    Ok(bytes)
}

struct PendingImage {
    index: usize,
    format: Format,
    bytes: Vec<u8>,
}

#[derive(Serialize)]
struct SavedImage {
    file: String,
    mime_type: &'static str,
    sha256: String,
    bytes: usize,
}

/// Saves the latest usable images from one call and renders its text and image placeholders.
pub(crate) async fn process_call_result(
    inner: &Inner,
    ctx: &ToolContext,
    server: &str,
    tool: &str,
    result: &CallToolResult,
    approval_id: Option<&str>,
) -> Result<String, String> {
    if inner.max_images == 0
        || !result
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image(_)))
    {
        return render::render_call_result(result);
    }

    let mut captions = HashMap::new();
    let mut pending = VecDeque::new();
    for (index, block) in result.content.iter().enumerate() {
        let ContentBlock::Image(image) = block else {
            continue;
        };
        let Some(format) = Format::parse(&image.mime_type) else {
            continue;
        };
        let mime = format.mime_type;
        let caption = match decode(&image.data) {
            Ok(bytes) => {
                let kb = bytes.len().div_ceil(1024);
                if pending.len() == inner.max_images {
                    pending.pop_front();
                }
                pending.push_back(PendingImage {
                    index,
                    format,
                    bytes,
                });
                format!("[image {mime}, {kb} KB — not shown]")
            }
            Err(DecodeError::Invalid) => format!("[image {mime} — invalid data]"),
            Err(DecodeError::TooLarge(bytes)) => {
                let kb = bytes.div_ceil(1024);
                format!("[image {mime}, {kb} KB — too large to show]")
            }
        };
        captions.insert(index, caption);
    }

    if !pending.is_empty() {
        let dir = match inner.owner.image_dir(&ctx.run) {
            Some(dir) => dir,
            None if inner.owner.is_subagent(&ctx.run) => return render::render_call_result(result),
            None => inner.images_dir.clone(),
        };
        // Do not detach a pending create_dir_all from a child's scratch lifetime.
        let saved = if inner.owner.is_subagent(&ctx.run) {
            persist(&dir, pending)
        } else {
            tokio::task::spawn_blocking(move || persist(&dir, pending))
                .await
                .map_err(io::Error::other)
                .flatten()
        };
        match saved {
            Ok(saved) if !saved.is_empty() => {
                let mut images = Vec::with_capacity(saved.len());
                for (index, image) in saved {
                    captions.insert(
                        index,
                        format!(
                            "[image {}, {} KB, sha256 {}]",
                            image.mime_type,
                            image.bytes.div_ceil(1024),
                            &image.sha256[..12]
                        ),
                    );
                    images.push(image);
                }
                let mut event = json!({
                    "call_id": ctx.call.id,
                    "server": server,
                    "tool": tool,
                    "images": images,
                });
                if let Some(id) = approval_id {
                    event["approval_id"] = json!(id);
                }
                if let Err(error) = ctx.run.tape.event(EVENT, event).await {
                    tracing::warn!(server, tool, %error, "cannot record MCP images");
                }
            }
            Err(error) => tracing::warn!(server, tool, %error, "cannot save MCP images"),
            Ok(_) => {}
        }
    }

    render::render_call_result_with(result, |index, image| {
        captions
            .remove(&index)
            .unwrap_or_else(|| render::unshown_image(image))
    })
}

fn persist(dir: &Path, pending: VecDeque<PendingImage>) -> io::Result<Vec<(usize, SavedImage)>> {
    cortana_platform::private_dir(dir)?;
    check_directory(dir)?;
    #[cfg(unix)]
    fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    // Coordinate writers in the same data directory, including other Cortana processes.
    // A prune pass must not see another writer's temporary files.
    let directory = cortana_platform::directory_lock_file(dir)?;
    directory.lock()?;
    let mut saved = Vec::new();
    for image in pending {
        match save(dir, image.format, &image.bytes) {
            Ok(metadata) => saved.push((image.index, metadata)),
            Err(error) => tracing::warn!(block = image.index, %error, "cannot save an MCP image"),
        }
    }
    prune(dir, SystemTime::now());
    Ok(saved)
}

fn save(dir: &Path, format: Format, bytes: &[u8]) -> io::Result<SavedImage> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let sha256 = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let now = unix_millis();
    let (file, path) = loop {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let file = format!("{now:013}-{seq:04}-{}.{}", &sha256[..12], format.extension);
        let path = dir.join(&file);
        if !path.try_exists()? {
            break (file, path);
        }
    };
    files::replace_private(&path, bytes)?;
    Ok(SavedImage {
        file,
        mime_type: format.mime_type,
        sha256,
        bytes: bytes.len(),
    })
}

fn check_directory(dir: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected an image directory",
        ));
    }
    Ok(())
}

fn prune(dir: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut remaining = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_file()
            && let Ok(at) = metadata.modified()
        {
            if now.duration_since(at).is_ok_and(|age| age > MAX_AGE)
                && fs::remove_file(&path).is_ok()
            {
                continue;
            }
            remaining.push((at, path));
        }
    }
    let mut excess = remaining.len().saturating_sub(MAX_FILES);
    if excess > 0 {
        remaining.sort_unstable();
        for (_, path) in remaining {
            if fs::remove_file(path).is_ok() {
                excess -= 1;
                if excess == 0 {
                    break;
                }
            }
        }
    }
}

struct Candidate {
    target: Target,
    file: String,
    format: Format,
}

#[derive(Clone, Copy)]
enum Target {
    Tool(usize),
    User(usize),
}

fn candidates_for(images: &Value, target: Target) -> impl Iterator<Item = Candidate> {
    images
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .filter_map(move |image| {
            let file = image["file"].as_str().filter(|file| safe_file_name(file))?;
            let format = Format::parse(image["mime_type"].as_str()?)?;
            Some(Candidate {
                target,
                file: file.to_owned(),
                format,
            })
        })
}

/// Attaches recent, readable images to tool results and approval updates in the topic.
pub(crate) async fn hydrate(inner: &Inner, run: &RunContext, request: &mut LlmRequest) {
    if inner.max_images == 0 {
        return;
    }
    let mut messages = HashMap::<&str, Vec<usize>>::new();
    let mut approvals = HashMap::new();
    for (index, message) in request.messages.iter().enumerate() {
        match message {
            Message::Tool(result) => messages.entry(&result.call_id).or_default().push(index),
            Message::User(text) if text.starts_with("[Approval update: ") => {
                approvals.insert(text.as_str(), index);
            }
            _ => (),
        }
    }
    if messages.is_empty() && approvals.is_empty() {
        return;
    }
    let entries = match run.tape.entries().await {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(%error, "cannot read the tape for MCP images");
            return;
        }
    };
    let mut candidates = Vec::new();
    for entry in entries.iter().rev() {
        let data = match &entry.kind {
            EntryKind::Anchor { .. } => break,
            EntryKind::Event { name, data } if name == EVENT && data["approval_id"].is_null() => {
                data
            }
            EntryKind::Message(Message::User(text)) if entry.meta["source"] == "approval" => {
                if let Some(index) = approvals.remove(text.as_str()) {
                    candidates.extend(candidates_for(
                        &entry.meta["mcp_images"],
                        Target::User(index),
                    ));
                }
                continue;
            }
            EntryKind::Message(Message::Assistant(message)) => {
                // Providers can reuse an ID in later turns. Its events precede the next
                // assistant message, so move to the previous use when crossing this call.
                for call in &message.tool_calls {
                    if let Some(indices) = messages.get_mut(call.id.as_str()) {
                        indices.pop();
                    }
                }
                continue;
            }
            _ => continue,
        };
        let Some(&msg_index) = data["call_id"]
            .as_str()
            .and_then(|id| messages.get(id)?.last())
        else {
            continue;
        };
        candidates.extend(candidates_for(&data["images"], Target::Tool(msg_index)));
    }
    drop(entries);
    if candidates.is_empty() {
        return;
    }

    let dir = match inner.owner.image_dir(run) {
        Some(dir) => dir,
        None if inner.owner.is_subagent(run) => return,
        None => inner.images_dir.clone(),
    };
    let limit = inner.max_images;
    let loaded = tokio::task::spawn_blocking(move || load(&dir, candidates, limit)).await;
    match loaded {
        Ok(images) => {
            for (target, image) in images.into_iter().rev() {
                match target {
                    Target::Tool(index) => {
                        if let Message::Tool(result) = &mut request.messages[index] {
                            result.images.push(image);
                        }
                    }
                    Target::User(index) => {
                        request.user_images.entry(index).or_default().push(image)
                    }
                }
            }
        }
        Err(error) => tracing::debug!(%error, "cannot load MCP images"),
    }
}

fn safe_file_name(file: &str) -> bool {
    !file.contains(['/', '\\', '\0'])
        && !file.contains("..")
        && matches!(
            Path::new(file).components().next(),
            Some(Component::Normal(_))
        )
}

fn load(dir: &Path, candidates: Vec<Candidate>, limit: usize) -> Vec<(Target, Image)> {
    if let Err(error) = check_directory(dir) {
        tracing::debug!(%error, "cannot open the MCP image directory");
        return Vec::new();
    }
    candidates
        .into_iter()
        .filter_map(|candidate| match read(dir.join(&candidate.file)) {
            Ok(data) => Some((
                candidate.target,
                Image {
                    mime_type: candidate.format.mime_type.to_owned(),
                    data,
                },
            )),
            Err(error) => {
                tracing::debug!(file = candidate.file, %error, "cannot read an MCP image");
                None
            }
        })
        .take(limit)
        .collect()
}

fn read(path: PathBuf) -> io::Result<String> {
    let limit = MAX_IMAGE_BYTES as u64;
    let valid =
        |metadata: &fs::Metadata| metadata.is_file() && (1..=limit).contains(&metadata.len());
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular image file of at most 10 MiB",
        )
    };
    if !valid(&fs::symlink_metadata(&path)?) {
        return Err(invalid());
    }
    let file = cortana_platform::read_regular(&path)?;
    let metadata = file.metadata()?;
    if !valid(&metadata) {
        return Err(invalid());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return Err(invalid());
    }
    Ok(STANDARD.encode(bytes))
}

#[cfg(test)]
#[path = "images_tests.rs"]
mod tests;
