use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use url::Url;

/// A recognized Lark link appearing in message content.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DocumentLink {
    /// Original URL including any query or fragment.
    pub url: String,
    /// Document type in the first path segment.
    pub doc_type: String,
}

impl DocumentLink {
    /// Whether this document type can be read using `docs +fetch`.
    pub fn is_fetchable(&self) -> bool {
        matches!(self.doc_type.as_str(), "docx" | "wiki" | "docs")
    }
}

pub(crate) fn document_link(text: &str) -> Option<DocumentLink> {
    if !(text.starts_with("https://") || text.starts_with("http://"))
        || text.chars().any(char::is_whitespace)
        || text.contains('\\')
    {
        return None;
    }
    let url = Url::parse(text).ok()?;
    let host = url.domain()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !["larksuite.com", "feishu.cn", "larkoffice.com", "feishu.net"]
            .iter()
            .any(|suffix| {
                host == *suffix
                    || host
                        .strip_suffix(suffix)
                        .is_some_and(|name| name.ends_with('.'))
            })
    {
        return None;
    }
    let mut segments = url.path_segments()?;
    let doc_type = segments.next()?;
    if !matches!(
        doc_type,
        "docx" | "wiki" | "docs" | "sheets" | "base" | "file" | "minutes"
    ) || !segments.next().is_some_and(resource_key)
    {
        return None;
    }
    Some(DocumentLink {
        url: text.to_owned(),
        doc_type: doc_type.to_owned(),
    })
}

/// Extract distinct Lark document URLs in the order in which they appear.
pub fn document_links(content: &str) -> Vec<DocumentLink> {
    let mut seen = HashSet::new();
    content
        .match_indices("http")
        .filter_map(|(start, _)| {
            let url = content[start..]
                .split(|c: char| c.is_whitespace() || ")]>\"'，。；！？".contains(c))
                .next()?
                .trim_end_matches(['.', ',', ';', ':']);
            seen.insert(url).then(|| document_link(url)).flatten()
        })
        .collect()
}

pub(crate) struct Resource<'a> {
    pub key: &'a str,
    pub kind: &'static str,
    pub name: &'a str,
}

fn resource_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 512
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(crate) fn resources<'a>(content: &'a str, msg_type: &str) -> Vec<Resource<'a>> {
    if msg_type == "sticker" || content.trim_start().starts_with("[Sticker]") {
        return Vec::new();
    }
    let images = content.match_indices("![").filter_map(|(start, _)| {
        let (_, rest) = content[start + 2..].split_once("](")?;
        let (key, _) = rest.split_once(')')?;
        (key.starts_with("img_") && resource_key(key)).then_some(Resource {
            key,
            kind: "image",
            name: "",
        })
    });
    let files = content.split('<').skip(1).filter_map(|tag| {
        let (tag, _) = tag.split_once('>')?;
        let (kind, attributes) = tag.split_once(char::is_whitespace)?;
        if !matches!(kind, "file" | "audio" | "video") {
            return None;
        }
        let key = attribute(attributes, "key")?;
        resource_key(key).then_some(Resource {
            key,
            kind: "file",
            name: attribute(attributes, "name").unwrap_or_default(),
        })
    });
    let mut seen = HashSet::new();
    images
        .chain(files)
        .filter(|r| seen.insert((r.kind, r.key)))
        .collect()
}

fn attribute<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let marker = format!("{name}=\"");
    let (offset, _) = text
        .match_indices(&marker)
        .find(|&(index, _)| index == 0 || text[..index].ends_with(char::is_whitespace))?;
    text[offset + marker.len()..]
        .split_once('"')
        .map(|(value, _)| value)
}

pub(crate) fn private_data_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    private_dir(path)
}

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    let mut dir = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    match dir.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path)?.is_dir() {
                private_mode(path, 0o700)
            } else {
                Err(io::Error::other("Lark storage must be a real directory"))
            }
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn private_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

pub(crate) struct DownloadDir {
    root: PathBuf,
    relative: PathBuf,
}

impl DownloadDir {
    pub fn new(root: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        private_dir(root)?;
        loop {
            let relative = PathBuf::from(format!(
                ".download-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let path = root.join(&relative);
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(path) {
                Ok(()) => {
                    return Ok(Self {
                        root: root.to_owned(),
                        relative,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    pub fn output(&self) -> PathBuf {
        self.relative.join("resource")
    }

    pub fn save(
        &self,
        message_id: &str,
        resource: &Resource<'_>,
        limit: u64,
    ) -> io::Result<(PathBuf, u64)> {
        let path = self.root.join(self.output());
        let path = match fs::symlink_metadata(&path) {
            Ok(_) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Some CLI versions append a filename. Only accept a single output in this invocation's directory.
                let mut entries = fs::read_dir(self.root.join(&self.relative))?;
                let candidate = entries
                    .next()
                    .ok_or_else(|| io::Error::other("lark-cli produced no attachment"))??;
                if entries.next().is_some() {
                    return Err(io::Error::other(
                        "lark-cli produced ambiguous attachment output",
                    ));
                }
                candidate.path()
            }
            Err(error) => return Err(error),
        };
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() {
            return Err(io::Error::other(
                "lark-cli attachment must be a regular file",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() != 1 {
                return Err(io::Error::other(
                    "lark-cli attachment must not be a hard link",
                ));
            }
        }
        if metadata.len() > limit {
            return Err(io::Error::other(
                "Lark attachment exceeds the configured size limit",
            ));
        }
        let extension = [Path::new(resource.name), path.as_path()]
            .into_iter()
            .filter_map(|path| path.extension().and_then(|extension| extension.to_str()))
            .find(|extension| {
                !extension.is_empty()
                    && extension.len() <= 12
                    && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
            });
        let extension = match extension {
            Some(extension) => extension.to_owned(),
            None => sniff(&path)?.to_owned(),
        };
        let id = Sha256::digest(format!("{message_id}\0{}\0{}", resource.kind, resource.key));
        let filename: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut destination = self.root.join(filename);
        if !extension.is_empty() {
            destination.set_extension(extension);
        }
        private_mode(&path, 0o600)?;
        fs::rename(path, &destination)?;
        Ok((destination, metadata.len()))
    }
}

impl Drop for DownloadDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.root.join(&self.relative));
    }
}

fn sniff(path: &Path) -> io::Result<&'static str> {
    let mut head = Vec::with_capacity(16);
    File::open(path)?.take(16).read_to_end(&mut head)?;
    let extension = match head.as_slice() {
        [0x89, b'P', b'N', b'G', ..] => "png",
        [0xff, 0xd8, 0xff, ..] => "jpg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "gif",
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
        ] => "webp",
        [b'%', b'P', b'D', b'F', ..] => "pdf",
        _ => "",
    };
    Ok(extension)
}
