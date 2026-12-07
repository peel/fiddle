pub mod committer;
pub mod publish;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub use publish::{GitCli, GitError, PublishedBranch};

const SCRUBBED_ENVIRONMENT: [&str; 4] = [
    "GIT_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
];

pub(crate) fn repository_command(repository: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("--no-replace-objects").current_dir(repository);
    for variable in SCRUBBED_ENVIRONMENT {
        command.env_remove(variable);
    }
    command.envs(isolation(repository));
    command
}

pub(crate) fn isolation(repository: &Path) -> Vec<(&'static str, OsString)> {
    let mut environment = vec![("GIT_NO_LAZY_FETCH", OsString::from("1"))];
    if let Some(parent) = repository.parent() {
        environment.push(("GIT_CEILING_DIRECTORIES", parent.as_os_str().to_os_string()));
    }
    environment
}

pub(crate) const LOCAL_PATH: &str = "<local path>";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LocalPaths(Vec<String>);

impl LocalPaths {
    pub(crate) fn of(paths: &[&Path]) -> LocalPaths {
        LocalPaths::default().with(paths)
    }

    pub(crate) fn with(&self, paths: &[&Path]) -> LocalPaths {
        let mut spelled: Vec<String> = paths
            .iter()
            .filter(|path| path.is_absolute() && path.parent().is_some())
            .map(|path| path.display().to_string())
            .chain(self.0.iter().cloned())
            .collect();
        spelled.sort();
        spelled.dedup();
        spelled.sort_by_key(|spelled| std::cmp::Reverse(spelled.len()));
        LocalPaths(spelled)
    }

    pub(crate) fn redact(&self, text: &str) -> String {
        self.0.iter().fold(text.to_string(), |text, path| {
            text.replace(path, LOCAL_PATH)
        })
    }
}

pub(crate) fn spellings(printed: &[PathBuf]) -> Vec<PathBuf> {
    let mut spelled = Vec::new();
    for path in printed {
        spelled.push(path.clone());
        if let Ok(canonical) = path.canonicalize() {
            spelled.push(canonical);
        }
    }
    let checkouts: Vec<PathBuf> = spelled
        .iter()
        .filter(|path| path.file_name().is_some_and(|name| name == ".git"))
        .filter_map(|path| path.parent().map(Path::to_path_buf))
        .collect();
    spelled.extend(checkouts);
    spelled
}

pub(crate) fn git_directories(repository: &Path) -> Vec<PathBuf> {
    let output = repository_command(repository)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ])
        .output();
    match output {
        Ok(output) if output.status.success() => spellings(
            &String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(PathBuf::from)
                .collect::<Vec<_>>(),
        ),
        _ => Vec::new(),
    }
}

pub(crate) fn failure(output: &Output) -> String {
    match output.status.code() {
        Some(code) => format!(
            "exit {code}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        None => "git was killed before it answered".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_absolute_spelling_of_a_local_path_is_replaced() {
        let local = LocalPaths::of(&[
            Path::new("."),
            Path::new("record"),
            Path::new("/srv/record"),
        ]);
        assert_eq!(
            local.redact("fatal: record. in /srv/record/.git"),
            "fatal: record. in <local path>/.git"
        );
    }

    #[test]
    fn a_wider_set_replaces_the_longer_spelling_first() {
        let local = LocalPaths::of(&[Path::new("/srv")]).with(&[Path::new("/srv/worktree")]);
        assert_eq!(
            local.redact("fatal: '/srv/worktree' is dirty; /srv holds it"),
            "fatal: '<local path>' is dirty; <local path> holds it"
        );
    }
}
