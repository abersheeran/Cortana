use std::borrow::Cow;

use cortana_core::{BoxError, EntryKind, Message, TapeEntry};
use rusqlite::{OptionalExtension, Row, Rows, params};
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

/// A bounded window of sequenced records with trailing lookahead entries for step pairing.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordWindow {
    /// Records in ascending global sequence order.
    pub entries: Vec<SequencedEntry>,
    /// Records immediately following `entries` in the selected tapes, in ascending sequence order.
    pub lookahead: Vec<SequencedEntry>,
    /// Whether there are earlier records in the selected scope.
    pub more_before: bool,
    /// Whether there are later records after `entries` in the selected scope.
    pub more_after: bool,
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
    /// Matched segment kind (`user`, `reply`, `tool_call`, `tool_result`, `anchor`, or `event`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<&'static str>,
    /// Tool call identifier when a specific tool call or tool result matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// Whether the matched tool result failed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

impl SqliteTapeStore {
    /// Resolve a tape-local entry to its stable database-wide sequence.
    pub async fn entry_sequence(&self, tape: &str, id: u64) -> Result<Option<u64>, BoxError> {
        validate_name(tape)?;
        let tape = tape.to_owned();
        let id = i64::try_from(id)?;
        self.with_connection(move |connection| {
            Ok(connection
                .query_row(
                    "SELECT seq FROM entries WHERE tape = ?1 AND id = ?2",
                    params![tape, id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .map(u64::try_from)
                .transpose()?)
        })
        .await
    }

    /// Return the tape holding a global sequence, without reading its payload.
    pub async fn tape_for_sequence(&self, seq: u64) -> Result<Option<String>, BoxError> {
        let seq = i64::try_from(seq)?;
        self.with_connection(move |connection| {
            Ok(connection
                .query_row("SELECT tape FROM entries WHERE seq = ?1", [seq], |row| {
                    row.get(0)
                })
                .optional()?)
        })
        .await
    }

    /// Find the last matching record on a tape without loading its full history.
    /// The predicate runs on the connection's blocking worker, newest entry first.
    pub async fn latest_sequence(
        &self,
        tape: &str,
        matches: impl Fn(&TapeEntry) -> bool + Send + 'static,
    ) -> Result<Option<u64>, BoxError> {
        validate_name(tape)?;
        let tape = tape.to_owned();
        self.with_connection(move |connection| {
            let mut statement = connection.prepare_cached(
                "SELECT id, at, kind, meta, payload, seq FROM entries WHERE tape = ?1 ORDER BY id DESC",
            )?;
            let mut rows = statement.query([tape])?;
            while let Some(row) = rows.next()? {
                if matches(&decode_entry(row)?) {
                    return Ok(Some(row.get::<_, i64>(5)?.try_into()?));
                }
            }
            Ok(None)
        }).await
    }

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

    /// Read a bounded window of sequenced records across `tapes`, plus trailing lookahead entries.
    ///
    /// Cursor precedence is `before` (strictly earlier), then `from` (inclusive forward), then
    /// `around` (contextual window centered near the target sequence), otherwise the latest page.
    pub async fn record_window_for_tapes(
        &self,
        tapes: &[String],
        from: Option<u64>,
        before: Option<u64>,
        around: Option<u64>,
        limit: usize,
        lookahead: usize,
    ) -> Result<RecordWindow, BoxError> {
        let tapes = encode_tapes(tapes)?;
        let before = before.map(i64::try_from).transpose()?;
        let from = from.map(i64::try_from).transpose()?;
        let around = around.map(i64::try_from).transpose()?;
        self.with_connection(move |connection| {
            let transaction = connection.transaction()?;
            let scope = format!("tape IN (SELECT value FROM json_each(?2)) AND {RECORD_FILTER}");
            if before.is_none()
                && from.is_none()
                && let Some(center) = around
            {
                let before_fetch = i64::try_from(limit.saturating_add(1))?;
                let after_fetch = i64::try_from(limit.saturating_add(1).saturating_add(lookahead))?;
                let avail_before = {
                    let mut statement = transaction.prepare_cached(&format!(
                        "SELECT id, at, kind, meta, payload, tape, seq FROM entries
                         WHERE {scope} AND seq < ?3 ORDER BY seq DESC LIMIT ?4"
                    ))?;
                    let mut rows = statement.query(params![
                        MOVE_IGNORE_FRAME,
                        &tapes,
                        center,
                        before_fetch
                    ])?;
                    collect_sequenced(&mut rows)?
                };
                let avail_after = {
                    let mut statement = transaction.prepare_cached(&format!(
                        "SELECT id, at, kind, meta, payload, tape, seq FROM entries
                         WHERE {scope} AND seq >= ?3 ORDER BY seq LIMIT ?4"
                    ))?;
                    let mut rows =
                        statement.query(params![MOVE_IGNORE_FRAME, &tapes, center, after_fetch])?;
                    collect_sequenced(&mut rows)?
                };
                let before_cap = limit / 3;
                let mut take_before = before_cap.min(avail_before.len());
                let take_after = (limit - take_before).min(avail_after.len());
                if take_before + take_after < limit {
                    take_before = (limit - take_after).min(avail_before.len());
                }
                let more_before = avail_before.len() > take_before;
                let more_after = avail_after.len() > take_after;
                let mut entries = Vec::with_capacity(take_before + take_after);
                entries.extend(avail_before.into_iter().take(take_before).rev());
                let mut after_iter = avail_after.into_iter();
                entries.extend(after_iter.by_ref().take(take_after));
                let lookahead_entries: Vec<_> = after_iter.take(lookahead).collect();
                return Ok(RecordWindow {
                    entries,
                    lookahead: lookahead_entries,
                    more_before,
                    more_after,
                });
            }

            let cursor = before.or(from);
            let forward = before.is_none() && from.is_some();
            let fetch = i64::try_from(limit.saturating_add(1))?;
            let selection = match (cursor, forward) {
                (Some(_), true) => "AND seq >= ?3 ORDER BY seq",
                (Some(_), false) => "AND seq < ?3 ORDER BY seq DESC",
                (None, _) => "ORDER BY seq DESC",
            };
            let mut entries = {
                let mut statement = transaction.prepare_cached(&format!(
                    "SELECT id, at, kind, meta, payload, tape, seq FROM entries
                     WHERE {scope} {selection} LIMIT ?4"
                ))?;
                let mut rows =
                    statement.query(params![MOVE_IGNORE_FRAME, &tapes, cursor, fetch])?;
                collect_sequenced(&mut rows)?
            };
            let extra = entries.len() > limit;
            entries.truncate(limit);
            if !forward {
                entries.reverse();
            }
            let other_side = if cursor.is_some() {
                let range = if forward { "seq < ?3" } else { "seq >= ?3" };
                transaction.query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM entries WHERE {scope} AND {range})"),
                    params![MOVE_IGNORE_FRAME, &tapes, cursor],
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
            let lookahead_entries = if let Some(last) = entries.last()
                && lookahead > 0
            {
                let last_seq = i64::try_from(last.seq)?;
                let lookahead_fetch = i64::try_from(lookahead)?;
                let mut statement = transaction.prepare_cached(&format!(
                    "SELECT id, at, kind, meta, payload, tape, seq FROM entries
                     WHERE {scope} AND seq > ?3 ORDER BY seq LIMIT ?4"
                ))?;
                let mut rows = statement.query(params![
                    MOVE_IGNORE_FRAME,
                    &tapes,
                    last_seq,
                    lookahead_fetch
                ])?;
                collect_sequenced(&mut rows)?
            } else {
                Vec::new()
            };
            Ok(RecordWindow {
                entries,
                lookahead: lookahead_entries,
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
                Ok(Some(describe(decode_entry(row)?)))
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
            collect_hits(&mut rows, &terms, limit, |row| {
                Ok(Some(describe_record(row)?))
            })
        })
        .await
    }

    /// Search visible records across tapes using a caller-supplied hit extractor.
    pub async fn search_records_for_tapes<F>(
        &self,
        query: &str,
        tapes: Option<&[String]>,
        exclude_suffix: Option<&str>,
        limit: usize,
        render: F,
    ) -> Result<Vec<TranscriptHit>, BoxError>
    where
        F: Fn(SequencedEntry, &[&str]) -> Vec<TranscriptHit> + Send + 'static,
    {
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
            let mut hits = Vec::new();
            while hits.len() < limit
                && let Some(row) = rows.next()?
            {
                if !raw_row_may_match(row, &terms)? {
                    continue;
                }
                let sequenced = SequencedEntry {
                    seq: row.get::<_, i64>(6)?.try_into()?,
                    tape: row.get(5)?,
                    entry: decode_entry(row)?,
                };
                for hit in render(sequenced, &terms) {
                    hits.push(hit);
                    if hits.len() >= limit {
                        break;
                    }
                }
            }
            Ok(hits)
        })
        .await
    }
}

fn collect_sequenced(rows: &mut Rows<'_>) -> Result<Vec<SequencedEntry>, BoxError> {
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        entries.push(SequencedEntry {
            seq: row.get::<_, i64>(6)?.try_into()?,
            tape: row.get(5)?,
            entry: decode_entry(row)?,
        });
    }
    Ok(entries)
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
    describe: impl Fn(&Row<'_>) -> Result<Option<TranscriptEntry>, BoxError>,
) -> Result<Vec<TranscriptHit>, BoxError> {
    let mut hits = Vec::new();
    while hits.len() < limit
        && let Some(row) = rows.next()?
    {
        if !raw_row_may_match(row, terms)? {
            continue;
        }
        let Some(entry) = describe(row)? else {
            continue;
        };
        if let Some(text) = excerpt(&entry.text, terms) {
            hits.push(TranscriptHit {
                tape: row.get(5)?,
                id: entry.id,
                at: entry.at,
                role: entry.role,
                name: entry.name,
                text,
                section: None,
                call_id: None,
                is_error: false,
            });
        }
    }
    Ok(hits)
}

fn raw_row_may_match(row: &Row<'_>, terms: &[&str]) -> Result<bool, BoxError> {
    if terms.is_empty() || terms.iter().any(|term| term.contains(['"', '\\', '/'])) {
        return Ok(true);
    }
    if let Some(meta) = row.get_ref(3)?.as_str_or_null()?
        && (meta.contains("approval") || meta.contains("resume") || meta.contains("display_text"))
    {
        return Ok(true);
    }
    let payload = row.get_ref(4)?.as_str()?;
    if payload.contains("\\u") || payload.contains("本话题已挂载：") {
        return Ok(true);
    }
    if payload.is_ascii() {
        return Ok(terms.iter().all(|term| {
            term.is_ascii()
                && payload
                    .as_bytes()
                    .windows(term.len())
                    .any(|window| window.eq_ignore_ascii_case(term.as_bytes()))
        }));
    }
    if terms.iter().all(|term| {
        term.chars()
            .all(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
    }) {
        return Ok(terms.iter().all(|term| payload.contains(term)));
    }
    let lower = payload.to_lowercase();
    Ok(terms.iter().all(|term| lower.contains(term)))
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
