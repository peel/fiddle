pub mod publish;

use std::ffi::OsString;
use std::path::Path;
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

pub(crate) fn exit_status(output: &Output) -> String {
    match output.status.code() {
        Some(code) => format!("exit {code}"),
        None => "git was killed before it answered".to_string(),
    }
}
