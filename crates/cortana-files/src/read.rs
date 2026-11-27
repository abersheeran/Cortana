use std::{
    fmt::Write as _,
    fs,
    io::{self, BufRead, BufReader, Read, Seek},
    path::Path,
};

use cortana_core::ToolError;

use crate::{FilesConfig, MAX_DIR_ENTRIES, MAX_TEXT_LINES, Output, disk, images, paths};

const PROBE: usize = 8 * 1024;
const MAX_CHARS: usize = 50_000;

pub(super) fn read(
    config: &FilesConfig,
    display: &Path,
    path: &Path,
    offset: usize,
    limit: Option<usize>,
) -> Result<Output, ToolError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        return directory(
            display,
            path,
            offset,
            limit.unwrap_or(MAX_DIR_ENTRIES).min(MAX_DIR_ENTRIES),
        );
    }

    let (mut file, metadata) = disk::open_regular(path)?;
    let bytes = metadata.len();
    let mut probe = Vec::with_capacity(PROBE);
    (&mut file).take(PROBE as u64).read_to_end(&mut probe)?;
    if let Some(format) = images::Format::detect(&probe) {
        return images::read_file(config, display, file, bytes, format);
    }
    if probe.contains(&0)
        || std::str::from_utf8(&probe).is_err_and(|error| {
            error.error_len().is_some() || probe.len() < PROBE || bytes <= PROBE as u64
        })
    {
        return Ok(Output::new(
            display,
            format!("Binary file ({bytes} bytes). Only UTF-8 text files and PNG, JPEG, WebP, GIF images can be viewed directly."),
            "binary",
        ).stat("bytes", bytes));
    }

    file.rewind()?;
    let mut reader = BufReader::with_capacity(PROBE, file);
    let limit = limit.unwrap_or(MAX_TEXT_LINES).min(MAX_TEXT_LINES);
    let (page, lines) = text_page(&mut reader, offset, limit)?;
    Ok(Output::new(display, page, "text")
        .stat("bytes", bytes)
        .stat("lines", lines))
}

fn text_page(
    reader: &mut impl BufRead,
    offset: usize,
    limit: usize,
) -> Result<(String, usize), ToolError> {
    skip_lines(reader, offset - 1)?;
    if reader.fill_buf()?.is_empty() {
        return if offset == 1 {
            Ok(("Lines: (empty file)".into(), 0))
        } else {
            Err(format!("Line {offset} is past the end of the file.").into())
        };
    }

    let mut budget = MAX_CHARS;
    let mut scratch = Vec::with_capacity(PROBE + 3);
    let mut text = String::new();
    let mut lines = 0;
    let mut continuation = None;
    while lines < limit {
        let number = offset + lines;
        let Some(line) = read_line(reader, &mut scratch, budget, number)? else {
            break;
        };
        if line.clipped && lines > 0 {
            continuation = Some(number);
            break;
        }
        let _ = writeln!(text, "{number}\t{}", line.text);
        lines += 1;
        budget -= line.chars;
        if line.clipped {
            let _ = writeln!(
                text,
                "[Line {number} exceeded {MAX_CHARS} characters and was clipped.]"
            );
        }
        if budget == 0 {
            break;
        }
    }
    if continuation.is_none() && !reader.fill_buf()?.is_empty() {
        continuation = Some(offset + lines);
    }
    let mut page = format!(
        "Lines: {offset}-{}\n{}",
        offset + lines - 1,
        text.trim_end_matches('\n')
    );
    if let Some(next) = continuation {
        let _ = write!(page, "\n[Continue with offset={next}.]");
    }
    Ok((page, lines))
}

fn skip_lines(reader: &mut impl BufRead, mut remaining: usize) -> io::Result<()> {
    while remaining > 0 {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let end = chunk.iter().position(|byte| {
            if *byte == b'\n' {
                remaining -= 1;
            }
            remaining == 0
        });
        let consumed = end.map_or(chunk.len(), |index| index + 1);
        reader.consume(consumed);
    }
    Ok(())
}

struct Line {
    text: String,
    chars: usize,
    clipped: bool,
}

fn read_line(
    reader: &mut impl BufRead,
    scratch: &mut Vec<u8>,
    budget: usize,
    number: usize,
) -> Result<Option<Line>, ToolError> {
    let mut text = String::new();
    // Keep one extra scalar until the LF tells us whether a final CR counts as text.
    let mut remaining = budget + 1;
    let mut clipped = false;
    let mut seen = false;
    loop {
        let read = (&mut *reader)
            .take(PROBE as u64)
            .read_until(b'\n', scratch)?;
        if read == 0 && !seen {
            return Ok(None);
        }
        seen = true;
        let newline = scratch.last() == Some(&b'\n');
        if newline {
            scratch.pop();
        }
        if scratch.contains(&0) {
            return Err(format!("Line {number} contains a NUL byte. Expected UTF-8 text.").into());
        }
        let chunk = match std::str::from_utf8(scratch) {
            Ok(chunk) => chunk,
            Err(error) if error.error_len().is_none() && !newline && read > 0 => {
                // Save up to three bytes of an incomplete scalar for the next chunk.
                std::str::from_utf8(&scratch[..error.valid_up_to()])
                    .expect("validated UTF-8 prefix")
            }
            Err(_) => return Err(format!("Line {number} contains invalid UTF-8.").into()),
        };
        if !clipped {
            if let Some((end, _)) = chunk.char_indices().nth(remaining) {
                text.push_str(&chunk[..end]);
                remaining = 0;
                clipped = true;
            } else {
                text.push_str(chunk);
                remaining -= chunk.chars().count();
            }
        }
        let used = chunk.len();
        scratch.drain(..used);
        if newline || read == 0 {
            if newline && !clipped && text.ends_with('\r') {
                text.pop();
                remaining += 1;
            }
            break;
        }
    }
    let mut chars = budget + 1 - remaining;
    if chars > budget {
        text.pop();
        chars -= 1;
        clipped = true;
    }
    Ok(Some(Line {
        text,
        chars,
        clipped,
    }))
}

fn directory(
    display: &Path,
    path: &Path,
    offset: usize,
    limit: usize,
) -> Result<Output, ToolError> {
    let mut entries = fs::read_dir(path)?
        .map(|entry| entry.map(|entry| (entry.file_name(), entry)))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    if entries.is_empty() && offset == 1 {
        return Ok(
            Output::new(display, "Entries: (empty directory)", "directory").stat("lines", 0),
        );
    }
    if offset > entries.len() {
        return Err(format!("Entry {offset} is past the end of the directory.").into());
    }
    let end = (offset - 1).saturating_add(limit).min(entries.len());
    let mut page = format!("Entries: {offset}-{end} of {}", entries.len());
    for (index, (name, entry)) in entries[offset - 1..end].iter().enumerate() {
        let name = paths::shown(Path::new(name));
        let _ = write!(page, "\n{}\t{name}", offset + index);
        if let Ok(file_type) = entry.file_type() {
            if file_type.is_dir() {
                page.push('/');
            } else if file_type.is_symlink() {
                page.push_str(" (symlink)");
            } else if file_type.is_file()
                && let Ok(metadata) = entry.metadata()
            {
                let _ = write!(page, " ({} bytes)", metadata.len());
            }
        }
    }
    if end < entries.len() {
        let _ = write!(page, "\n[Continue with offset={}.]", end + 1);
    }
    Ok(Output::new(display, page, "directory").stat("lines", end - offset + 1))
}
