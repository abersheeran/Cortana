use super::Scratch;
use crate::policy::LocalPaths;
use cortana_core::{RunContext, ToolError};
use cortana_files::{ApprovalRequest, FileAccess, FileAction};
use cortana_subagent::{SUBAGENT_ALLOWED_PATHS_KEY, SUBAGENT_SCRATCH_KEY, is_subagent};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    SharedRead,
    ExclusiveWrite,
}

#[derive(Default)]
struct Holder {
    retained: Option<Mode>,
    readers: usize,
    writers: usize,
}
impl Holder {
    fn active(&self) -> bool {
        self.retained.is_some() || self.readers + self.writers > 0
    }
    fn conflicts(&self, mode: Mode) -> bool {
        self.writers > 0
            || self.retained == Some(Mode::ExclusiveWrite)
            || mode == Mode::ExclusiveWrite
    }
}

#[derive(Default)]
struct FileLeaseRegistry {
    paths: HashMap<PathBuf, HashMap<String, Holder>>,
    runs: std::collections::HashSet<String>,
}
static LEASES: LazyLock<Mutex<FileLeaseRegistry>> = LazyLock::new(Default::default);

struct Pin {
    path: PathBuf,
    owner: String,
    mode: Mode,
}
impl Drop for Pin {
    fn drop(&mut self) {
        let mut leases = LEASES.lock().unwrap();
        let holders = leases.paths.get_mut(&self.path).unwrap();
        let holder = holders.get_mut(&self.owner).unwrap();
        match self.mode {
            Mode::SharedRead => holder.readers -= 1,
            Mode::ExclusiveWrite => holder.writers -= 1,
        }
        if !holder.active() {
            holders.remove(&self.owner);
        }
        if holders.is_empty() {
            leases.paths.remove(&self.path);
        }
    }
}

fn pin(
    path: &Path,
    owner: &str,
    mode: Mode,
    retain: bool,
    run_id: Option<&str>,
) -> Result<Pin, ToolError> {
    // Missing files have no canonical spelling yet on case-insensitive volumes.
    let path = if cfg!(any(windows, target_os = "macos")) {
        PathBuf::from(path.as_os_str().to_ascii_lowercase())
    } else {
        path.to_owned()
    };
    let mut leases = LEASES.lock().unwrap();
    // Deferred approval may arrive on either side of run cancellation. Check
    // and retain under the same lock as release so no late approval leaks a lease.
    let retain = retain && run_id.is_none_or(|id| leases.runs.contains(id));
    let holders = leases.paths.entry(path.clone()).or_default();
    if holders
        .iter()
        .any(|(other, h)| other != owner && h.conflicts(mode))
    {
        return Err("FileBusy: another run holds an incompatible lease.".into());
    }
    let holder = holders.entry(owner.to_owned()).or_default();
    match mode {
        Mode::SharedRead => holder.readers += 1,
        Mode::ExclusiveWrite => holder.writers += 1,
    }
    if retain && holder.retained != Some(Mode::ExclusiveWrite) {
        holder.retained = Some(mode);
    }
    Ok(Pin {
        path,
        owner: owner.into(),
        mode,
    })
}

pub(super) fn start(run: &RunContext) {
    LEASES.lock().unwrap().runs.insert(run.run_id.clone());
}

pub(super) fn release(owner: &str, run_id: &str) {
    let mut leases = LEASES.lock().unwrap();
    leases.runs.remove(run_id);
    leases.paths.retain(|_, holders| {
        if let Some(h) = holders.get_mut(owner) {
            h.retained = None;
            // A blocking disk operation can outlive cancellation. Its pin owns
            // the target until the syscall finishes, even after this hook.
            if !h.active() {
                holders.remove(owner);
            }
        }
        !holders.is_empty()
    });
}

pub(super) struct Access {
    pub paths: LocalPaths,
    // Keep scratch alive until even cancelled blocking writes have returned.
    pub scratch: Option<Arc<Scratch>>,
}

pub(super) const SUBAGENT_DISPLAY_PATHS_KEY: &str = "cortana.subagent.display_paths";

pub(super) fn display_aliases(display: &Path, resolved: &Path) -> Vec<PathBuf> {
    let mut out = vec![display.to_path_buf()];
    if resolved != display {
        out.push(resolved.to_path_buf());
    }
    #[cfg(target_os = "macos")]
    for root in ["/private/tmp", "/private/var"] {
        if let Ok(rest) = resolved.strip_prefix(root) {
            let alias = Path::new(root.strip_prefix("/private").unwrap()).join(rest);
            if alias.canonicalize().ok().as_deref() == Some(resolved) && !out.contains(&alias) {
                out.push(alias);
            }
        }
    }
    out
}

pub(crate) fn private(run: &RunContext, request: &ApprovalRequest<'_>) -> bool {
    run.state
        .get(SUBAGENT_SCRATCH_KEY)
        .and_then(|v| v.as_str())
        .is_some_and(|dir| {
            let dir = Path::new(dir);
            request.path_resolved
                && crate::policy::under(request.resolved_path, dir)
                && display_aliases(dir, dir)
                    .iter()
                    .any(|alias| crate::policy::under(request.display_path, alias))
        })
}

fn in_roots(run: &RunContext, key: &str, path: &Path) -> bool {
    run.state
        .get(key)
        .and_then(|v| v.as_array())
        .is_some_and(|paths| {
            paths
                .iter()
                .filter_map(|p| p.as_str())
                .any(|root| crate::policy::under(path, Path::new(root)))
        })
}

impl FileAccess for Access {
    fn acquire(
        &self,
        run: &RunContext,
        request: &ApprovalRequest<'_>,
        retain: bool,
    ) -> Result<Box<dyn Send>, ToolError> {
        if is_subagent(run) {
            let scratch = private(run, request);
            if !request.path_resolved || self.scratch.is_none() {
                return Err("PathNotInSubagentScope".into());
            }
            for path in [request.display_path, request.resolved_path] {
                if self.paths.forbidden_child_path(path, scratch)
                    || path
                        .components()
                        .any(|p| p == std::path::Component::ParentDir)
                {
                    return Err("PathNotInSubagentScope: protected path.".into());
                }
            }
            if !scratch
                && (!in_roots(run, SUBAGENT_ALLOWED_PATHS_KEY, request.resolved_path)
                    || !(in_roots(run, SUBAGENT_ALLOWED_PATHS_KEY, request.display_path)
                        || in_roots(run, SUBAGENT_DISPLAY_PATHS_KEY, request.display_path)))
            {
                return Err("PathNotInSubagentScope".into());
            }
        }
        let mode = if matches!(request.action, FileAction::Read { .. }) {
            Mode::SharedRead
        } else {
            Mode::ExclusiveWrite
        };
        Ok(Box::new(pin(
            request.resolved_path,
            run.tape.name(),
            mode,
            retain,
            Some(&run.run_id),
        )?))
    }
}

#[cfg(test)]
mod tests {
    use super::{Mode::*, *};
    fn pin(path: &Path, owner: &str, mode: Mode, retain: bool) -> Result<Pin, ToolError> {
        super::pin(path, owner, mode, retain, None)
    }
    fn release(owner: &str) {
        super::release(owner, "");
    }
    #[test]
    fn readers_upgrade_reenter_and_hold_until_release() {
        let p = Path::new("/lease-test/a");
        let take = |owner, mode| pin(p, owner, mode, true).map(drop);
        take("r1", SharedRead).unwrap();
        take("r2", SharedRead).unwrap();
        assert!(take("r1", ExclusiveWrite).is_err());
        release("r2");
        take("r1", ExclusiveWrite).unwrap();
        take("r1", SharedRead).unwrap();
        assert!(
            take("r2", SharedRead)
                .unwrap_err()
                .to_string()
                .starts_with("FileBusy:")
        );
        release("r1");
        take("r2", ExclusiveWrite).unwrap();
        release("r2");
    }
    #[test]
    fn denied_upgrade_and_cancelled_io() {
        let p = Path::new("/lease-test/b");
        drop(pin(p, "a", SharedRead, true).unwrap());
        drop(pin(p, "a", ExclusiveWrite, false).unwrap());
        let inflight = pin(p, "b", SharedRead, true).unwrap();
        release("b");
        assert!(pin(p, "a", ExclusiveWrite, false).is_err());
        drop(inflight);
        drop(pin(p, "a", ExclusiveWrite, false).unwrap());
        release("a");
        assert!(pin(p, "b", ExclusiveWrite, false).is_ok());
    }
}
