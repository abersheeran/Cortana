//! Shared authorization and process ownership for native and MCP desktop operations.
#[cfg(target_os = "macos")]
use cortana_core::RunContext;
use cortana_core::ToolContext;
use serde::Serialize;
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
mod approval;
#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
pub(crate) use native::tool;

#[derive(Clone, Debug, Serialize)]
struct Window {
    pid: i32,
    window_id: u32,
    app_name: String,
    title: String,
    // Quartz screen coordinates: x, y, width, height.
    bounds: [f64; 4],
}
impl Window {
    fn protected(&self) -> bool {
        self.pid <= 1
            || self.pid as u32 == std::process::id()
            || self.app_name.is_empty()
            || [
                "WindowServer",
                "Dock",
                "SystemUIServer",
                "ControlCenter",
                "NotificationCenter",
                "Spotlight",
                "SecurityAgent",
                "CoreServicesUIAgent",
                "UserNotificationCenter",
                "loginwindow",
                "System Settings",
                "System Preferences",
                "Keychain Access",
                "ScreenSaverEngine",
            ]
            .iter()
            .any(|n| self.app_name.eq_ignore_ascii_case(n))
    }
    fn same(&self, live: &Self) -> bool {
        self.pid == live.pid
            && self.window_id == live.window_id
            && self.app_name == live.app_name
            && self
                .bounds
                .iter()
                .zip(live.bounds)
                .all(|(a, b)| (a - b).abs() <= 2.)
    }
    fn contains(&self, x: f64, y: f64) -> bool {
        x > 0. && y > 0. && x < self.bounds[2] && y < self.bounds[3]
    }
}

const STALE: &str = "StaleSnapshot: inspect this window again.";
const BUSY: &str = "ProcessBusy: another run holds this application.";
struct Snapshot {
    window: Window,
    owner: String,
    source: String,
    created: Instant,
    elements: Value,
}
#[derive(Default)]
struct SnapshotRegistry(HashMap<String, Snapshot>);
#[derive(Default)]
struct DesktopLeaseRegistry {
    leases: HashMap<i32, (String, HashSet<u32>)>,
    snapshots: SnapshotRegistry,
    // The bounds seen before an MCP observation must still match when it returns.
    observing: HashMap<(String, String), Window>,
}
static DESKTOP: LazyLock<Arc<Mutex<DesktopLeaseRegistry>>> = LazyLock::new(Default::default);
pub(crate) fn release(owner: &str) {
    DESKTOP.lock().unwrap().release(owner, None);
}

impl DesktopLeaseRegistry {
    fn inspect(&mut self, owner: &str, w: &Window) -> Result<(), String> {
        if w.protected() {
            return Err("Protected desktop process.".into());
        }
        let (holder, windows) = self
            .leases
            .entry(w.pid)
            .or_insert_with(|| (owner.to_owned(), HashSet::new()));
        if holder != owner {
            return Err(BUSY.into());
        }
        windows.insert(w.window_id);
        Ok(())
    }
    fn held(&self, owner: &str, w: &Window) -> bool {
        self.leases
            .get(&w.pid)
            .is_some_and(|(holder, windows)| holder == owner && windows.contains(&w.window_id))
    }
    fn release(&mut self, owner: &str, id: Option<u32>) {
        self.leases.retain(|_, (holder, windows)| {
            if holder != owner {
                return true;
            }
            windows.retain(|w| id.is_some_and(|id| id != *w));
            !windows.is_empty()
        });
        self.observing
            .retain(|(tape, _), w| tape != owner || id.is_some_and(|id| id != w.window_id));
        self.snapshots
            .0
            .retain(|_, s| s.owner != owner || id.is_some_and(|id| s.window.window_id != id));
    }
    fn record(
        &mut self,
        owner: &str,
        source: &str,
        id: &str,
        window: Window,
        elements: Value,
    ) -> Result<(), String> {
        if window.protected()
            || !self.held(owner, &window)
            || id.is_empty()
            || self.snapshots.0.contains_key(id)
        {
            return Err(STALE.into());
        }
        // One current view per window, even when switching between MCP and native.
        self.snapshots
            .0
            .retain(|_, s| s.window.window_id != window.window_id);
        self.snapshots.0.insert(
            id.into(),
            Snapshot {
                owner: owner.into(),
                source: source.into(),
                window,
                created: Instant::now(),
                elements,
            },
        );
        Ok(())
    }
    fn verify(&self, owner: &str, source: &str, id: &str, w: &Window) -> Result<(), String> {
        let snap = self.snapshots.0.get(id).ok_or(STALE)?;
        if snap.owner != owner
            || snap.source != source
            || w.protected()
            || !self.held(owner, w)
            || snap.created.elapsed() > Duration::from_secs(120)
            || !snap.window.same(w)
        {
            return Err(STALE.into());
        }
        Ok(())
    }
    fn consume(
        &mut self,
        owner: &str,
        source: &str,
        id: &str,
        w: &Window,
    ) -> Result<Value, String> {
        self.verify(owner, source, id, w)?;
        Ok(self.snapshots.0.remove(id).ok_or(STALE)?.elements)
    }
}

fn window_id(args: &Map<String, Value>) -> Result<u32, String> {
    args.get("window_id")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v > 0)
        .ok_or_else(|| "StaleSnapshot: explicit window_id required.".into())
}
fn snapshot_id(args: &Map<String, Value>) -> Result<&str, String> {
    let a = args.get("snapshot_id").and_then(Value::as_str);
    let b = args.get("snapshot").and_then(Value::as_str);
    if a.is_some() && b.is_some() && a != b {
        return Err(STALE.into());
    }
    a.or(b)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| STALE.into())
}
fn key(name: &str) -> Result<u16, String> {
    Ok(match name {
        "Return" => 36,
        "Tab" => 48,
        "Escape" => 53,
        "Space" => 49,
        "Backspace" => 51,
        "Delete" => 117,
        "ArrowUp" => 126,
        "ArrowDown" => 125,
        "ArrowLeft" => 123,
        "ArrowRight" => 124,
        "Home" => 115,
        "End" => 119,
        "PageUp" => 116,
        "PageDown" => 121,
        _ => return Err("Only unmodified navigation keys are available.".into()),
    })
}

#[derive(PartialEq, Debug)]
enum Peek {
    List,
    Inspect,
    Act,
}
fn peek_kind(tool: &str, args: &Map<String, Value>) -> Result<Peek, String> {
    if args.iter().any(|(name, value)| match name.as_str() {
        "foreground" | "web_focus" | "activate" | "bring_to_front" | "focus" | "paste"
        | "use_clipboard" => value != false,
        "background" => value != true,
        "capture_focus" => value != "background",
        "mode" | "capture_mode" => value != "window",
        "screen" | "screen_id" | "screen_index" | "keys" | "pasteboard" | "hotkeys" | "command"
        | "bundle_id" | "activate_app" | "use_pasteboard" | "window" | "target_pid"
        | "target_window_id" => true,
        "modifiers" | "hotkey" | "clipboard" | "window_title" | "window_index" | "app" | "path"
        | "output" | "output_path" => true,
        _ => false,
    }) {
        return Err("Foreground, global or alternate targets are disabled.".into());
    }
    let kind = match tool {
        "window" if args.get("action").is_some_and(|v| v == "list") => return Ok(Peek::List),
        "see" | "inspect_ui" | "image" | "verify_state" => Peek::Inspect,
        "click" | "drag" | "scroll" | "type" | "press" | "set_value" | "action" | "select_text" => {
            Peek::Act
        }
        _ => return Err("Unsupported desktop operation.".into()),
    };
    window_id(args)?;
    if kind == Peek::Act {
        snapshot_id(args)?;
        if tool == "press" {
            key(args
                .get("key")
                .and_then(Value::as_str)
                .ok_or("Missing key")?)?;
        }
        if tool == "action"
            && !matches!(
                args.get("action").and_then(Value::as_str),
                Some("AXPress" | "AXIncrement" | "AXDecrement")
            )
        {
            return Err("Unsupported accessibility action.".into());
        }
    }
    Ok(kind)
}

#[cfg(target_os = "macos")]
fn live(id: u32) -> Result<Window, String> {
    native::live(id)
}
#[cfg(not(target_os = "macos"))]
fn live(_: u32) -> Result<Window, String> {
    Err("macOS window verification unavailable.".into())
}

fn check_coords(w: &Window, args: &Map<String, Value>) -> Result<(), String> {
    for name in ["coords", "from_coords", "to_coords"] {
        if let Some(value) = args.get(name) {
            let (x, y) = value
                .as_str()
                .and_then(|s| s.split_once(','))
                .ok_or(STALE)?;
            if !w.contains(
                x.trim().parse::<f64>().map_err(|_| STALE)? - w.bounds[0],
                y.trim().parse::<f64>().map_err(|_| STALE)? - w.bounds[1],
            ) {
                return Err(STALE.into());
            }
        }
    }
    Ok(())
}

pub(crate) fn verify_pre(
    ctx: &ToolContext,
    server: &str,
    tool: &str,
    args: &Map<String, Value>,
) -> Result<(), String> {
    let kind = peek_kind(tool, args)?;
    if kind == Peek::List {
        return Ok(());
    }
    let w = live(window_id(args)?)?;
    if w.protected() {
        return Err("Protected desktop process.".into());
    }
    let owner = ctx.run.tape.name();
    if let Some(value) = args.get("app_target")
        && value != &Value::String(format!("PID:{}", w.pid))
    {
        return Err(STALE.into());
    }
    if args
        .get("pid")
        .is_some_and(|v| v.as_i64() != Some(w.pid.into()))
    {
        return Err(STALE.into());
    }
    let reg = DESKTOP.lock().unwrap();
    if reg
        .leases
        .get(&w.pid)
        .is_some_and(|(holder, _)| holder != owner)
    {
        return Err(BUSY.into());
    }
    if kind == Peek::Inspect {
        if args.contains_key("snapshot") || args.contains_key("snapshot_id") {
            reg.verify(owner, server, snapshot_id(args)?, &w)?;
        }
    } else {
        check_coords(&w, args)?;
        reg.verify(owner, server, snapshot_id(args)?, &w)?;
    }
    Ok(())
}

pub(crate) fn pre(
    ctx: &ToolContext,
    server: &str,
    tool: &str,
    args: &mut Map<String, Value>,
) -> Result<(), String> {
    let kind = peek_kind(tool, args)?;
    if kind == Peek::List {
        return Ok(());
    }
    let w = live(window_id(args)?)?;
    let owner = ctx.run.tape.name();
    if let Some(value) = args.get("app_target")
        && value != &Value::String(format!("PID:{}", w.pid))
    {
        return Err(STALE.into());
    }
    if args
        .get("pid")
        .is_some_and(|v| v.as_i64() != Some(w.pid.into()))
    {
        return Err(STALE.into());
    }
    let mut reg = DESKTOP.lock().unwrap();
    if reg
        .leases
        .get(&w.pid)
        .is_some_and(|(holder, _)| holder != owner)
    {
        return Err(BUSY.into());
    }
    if kind == Peek::Inspect {
        if args.contains_key("snapshot") || args.contains_key("snapshot_id") {
            reg.verify(owner, server, snapshot_id(args)?, &w)?;
        }
        reg.inspect(owner, &w)?;
        reg.observing
            .insert((owner.to_owned(), ctx.call.id.clone()), w.clone());
        args.insert("app_target".into(), Value::String(format!("PID:{}", w.pid)));
        if tool == "inspect_ui" {
            args.insert("fresh".into(), true.into());
        }
    } else {
        check_coords(&w, args)?;
        let id = snapshot_id(args)?.to_owned();
        reg.consume(owner, server, &id, &w)?;
        args.remove("snapshot_id");
        args.insert("snapshot".into(), id.into());
        if tool == "click" {
            args.insert("background".into(), true.into());
        }
        if tool == "drag" {
            args.insert("foreground".into(), false.into());
        }
    }
    Ok(())
}

pub(crate) fn post(
    ctx: &ToolContext,
    server: &str,
    tool: &str,
    args: &Map<String, Value>,
    text: Option<&str>,
) -> Result<(), String> {
    if !matches!(tool, "see" | "inspect_ui" | "image" | "verify_state") {
        return Ok(());
    }
    let owner = ctx.run.tape.name();
    let observed = DESKTOP
        .lock()
        .unwrap()
        .observing
        .remove(&(owner.to_owned(), ctx.call.id.clone()));
    let Some(text) = text else {
        return Ok(());
    };
    let observed = observed.ok_or(STALE)?;
    let w = live(window_id(args)?)?;
    if !observed.same(&w) {
        return Err(STALE.into());
    }
    let data = serde_json::from_str::<Value>(text).ok();
    let id = data
        .as_ref()
        .and_then(|v| v["snapshot_id"].as_str())
        .or_else(|| {
            text.lines()
                .find_map(|line| line.trim().strip_prefix("Snapshot ID:").map(str::trim))
        });
    if let Some(id) = id.filter(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }) {
        if args.get("app_target") != Some(&Value::String(format!("PID:{}", w.pid))) {
            return Err(STALE.into());
        }
        DESKTOP
            .lock()
            .unwrap()
            .record(owner, server, id, observed, Value::Null)?;
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn fixture(pid: i32, wid: u32) -> Result<String, String> {
    let w = live(wid)?;
    if w.pid != pid || !w.app_name.starts_with("CortanaSynth") {
        return Err("Not a synthetic window".into());
    }
    Ok(w.app_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn target(pid: i32, id: u32) -> Window {
        Window {
            pid,
            window_id: id,
            app_name: "Synthetic".into(),
            title: String::new(),
            bounds: [1., 1., 300., 200.],
        }
    }
    #[test]
    fn process_exclusive_and_protected() {
        let mut r = DesktopLeaseRegistry::default();
        let a = target(999001, 1);
        r.inspect("a", &a).unwrap();
        assert!(
            r.inspect("b", &target(a.pid, 2))
                .unwrap_err()
                .starts_with("ProcessBusy:")
        );
        r.inspect("b", &target(999002, 2)).unwrap();
        r.release("a", Some(1));
        r.inspect("b", &a).unwrap();
        assert!(r.inspect("b", &target(1, 1)).is_err());
        assert!(
            r.inspect(
                "a",
                &Window {
                    app_name: "Dock".into(),
                    ..a
                }
            )
            .is_err()
        );
    }
    #[test]
    fn snapshot_is_bound_fresh_and_single_use() {
        let mut r = DesktopLeaseRegistry::default();
        let mut w = target(999003, 42);
        r.inspect("a", &w).unwrap();
        r.record("a", "native", "1", w.clone(), Value::Null)
            .unwrap();
        assert!(r.consume("b", "native", "1", &w).is_err());
        assert!(r.consume("a", "peek", "1", &w).is_err());
        assert!(r.consume("a", "native", "1", &target(999004, 42)).is_err());
        w.bounds[0] += 2.1;
        assert!(r.consume("a", "native", "1", &w).is_err());
        w.bounds[0] -= 1.;
        r.consume("a", "native", "1", &w).unwrap();
        assert!(r.consume("a", "native", "1", &w).is_err());
        r.record("a", "native", "2", w.clone(), Value::Null)
            .unwrap();
        r.snapshots.0.get_mut("2").unwrap().created -= Duration::from_secs(121);
        assert!(r.consume("a", "native", "2", &w).is_err());
        r.release("a", None);
        assert!(!r.held("a", &w));
    }
    #[test]
    fn peekaboo_gate_fails_closed() {
        use serde_json::json;
        let check = |tool, args: Value| peek_kind(tool, args.as_object().unwrap());
        for tool in [
            "hotkey",
            "app",
            "clipboard",
            "paste",
            "space",
            "dock",
            "menu",
            "dialog",
            "agent",
            "browser",
        ] {
            assert!(check(tool, json!({"window_id":42,"snapshot":"s"})).is_err());
        }
        for args in [
            json!({}),
            json!({"window_id":42}),
            json!({"window_id":42,"snapshot":"s","foreground":true}),
            json!({"window_id":42,"snapshot":"s","web_focus":true}),
            json!({"window_id":42,"snapshot":"s","capture_focus":"foreground"}),
        ] {
            assert!(check("click", args).is_err());
        }
        assert_eq!(
            check("inspect_ui", json!({"window_id":42})),
            Ok(Peek::Inspect)
        );
        assert_eq!(
            check("click", json!({"window_id":42,"snapshot_id":"s"})),
            Ok(Peek::Act)
        );
        assert!(key("Command+Tab").is_err());
    }
}
