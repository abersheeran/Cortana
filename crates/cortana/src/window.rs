//! Shared authorization and process ownership for native and MCP desktop operations.
use cortana_core::RunContext;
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
struct Lease {
    owner: String,
    app_name: String,
    windows: HashMap<u32, [f64; 4]>,
}
#[derive(Default)]
struct DesktopLeaseRegistry {
    leases: HashMap<i32, Lease>,
    snapshots: SnapshotRegistry,
}
static DESKTOP: LazyLock<Arc<Mutex<DesktopLeaseRegistry>>> = LazyLock::new(Default::default);
pub(crate) fn release(owner: &str) {
    DESKTOP.lock().unwrap().release(owner, None);
}

/// Atomically validates and pre-reserves all subagent `allowed_windows` before any child spawns.
/// Rejects protected windows, duplicate window IDs, same-PID windows assigned to different
/// children in the batch, and PIDs currently leased by another run.
pub(crate) fn reserve_batch(assignments: &[(String, &[u32])]) -> Result<Vec<String>, String> {
    let mut resolved = Vec::new();
    for (owner, wids) in assignments {
        if wids.is_empty() {
            continue;
        }
        let mut windows = Vec::with_capacity(wids.len());
        for &wid in *wids {
            windows.push(live(wid)?);
        }
        resolved.push((owner.clone(), windows));
    }
    if resolved.is_empty() {
        return Ok(Vec::new());
    }
    DESKTOP.lock().unwrap().reserve_batch(&resolved)?;
    Ok(resolved.into_iter().map(|(owner, _)| owner).collect())
}

/// Fast-path conflict guard for parent Peekaboo MCP calls.
///
/// When no other run holds a desktop lease this is a no-op so all parent Peekaboo tools and
/// shortcuts keep working unchanged. When another run (such as a concurrent subagent) holds a
/// lease, rejects only calls targeting that leased window, PID, app, or screen coordinates.
pub(crate) fn check_parent_peekaboo_conflict(
    run: &RunContext,
    args: &Map<String, Value>,
) -> Result<(), String> {
    let caller = run.tape.name();
    let other_leases: Vec<ActiveLease> = {
        let reg = DESKTOP.lock().unwrap();
        reg.leases
            .iter()
            .filter(|(_, lease)| lease.owner != caller)
            .map(|(&pid, lease)| {
                (
                    pid,
                    lease.app_name.clone(),
                    lease.windows.iter().map(|(&wid, &b)| (wid, b)).collect(),
                )
            })
            .collect()
    };
    if other_leases.is_empty() {
        return Ok(());
    }
    check_conflicts_against(&other_leases, args, |wid| live(wid).ok())
}

type ActiveLease = (i32, String, Vec<(u32, [f64; 4])>);

fn check_conflicts_against(
    other_leases: &[ActiveLease],
    args: &Map<String, Value>,
    resolve: impl Fn(u32) -> Option<Window>,
) -> Result<(), String> {
    let leased_pid = |pid: i32| other_leases.iter().any(|(p, _, _)| *p == pid);
    let leased_wid = |wid: u32| {
        other_leases
            .iter()
            .any(|(_, _, wins)| wins.iter().any(|(id, _)| *id == wid))
    };

    for key in ["window_id", "target_window_id"] {
        if let Some(wid) = args
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            && wid > 0
            && (leased_wid(wid) || resolve(wid).is_some_and(|w| leased_pid(w.pid)))
        {
            return Err(BUSY.into());
        }
    }

    for key in ["pid", "target_pid"] {
        if let Some(pid) = args
            .get(key)
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            && leased_pid(pid)
        {
            return Err(BUSY.into());
        }
    }

    for key in ["app_target", "app"] {
        if let Some(raw) = args.get(key).and_then(Value::as_str) {
            let trimmed = raw.trim();
            if let Some(rest) = trimmed
                .strip_prefix("PID:")
                .or_else(|| trimmed.strip_prefix("pid:"))
                && let Ok(pid) = rest.trim().parse::<i32>()
                && leased_pid(pid)
            {
                return Err(BUSY.into());
            }
            if other_leases.iter().any(|(_, app_name, _)| {
                !app_name.is_empty() && app_name.eq_ignore_ascii_case(trimmed)
            }) {
                return Err(BUSY.into());
            }
        }
    }

    let mut points = Vec::new();
    for key in ["coords", "from_coords", "to_coords"] {
        if let Some(val) = args.get(key)
            && let Some(pt) = parse_point(val)
        {
            points.push(pt);
        }
    }
    if !points.is_empty() {
        let mut boxes = Vec::new();
        for (_, _, wins) in other_leases {
            for &(wid, cached) in wins {
                let bounds = resolve(wid).map_or(cached, |w| w.bounds);
                boxes.push(bounds);
            }
        }
        for (x, y) in points {
            if boxes
                .iter()
                .any(|b| x >= b[0] && y >= b[1] && x <= b[0] + b[2] && y <= b[1] + b[3])
            {
                return Err(BUSY.into());
            }
        }
    }

    Ok(())
}

fn parse_point(value: &Value) -> Option<(f64, f64)> {
    if let Some(text) = value.as_str() {
        let (x, y) = text.split_once(',')?;
        return Some((x.trim().parse().ok()?, y.trim().parse().ok()?));
    }
    if let Some(obj) = value.as_object() {
        return Some((obj.get("x")?.as_f64()?, obj.get("y")?.as_f64()?));
    }
    None
}

impl DesktopLeaseRegistry {
    fn reserve_batch(&mut self, assignments: &[(String, Vec<Window>)]) -> Result<(), String> {
        let mut seen_wids = HashSet::new();
        let mut batch_pids: HashMap<i32, &str> = HashMap::new();
        for (owner, windows) in assignments {
            for w in windows {
                if w.protected() {
                    return Err("Protected desktop process.".into());
                }
                if !seen_wids.insert(w.window_id) {
                    return Err("WindowConflict: duplicate window_id across subagent batch.".into());
                }
                if let Some(&prev) = batch_pids.get(&w.pid)
                    && prev != owner
                {
                    return Err(
                        "ProcessBusy: multiple subagent tasks target the same application process."
                            .into(),
                    );
                }
                if self
                    .leases
                    .get(&w.pid)
                    .is_some_and(|lease| lease.owner != *owner)
                {
                    return Err(BUSY.into());
                }
                batch_pids.insert(w.pid, owner.as_str());
            }
        }
        for (owner, windows) in assignments {
            for w in windows {
                let lease = self.leases.entry(w.pid).or_insert_with(|| Lease {
                    owner: owner.clone(),
                    app_name: w.app_name.clone(),
                    windows: HashMap::new(),
                });
                lease.app_name = w.app_name.clone();
                lease.windows.insert(w.window_id, w.bounds);
            }
        }
        Ok(())
    }

    fn inspect(&mut self, owner: &str, w: &Window) -> Result<(), String> {
        if w.protected() {
            return Err("Protected desktop process.".into());
        }
        let lease = self.leases.entry(w.pid).or_insert_with(|| Lease {
            owner: owner.to_owned(),
            app_name: w.app_name.clone(),
            windows: HashMap::new(),
        });
        if lease.owner != owner {
            return Err(BUSY.into());
        }
        lease.app_name = w.app_name.clone();
        lease.windows.insert(w.window_id, w.bounds);
        Ok(())
    }
    fn held(&self, owner: &str, w: &Window) -> bool {
        self.leases
            .get(&w.pid)
            .is_some_and(|lease| lease.owner == owner && lease.windows.contains_key(&w.window_id))
    }
    #[cfg(target_os = "macos")]
    fn leased_by_other(&self, owner: &str, pid: i32) -> bool {
        self.leases
            .get(&pid)
            .is_some_and(|lease| lease.owner != owner)
    }
    fn release(&mut self, owner: &str, id: Option<u32>) {
        self.leases.retain(|_, lease| {
            if lease.owner != owner {
                return true;
            }
            lease.windows.retain(|w, _| id.is_some_and(|id| id != *w));
            !lease.windows.is_empty()
        });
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
        // One current view per window.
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

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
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

#[cfg(target_os = "macos")]
fn live(id: u32) -> Result<Window, String> {
    native::live(id)
}
#[cfg(not(target_os = "macos"))]
fn live(_: u32) -> Result<Window, String> {
    Err("macOS window verification unavailable.".into())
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
    use serde_json::json;

    fn target(pid: i32, id: u32) -> Window {
        Window {
            pid,
            window_id: id,
            app_name: "Synthetic".into(),
            title: String::new(),
            bounds: [100., 100., 300., 200.],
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
    fn reserve_batch_is_atomic_and_rejects_same_pid_across_tasks() {
        let mut r = DesktopLeaseRegistry::default();
        let w1 = target(5001, 10);
        let w2 = target(5001, 11);
        let w3 = target(5002, 20);
        // Same PID across two children fails atomically without retaining partial leases.
        let err = r
            .reserve_batch(&[
                ("child-a".into(), vec![w3.clone()]),
                ("child-b".into(), vec![w1.clone()]),
                ("child-c".into(), vec![w2.clone()]),
            ])
            .unwrap_err();
        assert!(err.starts_with("ProcessBusy:"), "{err}");
        assert!(r.leases.is_empty());

        // Same child MAY hold two windows of the same PID, while another child holds a different PID.
        r.reserve_batch(&[
            ("child-a".into(), vec![w1.clone(), w2.clone()]),
            ("child-b".into(), vec![w3.clone()]),
        ])
        .unwrap();
        assert!(r.held("child-a", &w1));
        assert!(r.held("child-a", &w2));
        assert!(r.held("child-b", &w3));

        // Another batch targeting an already-leased PID fails atomically.
        assert!(
            r.reserve_batch(&[("child-d".into(), vec![target(5002, 21)])])
                .unwrap_err()
                .starts_with("ProcessBusy:")
        );
    }
    #[test]
    fn parent_peekaboo_conflict_blocks_only_leased_targets_and_allows_others() {
        let leases = vec![(
            5001,
            "TextEdit".to_owned(),
            vec![(10u32, [100., 100., 300., 200.])],
        )];
        let resolve = |wid: u32| -> Option<Window> {
            match wid {
                10 => Some(Window {
                    pid: 5001,
                    window_id: 10,
                    app_name: "TextEdit".into(),
                    title: "Doc1".into(),
                    bounds: [100., 100., 300., 200.],
                }),
                11 => Some(Window {
                    pid: 5001,
                    window_id: 11,
                    app_name: "TextEdit".into(),
                    title: "Doc2".into(),
                    bounds: [500., 100., 300., 200.],
                }),
                _ => None,
            }
        };
        let check = |v: Value| check_conflicts_against(&leases, v.as_object().unwrap(), resolve);

        // Conflicts: direct window_id, sibling window of same PID, pid, app_target, app, coords inside box.
        for bad in [
            json!({"window_id": 10}),
            json!({"target_window_id": 11}),
            json!({"pid": 5001}),
            json!({"target_pid": 5001}),
            json!({"app_target": "PID:5001"}),
            json!({"app": "textedit"}),
            json!({"coords": "150, 150"}),
            json!({"from_coords": "10,10", "to_coords": "200,250"}),
            json!({"coords": {"x": 100, "y": 300}}),
        ] {
            assert!(
                check(bad.clone()).unwrap_err().starts_with("ProcessBusy:"),
                "expected conflict for {bad}"
            );
        }

        // Unrelated parent Peekaboo calls (different app/window/coords/hotkeys) are allowed!
        for ok in [
            json!({"keys": "cmd+c"}),
            json!({"app": "Safari"}),
            json!({"app_target": "PID:9999"}),
            json!({"window_id": 99}),
            json!({"coords": "20, 20"}),
            json!({"action": "list"}),
        ] {
            assert!(check(ok.clone()).is_ok(), "unexpected conflict for {ok}");
        }
        assert!(key("Command+Tab").is_err());
    }
}
