use std::{
    io::{self, BufRead, Write},
    sync::{Arc, Mutex},
};

use cortana_core::BoxError;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard, mpsc, oneshot};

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
    pub(super) fn read_stdin(&self) -> io::Result<mpsc::UnboundedReceiver<io::Result<String>>> {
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
        Ok(lines)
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
}
