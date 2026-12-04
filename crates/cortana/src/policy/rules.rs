use std::path::{Path, PathBuf};

use cortana_core::BoxError;
use cortana_files::{expand, resolve};

use super::{
    paths::{hidden_path, lexical, same, under},
    shell::{CommandLine, assignment, basename},
};

#[derive(Clone, Default)]
pub(crate) struct FileRules {
    pub(crate) allow: Vec<FilePattern>,
    pub(crate) ask: Vec<FilePattern>,
}

#[derive(Clone)]
pub(crate) struct FilePattern {
    path: PathBuf,
    subtree: bool,
}

impl FilePattern {
    pub(crate) fn parse(raw: &str, home: Option<&Path>) -> Result<Self, BoxError> {
        let (raw, subtree) = match raw.strip_suffix("/**") {
            Some("") => ("/", true),
            Some(dir) => (dir, true),
            None => (raw, false),
        };
        if raw.contains(['*', '?', '[', ']']) {
            return Err("Only a trailing /** path pattern is supported.".into());
        }
        let path = expand(raw, home)?;
        if hidden_path(&path) {
            return Err("The path rule contains hidden characters.".into());
        }
        Ok(Self { path, subtree })
    }

    fn matches(&self, root: &Path, path: &Path) -> bool {
        if self.subtree {
            under(path, root)
        } else {
            same(path, root)
        }
    }

    pub(super) fn asks(&self, display: &Path, resolved: &Path) -> bool {
        self.matches(&lexical(&self.path), &lexical(display)) || self.allows(resolved)
    }

    pub(super) fn allows(&self, resolved: &Path) -> bool {
        // A symlink inside an allowed subtree must not authorize an unrelated target.
        resolve(&self.path).is_ok_and(|root| self.matches(&root, resolved))
    }
}

#[derive(Clone, Default)]
pub(crate) struct ShellRules {
    pub(crate) allow: Vec<String>,
    pub(crate) ask: Vec<String>,
}

impl ShellRules {
    pub(super) fn asks(&self, command: &str, line: &CommandLine<'_>) -> bool {
        self.ask.iter().any(|rule| {
            let rule = rule.trim();
            match prefix(rule) {
                Some(prefix) => line
                    .segments
                    .iter()
                    .any(|segment| prefix_matches(prefix, segment.executable_words(), true)),
                None => {
                    rule == command.trim()
                        || line
                            .segments
                            .iter()
                            .any(|segment| rule == segment.raw.trim())
                }
            }
        })
    }

    pub(super) fn allows(&self, command: &str, line: &CommandLine<'_>) -> bool {
        let words = line
            .words()
            .filter(|words| words.first().is_some_and(|word| assignment(word).is_none()));
        self.allow.iter().any(|rule| {
            let rule = rule.trim();
            match prefix(rule) {
                Some(prefix) => words.is_some_and(|words| prefix_matches(prefix, words, false)),
                None => rule == command.trim(),
            }
        })
    }
}

fn prefix(rule: &str) -> Option<&str> {
    rule.strip_suffix('*')
        .filter(|prefix| prefix.ends_with(char::is_whitespace))
}

fn prefix_matches(prefix: &str, words: &[String], match_basename: bool) -> bool {
    let mut rule = prefix.split_whitespace();
    let (Some(verb), Some((executable, args))) = (rule.next(), words.split_first()) else {
        return false;
    };
    let executable = if match_basename && !verb.contains('/') {
        basename(executable)
    } else {
        executable
    };
    executable == verb
        && rule
            .enumerate()
            .all(|(index, word)| args.get(index).is_some_and(|arg| arg == word))
}
