use std::{
    io::{self, BufRead, Write},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use cortana_core::BoxError;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard, mpsc, oneshot};

use crate::app::Conversation;

#[derive(Clone, Default)]
pub(super) struct Terminal(Arc<Inner>);

#[derive(Default)]
struct Inner {
    prompts: AsyncMutex<()>,
    input: Mutex<Input>,
}

#[derive(Default)]
struct Input {
    waiting: Option<oneshot::Sender<String>>,
    closed: bool,
}

struct Waiting<'a> {
    input: &'a Mutex<Input>,
    _prompt: MutexGuard<'a, ()>,
    reply: oneshot::Receiver<String>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.input.lock().unwrap().waiting.take();
    }
}

impl Terminal {
    /// Start routing stdin to waiting prompts and the chat queue.
    pub(super) fn read_stdin(&self) -> io::Result<TerminalChat> {
        let (chat, lines) = mpsc::unbounded_channel();
        let terminal = self.clone();
        // A blocked terminal read must not hold up runtime shutdown on Ctrl-C.
        std::thread::Builder::new()
            .name("cortana-stdin".into())
            .spawn(move || {
                for line in io::stdin().lock().lines() {
                    match line {
                        Ok(line) => {
                            if let Some(line) = terminal.route(line)
                                && chat.send(Ok(line)).is_err()
                            {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ = chat.send(Err(error));
                            break;
                        }
                    }
                }
                terminal.close_input();
            })?;
        Ok(TerminalChat::new(lines))
    }

    pub(super) async fn ask(&self, text: &str) -> Result<String, BoxError> {
        let mut waiting = self.wait_for_line().await?;
        {
            let mut stdout = io::stdout().lock();
            write!(stdout, "\n{text}\n> ")?;
            stdout.flush()?;
        }
        Ok((&mut waiting.reply)
            .await
            .map_err(|_| "Terminal input closed while waiting for an answer")?)
    }

    async fn wait_for_line(&self) -> Result<Waiting<'_>, BoxError> {
        let prompt = self.0.prompts.lock().await;
        let mut input = self.0.input.lock().unwrap();
        if input.closed {
            return Err("Terminal input is closed".into());
        }
        let (waiting, reply) = oneshot::channel();
        input.waiting = Some(waiting);
        Ok(Waiting {
            input: &self.0.input,
            _prompt: prompt,
            reply,
        })
    }

    fn route(&self, line: String) -> Option<String> {
        match self.0.input.lock().unwrap().waiting.take() {
            Some(waiting) => waiting.send(line).err(),
            None => Some(line),
        }
    }

    fn close_input(&self) {
        let mut input = self.0.input.lock().unwrap();
        input.closed = true;
        input.waiting.take();
    }
}

/// Access to the terminal chat's queued input and output.
pub(super) struct TerminalChat(AsyncMutex<ChatLines>);

struct ChatLines {
    receiver: mpsc::UnboundedReceiver<io::Result<String>>,
    // Keep a line here when the handler declines to consume it.
    head: Option<io::Result<String>>,
}

impl TerminalChat {
    fn new(receiver: mpsc::UnboundedReceiver<io::Result<String>>) -> Self {
        Self(AsyncMutex::new(ChatLines {
            receiver,
            head: None,
        }))
    }

    /// Wait for the next line or input error in arrival order.
    pub(super) async fn recv(&self) -> Option<io::Result<String>> {
        let mut lines = self.0.lock().await;
        match lines.head.take() {
            Some(line) => Some(line),
            None => lines.receiver.recv().await,
        }
    }
}

#[async_trait]
impl Conversation for TerminalChat {
    fn next_if(&self, accept: &dyn Fn(&str) -> bool) -> Option<String> {
        // The chat loop waits in recv only between responses.
        let mut lines = self.0.try_lock().ok()?;
        loop {
            let line = lines
                .head
                .take()
                .or_else(|| lines.receiver.try_recv().ok())?;
            match line {
                Ok(text) if text.trim().is_empty() => continue,
                Ok(text) if accept(&text) => return Some(text),
                line => {
                    lines.head = Some(line);
                    return None;
                }
            }
        }
    }

    async fn send(&self, text: &str) -> Result<(), BoxError> {
        print_message(text)
    }
}

/// Print a message that is delivered outside the regular response stream.
pub(super) fn print_message(text: &str) -> Result<(), BoxError> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "\n{text}\n")?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn answers_go_to_the_waiting_prompt_before_chat() {
        let terminal = Terminal::default();
        assert_eq!(terminal.route("chat".into()).as_deref(), Some("chat"));
        let mut waiting = terminal.wait_for_line().await.unwrap();
        assert!(terminal.route("1, 3".into()).is_none());
        assert_eq!((&mut waiting.reply).await.unwrap(), "1, 3");
        assert_eq!(
            terminal.route("chat again".into()).as_deref(),
            Some("chat again")
        );
    }

    #[tokio::test]
    async fn cancellation_releases_the_prompt_and_eof_wakes_its_waiter() {
        let terminal = Terminal::default();
        let first = terminal.wait_for_line().await.unwrap();
        let second = terminal.wait_for_line();
        tokio::pin!(second);
        tokio::select! {
            biased;
            _ = &mut second => panic!("another prompt was displayed first"),
            _ = std::future::ready(()) => (),
        }
        drop(first);
        let mut second = second.await.unwrap();
        terminal.close_input();
        assert!((&mut second.reply).await.is_err());
        drop(second);
        assert!(terminal.wait_for_line().await.is_err());
    }

    #[tokio::test]
    async fn chat_queue_preserves_declined_lines_and_read_errors() {
        let (send, receive) = mpsc::unbounded_channel();
        let chat = TerminalChat::new(receive);
        for text in ["first", "  ", "second", "/dream", "later"] {
            send.send(Ok(text.into())).unwrap();
        }
        send.send(Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid input",
        )))
        .unwrap();
        drop(send);

        let accept = |text: &str| text != "/dream";
        assert_eq!(chat.next_if(&accept).as_deref(), Some("first"));
        assert_eq!(chat.next_if(&accept).as_deref(), Some("second"));
        assert!(chat.next_if(&accept).is_none());
        assert!(chat.next_if(&accept).is_none());
        assert_eq!(chat.recv().await.unwrap().unwrap(), "/dream");
        assert_eq!(chat.recv().await.unwrap().unwrap(), "later");
        assert!(chat.next_if(&accept).is_none());
        assert_eq!(
            chat.recv().await.unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(chat.recv().await.is_none());
    }
}
