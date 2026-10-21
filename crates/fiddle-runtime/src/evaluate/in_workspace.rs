use super::{Answered, Check, Tree, Unanswered};
use crate::factory::docker_worker::{DockerWorker, WorkerError};
use crate::scanner::{ScanError, ScanReport, Scanner, Wizcli};
use crate::workspace::{Workspace, WorkspaceCommand, WorkspaceError};
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

const REFUSED_BEFORE: &str = "an earlier check found the worker cannot answer, so no check runs";
const WORKER_FAULT: &str = "the confined worker did not run the check";
const SCAN_ONLY_IN_WORKSPACE: &str = "this tree runs exit-status checks and has no image to rescan";

pub struct Rescan {
    pub scratch: PathBuf,

    pub image: String,
}

pub struct InWorkspace<'a> {
    workspace: &'a Workspace,
    timeout: Duration,
    rescan: Option<Rescan>,
}

impl<'a> InWorkspace<'a> {
    pub fn new(workspace: &'a Workspace, timeout: Duration, rescan: Rescan) -> Self {
        Self {
            workspace,
            timeout,
            rescan: Some(rescan),
        }
    }

    pub fn checks_only(workspace: &'a Workspace, timeout: Duration) -> Self {
        Self {
            workspace,
            timeout,
            rescan: None,
        }
    }
}

#[async_trait]
impl Tree for InWorkspace<'_> {
    async fn run(&self, check: &Check) -> Result<Answered, Unanswered> {
        let command = WorkspaceCommand {
            program: check.program.clone(),
            args: check.args.clone(),
            timeout: self.timeout,
        };
        match self.workspace.run(&command).await {
            Ok(result) => Ok(Answered {
                exit_code: result.exit_code,
                stdout: result.stdout,
                stderr: result.stderr,
            }),

            Err(WorkspaceError::Cancelled) => Err(Unanswered::Cancelled),

            Err(WorkspaceError::Timeout { program, timeout }) => {
                Err(Unanswered::TimedOut { program, timeout })
            }

            Err(WorkspaceError::Io { source, .. }) => Err(Unanswered::NotStarted {
                program: check.program.clone(),
                source,
            }),

            Err(WorkspaceError::Unstartable { why, .. }) => Err(Unanswered::NotStarted {
                program: check.program.clone(),
                source: std::io::Error::new(
                    match why {
                        crate::workspace::command::NOT_EXECUTABLE => {
                            std::io::ErrorKind::PermissionDenied
                        }
                        _ => std::io::ErrorKind::NotFound,
                    },
                    why,
                ),
            }),

            Err(unreachable) => Err(Unanswered::NotStarted {
                program: check.program.clone(),
                source: std::io::Error::other(unreachable.to_string()),
            }),
        }
    }

    async fn scan(&self, check: &Check) -> Result<ScanReport, ScanError> {
        if self.workspace.cancel().is_cancelled() {
            return Err(ScanError::Failed {
                status: "the attempt was cancelled before the scanner started".to_string(),
                stderr: String::new(),
            });
        }

        let Some(rescan) = &self.rescan else {
            return Err(ScanError::Failed {
                status: SCAN_ONLY_IN_WORKSPACE.to_string(),
                stderr: String::new(),
            });
        };

        Wizcli::new(
            PathBuf::from(&check.program),
            check.args.clone(),
            rescan.scratch.clone(),
            self.timeout,
            self.workspace.cancel().clone(),
        )
        .scan(&rescan.image)
        .await
    }
}

pub struct InWorker {
    worker: tokio::sync::Mutex<DockerWorker>,
    timeout: Duration,
    refused: Mutex<Option<(String, WorkerError)>>,
}

impl InWorker {
    pub fn new(worker: DockerWorker, timeout: Duration) -> Self {
        Self {
            worker: tokio::sync::Mutex::new(worker),
            timeout,
            refused: Mutex::new(None),
        }
    }

    pub fn into_parts(self) -> (DockerWorker, Option<(String, WorkerError)>) {
        let refused = self
            .refused
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (self.worker.into_inner(), refused)
    }

    fn refuse(&self, check: &Check, error: WorkerError) {
        self.refused
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert((check.name(), error));
    }

    fn refused(&self) -> bool {
        self.refused
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }
}

#[async_trait]
impl Tree for InWorker {
    async fn run(&self, check: &Check) -> Result<Answered, Unanswered> {
        let not_started = |why: &'static str| Unanswered::NotStarted {
            program: check.program.clone(),
            source: std::io::Error::other(why),
        };
        if self.refused() {
            return Err(not_started(REFUSED_BEFORE));
        }
        let command = WorkspaceCommand {
            program: check.program.clone(),
            args: check.args.clone(),
            timeout: self.timeout,
        };
        let ran = self.worker.lock().await.run(&command).await;
        match ran {
            Ok(result) => Ok(Answered {
                exit_code: result.exit_code,
                stdout: result.stdout,
                stderr: result.stderr,
            }),
            Err(WorkerError::TimedOut { timeout, .. }) => Err(Unanswered::TimedOut {
                program: check.program.clone(),
                timeout,
            }),
            Err(WorkerError::Cancelled { .. }) => Err(Unanswered::Cancelled),
            Err(refused) => {
                self.refuse(check, refused);
                Err(not_started(WORKER_FAULT))
            }
        }
    }

    async fn scan(&self, _check: &Check) -> Result<ScanReport, ScanError> {
        Err(ScanError::Failed {
            status: SCAN_ONLY_IN_WORKSPACE.to_string(),
            stderr: String::new(),
        })
    }
}
