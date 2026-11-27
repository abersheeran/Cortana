use serde::Deserialize;

/// The kind of attachment Telegram included in a message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MediaKind {
    /// Still photo, possibly offered at several resolutions.
    Photo,
    /// Animated GIF or silent video.
    Animation,
    /// General file.
    Document,
    /// Video clip.
    Video,
    /// Round video message.
    VideoNote,
    /// Audio file, such as music.
    Audio,
    /// Voice message.
    Voice,
    /// Static, animated, or video sticker.
    Sticker,
}

/// Metadata for one downloadable attachment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncomingAttachment {
    /// Telegram identifier used to download the file.
    pub file_id: String,
    /// Telegram's stable identifier for the same file across bots.
    pub file_unique_id: String,
    /// Kind selected from the message's media fields.
    pub kind: MediaKind,
    /// Original filename, when supplied.
    pub file_name: Option<String>,
    /// Media type reported by Telegram, when supplied.
    pub mime_type: Option<String>,
    /// Size in bytes, when supplied.
    pub file_size: Option<u64>,
    /// Image or video width in pixels, when supplied.
    pub width: Option<u32>,
    /// Image or video height in pixels, when supplied.
    pub height: Option<u32>,
    /// Audio or video duration in seconds, when supplied.
    pub duration: Option<u32>,
    /// Emoji associated with a sticker, when supplied.
    pub emoji: Option<String>,
}

/// A complete file downloaded from Telegram within the caller's size limit.
#[derive(Debug, PartialEq, Eq)]
pub struct DownloadedFile {
    /// File contents.
    pub bytes: Vec<u8>,
}

/// The Bot API method and form field used to upload an attachment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendMediaKind {
    /// Send as a photo.
    Photo,
    /// Send as an animation.
    Animation,
    /// Send as an audio file.
    Audio,
    /// Send as a voice message.
    Voice,
    /// Send as a video.
    Video,
    /// Send as a general file.
    Document,
}

impl SendMediaKind {
    pub(super) fn endpoint(self) -> (&'static str, &'static str) {
        match self {
            Self::Photo => ("sendPhoto", "photo"),
            Self::Animation => ("sendAnimation", "animation"),
            Self::Audio => ("sendAudio", "audio"),
            Self::Voice => ("sendVoice", "voice"),
            Self::Video => ("sendVideo", "video"),
            Self::Document => ("sendDocument", "document"),
        }
    }
}

/// One local file to upload to a chat.
#[derive(Debug)]
pub struct OutboundMedia {
    /// Preferred Telegram message type.
    pub kind: SendMediaKind,
    /// Filename sent with the multipart upload.
    pub file_name: String,
    /// MIME type of the file.
    pub mime_type: String,
    /// File contents.
    pub bytes: Vec<u8>,
    /// Optional Markdown caption, limited to 1,024 visible UTF-16 units.
    pub caption: Option<String>,
    /// Allow photos over 10 MiB or rejected by Telegram's image processor to be
    /// sent as a document instead.
    pub fallback_to_document: bool,
}

/// A successfully uploaded attachment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SentMedia {
    /// Message ID assigned by Telegram.
    pub message_id: i64,
    /// The type actually sent, including any fallback to a document.
    pub kind: SendMediaKind,
}

#[derive(Deserialize)]
pub(super) struct File {
    file_id: String,
    file_unique_id: String,
    file_name: Option<String>,
    mime_type: Option<String>,
    file_size: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    length: Option<u32>,
    duration: Option<u32>,
    emoji: Option<String>,
}

impl File {
    pub(super) fn photo_rank(&self) -> (u64, u64) {
        (
            u64::from(self.width.unwrap_or_default()) * u64::from(self.height.unwrap_or_default()),
            self.file_size.unwrap_or_default(),
        )
    }

    pub(super) fn attachment(self, kind: MediaKind) -> IncomingAttachment {
        IncomingAttachment {
            file_id: self.file_id,
            file_unique_id: self.file_unique_id,
            kind,
            file_name: self.file_name,
            mime_type: self.mime_type,
            file_size: self.file_size,
            width: self.width.or(self.length),
            height: self.height.or(self.length),
            duration: self.duration,
            emoji: self.emoji,
        }
    }
}
