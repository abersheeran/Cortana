use std::borrow::Cow;

use cortana_core::{BoxError, EntryKind, Message, TapeEntry};
use rusqlite::{Row, Rows, params};
use serde::Serialize;

use crate::{SqliteTapeStore, decode_entry, validate_name};

/// Ignore frame written when an older version moved an input between contexts.
pub const MOVE_IGNORE_FRAME: &str = "[主人把上一条移到了别的话题，请忽略]";

/// Render a saved command reply with the current MCP status label.
pub fn conversation_reply_text(text: &str) -> Cow<'_, str> {
    const LEGACY_LABEL: &str = "\n本话题已挂载：";
    if text.contains(LEGACY_LABEL) {
        text.replace(LEGACY_LABEL, "\n当前已加载：").into()
    } else {
        text.into()
    }
}

const RECORD_FILTER: &str = "
    json_extract(meta, '$.source') IS NOT 'retopic'
    AND NOT (kind = 'message' AND json_extract(payload, '$.role') = 'user'
             AND json_extract(payload, '$.data') = ?1)
    AND NOT (kind = 'event' AND json_extract(payload, '$.name') = 'topic_input')";

/// A tape record with its database-wide append position.
#[derive(Clone, Debug, PartialEq)]
pub struct SequencedEntry {
    /// Global SQLite sequence number, shared by all tapes.
    pub seq: u64,
    /// Tape containing the record.
    pub tape: String,
    /// Record, including its tape-local ID.
    pub entry: TapeEntry,
}

/// Activity on one tape.
#[derive(Debug, Serialize)]
pub struct TapeSummary {
    /// Tape name.
    pub name: String,
    /// Number of entries on the tape.
    pub entries: u64,
    /// Oldest entry time, in Unix milliseconds.
    pub first_at: u64,
    /// Newest entry time, in Unix milliseconds.
    pub last_at: u64,
}

/// A page of original transcript entries.
#[derive(Debug, Serialize)]
pub struct TranscriptPage {
    /// Records in ascending entry ID order.
    pub entries: Vec<TranscriptEntry>,
    /// Whether there are earlier records in the selected scope.
    pub more_before: bool,
    /// Whether there are later records in the selected scope.
    pub more_after: bool,
}

/// The text and metadata of a record in a transcript.
#[derive(Debug, Serialize)]
pub struct TranscriptEntry {
    /// Entry ID within the tape, or the global sequence for a multi-tape query.
    pub id: u64,
    /// Time recorded, in Unix milliseconds.
    pub at: u64,
    /// Record kind: `message`, `anchor`, or `event`.
    pub kind: &'static str,
    /// Speaker for a user, assistant, or tool message.
    pub role: Option<&'static str>,
    /// Tool, event, or anchor name. A batch of tool calls uses the first name.
    pub name: Option<String>,
    /// Message text or compact JSON, limited to 4,000 characters.
    pub text: String,
    /// Whether this record is a failed tool result.
    pub is_error: bool,
}

/// A transcript record that matched a search.
#[derive(Debug, Serialize)]
pub struct TranscriptHit {
    /// Tape containing the record.
    pub tape: String,
    /// Entry ID within the tape, or the global sequence for a multi-tape query.
    pub id: u64,
    /// Time recorded, in Unix milliseconds.
    pub at: u64,
    /// Speaker for a user, assistant, or tool message.
    pub role: Option<&'static str>,
    /// Tool, event, or anchor name, if present.
    pub name: Option<String>,
    /// Excerpt of at most 300 characters near the first match.
    pub text: String,
}

impl SqliteTapeStore {
    /// Read records from the selected tapes in database-wide append order.
    pub async fn entries_for_tapes(
        &self,
        tapes: &[String],
    ) -> Result<Vec<SequencedEntry>, BoxError> {
        if tapes.is_empty() {
            return Ok(Vec::new());
        }
        for tape in tapes {
            validate_name(tape)?;
        }
        let tapes = serde_json::to_string(tapes)?;
        self.with_connection(move |connection| {
            let mut statement = connection.prepare_cached(
                "SELECT id, at, kind, meta, payload, seq, tape FROM entries
                 WHERE tape IN (SELECT value FROM json_each(?1)) ORDER BY seq",
            )?;
            let mut rows = statement.query([tapes])?;
            let mut entries = Vec::new();
            while let Some(row) = rows.next()? {
                entries.push(SequencedEntry {
                    seq: row.get::<_, i64>(5)?.try_into()?,
                    tape: row.get(6)?,
                    entry: decode_entry(row)?,
                });
            }
            Ok(entries)
        })
        .await
    }

    /// List nonempty tapes, newest activity first.
    pub async fn tapes(&self) -> Result<Vec<TapeSummary>, BoxError> {
        self.with_connection(|connection| {
            let mut statement = connection.prepare_cached(
                "SELECT tape, count(*), min(at), max(at) FROM entries
                 GROUP BY tape ORDER BY max(at) DESC, max(seq) DESC",
            )?;
            let mut rows = statement.query([])?;
            collect_tapes(&mut rows)
        })
        .await
    }

    /// List tapes with visible transcript entries, newest activity first.
    ///
    /// Internal legacy frames hidden by [Self::transcript_page_for_tapes] are excluded from each
    /// tape's entry count and timestamps, and tapes containing only hidden frames are omitted.
    pub async fn transcript_tapes(&self) -> Result<Vec<TapeSummary>, BoxError> {
        self.with_connection(|connection| {
            let mut statement = connection.prepare_cached(&format!(
                "SELECT tape, count(*), min(at), max(at) FROM entries
                 WHERE {RECORD_FILTER}
                 GROUP BY tape ORDER BY max(at) DESC, max(seq) DESC"
            ))?;
            let mut rows = statement.query([MOVE_IGNORE_FRAME])?;
            collect_tapes(&mut rows)
        })
        .await
    }

    /// Read up to `limit` entries from `from` inclusive, or the latest page when absent.
    pub async fn transcript_page(
        &self,
        tape: &str,
        from: Option<u64>,
        limit: usize,
    ) -> Result<TranscriptPage, BoxError> {
        validate_name(tape)?;
        let tape = tape.to_owned();
        let from = from.map(i64::try_from).transpose()?;
        let fetch = i64::try_from(limit.saturating_add(1))?;
        self.with_connection(move |connection| {
            // The existence check and the page must see the same snapshot across writers.
            let transaction = connection.transaction()?;
            let mut entries = Vec::new();
            let more_before = if let Some(from) = from {
                let mut statement = transaction.prepare_cached(
                    "SELECT id, at, kind, meta, payload FROM entries
                     WHERE tape = ?1 AND id >= ?2 ORDER BY id LIMIT ?3",
                )?;
                collect(
                    &mut statement.query(params![&tape, from, fetch])?,
                    &mut entries,
                )?;
                transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM entries WHERE tape = ?1 AND id < ?2)",
                    params![&tape, from],
                    |row| row.get(0),
                )?
            } else {
                let mut statement = transaction.prepare_cached(
                    "SELECT id, at, kind, meta, payload FROM entries
                     WHERE tape = ?1 ORDER BY id DESC LIMIT ?2",
                )?;
                collect(&mut statement.query(params![&tape, fetch])?, &mut entries)?;
                entries.len() > limit
            };
            let more_after = from.is_some() && entries.len() > limit;
            entries.truncate(limit);
            if from.is_none() {
                entries.reverse();
            }
            Ok(TranscriptPage {
                entries,
                more_before,
                more_after,
            })
        })
        .await
    }

    /// Read a merged page in ascending global sequence order, with sequence numbers as IDs.
    ///
    /// `before` selects the latest records strictly below its sequence and takes precedence
    /// over `from`. Otherwise `from` selects forward from its sequence inclusive, or the
    /// latest page is returned if neither cursor is present. Internal legacy frames are hidden.
    pub async fn transcript_page_for_tapes(
        &self,
        tapes: &[String],
        from: Option<u64>,
        before: Option<u64>,
        limit: usize,
    ) -> Result<TranscriptPage, BoxError> {
        let tapes = encode_tapes(tapes)?;
        let cursor = before.or(from).map(i64::try_from).transpose()?;
        let forward = before.is_none() && from.is_some();
        let fetch = i64::try_from(limit.saturating_add(1))?;
        self.with_connection(move |connection| {
            let transaction = connection.transaction()?;
            let scope = format!("tape IN (SELECT value FROM json_each(?2)) AND {RECORD_FILTER}");
            let selection = match (cursor, forward) {
                (Some(_), true) => "AND seq >= ?3 ORDER BY seq",
                (Some(_), false) => "AND seq < ?3 ORDER BY seq DESC",
                (None, _) => "ORDER BY seq DESC",
            };
            let mut statement = transaction.prepare_cached(&format!(
                "SELECT id, at, kind, meta, payload, tape, seq FROM entries
                 WHERE {scope} {selection} LIMIT ?4"
            ))?;
            let mut rows = statement.query(params![MOVE_IGNORE_FRAME, tapes, cursor, fetch])?;
            let mut entries = Vec::new();
            while let Some(row) = rows.next()? {
                let mut entry = describe_record(row)?;
                clip(&mut entry.text, 4_000);
                entries.push(entry);
            }
            let extra = entries.len() > limit;
            entries.truncate(limit);
            if !forward {
                entries.reverse();
            }
            let other_side = if cursor.is_some() {
                let range = if forward { "seq < ?3" } else { "seq >= ?3" };
                transaction.query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM entries WHERE {scope} AND {range})"),
                    params![MOVE_IGNORE_FRAME, tapes, cursor],
                    |row| row.get::<_, bool>(0),
                )?
            } else {
                false
            };
            let (more_before, more_after) = if forward {
                (other_side, extra)
            } else {
                (extra, other_side)
            };
            Ok(TranscriptPage {
                entries,
                more_before,
                more_after,
            })
        })
        .await
    }

    /// Search rendered entry text for every whitespace-separated term, ignoring case.
    ///
    /// An empty query matches every entry. Results are newest first, across all tapes
    /// unless `tape` is supplied.
    pub async fn search_transcripts(
        &self,
        query: &str,
        tape: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TranscriptHit>, BoxError> {
        if let Some(tape) = tape {
            validate_name(tape)?;
        }
        let query = query.to_lowercase();
        let tape = tape.map(str::to_owned);
        self.with_connection(move |connection| {
            let terms = query.split_whitespace().collect::<Vec<_>>();
            let mut statement = connection.prepare_cached(if tape.is_some() {
                "SELECT id, at, kind, meta, payload, tape FROM entries
                 WHERE tape = ?1 ORDER BY at DESC, seq DESC"
            } else {
                "SELECT id, at, kind, meta, payload, tape FROM entries
                 ORDER BY at DESC, seq DESC"
            })?;
            let mut rows = match &tape {
                Some(tape) => statement.query([tape])?,
                None => statement.query([])?,
            };
            collect_hits(&mut rows, &terms, limit, |row| {
                Ok(describe(decode_entry(row)?))
            })
        })
        .await
    }

    /// Search the selected tapes, or all tapes when no selection is given.
    ///
    /// Any tape whose name ends in `exclude_suffix` is skipped, along with internal legacy
    /// frames. Matches follow the same text and sort rules as [Self::search_transcripts].
    /// Each hit carries its original tape name and global sequence number as its ID.
    pub async fn search_transcripts_for_tapes(
        &self,
        query: &str,
        tapes: Option<&[String]>,
        exclude_suffix: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TranscriptHit>, BoxError> {
        let tapes = tapes.map(encode_tapes).transpose()?;
        let exclude_suffix = exclude_suffix
            .filter(|suffix| !suffix.is_empty())
            .map(str::to_owned);
        let query = query.to_lowercase();
        self.with_connection(move |connection| {
            let terms = query.split_whitespace().collect::<Vec<_>>();
            let mut statement = connection.prepare_cached(&format!(
                "SELECT id, at, kind, meta, payload, tape, seq FROM entries
                 WHERE (?2 IS NULL OR tape IN (SELECT value FROM json_each(?2)))
                   AND (?3 IS NULL OR substr(tape, -length(?3)) <> ?3)
                   AND {RECORD_FILTER}
                 ORDER BY at DESC, seq DESC"
            ))?;
            let mut rows = statement.query(params![MOVE_IGNORE_FRAME, tapes, exclude_suffix])?;
            collect_hits(&mut rows, &terms, limit, describe_record)
        })
        .await
    }
}

fn collect_tapes(rows: &mut Rows<'_>) -> Result<Vec<TapeSummary>, BoxError> {
    let mut tapes = Vec::new();
    while let Some(row) = rows.next()? {
        tapes.push(TapeSummary {
            name: row.get(0)?,
            entries: row.get::<_, i64>(1)?.try_into()?,
            first_at: row.get::<_, i64>(2)?.try_into()?,
            last_at: row.get::<_, i64>(3)?.try_into()?,
        });
    }
    Ok(tapes)
}

fn encode_tapes(tapes: &[String]) -> Result<String, BoxError> {
    for tape in tapes {
        validate_name(tape)?;
    }
    Ok(serde_json::to_string(tapes)?)
}

fn collect_hits(
    rows: &mut Rows<'_>,
    terms: &[&str],
    limit: usize,
    describe: impl Fn(&Row<'_>) -> Result<TranscriptEntry, BoxError>,
) -> Result<Vec<TranscriptHit>, BoxError> {
    let mut hits = Vec::new();
    while hits.len() < limit
        && let Some(row) = rows.next()?
    {
        let entry = describe(row)?;
        if let Some(text) = excerpt(&entry.text, terms) {
            hits.push(TranscriptHit {
                tape: row.get(5)?,
                id: entry.id,
                at: entry.at,
                role: entry.role,
                name: entry.name,
                text,
            });
        }
    }
    Ok(hits)
}

fn describe_record(row: &Row<'_>) -> Result<TranscriptEntry, BoxError> {
    let mut saved = decode_entry(row)?;
    if let EntryKind::Event { name, data } = &mut saved.kind
        && name == "desktop_reply"
        && let Some(text) = data.as_str()
        && let Cow::Owned(updated) = conversation_reply_text(text)
    {
        *data = updated.into();
    }
    let mut entry = describe(saved);
    entry.id = row.get::<_, i64>(6)?.try_into()?;
    if entry.kind == "anchor" && entry.name.as_deref() == Some("topic") {
        entry.name = Some("context".into());
        entry.text.clear();
    }
    Ok(entry)
}

fn collect(
    rows: &mut rusqlite::Rows<'_>,
    entries: &mut Vec<TranscriptEntry>,
) -> Result<(), BoxError> {
    while let Some(row) = rows.next()? {
        let mut entry = describe(decode_entry(row)?);
        clip(&mut entry.text, 4_000);
        entries.push(entry);
    }
    Ok(())
}

fn describe(entry: TapeEntry) -> TranscriptEntry {
    let (kind, role, name, text, is_error) = match entry.kind {
        EntryKind::Message(message) => {
            let (role, name, text, is_error) = match message {
                Message::System(text) => (None, None, text, false),
                Message::User(text) => (Some("user"), None, text, false),
                Message::Assistant(message) => {
                    let mut text = message.content;
                    let name = message.tool_calls.first().map(|call| call.name.clone());
                    if name.is_some() {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(
                            &serde_json::to_string(&message.tool_calls)
                                .expect("tool calls serialize"),
                        );
                    }
                    (Some("assistant"), name, text, false)
                }
                Message::Tool(result) => (
                    Some("tool"),
                    Some(result.name),
                    result.content,
                    result.is_error,
                ),
            };
            ("message", role, name, text, is_error)
        }
        EntryKind::Anchor { name, state } => ("anchor", None, Some(name), state.to_string(), false),
        EntryKind::Event { name, data } => ("event", None, Some(name), data.to_string(), false),
    };
    TranscriptEntry {
        id: entry.id,
        at: entry.at,
        kind,
        role,
        name,
        text,
        is_error,
    }
}

fn excerpt(text: &str, terms: &[&str]) -> Option<String> {
    let start = if terms.is_empty() {
        0
    } else {
        let lower = text.to_lowercase();
        let first = terms.iter().try_fold(lower.len(), |first, term| {
            Some(first.min(lower.find(term)?))
        })?;
        let mut before = lower[..first].chars().count();
        // A lowercase character can expand into several characters.
        let mut original = 0_usize;
        for ch in text.chars() {
            let Some(remaining) = before.checked_sub(ch.to_lowercase().count()) else {
                break;
            };
            before = remaining;
            original += 1;
        }
        original.saturating_sub(80)
    };
    let mut excerpt = if start > 0 {
        let (byte, _) = text.char_indices().nth(start)?;
        format!("…{}", &text[byte..])
    } else {
        text.to_owned()
    };
    clip(&mut excerpt, 300);
    Some(excerpt)
}

fn clip(text: &mut String, limit: usize) {
    if let Some((end, _)) = text.char_indices().nth(limit)
        && let Some((last, _)) = text[..end].char_indices().next_back()
    {
        text.truncate(last);
        text.push('…');
    }
}
