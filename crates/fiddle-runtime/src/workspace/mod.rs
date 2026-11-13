mod changes;
pub mod command;
pub mod declared;
pub mod path;

pub use changes::{Content, FileEdit};
pub use command::{CommandResult, WorkspaceCommand};
pub use declared::{DeclaredCommand, Extend, Undeclared};
pub use path::WorkspacePath;

use fiddle_core::AttemptId;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const IGNORE_FILE: &str = ".gitignore";

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("path {path} escapes the workspace: {reason}")]
    Escape { path: String, reason: String },

    #[error("path {path} is not part of the project: {reason}")]
    NotProject { path: String, reason: String },

    #[error("io error at {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("git {command} failed: {stderr}")]
    Git { command: String, stderr: String },

    #[error("{program} did not finish within {timeout:?} and was killed")]
    Timeout { program: String, timeout: Duration },

    #[error("`{program}` cannot be started: {why}")]
    Unstartable { program: String, why: &'static str },

    #[error("cancelled")]
    Cancelled,

    #[error("path {path} is guarded: {reason}")]
    Guarded { path: String, reason: String },
}

pub struct Workspace {
    root: PathBuf,
    home: PathBuf,
    fixture: PathBuf,
    baseline_ignore: PathBuf,
    stamp: String,
    cut_from: String,
    cancel: CancellationToken,
    removed: bool,
    attempt: String,
    guarded: std::sync::Mutex<Vec<(WorkspacePath, String)>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Committed {
    pub link: bool,
    object: String,
}

impl Workspace {
    pub fn create(
        fixture: &Path,
        root: &Path,
        attempt: &AttemptId,
        cancel: CancellationToken,
    ) -> Result<Self, WorkspaceError> {
        Workspace::create_at(fixture, root, attempt, "HEAD", cancel)
    }

    pub fn create_at(
        fixture: &Path,
        root: &Path,
        attempt: &AttemptId,
        revision: &str,
        cancel: CancellationToken,
    ) -> Result<Self, WorkspaceError> {
        std::fs::create_dir_all(root).map_err(|source| WorkspaceError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let path = root.join(attempt.0.as_str());
        let home = root.join(format!("{}.home", attempt.0));
        std::fs::create_dir_all(&home).map_err(|source| WorkspaceError::Io {
            path: home.clone(),
            source,
        })?;
        git(
            fixture,
            &[
                "worktree",
                "add",
                "--detach",
                "-q",
                &path.to_string_lossy(),
                revision,
            ],
        )?;
        let baseline_ignore = root.join(format!("{}.ignore", attempt.0));
        let stamp = base_date(&path)?;
        let cut_from = String::from_utf8_lossy(&git_stdout(&path, &["rev-parse", "HEAD"])?)
            .trim()
            .to_string();
        let workspace = Workspace {
            root: path,
            home,
            fixture: fixture.to_path_buf(),
            baseline_ignore,
            stamp,
            cut_from,
            cancel,
            removed: false,
            attempt: attempt.0.clone(),
            guarded: std::sync::Mutex::new(Vec::new()),
        };
        workspace.snapshot_baseline_ignore()?;
        Ok(workspace)
    }

    fn snapshot_baseline_ignore(&self) -> Result<(), WorkspaceError> {
        let committed = git_stdout(
            &self.root,
            &["ls-tree", "-z", "--name-only", "HEAD", "--", IGNORE_FILE],
        )?;
        let rules = if committed.is_empty() {
            Vec::new()
        } else {
            git_stdout(&self.root, &["show", &format!("HEAD:{IGNORE_FILE}")])?
        };
        std::fs::write(&self.baseline_ignore, rules).map_err(|source| WorkspaceError::Io {
            path: self.baseline_ignore.clone(),
            source,
        })
    }

    pub fn baseline_ignore(&self) -> &Path {
        &self.baseline_ignore
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn stamp(&self) -> &str {
        &self.stamp
    }

    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn attempt(&self) -> &str {
        &self.attempt
    }

    pub fn cut_from(&self) -> &str {
        &self.cut_from
    }

    pub(crate) fn fixture(&self) -> &Path {
        &self.fixture
    }

    pub fn committed_file(
        &self,
        revision: &str,
        path: &str,
    ) -> Result<Option<Committed>, WorkspaceError> {
        let listed = git_stdout(
            &self.root,
            &[
                "--no-replace-objects",
                "--literal-pathspecs",
                "ls-tree",
                "-z",
                revision,
                "--",
                path,
            ],
        )?;
        let listed = String::from_utf8_lossy(&listed);
        let Some((entry, named)) = listed.trim_end_matches('\0').split_once('\t') else {
            return Ok(None);
        };
        if named != path {
            return Ok(None);
        }
        let fields: Vec<&str> = entry.split_whitespace().collect();
        let [mode, kind, object] = fields[..] else {
            return Err(WorkspaceError::Git {
                command: format!("ls-tree -z {revision} -- {path}"),
                stderr: format!("git listed {entry:?}, which is not a mode, a type and an object"),
            });
        };
        if kind != "blob" {
            return Ok(None);
        }
        Ok(Some(Committed {
            link: mode == "120000",
            object: object.to_string(),
        }))
    }

    pub fn committed_size(&self, committed: &Committed) -> Result<u64, WorkspaceError> {
        let told = git_stdout(
            &self.root,
            &["--no-replace-objects", "cat-file", "-s", &committed.object],
        )?;
        let told = String::from_utf8_lossy(&told);
        told.trim().parse::<u64>().map_err(|_| WorkspaceError::Git {
            command: format!("cat-file -s {}", committed.object),
            stderr: format!("git told a size of {:?} for a blob", told.trim()),
        })
    }

    pub fn committed_bytes(&self, committed: &Committed) -> Result<Vec<u8>, WorkspaceError> {
        git_stdout(
            &self.root,
            &[
                "--no-replace-objects",
                "cat-file",
                "blob",
                &committed.object,
            ],
        )
    }

    pub fn resolve(&self, path: &WorkspacePath) -> Result<PathBuf, WorkspaceError> {
        let escape = |reason: &str| WorkspaceError::Escape {
            path: path.as_str().to_string(),
            reason: reason.to_string(),
        };
        let root = self.canonical_root()?;

        let mut resolved = root.clone();
        let mut components = path.as_str().split('/').peekable();
        while let Some(component) = components.next() {
            let leaf = components.peek().is_none();
            let candidate = resolved.join(component);
            match candidate.symlink_metadata() {
                Ok(_) => match candidate.canonicalize() {
                    Ok(real) if real.starts_with(&root) => resolved = real,
                    Ok(_) if leaf => return Err(escape("the path resolves outside the workspace")),
                    Ok(_) => {
                        return Err(escape(
                            "the parent directory resolves outside the workspace",
                        ))
                    }
                    Err(_) => return Err(escape("the path is a link that does not resolve")),
                },
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                    resolved.push(component);
                    break;
                }
                Err(source) => {
                    return Err(WorkspaceError::Io {
                        path: candidate,
                        source,
                    })
                }
            }
        }
        for component in components {
            resolved.push(component);
        }

        if !resolved.starts_with(&root) {
            return Err(escape("the path resolves outside the workspace"));
        }
        Ok(resolved)
    }

    fn canonical_root(&self) -> Result<PathBuf, WorkspaceError> {
        self.root
            .canonicalize()
            .map_err(|source| WorkspaceError::Io {
                path: self.root.clone(),
                source,
            })
    }

    pub fn read(&self, path: &WorkspacePath) -> Result<String, WorkspaceError> {
        let resolved = self.resolve(path)?;
        if !self.list()?.contains(path) {
            return Err(WorkspaceError::NotProject {
                path: path.as_str().to_string(),
                reason: "the project does not contain that file".to_string(),
            });
        }
        std::fs::read_to_string(&resolved).map_err(|source| WorkspaceError::Io {
            path: resolved,
            source,
        })
    }

    pub fn guard(&self, path: WorkspacePath, reason: &str) {
        self.guarded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((path, reason.to_string()));
    }

    pub fn write(&self, path: &WorkspacePath, contents: &str) -> Result<(), WorkspaceError> {
        if let Some((_, reason)) = self
            .guarded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|(guarded, _)| guarded == path)
        {
            return Err(WorkspaceError::Guarded {
                path: path.as_str().to_string(),
                reason: reason.clone(),
            });
        }
        let resolved = self.prepared(path, self.resolve(path)?)?;
        std::fs::write(&resolved, contents).map_err(|source| WorkspaceError::Io {
            path: resolved,
            source,
        })
    }

    fn prepared(&self, path: &WorkspacePath, resolved: PathBuf) -> Result<PathBuf, WorkspaceError> {
        let (Some(parent), Some(leaf)) = (resolved.parent(), resolved.file_name()) else {
            return Ok(resolved);
        };
        std::fs::create_dir_all(parent).map_err(|source| WorkspaceError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let root = self.canonical_root()?;
        let parent = parent.canonicalize().map_err(|source| WorkspaceError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        if !parent.starts_with(&root) {
            return Err(WorkspaceError::Escape {
                path: path.as_str().to_string(),
                reason: "the parent directory resolves outside the workspace".to_string(),
            });
        }
        Ok(parent.join(leaf))
    }

    pub fn move_to(&self, revision: &str) -> Result<(), WorkspaceError> {
        if !self.changed_files()?.is_empty() {
            return Err(WorkspaceError::Git {
                command: format!("checkout {revision}"),
                stderr: "the workspace already holds changes, and moving it would lose them"
                    .to_string(),
            });
        }
        git(&self.root, &["checkout", "--detach", "-q", revision])
    }

    pub fn remove(&mut self) -> Result<(), WorkspaceError> {
        if self.removed {
            return Ok(());
        }
        self.removed = true;
        let worktree = git(
            &self.fixture,
            &[
                "worktree",
                "remove",
                "--force",
                &self.root.to_string_lossy(),
            ],
        );
        let home = discarded(&self.home, removed_even_if_read_only);
        let baseline = discarded(&self.baseline_ignore, |path| std::fs::remove_file(path));
        worktree.and(home).and(baseline)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            eprintln!("{}", left_on_disk(&error, &self.attempt));
        }
    }
}

pub fn left_on_disk(error: &WorkspaceError, attempt: &str) -> String {
    let cause = match error {
        WorkspaceError::Io { source, .. } => {
            format!("a file could not be removed ({})", source.kind())
        }
        WorkspaceError::Git { .. } => "git could not remove the worktree".to_string(),
        WorkspaceError::Timeout { .. } => "the removal did not finish in time".to_string(),
        WorkspaceError::Cancelled => "the removal was cancelled".to_string(),
        WorkspaceError::Escape { .. }
        | WorkspaceError::NotProject { .. }
        | WorkspaceError::Guarded { .. }
        | WorkspaceError::Unstartable { .. } => "the removal was refused".to_string(),
    };
    format!(
        "fiddle could not clean up the workspace of the attempt `{attempt}`: {cause}. The \
         entries `{attempt}`, `{attempt}.home` and `{attempt}.ignore` are left in the workspace \
         directory; remove them by hand, then run `git worktree prune` in the repository"
    )
}

pub(crate) fn removed_even_if_read_only(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(refused) if refused.kind() == std::io::ErrorKind::PermissionDenied => {
            made_writable(path)?;
            std::fs::remove_dir_all(path)
        }
        other => other,
    }
}

fn made_writable(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Ok(());
    }
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700))?;
    }
    for entry in std::fs::read_dir(dir)? {
        made_writable(&entry?.path())?;
    }
    Ok(())
}

fn discarded<F>(path: &Path, remove: F) -> Result<(), WorkspaceError>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    match remove(path) {
        Err(source) if source.kind() != std::io::ErrorKind::NotFound => Err(WorkspaceError::Io {
            path: path.to_path_buf(),
            source,
        }),
        _ => Ok(()),
    }
}

fn base_date(worktree: &Path) -> Result<String, WorkspaceError> {
    let read = git_stdout(worktree, &["log", "-1", "--format=%cI", "HEAD"])?;
    let stamp = String::from_utf8_lossy(&read).trim().to_string();
    match is_iso_instant(&stamp) {
        true => Ok(stamp),
        false => Err(WorkspaceError::Git {
            command: "log -1 --format=%cI HEAD".to_string(),
            stderr: format!("the base revision reported {stamp:?}, which is no instant"),
        }),
    }
}

fn is_iso_instant(stamp: &str) -> bool {
    stamp.len() >= 20
        && stamp.len() <= 32
        && stamp
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | ':' | 'T' | 'Z' | '+' | '.'))
}

fn git(dir: &Path, args: &[&str]) -> Result<(), WorkspaceError> {
    git_stdout(dir, args).map(|_| ())
}

fn git_stdout(dir: &Path, args: &[&str]) -> Result<Vec<u8>, WorkspaceError> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|source| WorkspaceError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
    if !output.status.success() {
        return Err(WorkspaceError::Git {
            command: args.join(" "),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(output.stdout)
}
