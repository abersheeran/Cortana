use std::{
    fs::File,
    io::{self, Read as _},
    os::{
        fd::AsFd,
        unix::{fs::FileTypeExt, net},
    },
    pin::Pin,
};

use cortana_core::BoxError;
use serde_json::json;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::{UnixStream, unix::pipe},
    runtime::Handle,
    signal::unix::{Signal, SignalKind, signal},
};

type Reader = BufReader<Pin<Box<dyn AsyncRead + Send>>>;
type Writer = Pin<Box<dyn AsyncWrite + Send>>;

pub(crate) struct Stdout {
    pub writer: Writer,
    pub ready: bool,
}

impl Stdout {
    pub(crate) fn open() -> Self {
        Self {
            writer: stdout_pipe().unwrap_or_else(|_| Box::pin(tokio::io::stdout())),
            ready: false,
        }
    }

    pub(crate) async fn fatal(&mut self, error: &str) {
        let _ =
            super::write_line(&mut self.writer, &json!({"event": "fatal", "error": error})).await;
    }
}

fn stdout_pipe() -> io::Result<Writer> {
    let file = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let kind = file.metadata()?.file_type();
    if kind.is_socket() {
        Ok(Box::pin(socket(file)?))
    } else {
        Ok(Box::pin(pipe::Sender::from_file(file)?))
    }
}

pub(crate) struct Stdin {
    reader: Reader,
    signals: Signals,
}

impl Stdin {
    pub(crate) fn open() -> io::Result<Self> {
        let signals = Signals {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        };
        let file = File::from(io::stdin().as_fd().try_clone_to_owned()?);
        let kind = file.metadata()?.file_type();
        let reader: Pin<Box<dyn AsyncRead + Send>> = if kind.is_socket() {
            Box::pin(socket(file)?)
        } else if kind.is_fifo() {
            Box::pin(pipe::Receiver::from_file(file)?)
        } else {
            // A terminal or special file may not register with the async I/O driver.
            // A blocked read on this thread doesn't keep the runtime alive on shutdown.
            Box::pin(blocking_input(file)?)
        };
        Ok(Self {
            reader: BufReader::new(reader),
            signals,
        })
    }

    pub(crate) async fn during_startup<T>(
        &mut self,
        work: impl Future<Output = Result<T, BoxError>>,
    ) -> Result<Option<T>, BoxError> {
        tokio::select! {
            biased;
            () = self.signals.wait() => Ok(None),
            result = async {
                if self.reader.fill_buf().await?.is_empty() {
                    Ok(None)
                } else {
                    // Keep any request bytes for the protocol reader once it is ready.
                    std::future::pending().await
                }
            } => result,
            result = work => result.map(Some),
        }
    }

    pub(crate) fn into_parts(self) -> (impl AsyncBufRead + Send + Unpin, impl Future<Output = ()>) {
        let Self {
            reader,
            mut signals,
        } = self;
        (reader, async move { signals.wait().await })
    }
}

struct Signals {
    interrupt: Signal,
    terminate: Signal,
}

impl Signals {
    async fn wait(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => (),
            _ = self.terminate.recv() => (),
        }
    }
}

fn socket(file: File) -> io::Result<UnixStream> {
    // Node's child_process pipes on Unix are socket pairs.
    let stream = net::UnixStream::from(std::os::fd::OwnedFd::from(file));
    stream.set_nonblocking(true)?;
    UnixStream::from_std(stream)
}

fn blocking_input(mut file: File) -> io::Result<tokio::io::DuplexStream> {
    let (reader, mut writer) = tokio::io::duplex(8192);
    let handle = Handle::current();
    std::thread::Builder::new()
        .name("cortana-desktop-stdin".into())
        .spawn(move || {
            let mut bytes = [0; 8192];
            loop {
                match file.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(n) => {
                        if handle.block_on(writer.write_all(&bytes[..n])).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        tracing::warn!(%error, "Could not read desktop input");
                        break;
                    }
                }
            }
        })?;
    Ok(reader)
}
