//! All CF references are confined to one synchronous worker. Create/Copy returns
//! are owned by Cf. Array members and dictionary values borrow their container.
use super::*;
use std::{
    ffi::{c_char, c_void},
    ptr,
    sync::OnceLock,
    thread::sleep,
};

type Ref = *const c_void;
type Post = unsafe extern "C" fn(i32, Ref) -> i32;
#[derive(Default, Clone, Copy)]
#[repr(C)]
struct Point {
    x: f64,
    y: f64,
}
#[derive(Default)]
#[repr(C)]
struct Rect {
    origin: Point,
    size: Point,
}
#[derive(Default)]
#[repr(C)]
struct ProcessSerialNumber {
    high: u32,
    low: u32,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(r: Ref);
    fn CFRetain(r: Ref) -> Ref;
    fn CFGetTypeID(r: Ref) -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(r: Ref) -> isize;
    fn CFArrayGetValueAtIndex(r: Ref, i: isize) -> Ref;
    fn CFDictionaryGetValue(d: Ref, key: Ref) -> Ref;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(n: Ref, kind: i32, p: *mut f64) -> u8;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithBytes(
        a: Ref,
        bytes: *const u8,
        len: isize,
        encoding: u32,
        external: u8,
    ) -> Ref;
    fn CFStringGetCString(s: Ref, out: *mut c_char, size: isize, encoding: u32) -> u8;
    static kCFBooleanTrue: Ref;
}
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> Ref;
    fn AXUIElementSetMessagingTimeout(e: Ref, timeout: f32) -> i32;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementCopyAttributeValue(e: Ref, k: Ref, out: *mut Ref) -> i32;
    fn AXUIElementSetAttributeValue(e: Ref, k: Ref, v: Ref) -> i32;
    fn AXUIElementPerformAction(e: Ref, k: Ref) -> i32;
    fn _AXUIElementGetWindow(e: Ref, id: *mut u32) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(v: Ref, kind: u32, out: *mut Point) -> u8;
    fn GetFrontProcess(psn: *mut ProcessSerialNumber) -> i32;
    fn GetProcessPID(psn: *const ProcessSerialNumber, pid: *mut i32) -> i32;
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(options: u32, id: u32) -> Ref;
    fn CGRectMakeWithDictionaryRepresentation(dict: Ref, out: *mut Rect) -> u8;
    static kCGWindowNumber: Ref;
    static kCGWindowOwnerPID: Ref;
    static kCGWindowOwnerName: Ref;
    static kCGWindowName: Ref;
    static kCGWindowBounds: Ref;
    static kCGWindowLayer: Ref;
    static kCGWindowAlpha: Ref;
    fn CGEventSourceCreate(state: i32) -> Ref;
    fn CGEventCreateMouseEvent(src: Ref, kind: u32, p: Point, button: u32) -> Ref;
    fn CGEventCreateScrollWheelEvent2(
        src: Ref,
        unit: u32,
        count: u32,
        y: i32,
        x: i32,
        z: i32,
    ) -> Ref;
    fn CGEventSetLocation(event: Ref, p: Point);
    fn CGEventSetWindowLocation(event: Ref, p: Point);
    fn CGEventSetFlags(event: Ref, flags: u64);
    fn CGEventSetIntegerValueField(event: Ref, field: u32, v: i64);
    fn CGEventCreateKeyboardEvent(src: Ref, code: u16, down: bool) -> Ref;
    fn CGEventKeyboardSetUnicodeString(event: Ref, len: usize, chars: *const u16);
    fn CGEventPostToPid(pid: i32, event: Ref);
}
struct Cf(Ref);
impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}
const UTF8: u32 = 0x08000100;
impl Cf {
    fn own(r: Ref) -> Result<Self, String> {
        if r.is_null() {
            Err("macOS returned no object.".into())
        } else {
            Ok(Self(r))
        }
    }
    fn string(s: &str) -> Result<Self, String> {
        Self::own(unsafe {
            CFStringCreateWithBytes(ptr::null(), s.as_ptr(), s.len() as isize, UTF8, 0)
        })
    }
    fn attr(&self, key: &str) -> Option<Cf> {
        let mut out = ptr::null();
        let name = Cf::string(key).ok()?;
        if unsafe { AXUIElementCopyAttributeValue(self.0, name.0, &mut out) } != 0 {
            return None;
        }
        Cf::own(out).ok()
    }
    fn set(&self, key: &str, value: Ref) -> Result<(), String> {
        let name = Cf::string(key)?;
        if unsafe { AXUIElementSetAttributeValue(self.0, name.0, value) } == 0 {
            Ok(())
        } else {
            Err(format!("Could not set {key} on this control."))
        }
    }
    fn label(&self, key: &str) -> String {
        self.attr(key).map(|v| text(v.0)).unwrap_or_default()
    }
    fn point(&self, key: &str, kind: u32) -> Option<Point> {
        let value = self.attr(key)?;
        let mut p = Point::default();
        unsafe {
            (CFGetTypeID(value.0) == AXValueGetTypeID()
                && AXValueGetValue(value.0, kind, &mut p) != 0)
                .then_some(p)
        }
    }
    fn items(&self, limit: isize) -> impl Iterator<Item = Ref> + '_ {
        let n = unsafe {
            if CFGetTypeID(self.0) == CFArrayGetTypeID() {
                CFArrayGetCount(self.0).min(limit)
            } else {
                0
            }
        };
        (0..n).map(|i| unsafe { CFArrayGetValueAtIndex(self.0, i) })
    }
    fn children(&self, key: &str) -> Vec<Cf> {
        let Some(items) = self.attr(key) else {
            return vec![];
        };
        items
            .items(256)
            .filter_map(|v| unsafe {
                (CFGetTypeID(v) == AXUIElementGetTypeID()).then(|| Cf(CFRetain(v)))
            })
            .collect()
    }
}
fn text(v: Ref) -> String {
    let mut bytes = [0u8; 4096];
    unsafe {
        if v.is_null()
            || CFGetTypeID(v) != CFStringGetTypeID()
            || CFStringGetCString(v, bytes.as_mut_ptr().cast(), bytes.len() as isize, UTF8) == 0
        {
            return String::new();
        }
    }
    String::from_utf8_lossy(bytes.split(|b| *b == 0).next().unwrap_or_default()).into_owned()
}
fn number(v: Ref) -> Option<f64> {
    let mut n = 0.;
    unsafe {
        (!v.is_null()
            && CFGetTypeID(v) == CFNumberGetTypeID()
            && CFNumberGetValue(v, 6, &mut n) != 0)
            .then_some(n)
    }
}
pub(super) fn trusted() -> Result<(), String> {
    if unsafe { AXIsProcessTrusted() } == 0 {
        return Err("缺少辅助功能权限，请前往 Cortana → 设置 → 系统权限。".into());
    }
    Ok(())
}
pub(super) fn windows() -> Result<Vec<Window>, String> {
    let list = Cf::own(unsafe { CGWindowListCopyWindowInfo(0, 0) })?;
    // CGWindowList guarantees an array of CGWindowInfo dictionaries.
    Ok(list
        .items(isize::MAX)
        .filter_map(|d| unsafe {
            let get = |key| CFDictionaryGetValue(d, key);
            let mut rect = Rect::default();
            let bounds = get(kCGWindowBounds);
            if number(get(kCGWindowLayer))? != 0.
                || number(get(kCGWindowAlpha))? <= 0.
                || bounds.is_null()
                || CGRectMakeWithDictionaryRepresentation(bounds, &mut rect) == 0
                || rect.size.x < 40.
                || rect.size.y < 40.
            {
                return None;
            }
            Some(Window {
                pid: number(get(kCGWindowOwnerPID))? as i32,
                window_id: number(get(kCGWindowNumber))? as u32,
                app_name: text(get(kCGWindowOwnerName)),
                title: text(get(kCGWindowName)),
                bounds: [rect.origin.x, rect.origin.y, rect.size.x, rect.size.y],
            })
        })
        .collect())
}

struct Tree {
    nodes: Vec<Cf>,
    rows: Vec<Value>,
}
impl Tree {
    fn read(w: &Window, active: &dyn Fn() -> bool) -> Result<Self, String> {
        let app = Cf::own(unsafe { AXUIElementCreateApplication(w.pid) })?;
        unsafe {
            AXUIElementSetMessagingTimeout(app.0, 1.5);
        }
        let win = app
            .children("AXWindows")
            .into_iter()
            .find(|node| {
                let mut id = 0;
                unsafe { _AXUIElementGetWindow(node.0, &mut id) == 0 && id == w.window_id }
            })
            .ok_or_else(|| {
                format!(
                    "StaleSnapshot: AXWindows missing window {} for pid {}.",
                    w.window_id, w.pid
                )
            })?;
        let mut tree = Tree {
            nodes: Vec::new(),
            rows: Vec::new(),
        };
        tree.visit(win, w, 0, active)?;
        Ok(tree)
    }
    fn visit(
        &mut self,
        node: Cf,
        w: &Window,
        depth: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if !active() {
            return Err(STALE.into());
        }
        if depth > 10 || self.nodes.len() >= 256 {
            return Ok(());
        }
        unsafe {
            AXUIElementSetMessagingTimeout(node.0, 1.5);
        }
        let role = node.label("AXRole");
        let secure = node.label("AXSubrole") == "AXSecureTextField";
        let mut row = json!({"ref":format!("e{}",self.nodes.len()+1),"role":role,"title":node.label("AXTitle"),
            "label":node.label("AXDescription"),"identifier":node.label("AXIdentifier"),
            "value":if secure{String::new()}else{node.label("AXValue")}});
        if let (Some(p), Some(size)) = (node.point("AXPosition", 1), node.point("AXSize", 2)) {
            row["frame"] = json!([p.x, p.y, size.x, size.y]);
            row["x"] = json!(p.x + size.x / 2. - w.bounds[0]);
            row["y"] = json!(p.y + size.y / 2. - w.bounds[1]);
        }
        let children = node.children("AXChildren");
        self.nodes.push(node);
        self.rows.push(row);
        for child in children {
            if self.nodes.len() >= 256 {
                break;
            }
            self.visit(child, w, depth + 1, active)?;
        }
        Ok(())
    }
}

fn poster() -> Result<Post, String> {
    static POST: OnceLock<Option<Post>> = OnceLock::new();
    // Keep the library loaded as long as its function pointer can be used.
    POST.get_or_init(|| unsafe {
        let h = libc::dlopen(
            c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight".as_ptr(),
            libc::RTLD_LAZY,
        );
        if h.is_null() {
            return None;
        }
        let f = libc::dlsym(h, c"SLEventPostToPid".as_ptr());
        if f.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*mut c_void, Post>(f))
        }
    })
    .ok_or_else(|| "Window-routed input is unavailable on this macOS version.".into())
}
#[cfg(test)]
static TEST_FRONTMOST_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Returns the live frontmost application PID via Process Manager (`GetFrontProcess` +
/// `GetProcessPID`), failing closed if macOS cannot report it.
pub(super) fn frontmost_pid() -> Result<i32, String> {
    #[cfg(test)]
    {
        let override_pid = TEST_FRONTMOST_PID.load(std::sync::atomic::Ordering::SeqCst);
        if override_pid < 0 {
            return Err("ForegroundBusy: unable to determine frontmost application.".into());
        }
        if override_pid > 0 {
            return Ok(override_pid);
        }
    }
    let mut psn = ProcessSerialNumber::default();
    let mut pid: i32 = 0;
    unsafe {
        if GetFrontProcess(&mut psn) != 0 || GetProcessPID(&psn, &mut pid) != 0 || pid <= 0 {
            return Err("ForegroundBusy: unable to determine frontmost application.".into());
        }
    }
    Ok(pid)
}

/// Refuses background input (mouse, drag, scroll, AX action, or keyboard) whenever the target
/// application is currently the owner's frontmost app.
pub(super) fn check_not_frontmost(w: &Window) -> Result<(), String> {
    if frontmost_pid()? == w.pid {
        return Err(
            "ForegroundBusy: target application is in the foreground; background input refused."
                .into(),
        );
    }
    Ok(())
}

fn ax_window_id(elem: &Cf) -> Option<u32> {
    let mut wid = 0u32;
    unsafe {
        if CFGetTypeID(elem.0) == AXUIElementGetTypeID()
            && _AXUIElementGetWindow(elem.0, &mut wid) == 0
            && wid > 0
        {
            Some(wid)
        } else {
            None
        }
    }
}

fn control_window_id(node: &Cf) -> Option<u32> {
    if let Some(win) = node.attr("AXWindow")
        && let Some(wid) = ax_window_id(&win)
    {
        return Some(wid);
    }
    let mut cur = node.attr("AXParent");
    for _ in 0..8 {
        let Some(elem) = cur else {
            break;
        };
        if let Some(wid) = ax_window_id(&elem) {
            return Some(wid);
        }
        if let Some(win) = elem.attr("AXWindow")
            && let Some(wid) = ax_window_id(&win)
        {
            return Some(wid);
        }
        cur = elem.attr("AXParent");
    }
    None
}

fn app_ax(pid: i32) -> Result<Cf, String> {
    let app = Cf::own(unsafe { AXUIElementCreateApplication(pid) })?;
    unsafe { AXUIElementSetMessagingTimeout(app.0, 1.5) };
    Ok(app)
}

struct Input<'a> {
    src: Cf,
    w: &'a Window,
    active: &'a dyn Fn() -> bool,
}
impl Input<'_> {
    fn verify(&self) -> Result<(), String> {
        if !(self.active)() {
            return Err("StaleSnapshot: run or window lease no longer active.".into());
        }
        check_not_frontmost(self.w)?;
        let current = live(self.w.window_id)?;
        if !self.w.same(&current) {
            return Err(format!(
                "StaleSnapshot: window {} changed during action ({:?} -> {:?}).",
                self.w.window_id, self.w.bounds, current.bounds
            ));
        }
        Ok(())
    }
    fn point(&self, x: Option<f64>, y: Option<f64>) -> Result<Point, String> {
        let (x, y) = (x.ok_or("Missing x")?, y.ok_or("Missing y")?);
        if !self.w.contains(x, y) {
            return Err("Coordinates must be inside this window.".into());
        }
        Ok(Point { x, y })
    }
    fn mouse(
        &self,
        kind: u32,
        p: Point,
        button: u32,
        count: i64,
        scroll: Option<(i32, i32)>,
    ) -> Result<(), String> {
        if !self.w.contains(p.x, p.y) {
            return Err(STALE.into());
        }
        self.verify()?;
        let screen = Point {
            x: p.x + self.w.bounds[0],
            y: p.y + self.w.bounds[1],
        };
        let post = poster()?;
        unsafe {
            let ev = if let Some((dx, dy)) = scroll {
                let ev = Cf::own(CGEventCreateScrollWheelEvent2(self.src.0, 0, 2, dy, dx, 0))?;
                CGEventSetLocation(ev.0, screen);
                ev
            } else {
                Cf::own(CGEventCreateMouseEvent(self.src.0, kind, screen, button))?
            };
            CGEventSetFlags(ev.0, 0);
            CGEventSetWindowLocation(ev.0, p);
            let wid = i64::from(self.w.window_id);
            for (field, value) in [
                (40, self.w.pid.into()),
                (51, wid),
                (91, wid),
                (92, wid),
                (1, count),
                (3, button.into()),
                (7, 3),
            ] {
                CGEventSetIntegerValueField(ev.0, field, value);
            }
            post(self.w.pid, ev.0);
        }
        Ok(())
    }
    fn verify_keyboard_window(&self, app: &Cf) -> Result<(), String> {
        let win_count = app.attr("AXWindows").map_or(0, |arr| arr.items(64).count());
        let main_wid = app.attr("AXMainWindow").and_then(|w| ax_window_id(&w));
        if win_count > 1 {
            if main_wid != Some(self.w.window_id) {
                return Err(format!(
                    "KeyboardTargetMismatch: window {} is not the application's active main window (main={main_wid:?}).",
                    self.w.window_id
                ));
            }
        } else if let Some(mw) = main_wid
            && mw != self.w.window_id
        {
            return Err(format!(
                "KeyboardTargetMismatch: window {} does not match application main window {mw}.",
                self.w.window_id
            ));
        }
        if let Some(focused) = app.attr("AXFocusedUIElement")
            && let Some(fwid) = control_window_id(&focused)
            && fwid != self.w.window_id
        {
            return Err(format!(
                "KeyboardTargetMismatch: focused control belongs to window {fwid}, not {}.",
                self.w.window_id
            ));
        }
        Ok(())
    }
    fn keyboard(&self, app: &Cf, code: u16, chars: &[u16]) -> Result<(), String> {
        self.verify()?;
        self.verify_keyboard_window(app)?;
        for down in [true, false] {
            unsafe {
                let ev = Cf::own(CGEventCreateKeyboardEvent(self.src.0, code, down))?;
                CGEventSetFlags(ev.0, 0);
                if !chars.is_empty() {
                    CGEventKeyboardSetUnicodeString(ev.0, chars.len(), chars.as_ptr());
                }
                CGEventPostToPid(self.w.pid, ev.0);
            }
        }
        Ok(())
    }
    fn act(&self, a: &Action, tree: &Tree, previous: &Value) -> Result<(), String> {
        let mut xy = (a.x, a.y);
        let mut control = None;
        let mut pressable = false;
        if let Some(reference) = &a.reference {
            let i = tree
                .rows
                .iter()
                .position(|row| row["ref"] == *reference)
                .ok_or(STALE)?;
            let row = &tree.rows[i];
            if ["identifier", "label", "role", "title", "frame"]
                .iter()
                .any(|k| previous[i][*k] != row[*k])
            {
                return Err(STALE.into());
            }
            xy = (row["x"].as_f64(), row["y"].as_f64());
            control = Some(&tree.nodes[i]);
            pressable = matches!(
                row["role"].as_str(),
                Some("AXButton" | "AXRadioButton" | "AXCheckBox" | "AXLink" | "AXPopUpButton")
            );
        }
        self.verify()?;
        if matches!(a.action.as_str(), "type" | "set_value" | "press_key") {
            let node = control.ok_or("A control ref is required.")?;
            if control_window_id(node) != Some(self.w.window_id) {
                return Err(STALE.into());
            }
            if a.action == "set_value" {
                let val = Cf::string(
                    a.value
                        .as_deref()
                        .or(a.text.as_deref())
                        .ok_or("Missing value")?,
                )?;
                return node.set("AXValue", val.0);
            }
            let code = a.key.as_deref().map(key).transpose()?;
            let app = app_ax(self.w.pid)?;
            let win_count = app.attr("AXWindows").map_or(0, |arr| arr.items(64).count());
            let main_wid = app.attr("AXMainWindow").and_then(|w| ax_window_id(&w));
            // On a multi-window background process, AppKit routes CGEventPostToPid key events to
            // AXMainWindow. A window-routed SLEventPostToPid click into the control switches
            // AXMainWindow without raising z-order or activating the app.
            if win_count > 1 && main_wid != Some(self.w.window_id) {
                let pt = self.point(xy.0, xy.1)?;
                self.mouse(1, pt, 0, 1, None)?;
                self.mouse(2, pt, 0, 1, None)?;
                sleep(Duration::from_millis(25));
            }
            node.set("AXFocused", unsafe { kCFBooleanTrue })?;
            sleep(Duration::from_millis(25));
            self.verify()?;
            self.verify_keyboard_window(&app)?;
            if a.action == "press_key" {
                return self.keyboard(&app, code.ok_or("Missing key")?, &[]);
            }
            let text = a.text.as_deref().ok_or("Missing text")?;
            if a.clear {
                node.set("AXValue", Cf::string("")?.0)?;
            }
            for ch in text.chars() {
                self.keyboard(&app, 0, ch.encode_utf16(&mut [0; 2]))?;
                sleep(Duration::from_millis(25));
            }
            return Ok(());
        }
        let start = self.point(xy.0, xy.1)?;
        let (button, down, up, drag) = match a.button.as_deref().unwrap_or("left") {
            "left" => (0, 1, 2, 6),
            "right" => (1, 3, 4, 7),
            "middle" => (2, 25, 26, 27),
            _ => return Err("Unknown button.".into()),
        };
        let steps = a.steps.unwrap_or(20).clamp(1, 120);
        match a.action.as_str() {
            "click" => {
                let count = a.click_count.unwrap_or(1).clamp(1, 3);
                if button == 0
                    && count == 1
                    && pressable
                    && let Some(node) = control
                    && unsafe { AXUIElementPerformAction(node.0, Cf::string("AXPress")?.0) } == 0
                {
                    return Ok(());
                }
                for n in 1..=count {
                    self.mouse(down, start, button, n.into(), None)?;
                    self.mouse(up, start, button, n.into(), None)?;
                }
            }
            "scroll" => self.mouse(22, start, 0, 0, Some((a.delta_x, a.delta_y)))?,
            "move" if a.end_x.is_none() && a.end_y.is_none() => self.mouse(5, start, 0, 0, None)?,
            "move" | "drag" => {
                let end = self.point(a.end_x, a.end_y)?;
                let dragging = a.action == "drag";
                self.mouse(
                    if dragging { down } else { 5 },
                    start,
                    button,
                    dragging.into(),
                    None,
                )?;
                let mut last = start;
                let res = (|| -> Result<(), String> {
                    for i in 1..=steps {
                        sleep(Duration::from_millis(18));
                        let t = f64::from(i) / f64::from(steps);
                        let p = Point {
                            x: start.x + (end.x - start.x) * t,
                            y: start.y + (end.y - start.y) * t,
                        };
                        self.mouse(
                            if dragging { drag } else { 5 },
                            p,
                            button,
                            dragging.into(),
                            None,
                        )?;
                        last = p;
                    }
                    Ok(())
                })();
                if dragging {
                    let fg_aborted = res
                        .as_ref()
                        .is_err_and(|e| e.starts_with("ForegroundBusy:"));
                    if res.is_ok() {
                        self.mouse(up, end, button, 1, None)?;
                    } else if !fg_aborted
                        && check_not_frontmost(self.w).is_ok()
                        && live(self.w.window_id).is_ok_and(|live| {
                            live.pid == self.w.pid && live.window_id == self.w.window_id
                        })
                        && let Ok(post) = poster()
                    {
                        let screen = Point {
                            x: last.x + self.w.bounds[0],
                            y: last.y + self.w.bounds[1],
                        };
                        unsafe {
                            if let Ok(ev) =
                                Cf::own(CGEventCreateMouseEvent(self.src.0, up, screen, button))
                            {
                                CGEventSetFlags(ev.0, 0);
                                CGEventSetWindowLocation(ev.0, last);
                                let wid = i64::from(self.w.window_id);
                                for (field, value) in [
                                    (40, self.w.pid.into()),
                                    (51, wid),
                                    (91, wid),
                                    (92, wid),
                                    (1, 1),
                                    (3, button.into()),
                                    (7, 3),
                                ] {
                                    CGEventSetIntegerValueField(ev.0, field, value);
                                }
                                post(self.w.pid, ev.0);
                            }
                        }
                    }
                }
                res?;
            }
            _ => return Err("Unknown action.".into()),
        }
        Ok(())
    }
}
pub(super) fn drive(
    w: &Window,
    a: &Action,
    previous: Option<Value>,
    active: &dyn Fn() -> bool,
) -> Result<Value, String> {
    let tree = Tree::read(w, active)?;
    if let Some(previous) = previous {
        // CGEventTypes.h: kCGEventSourceStatePrivate is -1. 1 is HID system state.
        let input = Input {
            src: Cf::own(unsafe { CGEventSourceCreate(-1) })?,
            w,
            active,
        };
        input.act(a, &tree, &previous)?;
        sleep(Duration::from_millis(35));
        return Ok(Value::Array(Tree::read(w, active)?.rows));
    }
    Ok(Value::Array(tree.rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    struct ResetFrontmost;
    impl Drop for ResetFrontmost {
        fn drop(&mut self) {
            TEST_FRONTMOST_PID.store(0, Ordering::SeqCst);
        }
    }

    #[test]
    fn foreground_check_blocks_frontmost_and_fails_closed_on_query_error() {
        let _reset = ResetFrontmost;
        let w = Window {
            pid: 4242,
            window_id: 77,
            app_name: "TestApp".into(),
            title: "Win".into(),
            bounds: [10., 10., 200., 120.],
        };
        TEST_FRONTMOST_PID.store(9999, Ordering::SeqCst);
        assert!(check_not_frontmost(&w).is_ok());

        TEST_FRONTMOST_PID.store(4242, Ordering::SeqCst);
        assert!(
            check_not_frontmost(&w)
                .unwrap_err()
                .starts_with("ForegroundBusy:")
        );

        // Input::verify() enforces foreground refusal for mouse, drag, scroll, AXPress, and keyboard.
        let active = || true;
        let input = Input {
            src: Cf::own(unsafe { CGEventSourceCreate(-1) }).unwrap(),
            w: &w,
            active: &active,
        };
        assert!(
            input
                .mouse(1, Point { x: 50., y: 50. }, 0, 1, None)
                .unwrap_err()
                .starts_with("ForegroundBusy:")
        );
        let app = app_ax(w.pid).unwrap();
        assert!(
            input
                .keyboard(&app, 36, &[])
                .unwrap_err()
                .starts_with("ForegroundBusy:")
        );

        // Failure to query frontmost PID fails closed.
        TEST_FRONTMOST_PID.store(-1, Ordering::SeqCst);
        assert!(
            check_not_frontmost(&w)
                .unwrap_err()
                .starts_with("ForegroundBusy:")
        );
    }
}
