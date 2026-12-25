use std::collections::BTreeMap;

use cortana_channel_telegram::{Button, Prompt, Reply};
use cortana_core::BoxError;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::Desktop;
use crate::prompt_surface::{PromptContext, PromptSource};

#[derive(Default)]
pub(super) struct Prompts {
    next: u64,
    open: BTreeMap<u64, OpenPrompt>,
}

struct OpenPrompt {
    prompt: Prompt,
    hint: String,
    source: Option<PromptSource>,
    replies: mpsc::UnboundedSender<Reply>,
}

impl OpenPrompt {
    fn frame(&self, id: u64) -> Value {
        json!({
            "event": "prompt", "prompt_id": format!("p-{id}"),
            "html": self.prompt.html, "buttons": buttons(&self.prompt.buttons), "hint": self.hint,
            "source": self.source,
        })
    }
}

pub(crate) struct DesktopPrompt {
    desktop: Desktop,
    id: u64,
    replies: mpsc::UnboundedReceiver<Reply>,
}

impl Desktop {
    pub(crate) fn ask(
        &self,
        prompt: &Prompt,
        hint: &str,
        context: &PromptContext,
    ) -> Result<DesktopPrompt, BoxError> {
        let (sender, replies) = mpsc::unbounded_channel();
        let mut prompts = self.prompts.lock().unwrap();
        prompts.next += 1;
        let id = prompts.next;
        let open = OpenPrompt {
            prompt: Prompt {
                html: prompt.html.clone(),
                buttons: prompt.buttons.clone(),
            },
            hint: hint.into(),
            source: context.source.clone(),
            replies: sender,
        };
        self.emit(open.frame(id))?;
        prompts.open.insert(id, open);
        Ok(DesktopPrompt {
            desktop: self.clone(),
            id,
            replies,
        })
    }

    pub(super) fn open_prompts(&self) -> Value {
        let prompts = self.prompts.lock().unwrap();
        let cards = prompts
            .open
            .iter()
            .map(|(&id, prompt)| prompt.frame(id))
            .collect::<Vec<_>>();
        json!({ "prompts": cards })
    }

    /// Simulate a button click on an open desktop prompt.
    #[cfg(test)]
    pub(crate) fn click_prompt(&self, id: &str, button: &str) {
        self.answer(id, Reply::Button(button.into())).unwrap();
    }

    pub(super) fn answer(&self, id: &str, reply: Reply) -> Result<(), BoxError> {
        let prompts = self.prompts.lock().unwrap();
        let prompt = id
            .strip_prefix("p-")
            .and_then(|id| id.parse::<u64>().ok())
            .filter(|key| format!("p-{key}") == id)
            .and_then(|id| prompts.open.get(&id))
            .ok_or("Unknown or closed prompt")?;
        if let Reply::Button(data) = &reply
            && !prompt
                .prompt
                .buttons
                .iter()
                .flatten()
                .any(|button| button.data == *data)
        {
            return Err("Unknown button for this prompt".into());
        }
        prompt
            .replies
            .send(reply)
            .map_err(|_| "Unknown or closed prompt".into())
    }
}

impl DesktopPrompt {
    pub(crate) async fn reply(&mut self) -> Reply {
        self.replies
            .recv()
            .await
            .expect("an open prompt keeps its sender")
    }

    pub(crate) fn edit(&mut self, prompt: &Prompt) -> Result<(), BoxError> {
        let mut prompts = self.desktop.prompts.lock().unwrap();
        let open = prompts.open.get_mut(&self.id).expect("prompt is open");
        let id = self.id;
        self.desktop.emit(json!({
            "event": "prompt_updated", "prompt_id": format!("p-{id}"),
            "html": prompt.html, "buttons": buttons(&prompt.buttons),
        }))?;
        open.prompt.html.clone_from(&prompt.html);
        open.prompt.buttons.clone_from(&prompt.buttons);
        Ok(())
    }

    pub(crate) fn close(self, html: &str) -> Result<(), BoxError> {
        self.finish(Some(html))
    }

    fn finish(&self, html: Option<&str>) -> Result<(), BoxError> {
        let mut prompts = self.desktop.prompts.lock().unwrap();
        let id = self.id;
        if prompts.open.remove(&id).is_some() {
            self.desktop.emit(json!({
                "event": "prompt_closed", "prompt_id": format!("p-{id}"), "html": html,
            }))?;
        }
        Ok(())
    }
}

impl Drop for DesktopPrompt {
    fn drop(&mut self) {
        let _ = self.finish(None);
    }
}

fn buttons(rows: &[Vec<Button>]) -> Value {
    let rows = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|button| json!({"label": button.label, "data": button.data}))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    json!(rows)
}
