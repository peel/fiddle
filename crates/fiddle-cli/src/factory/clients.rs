use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use fiddle_runtime::agent::exchange::Recorder;
use fiddle_runtime::agent::transcript::Transcripts;
use fiddle_runtime::agent::AgentBudget;
use fiddle_runtime::capture::{Capture, Capturing, Costs};
use fiddle_runtime::cve::factory::Deployment;
use fiddle_runtime::effect::EffectContext;
use fiddle_runtime::gateway::{
    captured_messages_model, completion_model, Gateway, Protocol, Redaction, Thinking,
};
use fiddle_runtime::git::GitCli;
use fiddle_runtime::github::GhCli;
use fiddle_runtime::jira::JiraHttp;
use fiddle_runtime::workspace::{DeclaredCommand, Extend, WorkspaceCommand};
use tokio_util::sync::CancellationToken;

use crate::config::{self, Config};

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ClientRefusal {
    #[error("the document names no {table} table")]
    Unconfigured { table: &'static str },

    #[error("{table} names its {part} in {variable}, and that variable is unset or empty")]
    Unresolved {
        table: &'static str,
        part: &'static str,
        variable: String,
    },

    #[error("the {table} client could not be built from the document")]
    Unbuilt { table: &'static str },

    #[error("{table} names no {key}")]
    Unnamed {
        table: &'static str,
        key: &'static str,
    },
}

const AGENT_TABLE: &str = "[agent]";

const JIRA_TABLE: &str = "[jira]";

const GITHUB_TABLE: &str = "[github]";

const CVE_TABLE: &str = "[orchestration.cve]";

const FILING_TABLE: &str = "[jira.filing]";

const WORKSPACE_TABLE: &str = "[workspace]";

struct ModelSettings {
    protocol: Protocol,
    thinking: Thinking,
    base_url: String,
    key: String,
    variable: String,
    model: String,
    max_tokens: u64,
}

struct JiraSettings {
    base_url: String,
    user: String,
    token: String,
    timeout: Duration,
}

struct GitHubSettings {
    repository: String,
    account: Option<String>,
    handle: String,
    program: PathBuf,
    args: Vec<String>,
    git: PathBuf,
    token: String,
    variable: String,
    config_dir: PathBuf,
    timeout: Duration,
}

type Resolved<T> = Option<Result<T, ClientRefusal>>;

#[derive(Default)]
pub struct Clients {
    model: Resolved<ModelSettings>,
    jira: Resolved<JiraSettings>,
    github: Resolved<GitHubSettings>,
    cve: Resolved<Deployment>,
    result_bytes: Option<usize>,
    ledger_token: Option<String>,
    transcripts: Option<Transcripts>,
    recorder: Recorder,
}

impl std::fmt::Debug for Clients {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = |resolved: Option<Result<(), &ClientRefusal>>| match resolved {
            None => "unconfigured".to_string(),
            Some(Ok(())) => "resolved".to_string(),
            Some(Err(refusal)) => refusal.to_string(),
        };
        f.debug_struct("Clients")
            .field(
                "model",
                &state(self.model.as_ref().map(|r| r.as_ref().map(|_| ()))),
            )
            .field(
                "jira",
                &state(self.jira.as_ref().map(|r| r.as_ref().map(|_| ()))),
            )
            .field(
                "github",
                &state(self.github.as_ref().map(|r| r.as_ref().map(|_| ()))),
            )
            .field(
                "cve",
                &state(self.cve.as_ref().map(|r| r.as_ref().map(|_| ()))),
            )
            .finish()
    }
}

fn environment(
    table: &'static str,
    part: &'static str,
    variable: &str,
) -> Result<String, ClientRefusal> {
    std::env::var(variable)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ClientRefusal::Unresolved {
            table,
            part,
            variable: variable.to_string(),
        })
}

fn deployment(
    config: &Config,
    sweep: &config::OrchestrationCve,
) -> Result<Deployment, ClientRefusal> {
    let unconfigured = |table| ClientRefusal::Unconfigured { table };
    let filing = config
        .jira
        .as_ref()
        .and_then(|jira| jira.filing.as_ref())
        .ok_or(unconfigured(FILING_TABLE))?;
    let workspace = config
        .workspace
        .as_ref()
        .ok_or(unconfigured(WORKSPACE_TABLE))?;
    let check = workspace.check.as_ref().ok_or(ClientRefusal::Unnamed {
        table: WORKSPACE_TABLE,
        key: "check",
    })?;
    let agent = config.agent.as_ref().ok_or(unconfigured(AGENT_TABLE))?;
    let github = config.github.as_ref().ok_or(unconfigured(GITHUB_TABLE))?;
    let command_timeout = workspace.command_timeout.as_duration();
    Ok(Deployment {
        project: config.project.name.clone(),
        repo: github.repo.to_string(),
        head_owner: github.repo.owner.clone(),
        title: sweep.title.clone(),
        severities: sweep.severities.clone(),
        base: github.base.clone(),
        filing: filing.resolved(),
        check: WorkspaceCommand {
            program: check.program.clone(),
            args: check.args.clone(),
            timeout: command_timeout,
        },
        commands: Arc::new(
            workspace
                .commands
                .iter()
                .map(|command| DeclaredCommand {
                    program: command.program.clone(),
                    args: command.args.clone(),
                    extend: match command.extend {
                        config::Extend::None => Extend::None,
                        config::Extend::Arguments => Extend::Arguments,
                    },
                })
                .collect(),
        ),
        command_timeout,
        budget: AgentBudget {
            max_turns: agent.max_turns,
            max_tokens: agent.max_tokens,
            max_tokens_total: agent.max_tokens_total,
            deadline: agent.deadline.as_duration(),
            max_changed_files: agent.max_changed_files,
            tool_timeout: agent.tool_timeout.as_duration(),
        },
        max_attempts: u32::try_from(agent.max_capability_attempts).unwrap_or(u32::MAX),
    })
}

fn resolved<'a, T>(resolved: &'a Resolved<T>, table: &'static str) -> Result<&'a T, ClientRefusal> {
    match resolved {
        None => Err(ClientRefusal::Unconfigured { table }),
        Some(Err(refusal)) => Err(refusal.clone()),
        Some(Ok(settings)) => Ok(settings),
    }
}

pub struct Captured {
    pub model: rig_core::providers::anthropic::completion::CompletionModel<Capturing>,
    pub capture: Option<Arc<Capture>>,
    pub costs: Costs,
}

impl Clients {
    pub fn configured(config: &Config) -> Clients {
        Clients {
            model: config.agent.as_ref().map(|agent| {
                let base_url = match &agent.base_url {
                    config::WrittenOrNamed::Written(written) => written.clone(),
                    config::WrittenOrNamed::Named(variable) => {
                        environment(AGENT_TABLE, "base_url", variable)?
                    }
                };
                Ok(ModelSettings {
                    protocol: agent.protocol,
                    thinking: agent.thinking,
                    base_url,
                    key: environment(AGENT_TABLE, "api_key", &agent.api_key.env)?,
                    variable: agent.api_key.env.clone(),
                    model: agent.model.clone(),
                    max_tokens: agent.max_tokens,
                })
            }),
            jira: config.jira.as_ref().map(|jira| {
                Ok(JiraSettings {
                    base_url: jira.base_url.clone().unwrap_or_else(|| jira.site.clone()),
                    user: environment(JIRA_TABLE, "user", &jira.user.env)?,
                    token: environment(JIRA_TABLE, "token", &jira.token.env)?,
                    timeout: jira.timeout.as_duration(),
                })
            }),
            github: config.github.as_ref().map(|github| {
                Ok(GitHubSettings {
                    repository: github.repo.to_string(),
                    account: github.account.clone(),
                    handle: github
                        .handle()
                        .unwrap_or(fiddle_runtime::github::factory::MENTION)
                        .to_string(),
                    program: PathBuf::from(&github.cli.program),
                    args: github.cli.args.clone(),
                    git: github.git.clone(),
                    token: environment(GITHUB_TABLE, "token", &github.token.env)?,
                    variable: github.token.env.clone(),
                    config_dir: github.config_dir.clone(),
                    timeout: github.timeout.as_duration(),
                })
            }),
            result_bytes: config
                .factory
                .as_ref()
                .and_then(|factory| usize::try_from(factory.context.max_result_bytes).ok()),
            cve: config
                .orchestration
                .as_ref()
                .and_then(|orchestration| orchestration.cve.as_ref())
                .map(|sweep| deployment(config, sweep)),
            ledger_token: config
                .ledger
                .as_ref()
                .and_then(|ledger| std::env::var(&ledger.token.env).ok())
                .filter(|token| !token.trim().is_empty()),
            transcripts: None,
            recorder: Recorder::off(),
        }
    }

    pub fn recording(mut self, transcripts: Option<Transcripts>) -> Clients {
        let key = self
            .model
            .as_ref()
            .and_then(|model| model.as_ref().ok())
            .map_or("", |model| model.key.as_str());
        let redaction = self.covering(Redaction::of(key));
        self.recorder = transcripts
            .clone()
            .map_or_else(Recorder::off, |transcripts| {
                Recorder::into(transcripts, redaction)
            });
        self.transcripts = transcripts;
        self
    }

    fn covering(&self, redaction: Redaction) -> Redaction {
        let jira = self.jira.as_ref().and_then(|jira| jira.as_ref().ok());
        let github = self.github.as_ref().and_then(|github| github.as_ref().ok());
        [
            jira.map(|jira| jira.token.as_str()),
            github.map(|github| github.token.as_str()),
            self.ledger_token.as_deref(),
        ]
        .into_iter()
        .flatten()
        .fold(redaction, Redaction::also)
    }

    pub fn transcripts(&self) -> Option<&Transcripts> {
        self.transcripts.as_ref()
    }

    pub fn cve(&self) -> Result<&Deployment, ClientRefusal> {
        resolved(&self.cve, CVE_TABLE)
    }

    pub fn protocol(&self) -> Option<Protocol> {
        Some(
            self.model
                .as_ref()
                .and_then(|model| model.as_ref().ok())
                .map_or_else(Protocol::default, |model| model.protocol),
        )
    }

    pub fn model_name(&self) -> Result<&str, ClientRefusal> {
        resolved(&self.model, AGENT_TABLE).map(|model| model.model.as_str())
    }

    pub fn model(&self) -> Result<Gateway, ClientRefusal> {
        let model = resolved(&self.model, AGENT_TABLE)?;
        completion_model(
            model.protocol,
            model.thinking,
            &model.base_url,
            model.key.clone(),
            &model.variable,
            &model.model,
        )
        .map(|gateway| Gateway {
            redaction: self.covering(gateway.redaction),
            recorder: self.recorder.clone(),
            ..gateway
        })
        .map_err(|_| ClientRefusal::Unbuilt { table: AGENT_TABLE })
    }

    pub fn agent_max_tokens(&self) -> Option<u64> {
        self.model
            .as_ref()
            .and_then(|model| model.as_ref().ok())
            .map(|model| model.max_tokens)
    }

    pub fn result_bytes(&self) -> Option<usize> {
        self.result_bytes
    }

    pub fn thinking(&self) -> Option<Thinking> {
        self.model
            .as_ref()
            .and_then(|model| model.as_ref().ok())
            .map(|model| model.thinking)
    }

    pub fn captured(&self, capture: Option<&std::path::Path>) -> Result<Captured, ClientRefusal> {
        let model = resolved(&self.model, AGENT_TABLE)?;
        let unbuilt = || ClientRefusal::Unbuilt { table: AGENT_TABLE };
        let capture = capture
            .map(|dir| Capture::new(dir, &model.key))
            .transpose()
            .map_err(|_| unbuilt())?;
        let (built, costs) = captured_messages_model(
            &model.base_url,
            model.key.clone(),
            &model.variable,
            &model.model,
            capture.clone(),
        )
        .map_err(|_| unbuilt())?;
        Ok(Captured {
            model: built,
            capture,
            costs,
        })
    }

    pub fn jira(&self) -> Result<JiraHttp, ClientRefusal> {
        let jira = resolved(&self.jira, JIRA_TABLE)?;
        JiraHttp::new(&jira.base_url, &jira.user, &jira.token, jira.timeout)
            .map_err(|_| ClientRefusal::Unbuilt { table: JIRA_TABLE })
    }

    pub fn repository(&self) -> Result<&str, ClientRefusal> {
        resolved(&self.github, GITHUB_TABLE).map(|github| github.repository.as_str())
    }

    pub fn account(&self) -> Result<Option<&str>, ClientRefusal> {
        resolved(&self.github, GITHUB_TABLE).map(|github| github.account.as_deref())
    }

    pub fn handle(&self) -> Result<&str, ClientRefusal> {
        resolved(&self.github, GITHUB_TABLE).map(|github| github.handle.as_str())
    }

    pub fn github(&self) -> Result<GhCli, ClientRefusal> {
        let github = resolved(&self.github, GITHUB_TABLE)?;
        std::fs::create_dir_all(&github.config_dir).map_err(|_| ClientRefusal::Unbuilt {
            table: GITHUB_TABLE,
        })?;
        Ok(GhCli::new(
            github.program.clone(),
            github.args.clone(),
            github.token.clone(),
            &github.variable,
            github.config_dir.clone(),
            github.timeout,
        ))
    }

    pub fn git(&self) -> Result<GitCli, ClientRefusal> {
        let github = resolved(&self.github, GITHUB_TABLE)?;
        Ok(GitCli::new(
            github.git.clone(),
            github.token.clone(),
            &github.variable,
            github.timeout,
        ))
    }

    pub fn unresolved(&self) -> Option<ClientRefusal> {
        [
            self.model.as_ref().and_then(|model| model.as_ref().err()),
            self.jira.as_ref().and_then(|jira| jira.as_ref().err()),
            self.github
                .as_ref()
                .and_then(|github| github.as_ref().err()),
        ]
        .into_iter()
        .flatten()
        .next()
        .cloned()
    }

    pub(super) fn effects(
        &self,
        work: PathBuf,
        cancel: &CancellationToken,
    ) -> Result<EffectContext, ClientRefusal> {
        Ok(EffectContext {
            gh: self.github.is_some().then(|| self.github()).transpose()?,
            git: self.github.is_some().then(|| self.git()).transpose()?,
            jira: self.jira.is_some().then(|| self.jira()).transpose()?,
            work,
            cancel: cancel.clone(),
        })
    }
}
