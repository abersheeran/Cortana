use std::{
    collections::VecDeque,
    io,
    sync::{Arc, Mutex},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    task::JoinHandle,
    time::{self, Instant},
};

pub(crate) const PIPE_OPEN: &str = "a process kept the output open";

pub(crate) struct Reader {
    capture: Arc<Mutex<Capture>>,
    task: JoinHandle<io::Result<()>>,
    finished_bytes: Option<u64>,
}

impl Reader {
    pub(crate) fn new(pipe: impl AsyncRead + Unpin + Send + 'static, limit: usize) -> Self {
        let capture = Arc::new(Mutex::new(Capture::new(limit)));
        let task = tokio::spawn(read(pipe, capture.clone()));
        Self {
            capture,
            task,
            finished_bytes: None,
        }
    }

    /// Waits for EOF until `deadline` and returns the captured output and any warning.
    pub(crate) async fn finish(&mut self, deadline: Instant) -> (String, Option<&'static str>) {
        let warning = match time::timeout_at(deadline, &mut self.task).await {
            Ok(Ok(Ok(()))) => None,
            Ok(_) => Some("could not read the output"),
            Err(_) => {
                self.task.abort();
                Some(PIPE_OPEN)
            }
        };
        let mut capture = self.capture.lock().unwrap();
        self.finished_bytes = Some(capture.total);
        (capture.render(), warning)
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.finished_bytes
            .unwrap_or_else(|| self.capture.lock().unwrap().total)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read(mut pipe: impl AsyncRead + Unpin, capture: Arc<Mutex<Capture>>) -> io::Result<()> {
    let mut chunk = [0; 8192];
    loop {
        let read = pipe.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        capture.lock().unwrap().push(&chunk[..read]);
    }
}

pub(crate) struct Capture {
    limit: usize,
    total: u64,
    head: Vec<u8>,
    tail: VecDeque<u8>,
}

impl Capture {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            total: 0,
            head: Vec::with_capacity(limit),
            tail: VecDeque::with_capacity(limit),
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        let (head, rest) = bytes.split_at(bytes.len().min(self.limit - self.head.len()));
        self.head.extend_from_slice(head);
        let tail = &rest[rest.len().saturating_sub(self.limit)..];
        let discard = (self.tail.len() + tail.len()).saturating_sub(self.limit);
        self.tail.drain(..discard);
        self.tail.extend(tail.iter().copied());
    }

    pub(crate) fn render(&mut self) -> String {
        let tail = self.tail.make_contiguous();
        if self.head.contains(&0) || tail.contains(&0) {
            return format!("[binary output, {} bytes]", self.total);
        }
        if self.total == (self.head.len() + tail.len()) as u64 {
            // A character can straddle the boundary even when every byte was retained.
            return String::from_utf8_lossy(&[self.head.as_slice(), tail].concat()).into_owned();
        }
        let head = trim_incomplete_suffix(&self.head);
        let skip = tail
            .iter()
            .take(3)
            .take_while(|&&byte| continuation(byte))
            .count();
        let tail = &tail[skip..];
        let omitted = self.total - (head.len() + tail.len()) as u64;
        format!(
            "{}\n[… {omitted} bytes omitted …]\n{}",
            String::from_utf8_lossy(head),
            String::from_utf8_lossy(tail),
        )
    }
}

fn continuation(byte: u8) -> bool {
    byte & 0b1100_0000 == 0b1000_0000
}

fn trim_incomplete_suffix(bytes: &[u8]) -> &[u8] {
    let Some(offset) = bytes
        .iter()
        .rev()
        .take(3)
        .position(|&byte| !continuation(byte))
    else {
        return bytes;
    };
    let start = bytes.len() - offset - 1;
    if std::str::from_utf8(&bytes[start..]).is_err_and(|error| error.error_len().is_none()) {
        &bytes[..start]
    } else {
        bytes
    }
}
