use super::*;
use crate::claude_prompts::Owners;
use cortana_core::{Tool, tool as make_tool};
use serde_json::json;
mod ffi;

pub(super) fn live(id: u32) -> Result<Window, String> {
    ffi::windows()?
        .into_iter()
        .find(|w| w.window_id == id && !w.protected())
        .ok_or_else(|| format!("StaleSnapshot: window {id} not found or protected."))
}

pub(crate) fn tool(owners: Arc<Owners>) -> Arc<dyn Tool> {
    make_tool(
        "macos_ui",
        "Interact with a background Mac window. Inspect before acting. Each action consumes snapshot_id and returns fresh refs and a replacement snapshot. Coordinates are relative to the window's top left. For type and press_key give a focused control ref. No global keys.",
        json!({"type":"object","additionalProperties":false,"required":["action"],"properties":{
            "action":{"enum":["list_windows","inspect_window","release_window","move","click","drag","scroll","set_value","type","press_key"]},
            "window_id":{"type":"integer"},"snapshot_id":{"type":"string"},"ref":{"type":"string"},
            "x":{"type":"number"},"y":{"type":"number"},"end_x":{"type":"number"},"end_y":{"type":"number"},
            "steps":{"type":"integer","minimum":1,"maximum":120},"button":{"enum":["left","right","middle"]},"click_count":{"type":"integer","minimum":1,"maximum":3},
            "delta_x":{"type":"integer"},"delta_y":{"type":"integer"},"text":{"type":"string"},"value":{"type":"string"},"clear":{"type":"boolean"},"key":{"type":"string"}
        }}),
        move |ctx, args| {
            let owners = owners.clone();
            async move { execute(&owners, &ctx.run, args).await.map_err(Into::into) }
        },
    )
}

#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct Action {
    action: String,
    window_id: u32,
    snapshot_id: String,
    #[serde(rename = "ref")]
    reference: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    end_x: Option<f64>,
    end_y: Option<f64>,
    steps: Option<u32>,
    button: Option<String>,
    click_count: Option<u32>,
    delta_x: i32,
    delta_y: i32,
    text: Option<String>,
    value: Option<String>,
    clear: bool,
    key: Option<String>,
}

impl Action {
    fn validate(&self, w: &Window) -> Result<(), String> {
        let check_xy = |x: Option<f64>, y: Option<f64>| -> Result<(), String> {
            let (x, y) = (x.ok_or("Missing x")?, y.ok_or("Missing y")?);
            if !w.contains(x, y) {
                return Err("Coordinates must be inside this window.".into());
            }
            Ok(())
        };
        match self.action.as_str() {
            "set_value" => {
                self.reference
                    .as_deref()
                    .ok_or("A control ref is required.")?;
                self.value
                    .as_deref()
                    .or(self.text.as_deref())
                    .ok_or("Missing value")?;
            }
            "type" => {
                self.reference
                    .as_deref()
                    .ok_or("A control ref is required.")?;
                if let Some(k) = self.key.as_deref() {
                    key(k)?;
                }
                self.text.as_deref().ok_or("Missing text")?;
            }
            "press_key" => {
                self.reference
                    .as_deref()
                    .ok_or("A control ref is required.")?;
                key(self.key.as_deref().ok_or("Missing key")?)?;
            }
            "move" | "click" | "drag" | "scroll" => {
                if !matches!(
                    self.button.as_deref().unwrap_or("left"),
                    "left" | "right" | "middle"
                ) {
                    return Err("Unknown button.".into());
                }
                if self.reference.is_none() {
                    check_xy(self.x, self.y)?;
                }
                if self.action == "drag"
                    || (self.action == "move" && (self.end_x.is_some() || self.end_y.is_some()))
                {
                    check_xy(self.end_x, self.end_y)?;
                }
            }
            _ => return Err("Unknown macos_ui action.".into()),
        }
        Ok(())
    }
}

fn subagent_scope(run: &RunContext) -> Result<Option<HashSet<u32>>, String> {
    if !cortana_subagent::is_subagent(run) {
        return Ok(None);
    }
    let windows = cortana_subagent::subagent_allowed_windows(run)
        .filter(|list| !list.is_empty())
        .ok_or_else(|| {
            "WindowNotInSubagentScope: no windows assigned to this subagent.".to_owned()
        })?;
    Ok(Some(windows.into_iter().collect()))
}

async fn execute(owners: &Owners, run: &RunContext, args: Value) -> Result<String, String> {
    let action: Action = serde_json::from_value(args).map_err(|e| e.to_string())?;
    let id = action.window_id;
    let owner = run.tape.name();
    if !owners.is_run_authorized(run).await {
        return Err("Authorization revoked.".into());
    }
    let allowed = subagent_scope(run)?;
    ffi::trusted()?;
    if action.action == "list_windows" {
        let reg = DESKTOP.lock().unwrap();
        let windows = ffi::windows()?
            .into_iter()
            .filter(|w| {
                !w.protected()
                    && allowed.as_ref().is_none_or(|set| {
                        set.contains(&w.window_id) && !reg.leased_by_other(owner, w.pid)
                    })
            })
            .collect::<Vec<_>>();
        drop(reg);
        return Ok(json!({"windows":windows}).to_string());
    }
    if action.action == "release_window" {
        if let Some(set) = &allowed
            && id != 0
            && !set.contains(&id)
        {
            return Err(
                "WindowNotInSubagentScope: window_id is not assigned to this subagent.".into(),
            );
        }
        DESKTOP
            .lock()
            .unwrap()
            .release(owner, (id != 0).then_some(id));
        return Ok(json!({"released":id}).to_string());
    }
    if let Some(set) = &allowed
        && !set.contains(&id)
    {
        return Err("WindowNotInSubagentScope: window_id is not assigned to this subagent.".into());
    }
    let mut window = live(id)?;
    let previous = match action.action.as_str() {
        "inspect_window" => {
            DESKTOP.lock().unwrap().inspect(owner, &window)?;
            None
        }
        "move" | "click" | "drag" | "scroll" | "set_value" | "type" | "press_key" => {
            action.validate(&window)?;
            ffi::check_not_frontmost(&window)?;
            DESKTOP
                .lock()
                .unwrap()
                .verify(owner, "native", &action.snapshot_id, &window)?;
            super::approval::authorize(owners, run, &window, &action.action).await?;
            window = live(id)?;
            action.validate(&window)?;
            ffi::check_not_frontmost(&window)?;
            Some(
                DESKTOP
                    .lock()
                    .unwrap()
                    .consume(owner, "native", &action.snapshot_id, &window)?,
            )
        }
        _ => return Err("Unknown macos_ui action.".into()),
    };
    let expected = window.clone();
    let holder = owner.to_owned();
    // All CF objects stay on the blocking worker. Dropping the receiver stops
    // long trajectories at the next input boundary, including after an AX wait.
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let elements = tokio::task::spawn_blocking(move || {
        let active = || !tx.is_closed() && DESKTOP.lock().unwrap().held(&holder, &expected);
        ffi::drive(&expected, &action, previous, &active)
    })
    .await
    .map_err(|e| e.to_string())??;
    drop(rx);
    let current = live(id)?;
    if !window.same(&current) {
        return Err(STALE.into());
    }
    let snapshot = crate::subagents::identity();
    DESKTOP.lock().unwrap().record(
        owner,
        "native",
        &snapshot,
        current.clone(),
        elements.clone(),
    )?;
    Ok(json!({"window":current,"snapshot_id":snapshot,"elements":elements}).to_string())
}
