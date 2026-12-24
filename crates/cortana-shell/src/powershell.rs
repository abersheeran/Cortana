use std::{
    io,
    path::{Path, PathBuf},
};

use crate::PowerShellVersion;

struct Candidate {
    version: PowerShellVersion,
    root: &'static str,
    relative: &'static str,
    app_exec_alias: bool,
}

const CANDIDATES: [Candidate; 3] = [
    Candidate {
        version: PowerShellVersion::Seven,
        root: "ProgramFiles",
        relative: r"PowerShell\7\pwsh.exe",
        app_exec_alias: false,
    },
    Candidate {
        version: PowerShellVersion::Seven,
        root: "LOCALAPPDATA",
        relative: r"Microsoft\WindowsApps\Microsoft.PowerShell_8wekyb3d8bbwe\pwsh.exe",
        app_exec_alias: true,
    },
    Candidate {
        version: PowerShellVersion::Windows,
        root: "SystemRoot",
        relative: r"System32\WindowsPowerShell\v1.0\powershell.exe",
        app_exec_alias: false,
    },
];

struct Selected {
    raw: PathBuf,
    resolved: PathBuf,
    app_exec_alias: bool,
}

pub(super) struct PowerShell {
    pub(super) name: &'static str,
    selected: Option<Selected>,
}

impl PowerShell {
    #[cfg(windows)]
    pub(super) fn resolve(version: PowerShellVersion) -> Self {
        // Read the host's installation roots, never the command's cwd, PATH or shell.env.
        Self::select(version, |candidate| {
            let root = std::env::var_os(candidate.root)?;
            let raw = PathBuf::from(root).join(candidate.relative);
            let resolved = cortana_platform::resolve_local_executable_no_network(
                &raw,
                candidate.app_exec_alias,
            )
            .ok()?;
            Some(Selected {
                raw,
                resolved,
                app_exec_alias: candidate.app_exec_alias,
            })
        })
    }

    fn select(
        version: PowerShellVersion,
        mut find: impl FnMut(&Candidate) -> Option<Selected>,
    ) -> Self {
        let (version, selected) = CANDIDATES
            .iter()
            .filter(|c| version == PowerShellVersion::Auto || version == c.version)
            .find_map(|c| find(c).map(|selected| (c.version, Some(selected))))
            .unwrap_or((version, None));
        Self {
            name: if version == PowerShellVersion::Seven {
                "PowerShell 7"
            } else {
                "Windows PowerShell 5.1"
            },
            selected,
        }
    }

    #[cfg(windows)]
    pub(super) fn executable(&self) -> io::Result<&Path> {
        self.executable_with(cortana_platform::resolve_local_executable_no_network)
    }

    fn executable_with(
        &self,
        mut verify: impl FnMut(&Path, bool) -> io::Result<PathBuf>,
    ) -> io::Result<&Path> {
        let missing = || {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{} was not found. Install it or change shell.powershell and restart the backend",
                    self.name
                ),
            )
        };
        let selected = self.selected.as_ref().ok_or_else(missing)?;
        // Recheck the original installation after approval. In-place updates keep the same path.
        match verify(&selected.raw, selected.app_exec_alias) {
            Ok(current) if current == selected.resolved => Ok(&selected.resolved),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Err(missing()),
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{} changed before execution. Restart the backend to reselect shell.powershell",
                    self.name
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PowerShellVersion::{Auto, Seven, Windows};

    const MSI: &str = "ProgramFiles";
    const STORE: &str = "LOCALAPPDATA";
    const SYSTEM: &str = "SystemRoot";

    fn choose(version: PowerShellVersion, available: &[&str], expected: &[&str]) -> PowerShell {
        let mut probes = Vec::new();
        let shell = PowerShell::select(version, |candidate| {
            probes.push(candidate.root);
            assert_eq!(candidate.app_exec_alias, candidate.root == STORE);
            available.contains(&candidate.root).then(|| Selected {
                raw: Path::new(candidate.root).join(candidate.relative),
                resolved: Path::new("resolved").join(candidate.relative),
                app_exec_alias: candidate.app_exec_alias,
            })
        });
        assert_eq!(probes, expected);
        shell
    }

    fn assert_selected(shell: PowerShell, root: &str) {
        let (name, relative) = match root {
            MSI => ("PowerShell 7", r"PowerShell\7\pwsh.exe"),
            STORE => (
                "PowerShell 7",
                r"Microsoft\WindowsApps\Microsoft.PowerShell_8wekyb3d8bbwe\pwsh.exe",
            ),
            SYSTEM => (
                "Windows PowerShell 5.1",
                r"System32\WindowsPowerShell\v1.0\powershell.exe",
            ),
            _ => unreachable!(),
        };
        assert_eq!(shell.name, name);
        let resolved = Path::new("resolved").join(relative);
        let path = shell
            .executable_with(|raw, alias| {
                assert_eq!(raw, Path::new(root).join(relative));
                assert_eq!(alias, root == STORE);
                Ok(resolved.clone())
            })
            .unwrap();
        assert_eq!(path, resolved);
    }

    fn assert_missing(shell: PowerShell, name: &str) {
        assert_eq!(shell.name, name);
        let error = shell
            .executable_with(|_, _| panic!("no interpreter selected"))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error
                .to_string()
                .starts_with(&format!("{name} was not found"))
        );
    }

    #[test]
    fn auto_prefers_seven_and_falls_back_only_if_missing() {
        let all = &[MSI, STORE, SYSTEM];
        assert_selected(choose(Auto, all, &[MSI]), MSI);
        assert_selected(choose(Auto, &[STORE, SYSTEM], &[MSI, STORE]), STORE);
        assert_selected(choose(Auto, &[SYSTEM], all), SYSTEM);
        assert_missing(choose(Auto, &[], all), "Windows PowerShell 5.1");
    }

    #[test]
    fn pinned_seven_only_checks_msi_and_store() {
        assert_selected(choose(Seven, &[MSI, STORE, SYSTEM], &[MSI]), MSI);
        assert_selected(choose(Seven, &[STORE, SYSTEM], &[MSI, STORE]), STORE);
        assert_missing(choose(Seven, &[SYSTEM], &[MSI, STORE]), "PowerShell 7");
    }

    #[test]
    fn pinned_windows_only_checks_system_root() {
        assert_selected(choose(Windows, &[MSI, STORE, SYSTEM], &[SYSTEM]), SYSTEM);
        assert_missing(
            choose(Windows, &[MSI, STORE], &[SYSTEM]),
            "Windows PowerShell 5.1",
        );
    }

    #[test]
    fn rechecks_the_selected_path_without_falling_back() {
        let shell = choose(Auto, &[STORE, SYSTEM], &[MSI, STORE]);
        let error = shell
            .executable_with(|_, _| Err(io::ErrorKind::NotFound.into()))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("PowerShell 7 was not found"));
        for result in [
            shell.executable_with(|_, _| Ok(PathBuf::from("redirected"))),
            shell.executable_with(|_, _| Err(io::ErrorKind::InvalidInput.into())),
        ] {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(
                error
                    .to_string()
                    .contains("PowerShell 7 changed before execution")
            );
        }
    }
}
