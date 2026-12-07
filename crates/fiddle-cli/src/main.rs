use clap::Parser;
use config::ConfigError;
use fiddle_cli::exit::{self, Exit};
use fiddle_cli::factory::publish_refusal;
use fiddle_cli::render::{announcing, quoted_from, rule_that_failed, what_the_gate_found};
use fiddle_cli::{cli, config, factory, render};
use fiddle_core::{
    CapabilityId, FiddleBuild, InvocationRef, InvocationRefError, InvocationScheme, RunOutcome,
    WorkStateView,
};
use fiddle_runtime::agent::transcript;
use fiddle_runtime::capability::workflow::{
    Workflow, WorkflowCapability, WorkflowFile, WorkflowPorts,
};
use fiddle_runtime::effect::{DeploymentPolicy, EffectContext, Executor, StepParams};
use fiddle_runtime::human::interpret::InterpretationBounds;
use fiddle_runtime::human::DecisionChannel;
use fiddle_runtime::journal::{MeteredModel, ModelMeter};
use fiddle_runtime::ledger::{
    Activated, Activation, ExportContext, ExportDiagnostic, ExportReport, Exporter, ObservedRun,
    Projection, ProjectionError,
};
use fiddle_runtime::ports::{ChangePort, WorkItemPort};
use fiddle_runtime::toil::{Eligible, Refusal, Source, TicketFacts};
use fiddle_runtime::{
    Addressed, AgentBudget, AttemptContext, AttemptTrace, Capability, ConfiguredNames,
    DeclaredCommand, Extend, FixtureRepair, GatewayError, GhCli, GitCli, JiraError, JiraHttp,
    JiraWorkItemPort, ProposeChange, ProposeConfig, PublishChange, PublishConfig, RepairConfig,
    StubChangePort, StubMark, StubWorkItemPort, ToolHost, ToolReceipts, Transcripts,
    WorkspaceCommand, CAPABILITIES,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

const EXIT_INTERRUPTED: i32 = 130;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    let termination = match dispatch(&cli).await {
        Ok(outcome) => Termination::Ran(outcome),
        Err(error) => {
            eprintln!("{}", render::diagnostic(&error));
            Termination::Rejected(error)
        }
    };
    ExitCode::from(exit_code_for(&termination))
}

enum Termination {
    Ran(RunOutcome),
    Rejected(CliError),
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
enum CliError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    #[diagnostic(transparent)]
    InvocationRef(#[from] InvalidInvocationRef),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UnknownCapability(#[from] UnknownCapability),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Unconfigured(#[from] Unconfigured),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CredentialAbsent(#[from] CredentialAbsent),

    #[error(transparent)]
    #[diagnostic(transparent)]
    NamedValueAbsent(#[from] NamedValueAbsent),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Gateway(#[from] GatewayUnavailable),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ReviewUnreachable(#[from] ReviewUnreachable),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Jira(#[from] JiraUnusable),

    #[error(transparent)]
    #[diagnostic(transparent)]
    PathUnusable(#[from] PathUnusable),

    #[error(transparent)]
    #[diagnostic(transparent)]
    UnimplementedForm(#[from] UnimplementedForm),

    #[error(transparent)]
    #[diagnostic(transparent)]
    TranscriptSwitch(#[from] TranscriptSwitchUnknown),

    #[error(transparent)]
    #[diagnostic(transparent)]
    WorkflowDocument(#[from] WorkflowDocumentUnusable),

    #[error(transparent)]
    #[diagnostic(transparent)]
    WorkflowUnrunnable(#[from] WorkflowUnrunnable),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Ineligible(#[from] Ineligible),

    #[error(transparent)]
    #[diagnostic(transparent)]
    TicketUnread(#[from] TicketUnread),

    #[error(transparent)]
    #[diagnostic(transparent)]
    ForeignPullRequest(#[from] ForeignPullRequest),

    #[error(transparent)]
    #[diagnostic(transparent)]
    PullRequestRefused(#[from] PullRequestRefused),

    #[error(transparent)]
    #[diagnostic(transparent)]
    PullRequestUnread(#[from] PullRequestUnread),

    #[error(transparent)]
    #[diagnostic(transparent)]
    CapabilityOverAPullRequest(#[from] CapabilityOverAPullRequest),

    #[error(transparent)]
    #[diagnostic(transparent)]
    LedgerIdentity(#[from] LedgerIdentity),

    #[error(transparent)]
    #[diagnostic(transparent)]
    Factory(#[from] factory::FactoryError),
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("the factory ledger at {endpoint} did not confirm a factory token: {reason}")]
#[diagnostic(
    code(fiddle::ledger::identity),
    help("config check asks the ledger's whoami with the token [ledger] names; a run exports only with a factory token")
)]
struct LedgerIdentity {
    endpoint: String,
    reason: String,
    retryable: bool,
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("unknown capability `{requested}`")]
#[diagnostic(
    code(fiddle::capability::unknown),
    help("this build can execute: {known}")
)]
struct UnknownCapability {
    requested: String,
    known: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Selection {
    Mark,
    Repair,
    Publish,
    Propose,
    Mitigate,
    Toil,
    Checks,
    PullRequest,
}

impl Selection {
    fn id(self) -> CapabilityId {
        match self {
            Selection::Mark => fiddle_core::STUB_MARK,
            Selection::Repair => fiddle_core::FIXTURE_REPAIR,
            Selection::Publish => fiddle_core::PUBLISH_CHANGE,
            Selection::Propose => fiddle_core::PROPOSE_CHANGE,
            Selection::Mitigate => fiddle_core::CVE_MITIGATE,
            Selection::Toil => fiddle_core::TOIL,
            Selection::Checks => fiddle_core::CHECKS,
            Selection::PullRequest => fiddle_core::PULL_REQUEST,
        }
    }

    fn sweeps(self) -> bool {
        matches!(self, Selection::Mitigate)
    }

    fn runs_a_workflow(self) -> bool {
        matches!(
            self,
            Selection::Toil | Selection::Checks | Selection::PullRequest
        )
    }

    fn parse(requested: &str) -> Result<Self, UnknownCapability> {
        if requested == fiddle_core::STUB_MARK.0 {
            Ok(Selection::Mark)
        } else if requested == fiddle_core::FIXTURE_REPAIR.0 {
            Ok(Selection::Repair)
        } else if requested == fiddle_core::PUBLISH_CHANGE.0 {
            Ok(Selection::Publish)
        } else if requested == fiddle_core::PROPOSE_CHANGE.0 {
            Ok(Selection::Propose)
        } else if requested == fiddle_core::CVE_MITIGATE.0 {
            Ok(Selection::Mitigate)
        } else if requested == fiddle_core::TOIL.0 {
            Ok(Selection::Toil)
        } else if requested == fiddle_core::CHECKS.0 {
            Ok(Selection::Checks)
        } else if requested == fiddle_core::PULL_REQUEST.0 {
            Ok(Selection::PullRequest)
        } else {
            Err(UnknownCapability {
                requested: requested.to_string(),
                known: CAPABILITIES
                    .iter()
                    .map(|capability| capability.0)
                    .collect::<Vec<_>>()
                    .join(", "),
            })
        }
    }

    fn resolve(
        requested: Option<&str>,
        reference: &InvocationRef,
    ) -> Result<Self, UnknownCapability> {
        match requested {
            Some(requested) => Selection::parse(requested),
            None => Ok(Selection::default_for(reference.scheme())),
        }
    }

    fn default_for(scheme: InvocationScheme) -> Self {
        match scheme {
            InvocationScheme::Cve => Selection::Mitigate,
            InvocationScheme::Jira => Selection::Toil,
            InvocationScheme::Pr => Selection::PullRequest,
            InvocationScheme::Beans | InvocationScheme::Scheduled | InvocationScheme::Scanner => {
                Selection::Mark
            }
        }
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("`{capability}` needs {missing}, and {path} does not have it")]
#[diagnostic(
    code(fiddle::config::capability_unconfigured),
    help("add {missing} to {path}, or run a capability that does not need one")
)]
struct Unconfigured {
    capability: CapabilityId,
    missing: &'static str,
    path: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, fiddle_runtime::effect::VariantCount)]
enum CredentialPurpose {
    Model,
    Forge,
    Jira,
}

impl CredentialPurpose {
    #[cfg(test)]
    const ALL: [CredentialPurpose; CredentialPurpose::VARIANT_COUNT] = [
        CredentialPurpose::Model,
        CredentialPurpose::Forge,
        CredentialPurpose::Jira,
    ];

    fn table(self) -> &'static str {
        match self {
            CredentialPurpose::Model => "[agent]",
            CredentialPurpose::Forge => "[github]",
            CredentialPurpose::Jira => "[jira]",
        }
    }
}

impl std::fmt::Display for CredentialPurpose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CredentialPurpose::Model => "model",
            CredentialPurpose::Forge => "forge",
            CredentialPurpose::Jira => "jira",
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the {purpose} credential {variable} is not set")]
struct CredentialAbsent {
    purpose: CredentialPurpose,
    variable: String,
}

impl miette::Diagnostic for CredentialAbsent {
    fn code<'a>(&'a self) -> Option<Box<dyn std::fmt::Display + 'a>> {
        Some(Box::new("fiddle::config::credential_absent"))
    }

    fn help<'a>(&'a self) -> Option<Box<dyn std::fmt::Display + 'a>> {
        Some(Box::new(format!(
            "export {variable}, or set it as a repository secret, before running \
             a capability that reaches the {purpose}; {table} is where the \
             document names it",
            variable = self.variable,
            purpose = self.purpose,
            table = self.purpose.table(),
        )))
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("{key} names {variable}, and {variable} is not set")]
#[diagnostic(
    code(fiddle::config::named_value_absent),
    help(
        "export {variable} before the run, or write the value into {key} in the \
         configuration document"
    )
)]
struct NamedValueAbsent {
    key: &'static str,
    variable: String,
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error(transparent)]
#[diagnostic(
    code(fiddle::gateway::unavailable),
    help("check the endpoint and the credential the document names")
)]
struct GatewayUnavailable(GatewayError);

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("{0}")]
#[diagnostic(
    code(fiddle::toil::review_unreachable),
    help(
        "the ticket was not judged, so nothing was published on it; run the qualification \
         again once the model host answers"
    )
)]
struct ReviewUnreachable(String);

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("the jira client {1} describes could not be built: {0}")]
#[diagnostic(
    code(fiddle::jira::unusable),
    help("check `site`, `base_url`, and the credential `[jira]` names")
)]
struct JiraUnusable(JiraError, String);

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error(transparent)]
#[diagnostic(
    code(fiddle::transcript::switch_unknown),
    help("unset FIDDLE_TRANSCRIPT to record the transcript, or export FIDDLE_TRANSCRIPT=0 to record none")
)]
struct TranscriptSwitchUnknown(transcript::SwitchUnknown);

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("{key} names {path}, which could not be used: {reason}")]
#[diagnostic(
    code(fiddle::config::path_unusable),
    help("check {key} in the configuration document")
)]
struct PathUnusable {
    key: &'static str,
    path: String,
    reason: String,
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("the workflow document at {path} could not be read: {reason}")]
#[diagnostic(
    code(fiddle::workflow::document_unusable),
    help(
        "write the document at {path}; this build reads no other location for it, \
         and it runs no built-in capability in its place"
    )
)]
struct WorkflowDocumentUnusable {
    path: String,
    reason: String,
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("the workflow document at {path} names a step this build cannot run: {reason}")]
#[diagnostic(
    code(fiddle::workflow::unrunnable),
    help("correct the step the reason names, or select a capability that needs no document")
)]
struct WorkflowUnrunnable {
    path: String,
    reason: String,
}

const WORKFLOWS_DIR: &str = "workflows";

const PROMPTS_DIR: &str = "prompts";

const TOIL_DOCUMENT: &str = "toil.toml";

const TOIL_STAGE: &str = "toil";

const CHECKS_DOCUMENT: &str = "checks.toml";

const CHECKS_STAGE: &str = "checks";

const PULL_REQUEST_DOCUMENT: &str = "pull_request.toml";

const PULL_REQUEST_STAGE: &str = "pull_request";

const MENTION: &str = fiddle_runtime::github::factory::MENTION;

fn workflow_of(selection: Selection) -> (CapabilityId, &'static str, &'static str) {
    match selection {
        Selection::Checks => (fiddle_core::CHECKS, CHECKS_STAGE, CHECKS_DOCUMENT),
        Selection::PullRequest => (
            fiddle_core::PULL_REQUEST,
            PULL_REQUEST_STAGE,
            PULL_REQUEST_DOCUMENT,
        ),
        _ => (fiddle_core::TOIL, TOIL_STAGE, TOIL_DOCUMENT),
    }
}

fn workflows_root(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(WORKFLOWS_DIR)
}

fn workflow_document(path: &Path, stage: &str) -> Result<Workflow, WorkflowDocumentUnusable> {
    let unusable = |reason: String| WorkflowDocumentUnusable {
        path: path.display().to_string(),
        reason,
    };
    let text = std::fs::read_to_string(path).map_err(|source| unusable(source.to_string()))?;
    let file: WorkflowFile = toml::from_str(&text).map_err(|error| unusable(error.to_string()))?;
    let workflow = Workflow::try_from(file).map_err(|error| unusable(error.to_string()))?;
    if workflow.stage() != stage {
        return Err(unusable(format!(
            "this build files the run under the stage `{stage}`, and the document \
             names the stage `{}`",
            workflow.stage()
        )));
    }
    Ok(workflow)
}

struct SelectedWorkflow {
    document: PathBuf,
    workflow: Workflow,
}

struct Resolved<'a> {
    forge: Option<&'a Forge>,
    transcripts: Option<&'a Transcripts>,
    workflow: Option<SelectedWorkflow>,
    qualification: Option<Eligible>,
    pull_request: Option<fiddle_runtime::github::PullRequestFacts>,
    meter: &'a ModelMeter,
}

fn selected_workflow(
    selection: Selection,
    config_path: &Path,
) -> Result<Option<SelectedWorkflow>, WorkflowDocumentUnusable> {
    match selection {
        Selection::Toil | Selection::Checks | Selection::PullRequest => {
            let (_, stage, named) = workflow_of(selection);
            let document = workflows_root(config_path).join(named);
            let workflow = workflow_document(&document, stage)?;
            Ok(Some(SelectedWorkflow { document, workflow }))
        }
        Selection::Mark
        | Selection::Publish
        | Selection::Propose
        | Selection::Repair
        | Selection::Mitigate => Ok(None),
    }
}

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct InvalidInvocationRef(#[from] InvocationRefError);

impl miette::Diagnostic for InvalidInvocationRef {
    fn code<'a>(&'a self) -> Option<Box<dyn std::fmt::Display + 'a>> {
        Some(Box::new(match self.0 {
            InvocationRefError::Malformed(_) => "fiddle::invocation_ref::malformed",
            InvocationRefError::UnknownScheme(_) => "fiddle::invocation_ref::unknown_scheme",
            InvocationRefError::EmptyValue { .. } => "fiddle::invocation_ref::empty_value",
            InvocationRefError::IllegalValueCharacter { .. } => {
                "fiddle::invocation_ref::illegal_value_character"
            }
            InvocationRefError::MalformedPullRequest(_) => {
                "fiddle::invocation_ref::malformed_pull_request"
            }
        }))
    }

    fn help<'a>(&'a self) -> Option<Box<dyn std::fmt::Display + 'a>> {
        let help = match self.0 {
            InvocationRefError::Malformed(_) => format!(
                "write the scheme the work comes from, in the shape that scheme takes. \
                 {shapes}",
                shapes = schemes_by_shape(),
            ),
            InvocationRefError::UnknownScheme(_) => {
                "fiddle addresses work by its source; use a scheme it knows, such as `beans:fiddle-m0-demo`".to_string()
            }
            InvocationRefError::EmptyValue { scheme } => match scheme {
                Some(scheme) if scheme.stands_alone() => format!(
                    "`{scheme}` discovers its own work, so it needs no value: write \
                     `{scheme}` to sweep what the configuration names; acting on one named \
                     item is not implemented in this build"
                ),
                Some(InvocationScheme::Pr) => "the scheme is recognised but names no pull request; write `pr:<owner>/<repo>#<number>`, as in `pr:snowplow-incubator/snowplow-identities#275`".to_string(),
                Some(_) => "the scheme is recognised but names no work; append the identifier, as in `beans:fiddle-m0-demo`".to_string(),
                None => format!(
                    "no value follows the scheme, and the scheme is not one fiddle knows. \
                     {shapes}",
                    shapes = schemes_by_shape(),
                ),
            },
            InvocationRefError::IllegalValueCharacter { .. } => {
                "a reference names work, never a location: fiddle derives the paths it writes from this value, so it is an identifier only — write it with ASCII letters, digits, `-`, `_` and `:`, as in `beans:fiddle-m0-demo`".to_string()
            }
            InvocationRefError::MalformedPullRequest(_) => {
                "a `pr` reference names one pull request by its repository and number, as in `pr:snowplow-incubator/snowplow-identities#275`; the owner and the repository are written with ASCII letters, digits, `-`, `_` and `.`, and the number is a positive decimal with no leading zero".to_string()
            }
        };
        Some(Box::new(help))
    }
}

fn schemes_by_shape() -> String {
    format!(
        "Schemes that name the work they act on take a value, as in \
         `beans:fiddle-m0-demo`: {naming}. Schemes that discover their own work \
         need none: {alone}",
        naming = InvocationScheme::listed_naming_work(),
        alone = InvocationScheme::listed_standing_alone(),
    )
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("`{reference}` is not implemented in this build")]
#[diagnostic(
    code(fiddle::invocation_ref::unimplemented_form),
    help(
        "`{scheme}` discovers its own work; write `{scheme}` to sweep what the configuration names"
    )
)]
struct UnimplementedForm {
    reference: String,
    scheme: &'static str,
}

fn reference_from(argument: &str) -> Result<InvocationRef, CliError> {
    let reference: InvocationRef = argument.parse().map_err(InvalidInvocationRef::from)?;
    if reference.scheme().stands_alone() && !reference.value().is_empty() {
        return Err(UnimplementedForm {
            reference: reference.as_str().to_string(),
            scheme: reference.scheme().as_str(),
        }
        .into());
    }
    Ok(reference)
}

fn exit_code_for(termination: &Termination) -> u8 {
    exit::code(match termination {
        Termination::Ran(outcome) => Exit::Ran(outcome),
        Termination::Rejected(
            CliError::TicketUnread(_)
            | CliError::ReviewUnreachable(_)
            | CliError::PullRequestUnread(_),
        ) => Exit::Retryable,
        Termination::Rejected(CliError::LedgerIdentity(identity)) => match identity.retryable {
            true => Exit::Retryable,
            false => Exit::InvalidInput,
        },
        Termination::Rejected(CliError::Factory(refusal)) => refusal.exit(),
        Termination::Rejected(
            CliError::Config(
                ConfigError::NotFound(_)
                | ConfigError::Invalid { .. }
                | ConfigError::Unresolvable { .. },
            )
            | CliError::InvocationRef(_)
            | CliError::UnknownCapability(_)
            | CliError::Unconfigured(_)
            | CliError::CredentialAbsent(_)
            | CliError::NamedValueAbsent(_)
            | CliError::Gateway(_)
            | CliError::Jira(_)
            | CliError::PathUnusable(_)
            | CliError::UnimplementedForm(_)
            | CliError::TranscriptSwitch(_)
            | CliError::WorkflowDocument(_)
            | CliError::WorkflowUnrunnable(_)
            | CliError::Ineligible(_)
            | CliError::ForeignPullRequest(_)
            | CliError::PullRequestRefused(_)
            | CliError::CapabilityOverAPullRequest(_),
        ) => Exit::InvalidInput,
    })
}

const OBSERVE: CapabilityId = CapabilityId("observe");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PortKind {
    Jira,
    Stub,
}

type Ports = (Box<dyn WorkItemPort>, Box<dyn ChangePort>);

fn port_kind_for(scheme: InvocationScheme) -> PortKind {
    match scheme {
        InvocationScheme::Jira => PortKind::Jira,
        InvocationScheme::Beans
        | InvocationScheme::Scheduled
        | InvocationScheme::Scanner
        | InvocationScheme::Cve
        | InvocationScheme::Pr => PortKind::Stub,
    }
}

fn jira_http(jira: &config::Jira, config_path: &Path) -> Result<JiraHttp, CliError> {
    let user = resolve_credential(CredentialPurpose::Jira, &jira.user.env)?;
    let token = resolve_credential(CredentialPurpose::Jira, &jira.token.env)?;
    JiraHttp::new(
        jira.base_url.as_deref().unwrap_or(&jira.site),
        &user,
        &token,
        jira.timeout.as_duration(),
    )
    .map_err(|error| CliError::Jira(JiraUnusable(error, config_path.display().to_string())))
}

fn tracker_client(
    config: &config::Config,
    config_path: &Path,
    reference: &InvocationRef,
) -> Result<Option<JiraHttp>, CliError> {
    let wanted = config.jira.as_ref().filter(|jira| {
        jira.filing.is_some() || DecisionChannel::carried_by_the_issue(reference.scheme())
    });
    match wanted {
        Some(jira) => Ok(Some(jira_http(jira, config_path)?)),
        None => Ok(None),
    }
}

fn jira_work_items(jira: &config::Jira, config_path: &Path) -> Result<JiraWorkItemPort, CliError> {
    let http = jira_http(jira, config_path)?;
    Ok(JiraWorkItemPort::new(
        http,
        ConfiguredNames::new(
            jira.workflow.ready.clone(),
            jira.workflow.in_progress.clone(),
            jira.workflow.in_review.clone(),
            jira.workflow.blocked.clone(),
            jira.workflow.done.clone(),
        ),
        &jira.site,
    ))
}

fn ports(
    config: &config::Config,
    config_path: &Path,
    reference: &InvocationRef,
) -> Result<Ports, CliError> {
    let work_items: Box<dyn WorkItemPort> = match port_kind_for(reference.scheme()) {
        PortKind::Jira => {
            let jira = config.jira.as_ref().ok_or_else(|| Unconfigured {
                capability: OBSERVE,
                missing: "a [jira] table",
                path: config_path.display().to_string(),
            })?;
            Box::new(jira_work_items(jira, config_path)?)
        }
        PortKind::Stub => Box::new(StubWorkItemPort::new(&config.stub.root)),
    };
    Ok((work_items, Box::new(StubChangePort::new(&config.stub.root))))
}

async fn observe(
    config: &config::Config,
    config_path: &Path,
    reference: &InvocationRef,
    cancel: &CancellationToken,
) -> Result<WorkStateView, CliError> {
    let (work_items, changes) = ports(config, config_path, reference)?;
    Ok(fiddle_runtime::observe(
        work_items.as_ref(),
        changes.as_ref(),
        Addressed::of(reference),
        cancel,
    )
    .await)
}

fn not_work_this_build_takes_on(refusal: &Refusal) -> String {
    let stated = format!(
        "`{}` is not work this build takes on. {}. {}",
        refusal.work_item,
        rule_that_failed(refusal.failed_rule),
        what_the_gate_found(&refusal.found),
    );
    match quoted_from(refusal, Source::ModelHost) {
        Some(quoted) => format!("{stated}. {}", announcing(quoted)),
        None => stated,
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("{stated}")]
#[diagnostic(code(fiddle::toil::ineligible), help("{remedy}"))]
struct Ineligible {
    stated: String,
    remedy: String,
}

impl Ineligible {
    fn of(refusal: &Refusal) -> Self {
        Self {
            stated: not_work_this_build_takes_on(refusal),
            remedy: refusal.remedy.clone(),
        }
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("`{work_item}` could not be read, so nothing was qualified: {reason}")]
#[diagnostic(
    code(fiddle::toil::ticket_unread),
    help(
        "a ticket this build cannot read is a ticket it cannot qualify; the reference \
          parsed and the obstacle is in front of the request, so the same command can \
          be sent again"
    )
)]
struct TicketUnread {
    work_item: String,
    reason: String,
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("`{reference}` names the repository {named}, and this deployment serves {served}")]
#[diagnostic(
    code(fiddle::config::foreign_pull_request),
    help(
        "a deployment works on pull requests in the repository `[github] repo` names; run \
         `pr:{served}#<number>`, or run this reference from a deployment that serves {named}"
    )
)]
struct ForeignPullRequest {
    reference: String,
    named: String,
    served: String,
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("{pull_request} {reason}")]
#[diagnostic(code(fiddle::pull_request::refused), help("{remedy}"))]
struct PullRequestRefused {
    pull_request: String,
    reason: String,
    remedy: String,
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("{pull_request} could not be read, so nothing was run: {reason}")]
#[diagnostic(
    code(fiddle::pull_request::unread),
    help(
        "a pull request this build cannot read is one it cannot work on; the reference \
         parsed and the obstacle is in front of the request, so the same command can be \
         sent again"
    )
)]
struct PullRequestUnread {
    pull_request: String,
    reason: String,
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
#[error("`{reference}` names a pull request, and `{capability}` {reason}; nothing was run")]
#[diagnostic(
    code(fiddle::capability::over_a_pull_request),
    help(
        "run `{reference}` with `--capability pull_request`, which is what it selects with \
         no flag; `pull_request` reads the pull request's failing checks, pushes onto its own \
         branch and answers the mention"
    )
)]
struct CapabilityOverAPullRequest {
    capability: CapabilityId,
    reason: &'static str,
    reference: String,
}

fn only_pull_request_works_a_pull_request(
    selection: Selection,
    reference: &InvocationRef,
) -> Result<(), CapabilityOverAPullRequest> {
    if reference.scheme() != InvocationScheme::Pr {
        return Ok(());
    }
    let reason = match selection {
        Selection::PullRequest => return Ok(()),
        Selection::Toil => "works a tracker ticket, and there is no ticket for it to work",
        Selection::Checks => {
            "opens a pull request of its own after it pushes, so it would push and then stop \
             without an answer to the mention"
        }
        Selection::Mark
        | Selection::Repair
        | Selection::Publish
        | Selection::Propose
        | Selection::Mitigate => "does not read a pull request",
    };
    Err(CapabilityOverAPullRequest {
        capability: selection.id(),
        reason,
        reference: reference.as_str().to_string(),
    })
}

fn served_pull_request(
    config: &config::Config,
    config_path: &Path,
    selection: Selection,
    reference: &InvocationRef,
) -> Result<Option<(fiddle_core::PullRequestRef, String)>, CliError> {
    if !selection.runs_a_workflow() {
        return Ok(None);
    }
    let Some(named) = reference.pull_request() else {
        return Ok(None);
    };
    let github = config.github.as_ref().ok_or_else(|| Unconfigured {
        capability: selection.id(),
        missing: "[github]",
        path: config_path.display().to_string(),
    })?;
    let served = github.repo.to_string();
    match named.full_name().eq_ignore_ascii_case(&served) {
        true => Ok(Some((named, served))),
        false => Err(ForeignPullRequest {
            reference: reference.as_str().to_string(),
            named: named.full_name(),
            served,
        }
        .into()),
    }
}

async fn open_on_the_served_repository(
    named: &fiddle_core::PullRequestRef,
    served: &str,
    forge: &Forge,
    cancel: &CancellationToken,
) -> Result<fiddle_runtime::github::PullRequestFacts, CliError> {
    let pull_request = format!("{served}#{}", named.number);
    let unread = |reason: String| PullRequestUnread {
        pull_request: pull_request.clone(),
        reason,
    };
    let gh = forge
        .ctx
        .gh_client()
        .map_err(|error| unread(error.to_string()))?;
    let facts = fiddle_runtime::github::read_pull_request(gh, served, named.number, cancel)
        .await
        .map_err(|error| unread(error.to_string()))?;
    let refused = |reason: String, remedy: &str| PullRequestRefused {
        pull_request: pull_request.clone(),
        reason,
        remedy: remedy.to_string(),
    };
    let nothing_to_do = "a pull request that is no longer open takes no change; mention \
                         `@fiddle-ai` on an open one";
    if facts.merged {
        return Err(refused(
            "is merged, so there is nothing to do".to_string(),
            nothing_to_do,
        )
        .into());
    }
    if !facts.open {
        return Err(refused(
            "is closed, so there is nothing to do".to_string(),
            nothing_to_do,
        )
        .into());
    }
    match facts.head_repo.as_deref() {
        Some(head) if head.eq_ignore_ascii_case(served) => Ok(facts),
        Some(fork) => Err(refused(
            format!(
                "has its head branch `{}` in {fork}, and fiddle cannot push to a fork",
                facts.head_ref
            ),
            "push the branch to the repository this deployment serves and open the pull \
             request from there",
        )
        .into()),
        None => Err(refused(
            format!(
                "has its head branch `{}` in a repository that no longer exists, so there is \
                 no branch to push to",
                facts.head_ref
            ),
            "push the branch to the repository this deployment serves and open the pull \
             request from there",
        )
        .into()),
    }
}

fn qualifies_a_ticket(selection: Selection, reference: &InvocationRef) -> bool {
    selection == Selection::Toil && reference.scheme() == InvocationScheme::Jira
}

fn gate_refusal(
    config: &config::Config,
    selection: Selection,
    reference: &InvocationRef,
    observed: &WorkStateView,
) -> Option<Refusal> {
    if !qualifies_a_ticket(selection, reference) {
        return None;
    }
    let ticket = observed.work_item.value()?;
    fiddle_runtime::toil::deterministic(
        &facts_of(ticket, config),
        &config::toil_bounds(config).eligibility,
    )
    .refused()
    .cloned()
}

fn facts_of(ticket: &fiddle_core::WorkItemState, config: &config::Config) -> TicketFacts {
    TicketFacts {
        id: ticket.id.clone(),
        revision: ticket.revision.clone(),
        issue_type: ticket.issue_type.clone().unwrap_or_default(),
        labels: ticket.labels.clone(),
        repository: config.github.as_ref().map(|github| github.repo.to_string()),
        summary: ticket.summary.clone().unwrap_or_default(),
        description: ticket.description.clone(),
        comments: ticket.comments.clone(),
    }
}

async fn qualified(
    config: &config::Config,
    config_path: &Path,
    selection: Selection,
    reference: &InvocationRef,
    work_items: &dyn WorkItemPort,
    meter: &ModelMeter,
    cancel: &CancellationToken,
) -> Result<Option<Eligible>, CliError> {
    if !qualifies_a_ticket(selection, reference) {
        return Ok(None);
    }

    let observed = work_items.observe(reference.value(), cancel).await;
    let Some(ticket) = observed.value() else {
        return Err(TicketUnread {
            work_item: reference.value().to_string(),
            reason: match &observed {
                fiddle_core::Observation::Unavailable { source, reason } => {
                    format!("{source} answered: {reason}")
                }
                other => format!("the tracker answered {other:?}"),
            },
        }
        .into());
    };

    let qualification = match fiddle_runtime::toil::deterministic(
        &facts_of(ticket, config),
        &config::toil_bounds(config).eligibility,
    ) {
        fiddle_runtime::toil::Deterministic::Refused(refusal) => {
            fiddle_runtime::toil::Qualification::Refused(refusal)
        }
        fiddle_runtime::toil::Deterministic::Reached(reached) => {
            let agent = config.agent.as_ref().ok_or_else(|| Unconfigured {
                capability: selection.id(),
                missing: "[agent]",
                path: config_path.display().to_string(),
            })?;
            let gateway = model_client(agent)?;
            let review = fiddle_runtime::toil::ModelReview::new(
                metered(gateway.model, agent, "toil_review", meter),
                fiddle_runtime::toil::ReviewBounds {
                    max_tokens: agent.max_tokens,
                    deadline: agent.deadline.as_duration(),
                },
                gateway.redaction,
            );
            fiddle_runtime::toil::review_of(reached, &review).await
        }
    };
    match qualification {
        fiddle_runtime::toil::Qualification::Unreachable(unreachable) => Err(
            CliError::ReviewUnreachable(ReviewUnreachable(unreachable.named())),
        ),
        fiddle_runtime::toil::Qualification::Eligible(admitted) => Ok(Some(admitted)),
        fiddle_runtime::toil::Qualification::Refused(refusal) => {
            let tracker = tracker_client(config, config_path, reference)?;
            let unforged = config::PolicyTable::default();
            let untimed = config::ReadRetryTable::default();
            let trace = AttemptTrace::new();
            let told = match tracker {
                Some(http) => {
                    let ctx = EffectContext::tracking(
                        http,
                        config_path
                            .parent()
                            .unwrap_or_else(|| Path::new("."))
                            .to_path_buf(),
                        cancel.clone(),
                    );
                    let policy: &dyn DeploymentPolicy = match config.github.as_ref() {
                        Some(github) => &github.policy,
                        None => &unforged,
                    };
                    let read_retry = match config.github.as_ref() {
                        Some(github) => github.read_retry.as_read_retry(),
                        None => untimed.as_read_retry(),
                    };
                    let executor = Executor::new(
                        fiddle_core::TOIL,
                        config.project.name.clone(),
                        reference.as_str(),
                        policy,
                        &ctx,
                        &trace,
                        read_retry,
                    );
                    publish_refusal(
                        &executor,
                        &config.project.name,
                        reference,
                        &refusal,
                        ticket.revision.as_deref(),
                    )
                    .await
                }
                None => Err(JiraError::Unconfigured.into()),
            };
            match told {
                Ok(receipt) => eprintln!(
                    "{}",
                    render::refusal_published(
                        &refusal.work_item,
                        &receipt.effect_id.0,
                        receipt.external_ref.as_deref(),
                    )
                ),
                Err(reason) => eprintln!(
                    "{}",
                    render::refusal_unpublished(&refusal.work_item, &reason)
                ),
            }
            Err(Ineligible::of(&refusal).into())
        }
    }
}

fn build_identity() -> FiddleBuild {
    FiddleBuild::new(env!("CARGO_PKG_VERSION"), env!("FIDDLE_SOURCE_REVISION"))
}

fn resolve_credential(
    purpose: CredentialPurpose,
    variable: &str,
) -> Result<String, CredentialAbsent> {
    std::env::var(variable).map_err(|_| CredentialAbsent {
        purpose,
        variable: variable.to_string(),
    })
}

const MODEL_ENDPOINT: &str = "agent.base_url";

fn resolve_named(
    key: &'static str,
    value: &config::WrittenOrNamed,
) -> Result<String, NamedValueAbsent> {
    match value {
        config::WrittenOrNamed::Written(written) => Ok(written.clone()),
        config::WrittenOrNamed::Named(variable) => std::env::var(variable)
            .ok()
            .filter(|resolved| !resolved.trim().is_empty())
            .ok_or_else(|| NamedValueAbsent {
                key,
                variable: variable.clone(),
            }),
    }
}

fn transcripts(
    report_dir: &Path,
    reference: &InvocationRef,
) -> Result<Option<Transcripts>, CliError> {
    let asked = std::env::var(transcript::SWITCH).ok();
    if !transcript::requested(asked.as_deref()).map_err(TranscriptSwitchUnknown)? {
        return Ok(None);
    }
    let name = format!(
        "{}-{}",
        reference.slug(),
        fiddle_runtime::evidence::mint_attempt_id().0
    );
    Ok(Some(Transcripts::under(report_dir, &name)))
}

fn model_client(agent: &config::Agent) -> Result<fiddle_runtime::Gateway, CliError> {
    let base_url = resolve_named(MODEL_ENDPOINT, &agent.base_url)?;
    let credential = resolve_credential(CredentialPurpose::Model, &agent.api_key.env)?;
    fiddle_runtime::completion_model(
        agent.protocol,
        agent.thinking,
        &base_url,
        credential,
        &agent.api_key.env,
        &agent.model,
    )
    .map_err(|error| CliError::Gateway(GatewayUnavailable(error)))
}

fn metered(
    model: fiddle_runtime::GatewayModel,
    agent: &config::Agent,
    role: &str,
    meter: &ModelMeter,
) -> MeteredModel<fiddle_runtime::GatewayModel> {
    MeteredModel::wrapping(model, role, &agent.model, meter)
}

fn ledger_exporter(ledger: &config::Ledger, rule: fiddle_core::DeploymentRule) -> Exporter {
    let endpoint =
        resolve_named("ledger.endpoint", &ledger.endpoint).map_err(|absent| absent.to_string());
    let token = std::env::var(&ledger.token.env)
        .ok()
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "the ledger token is named by {}, and that variable is unset or empty",
                ledger.token.env
            )
        });
    Exporter::new(
        endpoint,
        token,
        ledger.timeout.as_duration(),
        ledger.resolved_spool().map(|(path, _)| path),
        rule,
    )
}

async fn ledger_identity(
    ledger: &config::Ledger,
) -> Result<fiddle_runtime::ledger::FactoryIdentity, LedgerIdentity> {
    ledger_exporter(ledger, fiddle_core::DeploymentRule::Allow)
        .identity()
        .await
        .map_err(|refused| LedgerIdentity {
            endpoint: match &ledger.endpoint {
                config::WrittenOrNamed::Written(written)
                    if !fiddle_runtime::ledger::names_userinfo(written) =>
                {
                    written.clone()
                }
                config::WrittenOrNamed::Written(_) => "the configured URL".to_string(),
                config::WrittenOrNamed::Named(variable) => format!("the URL in {variable}"),
            },
            reason: refused.reason,
            retryable: refused.retryable,
        })
}

fn cancel_on_interrupt(token: &CancellationToken) {
    let token = token.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        eprintln!("interrupted; stopping the attempt (interrupt again to exit immediately)");
        token.cancel();
        if tokio::signal::ctrl_c().await.is_ok() {
            std::process::exit(EXIT_INTERRUPTED);
        }
    });
}

struct Forge {
    ctx: EffectContext,
    trace: AttemptTrace,
    publishing: Option<Publishing>,
}

struct Publishing {
    head_sha: String,
    workflow: String,
}

async fn resolve_forge(
    config: &config::Config,
    config_path: &Path,
    cancel: &CancellationToken,
    selection: Selection,
    reference: &InvocationRef,
) -> Result<Forge, CliError> {
    let missing = |missing: &'static str| Unconfigured {
        capability: selection.id(),
        missing,
        path: config_path.display().to_string(),
    };
    let unusable = |key: &'static str, path: &Path, reason: String| PathUnusable {
        key,
        path: path.display().to_string(),
        reason,
    };

    let github = config.github.as_ref().ok_or_else(|| missing("[github]"))?;
    let (work, workflow): (PathBuf, Option<String>) = match selection {
        Selection::Publish => (
            github
                .work
                .as_ref()
                .ok_or_else(|| missing("github.work"))?
                .clone(),
            Some(
                github
                    .workflow
                    .clone()
                    .ok_or_else(|| missing("github.workflow"))?,
            ),
        ),
        Selection::Propose
        | Selection::Mitigate
        | Selection::Toil
        | Selection::Checks
        | Selection::PullRequest => {
            let workspace = config
                .workspace
                .as_ref()
                .ok_or_else(|| missing("[workspace]"))?;
            (
                fiddle_runtime::attempt_worktree(
                    &workspace.root,
                    &config.project.name,
                    &reference.as_str(),
                ),
                None,
            )
        }
        Selection::Mark | Selection::Repair => return Err(missing("[github]").into()),
    };

    let credential = resolve_credential(CredentialPurpose::Forge, &github.token.env)?;
    let timeout = github.timeout.as_duration();
    let gh = GhCli::new(
        PathBuf::from(&github.cli.program),
        github.cli.args.clone(),
        credential.clone(),
        &github.token.env,
        github.config_dir.clone(),
        timeout,
    );
    let git = GitCli::new(github.git.clone(), credential, &github.token.env, timeout);

    std::fs::create_dir_all(&github.config_dir)
        .map_err(|e| unusable("github.config_dir", &github.config_dir, e.to_string()))?;

    let publishing = match workflow {
        Some(workflow) => Some(Publishing {
            head_sha: git
                .head_sha(&work, cancel)
                .await
                .map_err(|e| unusable("github.work", &work, e.to_string()))?,
            workflow,
        }),
        None => None,
    };

    let ctx = EffectContext::new(gh, git, work, cancel.clone());
    let ctx = match tracker_client(config, config_path, reference)? {
        Some(client) => ctx.with_jira(client),
        None => ctx,
    };

    Ok(Forge {
        ctx,
        trace: AttemptTrace::new(),
        publishing,
    })
}

fn build_capability<'a>(
    selection: Selection,
    config: &'a config::Config,
    config_path: &Path,
    cancel: &CancellationToken,
    reference: &InvocationRef,
    resolved: Resolved<'a>,
) -> Result<Box<dyn Capability + 'a>, CliError> {
    let Resolved {
        forge,
        transcripts,
        workflow: selected,
        qualification,
        pull_request,
        meter,
    } = resolved;
    let missing = |missing: &'static str| Unconfigured {
        capability: selection.id(),
        missing,
        path: config_path.display().to_string(),
    };

    match selection {
        Selection::Mark => Ok(Box::new(StubMark::new(
            &config.stub.root,
            &config.project.name,
        ))),
        Selection::Publish => {
            let github = config.github.as_ref().ok_or_else(|| missing("[github]"))?;
            let forge = forge.ok_or_else(|| missing("[github]"))?;
            let publishing = forge
                .publishing
                .as_ref()
                .ok_or_else(|| missing("github.work"))?;

            let executor = Executor::new(
                fiddle_core::PUBLISH_CHANGE,
                config.project.name.clone(),
                reference.as_str(),
                &github.policy,
                &forge.ctx,
                &forge.trace,
                github.read_retry.as_read_retry(),
            );

            Ok(Box::new(PublishChange::new(
                executor,
                PublishConfig {
                    repo: github.repo.to_string(),
                    head_owner: github.repo.owner.clone(),
                    base: github.base.clone(),
                    head_sha: publishing.head_sha.clone(),
                    title: format!("{}: {}", config.project.name, reference.as_str()),
                    body: format!(
                        "Opened by fiddle for {} in project {}.\n\n\
                         This branch and this pull request are named after the \
                         effect identity fiddle derives from that pair, so a \
                         later attempt at the same work finds them rather than \
                         creating a second set.\n",
                        reference.as_str(),
                        config.project.name,
                    ),
                    workflow: publishing.workflow.clone(),
                    required_checks: github.required_checks.clone(),
                    stub_root: config.stub.root.clone(),
                    project: config.project.name.clone(),
                },
            )))
        }
        Selection::Repair => {
            let agent = config.agent.as_ref().ok_or_else(|| missing("[agent]"))?;
            let workspace = config
                .workspace
                .as_ref()
                .ok_or_else(|| missing("[workspace]"))?;
            let fixture = workspace
                .fixture
                .as_ref()
                .ok_or_else(|| missing("workspace.fixture"))?;
            let check = workspace
                .check
                .as_ref()
                .ok_or_else(|| missing("workspace.check"))?;

            let gateway = model_client(agent)?;

            let config::Isolation::GitWorktree = workspace.isolation;
            let config::Cleanup::Always = workspace.cleanup;

            Ok(Box::new(FixtureRepair::new(
                metered(gateway.model, agent, selection.id().0, meter),
                RepairConfig {
                    fixture: fixture.clone(),
                    workspace_root: workspace.root.clone(),
                    stub_root: config.stub.root.clone(),
                    project: config.project.name.clone(),
                    check: WorkspaceCommand {
                        program: check.program.clone(),
                        args: check.args.clone(),
                        timeout: workspace.command_timeout.as_duration(),
                    },
                    commands: declared_commands(workspace),
                    command_timeout: workspace.command_timeout.as_duration(),
                    budget: AgentBudget {
                        max_turns: agent.max_turns,
                        max_tokens: agent.max_tokens,
                        max_tokens_total: agent.max_tokens_total,
                        deadline: agent.deadline.as_duration(),
                        max_changed_files: agent.max_changed_files,
                        tool_timeout: agent.tool_timeout.as_duration(),
                    },
                    redaction: gateway.redaction,
                    transcripts: transcripts.cloned(),
                    cancel: cancel.clone(),
                },
            )))
        }

        Selection::Propose => {
            let github = config.github.as_ref().ok_or_else(|| missing("[github]"))?;
            let deciders = config::deciders(config);
            if deciders.is_empty() {
                return Err(missing("[github.decision]").into());
            }
            let agent = config.agent.as_ref().ok_or_else(|| missing("[agent]"))?;
            let workspace = config
                .workspace
                .as_ref()
                .ok_or_else(|| missing("[workspace]"))?;
            let fixture = workspace
                .fixture
                .as_ref()
                .ok_or_else(|| missing("workspace.fixture"))?;
            let check = workspace
                .check
                .as_ref()
                .ok_or_else(|| missing("workspace.check"))?;
            let forge = forge.ok_or_else(|| missing("[github]"))?;

            let gateway = model_client(agent)?;

            let config::Isolation::GitWorktree = workspace.isolation;
            let config::Cleanup::Always = workspace.cleanup;

            let executor = Executor::new(
                fiddle_core::PROPOSE_CHANGE,
                config.project.name.clone(),
                reference.as_str(),
                &github.policy,
                &forge.ctx,
                &forge.trace,
                github.read_retry.as_read_retry(),
            );

            Ok(Box::new(ProposeChange::new(
                executor,
                &forge.ctx,
                &forge.trace,
                metered(gateway.model, agent, selection.id().0, meter),
                ProposeConfig {
                    repo: github.repo.to_string(),
                    head_owner: github.repo.owner.clone(),
                    base: github.base.clone(),
                    title: format!("{}: {}", config.project.name, reference.as_str()),
                    body: format!(
                        "Opened by fiddle for {} in project {}, as a draft.\n\n\
                         The change was produced by one bounded attempt and passed \
                         the check this deployment configured. Marking it ready for \
                         review is the step fiddle will not take on its own: it \
                         asks in a comment below and acts only on a reply from \
                         somebody this deployment nominated.\n",
                        reference.as_str(),
                        config.project.name,
                    ),
                    project: config.project.name.clone(),
                    fixture: fixture.clone(),
                    workspace_root: workspace.root.clone(),
                    stub_root: config.stub.root.clone(),
                    check: WorkspaceCommand {
                        program: check.program.clone(),
                        args: check.args.clone(),
                        timeout: workspace.command_timeout.as_duration(),
                    },
                    commands: declared_commands(workspace),
                    command_timeout: workspace.command_timeout.as_duration(),
                    budget: AgentBudget {
                        max_turns: agent.max_turns,
                        max_tokens: agent.max_tokens,
                        max_tokens_total: agent.max_tokens_total,
                        deadline: agent.deadline.as_duration(),
                        max_changed_files: agent.max_changed_files,
                        tool_timeout: agent.tool_timeout.as_duration(),
                    },
                    redaction: gateway.redaction,
                    transcripts: transcripts.cloned(),
                    deciders,
                    interpretation: interpretation_bounds(agent),
                    author: github.author.as_ref().map(config::Author::resolved),
                    cancel: cancel.clone(),
                },
            )))
        }

        Selection::Mitigate => {
            let github = config.github.as_ref().ok_or_else(|| missing("[github]"))?;
            let scanner = config
                .scanner
                .as_ref()
                .ok_or_else(|| missing("[scanner]"))?;
            let sweep = config
                .orchestration
                .as_ref()
                .and_then(|orchestration| orchestration.cve.as_ref())
                .ok_or_else(|| missing("[orchestration.cve]"))?;
            let agent = config.agent.as_ref().ok_or_else(|| missing("[agent]"))?;
            let workspace = config
                .workspace
                .as_ref()
                .ok_or_else(|| missing("[workspace]"))?;
            let Some(check) = workspace.checks.first() else {
                return Err(missing("[[workspace.checks]]").into());
            };
            let forge = forge.ok_or_else(|| missing("[github]"))?;

            let gateway = model_client(agent)?;

            let config::Isolation::GitWorktree = workspace.isolation;
            let config::Cleanup::Always = workspace.cleanup;

            let scans = config.report.dir.join("scan");
            let rescans = config.report.dir.join("rescan");

            let executor = Executor::new(
                fiddle_core::CVE_MITIGATE,
                config.project.name.clone(),
                reference.as_str(),
                &github.policy,
                &forge.ctx,
                &forge.trace,
                github.read_retry.as_read_retry(),
            );

            Ok(Box::new(fiddle_runtime::CveMitigate::new(
                executor,
                &forge.ctx,
                fiddle_runtime::Wizcli::new(
                    PathBuf::from(&scanner.cli.program),
                    scanner.cli.args.clone(),
                    scans,
                    scanner.timeout.as_duration(),
                    cancel.clone(),
                ),
                metered(gateway.model, agent, selection.id().0, meter),
                fiddle_runtime::MitigateConfig {
                    repo: github.repo.to_string(),
                    head_owner: github.repo.owner.clone(),
                    base: github.base.clone(),
                    title: sweep.title.clone(),
                    settle: sweep.settle.as_duration(),
                    project: config.project.name.clone(),
                    stub_root: config.stub.root.clone(),
                    tree: workspace
                        .fixture
                        .as_ref()
                        .ok_or_else(|| missing("workspace.fixture"))?
                        .clone(),
                    workspace_root: workspace.root.clone(),
                    image: sweep.image.clone(),
                    severities: sweep.severities.clone(),
                    scratch: rescans,
                    checks: workspace
                        .checks
                        .iter()
                        .map(|check| fiddle_runtime::evaluate::Check {
                            program: check.program.clone(),
                            args: check.args.clone(),
                            success: match check.success {
                                config::Success::ExitZero => {
                                    fiddle_runtime::evaluate::Success::ExitZero
                                }
                                config::Success::ExitZeroAndNoOutput => {
                                    fiddle_runtime::evaluate::Success::ExitZeroAndNoOutput
                                }
                                config::Success::ArtefactWritten => {
                                    fiddle_runtime::evaluate::Success::ArtefactWritten
                                }
                            },
                        })
                        .collect(),
                    check: WorkspaceCommand {
                        program: check.program.clone(),
                        args: check.args.clone(),
                        timeout: workspace.command_timeout.as_duration(),
                    },
                    commands: declared_commands(workspace),
                    budget: AgentBudget {
                        max_turns: agent.max_turns,
                        max_tokens: agent.max_tokens,
                        max_tokens_total: agent.max_tokens_total,
                        deadline: agent.deadline.as_duration(),
                        max_changed_files: agent.max_changed_files,
                        tool_timeout: agent.tool_timeout.as_duration(),
                    },
                    redaction: gateway.redaction,
                    transcripts: transcripts.cloned(),
                    command_timeout: workspace.command_timeout.as_duration(),
                    findings: fiddle_runtime::cve::verdict::Budget::of(sweep.max_findings),
                    max_attempts: u32::try_from(agent.max_capability_attempts).unwrap_or(u32::MAX),
                    report_dir: config.report.dir.clone(),
                    today: fiddle_runtime::capability::cve::today_utc(),
                    filing: config
                        .jira
                        .as_ref()
                        .and_then(|jira| jira.filing.as_ref().map(config::JiraFiling::resolved)),
                    author: github.author.as_ref().map(config::Author::resolved),
                    account: github.account.clone(),
                    cancel: cancel.clone(),
                },
            )))
        }

        Selection::Toil | Selection::Checks | Selection::PullRequest => {
            let (capability_id, stage, named) = workflow_of(selection);
            let SelectedWorkflow { document, workflow } =
                selected.ok_or_else(|| WorkflowDocumentUnusable {
                    path: workflows_root(config_path)
                        .join(named)
                        .display()
                        .to_string(),
                    reason: "this build reads the document before it resolves a \
                             credential, and nothing read it"
                        .to_string(),
                })?;

            let github = config.github.as_ref().ok_or_else(|| missing("[github]"))?;
            let agent = config.agent.as_ref().ok_or_else(|| missing("[agent]"))?;
            let workspace = config
                .workspace
                .as_ref()
                .ok_or_else(|| missing("[workspace]"))?;
            let fixture = workspace
                .fixture
                .as_ref()
                .ok_or_else(|| missing("workspace.fixture"))?;
            let check = workspace
                .check
                .as_ref()
                .ok_or_else(|| missing("workspace.check"))?;
            let forge = forge.ok_or_else(|| missing("[github]"))?;

            let gateway = model_client(agent)?;

            let worktree = fiddle_runtime::attempt_worktree(
                &workspace.root,
                &config.project.name,
                &reference.as_str(),
            );
            let root = worktree.parent().unwrap_or(&workspace.root);
            let leaf = fiddle_core::AttemptId(
                worktree
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
            );
            let isolated = Arc::new(
                fiddle_runtime::workspace::Workspace::create(fixture, root, &leaf, cancel.clone())
                    .map_err(|error| PathUnusable {
                        key: "workspace.fixture",
                        path: fixture.display().to_string(),
                        reason: error.to_string(),
                    })?,
            );

            let executor = Executor::new(
                capability_id,
                config.project.name.clone(),
                reference.as_str(),
                &github.policy,
                &forge.ctx,
                &forge.trace,
                github.read_retry.as_read_retry(),
            );

            let capability = WorkflowCapability::new(
                capability_id,
                stage,
                workflow,
                executor,
                match pull_request {
                    Some(facts) => StepParams {
                        repo: Some(github.repo.to_string()),
                        head_owner: Some(github.repo.owner.clone()),
                        branch: Some(facts.head_ref),
                        base: Some(facts.base_ref),
                        title: Some(facts.title),
                        pull_request: Some(facts.number),
                        mention: Some(github.handle().unwrap_or(MENTION).to_string()),
                        account: github.account.clone(),
                        author: github.author.as_ref().map(config::Author::resolved),
                        ..StepParams::for_capability(capability_id)
                    },
                    None => StepParams {
                        repo: Some(github.repo.to_string()),
                        head_owner: Some(github.repo.owner.clone()),
                        branch: Some(fiddle_runtime::toil::branch(
                            &github.branch_prefix,
                            reference.value(),
                        )),
                        base: Some(github.base.clone()),
                        title: Some(fiddle_runtime::toil::pull_request_title(
                            reference.value(),
                            None,
                        )),
                        body: Some(render::opened_by_fiddle(
                            reference,
                            &config.project.name,
                            &document,
                        )),
                        draft: true,
                        account: github.account.clone(),
                        author: github.author.as_ref().map(config::Author::resolved),
                        ..StepParams::for_capability(capability_id)
                    },
                },
                WorkflowPorts {
                    model: metered(gateway.model, agent, selection.id().0, meter),
                    host: ToolHost {
                        workspace: isolated,
                        cancel: cancel.clone(),
                        check: WorkspaceCommand {
                            program: check.program.clone(),
                            args: check.args.clone(),
                            timeout: workspace.command_timeout.as_duration(),
                        },
                        commands: declared_commands(workspace),
                        command_timeout: workspace.command_timeout.as_duration(),
                        receipts: Arc::new(Mutex::new(ToolReceipts::default())),
                    },
                    budget: AgentBudget {
                        max_turns: agent.max_turns,
                        max_tokens: agent.max_tokens,
                        max_tokens_total: agent.max_tokens_total,
                        deadline: agent.deadline.as_duration(),
                        max_changed_files: agent.max_changed_files,
                        tool_timeout: agent.tool_timeout.as_duration(),
                    },
                    redaction: gateway.redaction,
                    transcripts: transcripts.cloned(),
                    prompts: workflows_root(config_path).join(PROMPTS_DIR),
                    stub_root: config.stub.root.clone(),
                },
            )
            .map_err(|refusal| WorkflowUnrunnable {
                path: document.display().to_string(),
                reason: refusal.to_string(),
            })?
            .bounded_by(config::toil_bounds(config).scope);
            let capability = match qualification {
                Some(admitted) => capability.qualified_by(admitted),
                None => capability,
            };

            Ok(Box::new(capability))
        }
    }
}

fn declared_commands(workspace: &config::Workspace) -> std::sync::Arc<Vec<DeclaredCommand>> {
    std::sync::Arc::new(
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
    )
}

fn interpretation_bounds(agent: &config::Agent) -> InterpretationBounds {
    InterpretationBounds {
        max_reply_bytes: 4_096,
        max_tokens: agent.max_tokens,
        deadline: agent.deadline.as_duration(),
    }
}

fn unrunnable_cve(config: &config::Config) -> Option<&'static str> {
    config.orchestration.as_ref()?.cve.as_ref()?;

    if config.github.is_none() {
        return Some("[github]");
    }
    if config.scanner.is_none() {
        return Some("[scanner]");
    }
    if config.agent.is_none() {
        return Some("[agent]");
    }
    let workspace = config.workspace.as_ref()?;
    if workspace.checks.is_empty() {
        return Some("[[workspace.checks]]");
    }
    if workspace.fixture.is_none() {
        return Some("workspace.fixture");
    }
    None
}

fn routed(path: &Path) -> Result<bool, CliError> {
    match factory::route(path) {
        factory::Route::Factory => Ok(true),
        factory::Route::Legacy => Ok(false),
        factory::Route::Unloaded => {
            config::load(path)?;
            Ok(false)
        }
    }
}

async fn dispatch(cli: &cli::Cli) -> Result<RunOutcome, CliError> {
    match &cli.command {
        cli::Command::Config { action } => match action {
            cli::ConfigCommand::Check { json, capability } => {
                let config = config::load(&cli.config)?;
                let asked = match capability.as_deref() {
                    Some(requested) => Some(Selection::parse(requested)?),
                    None => None,
                };
                if let Some(absent) = asked
                    .is_some_and(Selection::sweeps)
                    .then(|| unrunnable_cve(&config))
                    .flatten()
                {
                    return Err(Unconfigured {
                        capability: fiddle_core::CVE_MITIGATE,
                        missing: absent,
                        path: cli.config.display().to_string(),
                    }
                    .into());
                }
                if let Some(factory) = &config.factory {
                    if let Some(store) = &factory.record {
                        store.reach(&factory.record_prefix, &config).await?;
                    }
                }
                let identity = match &config.ledger {
                    Some(ledger) => Some(ledger_identity(ledger).await?),
                    None => None,
                };
                if *json {
                    println!("{}", render::config_check_json(&config, identity.as_ref()));
                } else {
                    println!("{}", render::config_check_human(&config, identity.as_ref()));
                }
                Ok(RunOutcome::Completed)
            }
        },
        cli::Command::Pilot {
            manifest,
            evidence,
            root,
            capture,
        } => {
            let config = config::load(&cli.config)?;
            let cancel = CancellationToken::new();
            cancel_on_interrupt(&cancel);
            println!(
                "{}",
                factory::pilot::pilot(&config, manifest, evidence, root, *capture, &cancel).await?
            );
            Ok(RunOutcome::Completed)
        }
        cli::Command::Budget { action } => {
            if !routed(&cli.config)? {
                return Err(factory::FactoryError::BudgetUnserved {
                    path: cli.config.display().to_string(),
                }
                .into());
            }
            println!(
                "{}",
                factory::budget(&factory::BUILT_IN, &cli.config, action).await?
            );
            Ok(RunOutcome::Completed)
        }
        cli::Command::Inspect {
            invocation_ref,
            capability,
            input,
            json,
        } => {
            let reference = reference_from(invocation_ref)?;
            if routed(&cli.config)? {
                let config = config::load(&cli.config)?;
                println!(
                    "{}",
                    factory::inspect(
                        &factory::BUILT_IN,
                        &config,
                        &cli.config,
                        &reference,
                        capability.as_deref(),
                        input.as_deref(),
                        *json,
                    )
                    .await?
                );
                return Ok(RunOutcome::Completed);
            }
            let selection = Selection::resolve(capability.as_deref(), &reference)?;
            only_pull_request_works_a_pull_request(selection, &reference)?;
            let config = config::load(&cli.config)?;
            if input.is_some() {
                return Err(factory::FactoryError::InputWithoutFactory {
                    path: cli.config.display().to_string(),
                }
                .into());
            }
            let cancel = CancellationToken::new();
            cancel_on_interrupt(&cancel);
            let observed = observe(&config, &cli.config, &reference, &cancel).await?;
            let expected_marker =
                fiddle_core::correlation_key(&config.project.name, &reference.as_str());
            let assessment = fiddle_core::assess(&observed, &expected_marker);
            let next_action = fiddle_core::derive_next(&observed, &expected_marker, selection.id());
            let would_refuse = gate_refusal(&config, selection, &reference, &observed)
                .map(|refusal| not_work_this_build_takes_on(&refusal));
            if *json {
                println!(
                    "{}",
                    render::inspect_json(
                        &reference,
                        &observed,
                        &assessment,
                        &next_action,
                        would_refuse.as_deref()
                    )
                );
            } else {
                println!(
                    "{}",
                    render::inspect_human(
                        &reference,
                        &observed,
                        &assessment,
                        &next_action,
                        would_refuse.as_deref()
                    )
                );
            }
            Ok(RunOutcome::Completed)
        }

        cli::Command::Run {
            invocation_ref,
            mode,
            capability,
            input,
            json,
        } => {
            let reference = reference_from(invocation_ref)?;
            if routed(&cli.config)? {
                let config = config::load(&cli.config)?;
                if capability.as_deref() == Some(fiddle_runtime::cve::sweep::SWEEP) {
                    let recording = factory::transcripts(&config, &reference)?;
                    let log = factory::RunLog::new();
                    let swept = factory::sweep::sweep(
                        &factory::BUILT_IN,
                        &config,
                        &cli.config,
                        &reference,
                        input.as_deref(),
                        &log,
                        recording.clone(),
                    )
                    .await;
                    if let Some(note) = recording.as_ref().and_then(render::transcript_note) {
                        eprintln!("{note}");
                    }
                    let ended = match &swept {
                        Ok(report) => report
                            .ran
                            .clone()
                            .filter(|_| !report.refused || spent(&log)),
                        Err(error) => spent_before(error, &log),
                    };
                    let export = match (&ended, log.capability()) {
                        (Some(outcome), Some(capability)) => Some(
                            observed_export(&config, capability, &reference, outcome, &log).await,
                        ),
                        _ => None,
                    };
                    let swept = match swept {
                        Ok(swept) => swept,
                        Err(error) => {
                            if let Some(export) = &export {
                                eprintln!("{}", render::export_note(export));
                            }
                            return Err(error.into());
                        }
                    };
                    match *json {
                        true => println!("{}", render::sweep_json(&swept, export.as_ref())),
                        false => {
                            println!("{}", render::sweep_human(&swept));
                            if let Some(export) = &export {
                                println!("{}", render::export_note(export));
                            }
                        }
                    }
                    let outcome = swept.sweep.outcome.clone();
                    render::rejection(&outcome);
                    return Ok(outcome);
                }
                let recording = factory::transcripts(&config, &reference)?;
                let log = factory::RunLog::new();
                let ran = factory::run_logged(
                    &factory::BUILT_IN,
                    &config,
                    &cli.config,
                    &reference,
                    capability.as_deref(),
                    input.as_deref(),
                    &log,
                    recording.clone(),
                )
                .await;
                if let Some(note) = recording.as_ref().and_then(render::transcript_note) {
                    eprintln!("{note}");
                }
                let ended = match &ran {
                    Ok(report) => Some(report.outcome()),
                    Err(error) => spent_before(error, &log),
                };
                let export = match (&ended, log.capability()) {
                    (Some(outcome), Some(capability)) => {
                        Some(observed_export(&config, capability, &reference, outcome, &log).await)
                    }
                    _ => None,
                };
                let report = match ran {
                    Ok(report) => report,
                    Err(error) => {
                        if let Some(export) = &export {
                            eprintln!("{}", render::export_note(export));
                        }
                        return Err(error.into());
                    }
                };
                match *json {
                    true => println!("{}", render::factory_run_json(&report, export.as_ref())),
                    false => {
                        println!("{}", render::factory_run_human(&report));
                        if let Some(export) = &export {
                            println!("{}", render::export_note(export));
                        }
                    }
                }
                let outcome = report.outcome();
                render::rejection(&outcome);
                return Ok(outcome);
            }
            let selection = Selection::resolve(capability.as_deref(), &reference)?;
            only_pull_request_works_a_pull_request(selection, &reference)?;
            let config = config::load(&cli.config)?;
            if input.is_some() {
                return Err(factory::FactoryError::InputWithoutFactory {
                    path: cli.config.display().to_string(),
                }
                .into());
            }
            let named = served_pull_request(&config, &cli.config, selection, &reference)?;
            let document = selected_workflow(selection, &cli.config)?;

            let recording = transcripts(&config.report.dir, &reference)?;

            let cancel = CancellationToken::new();
            cancel_on_interrupt(&cancel);
            let (work_items, changes) = ports(&config, &cli.config, &reference)?;
            let meter = ModelMeter::new();
            let qualification = qualified(
                &config,
                &cli.config,
                selection,
                &reference,
                work_items.as_ref(),
                &meter,
                &cancel,
            )
            .await?;
            let forge = match selection {
                Selection::Publish
                | Selection::Propose
                | Selection::Mitigate
                | Selection::Toil
                | Selection::Checks
                | Selection::PullRequest => {
                    Some(resolve_forge(&config, &cli.config, &cancel, selection, &reference).await?)
                }
                Selection::Mark | Selection::Repair => None,
            };
            let pull_request = match (named, forge.as_ref()) {
                (Some((named, served)), Some(forge)) => {
                    Some(open_on_the_served_repository(&named, &served, forge, &cancel).await?)
                }
                _ => None,
            };
            let selected = build_capability(
                selection,
                &config,
                &cli.config,
                &cancel,
                &reference,
                Resolved {
                    forge: forge.as_ref(),
                    transcripts: recording.as_ref(),
                    workflow: document,
                    qualification,
                    pull_request,
                    meter: &meter,
                },
            )?;
            let started = std::time::SystemTime::now();
            let record = fiddle_runtime::attempt(&AttemptContext {
                project: &config.project.name,
                reference: &reference,
                mode: *mode,
                build: build_identity(),
                report_dir: &config.report.dir,
                work_items: work_items.as_ref(),
                changes: changes.as_ref(),
                capability: selected.as_ref(),
                trace: forge.as_ref().map(|forge| &forge.trace),
                meter: Some(&meter),
                cancel: &cancel,
            })
            .await;
            let finished = std::time::SystemTime::now();
            let calls = record.model_calls.as_deref().unwrap_or_default();
            let activation = fiddle_runtime::ledger::activation(&Activated {
                bundle: &record.bundle,
                calls,
                trigger: trigger_of(&config),
                started,
                finished,
            });
            let (projection, export) = exported(
                &config,
                selection.id(),
                &reference,
                &activation,
                |projection| {
                    fiddle_runtime::ledger::usage_gap(
                        projection.run_id(),
                        &record.model_calls,
                        meter.observed(),
                        &meter.unrecorded(),
                    )
                },
                &cancel,
            )
            .await;

            if let Some(note) = recording.as_ref().and_then(render::transcript_note) {
                eprintln!("{note}");
            }
            if let Some(failure) = &record.evidence_failure {
                eprintln!("{}", render::evidence_failure(&config.report.dir, failure));
            }
            let reported = render::Reported {
                bundle: &record.bundle,
                published: record.published.as_deref(),
                activation: projection
                    .as_ref()
                    .ok()
                    .map(|projection| projection.activation()),
                export: &export,
            };
            if *json {
                println!("{}", render::run_json(&reported));
            } else {
                println!("{}", render::run_human(&reported));
            }
            Ok(record.bundle.outcome)
        }
    }
}

fn spent(log: &factory::RunLog) -> bool {
    !log.calls().is_empty() || log.charged().unwrap_or(0) != 0
}

fn spent_before(error: &factory::FactoryError, log: &factory::RunLog) -> Option<RunOutcome> {
    if !spent(log) {
        return None;
    }
    let reason = fiddle_core::Published::of(error.to_string());
    Some(match error.exit() {
        Exit::Waiting => RunOutcome::Suspended { reason },
        Exit::Rejected => RunOutcome::Rejected {
            findings: vec![reason],
        },
        Exit::Retryable => RunOutcome::Retryable { reason },
        Exit::Ran(_) | Exit::InvalidInput | Exit::Failed => RunOutcome::Failed { error: reason },
    })
}

async fn observed_export(
    config: &config::Config,
    capability: &'static str,
    reference: &InvocationRef,
    outcome: &RunOutcome,
    log: &factory::RunLog,
) -> ExportReport {
    let calls = log.calls();
    let invocation = reference.as_str();
    let requests = match log.requests().transpose() {
        Ok(requests) => requests,
        Err(reason) => {
            return match config.ledger {
                None => ExportReport::unconfigured(),
                Some(_) => ExportReport::unprojected(&ProjectionError::RequestsUnnamed { reason }),
            }
        }
    };
    let activation = match fiddle_runtime::ledger::observed_activation(&ObservedRun {
        attempt: fiddle_runtime::evidence::mint_attempt_id(),
        reference: &invocation,
        requests: requests.as_deref(),
        outcome,
        calls: &calls,
        trigger: trigger_of(config),
        started: log.started(),
        finished: std::time::SystemTime::now(),
    }) {
        Ok(activation) => activation,
        Err(unnamed) => {
            return match config.ledger {
                None => ExportReport::unconfigured(),
                Some(_) => ExportReport::unprojected(&unnamed),
            }
        }
    };
    let charged = log.charged();
    let cancel = CancellationToken::new();
    let (_, export) = exported(
        config,
        fiddle_core::CapabilityId(capability),
        reference,
        &activation,
        |projection| match charged {
            Some(charged) => fiddle_runtime::ledger::usage_gap(
                projection.run_id(),
                &Ok(calls.clone()),
                charged,
                &[],
            ),
            None if calls.is_empty() => None,
            None => fiddle_runtime::ledger::usage_gap(
                projection.run_id(),
                &Ok(calls.clone()),
                0,
                &[UNREAD_CHARGES.to_string()],
            ),
        },
        &cancel,
    )
    .await;
    export
}

const UNREAD_CHARGES: &str =
    "the record was not read after the run, so the calls it charged are unknown";

fn trigger_of(config: &config::Config) -> fiddle_runtime::ledger::Trigger {
    config
        .ledger
        .as_ref()
        .map(|ledger| ledger.trigger)
        .unwrap_or(fiddle_runtime::ledger::Trigger::Manual)
}

async fn exported(
    config: &config::Config,
    capability: fiddle_core::CapabilityId,
    reference: &InvocationRef,
    activation: &Activation,
    gap: impl FnOnce(&Projection) -> Option<ExportDiagnostic>,
    cancel: &CancellationToken,
) -> (Result<Projection, ProjectionError>, ExportReport) {
    let projection = fiddle_runtime::ledger::declared(
        config.ledger.as_ref().map(|ledger| &ledger.declaration),
        activation,
    );
    let export = match (&config.ledger, &projection) {
        (None, _) => ExportReport::unconfigured(),
        (Some(_), Err(error)) => ExportReport::unprojected(error),
        (Some(ledger), Ok(projection)) => {
            ledger_exporter(ledger, config.ledger_rule())
                .export(
                    projection,
                    gap(projection),
                    &ExportContext {
                        capability,
                        project: &config.project.name,
                        invocation_ref: &reference.as_str(),
                        work: config.report.dir.clone(),
                        cancel,
                    },
                )
                .await
        }
    };
    (projection, export)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fiddle_cli::exit::{INVALID_INPUT as EXIT_INVALID_INPUT, RETRYABLE as EXIT_RETRYABLE};
    use fiddle_cli::render::{announcement_for, refusal_note};
    use fiddle_core::{ChangeSetState, NextAction, Observation, Published};
    use fiddle_runtime::ChangePort;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn every_outcome_maps_to_the_row_the_table_documents() {
        let rows: [(RunOutcome, u8); RunOutcome::VARIANT_COUNT] = [
            (RunOutcome::Completed, 0),
            (
                RunOutcome::Suspended {
                    reason: Published::of("awaiting a decision"),
                },
                10,
            ),
            (
                RunOutcome::Retryable {
                    reason: Published::of("try again"),
                },
                11,
            ),
            (
                RunOutcome::Rejected {
                    findings: vec![Published::of("the diff changes a signature")],
                },
                12,
            ),
            (
                RunOutcome::Failed {
                    error: Published::of("will not succeed"),
                },
                20,
            ),
        ];
        for (outcome, code) in rows {
            assert_eq!(
                exit_code_for(&Termination::Ran(outcome.clone())),
                code,
                "{outcome:?} must exit {code}"
            );
        }

        assert_eq!(
            exit_code_for(&Termination::Rejected(CliError::UnknownCapability(
                UnknownCapability {
                    requested: "nonsense".into(),
                    known: "stub_mark".into(),
                }
            ))),
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(CliError::InvocationRef(
                InvalidInvocationRef(InvocationRefError::EmptyValue { scheme: None })
            ))),
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(CliError::CredentialAbsent(
                CredentialAbsent {
                    purpose: CredentialPurpose::Model,
                    variable: "LITELLM_API_KEY".into()
                }
            ))),
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(CliError::NamedValueAbsent(
                NamedValueAbsent {
                    key: MODEL_ENDPOINT,
                    variable: "FIDDLE_MODEL_BASE_URL".into()
                }
            ))),
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(CliError::Unconfigured(
                Unconfigured {
                    capability: fiddle_core::FIXTURE_REPAIR,
                    missing: "[agent]",
                    path: "fiddle.toml".to_string(),
                }
            ))),
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(CliError::Gateway(
                GatewayUnavailable(fiddle_runtime::GatewayError {
                    base_url: "https://gateway.invalid/v1".into(),
                    variable: "LITELLM_API_KEY".into(),
                })
            ))),
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(CliError::UnimplementedForm(
                UnimplementedForm {
                    reference: "cve:CVE-2026-1234".into(),
                    scheme: "cve",
                }
            ))),
            EXIT_INVALID_INPUT,
            "a form this build cannot act on is invalid input, not a run that failed"
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(CliError::TicketUnread(
                TicketUnread {
                    work_item: "ISP-42".into(),
                    reason: "the site could not be reached: HTTP 503".into(),
                }
            ))),
            EXIT_RETRYABLE,
            "a tracker this build could not read is an obstacle in front of the \
             request, not a request it could not parse"
        );
    }

    #[test]
    fn a_pull_request_reference_that_names_no_pull_request_is_refused_as_input_with_its_own_shape()
    {
        let refused = match reference_from("pr:acme/icecube") {
            Err(CliError::InvocationRef(refused)) => refused,
            other => panic!("`pr:acme/icecube` names no pull request number, got {other:?}"),
        };
        assert_eq!(
            miette::Diagnostic::code(&refused).map(|code| code.to_string()),
            Some("fiddle::invocation_ref::malformed_pull_request".to_string())
        );
        let help = miette::Diagnostic::help(&refused)
            .map(|help| help.to_string())
            .unwrap_or_default();
        assert!(
            help.contains("pr:snowplow-incubator/snowplow-identities#275"),
            "the advice shows the shape a `pr` reference takes, got {help}"
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(CliError::InvocationRef(refused))),
            EXIT_INVALID_INPUT,
            "a reference this build could not use is input no retry corrects"
        );
    }

    #[test]
    fn a_pull_request_reference_with_no_value_is_advised_in_the_shape_a_pull_request_takes() {
        let advice = |reference: &str| -> String {
            let refused = match reference_from(reference) {
                Err(CliError::InvocationRef(refused)) => refused,
                other => panic!("`{reference}` names no work, got {other:?}"),
            };
            assert_eq!(
                miette::Diagnostic::code(&refused).map(|code| code.to_string()),
                Some("fiddle::invocation_ref::empty_value".to_string()),
                "`{reference}` is refused for its empty value"
            );
            miette::Diagnostic::help(&refused)
                .map(|help| help.to_string())
                .unwrap_or_default()
        };
        let pull_request = advice("pr:");
        assert!(
            pull_request.contains("pr:<owner>/<repo>#<number>"),
            "a `pr` reference is a repository and a number, so its advice shows that shape, \
             got {pull_request}"
        );
        assert!(
            !pull_request.contains("beans:"),
            "and it does not offer a `beans` identifier a `pr` reference cannot take, got \
             {pull_request}"
        );
        let beans = advice("beans:");
        assert!(
            beans.contains("beans:fiddle-m0-demo"),
            "a scheme whose value is an identifier keeps the identifier example, got {beans}"
        );
    }

    #[test]
    fn a_ticket_that_could_not_be_read_and_a_reference_that_could_not_be_parsed_exit_apart() {
        let unread = Termination::Rejected(CliError::TicketUnread(TicketUnread {
            work_item: "ISP-42".into(),
            reason: "the site could not be reached: HTTP 503".into(),
        }));
        let unparsed = Termination::Rejected(CliError::InvocationRef(InvalidInvocationRef(
            InvocationRefError::EmptyValue { scheme: None },
        )));

        assert_eq!(
            exit_code_for(&unread),
            EXIT_RETRYABLE,
            "exit {EXIT_RETRYABLE} is the row for an obstacle in front of the request, \
             which is what a tracker that timed out, refused a credential or answered \
             5xx is"
        );
        assert_eq!(
            exit_code_for(&unparsed),
            EXIT_INVALID_INPUT,
            "and exit {EXIT_INVALID_INPUT} is the row for input this build could not \
             use, which no retry corrects"
        );
        assert_ne!(
            exit_code_for(&unread),
            exit_code_for(&unparsed),
            "a caller that retries reads both codes, so the two must not be one code; \
             this assertion reds if `TicketUnread` is moved back beside the invalid \
             input arm"
        );
    }

    #[test]
    fn every_registered_capability_can_be_selected() {
        for registered in CAPABILITIES {
            let selection = Selection::parse(registered.0).unwrap_or_else(|error| {
                panic!(
                    "`{registered}` is advertised by CAPABILITIES and cannot be \
                     selected: {error}"
                )
            });
            assert_eq!(
                selection.id(),
                registered,
                "a selection must run the capability it was asked for"
            );
        }
    }

    #[test]
    fn a_workflow_document_is_selectable_and_the_jira_scheme_resolves_to_toil() {
        assert_eq!(Selection::parse("toil").unwrap(), Selection::Toil);
        assert_eq!(
            Selection::default_for(InvocationScheme::Jira),
            Selection::Toil
        );
        assert_eq!(
            Selection::default_for(InvocationScheme::Cve),
            Selection::Mitigate
        );
    }

    #[test]
    fn the_pr_scheme_resolves_to_the_pull_request_document() {
        assert_eq!(
            Selection::parse("pull_request").unwrap(),
            Selection::PullRequest
        );
        assert_eq!(
            Selection::default_for(InvocationScheme::Pr),
            Selection::PullRequest,
            "a `pr` reference with no flag runs the pull request's own workflow"
        );
        assert_eq!(
            workflow_of(Selection::PullRequest),
            (
                fiddle_core::PULL_REQUEST,
                PULL_REQUEST_STAGE,
                PULL_REQUEST_DOCUMENT
            ),
            "and that workflow is `pull_request.toml`, filed under its own stage"
        );
        assert_eq!(
            Selection::default_for(InvocationScheme::Jira),
            Selection::Toil,
            "while a `jira` reference still runs toil"
        );
    }

    #[test]
    fn every_capability_but_pull_request_is_refused_over_a_pull_request() {
        let pr: InvocationRef = "pr:acme/icecube#7".parse().unwrap();
        let jira: InvocationRef = "jira:IDENT-1".parse().unwrap();
        let mut refused = Vec::new();
        for registered in CAPABILITIES {
            let selection = Selection::parse(registered.0).unwrap();
            match only_pull_request_works_a_pull_request(selection, &pr) {
                Ok(()) => assert_eq!(
                    selection,
                    Selection::PullRequest,
                    "only `pull_request` works a pull request, and `{registered}` was let through"
                ),
                Err(refusal) => {
                    assert_eq!(refusal.capability, registered);
                    assert_eq!(
                        exit_code_for(&Termination::Rejected(refusal.into())),
                        EXIT_INVALID_INPUT
                    );
                    refused.push(registered);
                }
            }
            assert!(
                only_pull_request_works_a_pull_request(selection, &jira).is_ok(),
                "`{registered}` over a reference that names no pull request is not this refusal"
            );
        }
        assert_eq!(
            refused.len(),
            CAPABILITIES.len() - 1,
            "every registered capability but `pull_request` is refused: {refused:?}"
        );
    }

    #[test]
    fn a_pull_request_is_qualified_by_no_ticket_gate() {
        let pr: InvocationRef = "pr:acme/icecube#7".parse().unwrap();
        let jira: InvocationRef = "jira:IDENT-1".parse().unwrap();
        assert!(
            !qualifies_a_ticket(Selection::PullRequest, &pr),
            "a pr: run has no ticket, so no gate qualifies it"
        );
        assert!(
            !qualifies_a_ticket(Selection::Toil, &pr),
            "not even when toil is asked for over it"
        );
        assert!(
            qualifies_a_ticket(Selection::Toil, &jira),
            "while a jira: toil run is still qualified"
        );
    }

    #[test]
    fn a_refused_or_foreign_pull_request_is_invalid_input_and_an_unread_one_is_retryable() {
        let foreign = CliError::ForeignPullRequest(ForeignPullRequest {
            reference: "pr:someone/else#7".into(),
            named: "someone/else".into(),
            served: "acme/icecube".into(),
        });
        let refused = CliError::PullRequestRefused(PullRequestRefused {
            pull_request: "acme/icecube#7".into(),
            reason: "is closed, so there is nothing to do".into(),
            remedy: "mention it on an open one".into(),
        });
        let unread = CliError::PullRequestUnread(PullRequestUnread {
            pull_request: "acme/icecube#7".into(),
            reason: "the forge answered 502".into(),
        });
        assert_eq!(
            exit_code_for(&Termination::Rejected(foreign)),
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(refused)),
            EXIT_INVALID_INPUT
        );
        assert_eq!(
            exit_code_for(&Termination::Rejected(unread)),
            EXIT_RETRYABLE,
            "a pull request the forge could not answer for is an obstacle a retry can pass"
        );
    }

    #[test]
    fn a_scheme_that_names_no_capability_of_its_own_still_selects_the_deterministic_one() {
        for scheme in [
            InvocationScheme::Beans,
            InvocationScheme::Scheduled,
            InvocationScheme::Scanner,
        ] {
            assert_eq!(
                Selection::default_for(scheme),
                Selection::Mark,
                "`{}` names no capability of its own",
                scheme.as_str()
            );
        }
    }

    #[test]
    fn an_unknown_capability_is_refused_with_the_known_list() {
        let error = Selection::parse("nope").unwrap_err();
        assert!(error.known.contains("stub_mark"), "{}", error.known);
        assert!(error.known.contains("fixture_repair"), "{}", error.known);
    }

    #[test]
    fn an_absent_credential_is_reported_under_the_name_that_was_asked_for() {
        let error = resolve_credential(
            CredentialPurpose::Model,
            "FIDDLE_A_VARIABLE_NOTHING_EXPORTS",
        )
        .unwrap_err();
        assert_eq!(error.variable, "FIDDLE_A_VARIABLE_NOTHING_EXPORTS");
        let rendered = render::diagnostic(&error);
        assert!(
            rendered.contains("FIDDLE_A_VARIABLE_NOTHING_EXPORTS"),
            "an operator must learn which variable to export: {rendered}"
        );
    }

    #[test]
    fn a_written_base_url_resolves_to_the_value_the_document_carries() {
        let resolved = resolve_named(
            MODEL_ENDPOINT,
            &config::WrittenOrNamed::Written("https://gateway.invalid/v1".to_string()),
        )
        .expect("a written endpoint needs no variable");
        assert_eq!(resolved, "https://gateway.invalid/v1");
    }

    #[test]
    fn a_named_base_url_that_nothing_exports_refuses_rather_than_defaults() {
        let error = resolve_named(
            MODEL_ENDPOINT,
            &config::WrittenOrNamed::Named("FIDDLE_A_VARIABLE_NOTHING_EXPORTS".to_string()),
        )
        .expect_err("an endpoint named by an unset variable is not a value");
        assert_eq!(error.key, MODEL_ENDPOINT);
        assert_eq!(error.variable, "FIDDLE_A_VARIABLE_NOTHING_EXPORTS");
        let rendered = render::diagnostic(&error);
        assert!(
            rendered.contains("FIDDLE_A_VARIABLE_NOTHING_EXPORTS")
                && rendered.contains(MODEL_ENDPOINT),
            "an operator must learn the variable to export and the key that \
             names it: {rendered}"
        );
    }

    #[test]
    fn a_repair_whose_named_endpoint_is_unset_is_refused_before_the_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(
            &path,
            "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [agent]\nmodel=\"m\"\n\
             base_url={env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}\n\
             api_key={env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}\n\
             [workspace]\nfixture=\"/nonexistent\"\n\
             check={program=\"true\",args=[]}\n",
        )
        .unwrap();
        let loaded = config::load(&path).unwrap();

        let Err(error) = build_capability(
            Selection::Repair,
            &loaded,
            &path,
            &CancellationToken::new(),
            &a_reference(),
            Resolved {
                forge: None,
                transcripts: None,
                workflow: None,
                qualification: None,
                pull_request: None,
                meter: &fiddle_runtime::journal::ModelMeter::new(),
            },
        ) else {
            panic!("nothing exports that variable, so no endpoint exists")
        };
        match error {
            CliError::NamedValueAbsent(absent) => {
                assert_eq!(absent.key, MODEL_ENDPOINT);
                assert_eq!(absent.variable, "FIDDLE_A_VARIABLE_NOTHING_EXPORTS");
            }
            other => panic!("expected the endpoint to be named, got {other:?}"),
        }
    }

    #[test]
    fn no_two_credential_purposes_name_one_table_or_one_thing() {
        for purpose in CredentialPurpose::ALL {
            for other in CredentialPurpose::ALL
                .into_iter()
                .filter(|candidate| *candidate != purpose)
            {
                assert_ne!(
                    purpose.table(),
                    other.table(),
                    "two purposes naming {} send an operator to one table for two \
                     credentials",
                    purpose.table()
                );
                assert_ne!(
                    purpose.to_string(),
                    other.to_string(),
                    "two purposes reported as `{purpose}` are one purpose to a reader"
                );
            }
        }
    }

    #[test]
    fn each_credential_is_described_by_the_thing_that_needs_it() {
        for purpose in CredentialPurpose::ALL {
            let rendered = render::diagnostic(&CredentialAbsent {
                purpose,
                variable: "A_VARIABLE".to_string(),
            });
            assert!(
                rendered.contains(&format!("the {purpose} credential A_VARIABLE is not set")),
                "a {purpose} credential must be reported as one: {rendered}"
            );
            assert!(
                rendered.contains(purpose.table()),
                "and the help must name the table the document writes it in: {rendered}"
            );
            for other in CredentialPurpose::ALL
                .into_iter()
                .filter(|candidate| *candidate != purpose)
            {
                assert!(
                    !rendered.contains(&other.to_string()),
                    "a {purpose} credential described with `{other}` sends an \
                     operator to {}: {rendered}",
                    other.table()
                );
            }
        }
    }

    #[test]
    fn the_deterministic_capability_is_built_without_a_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(
            &path,
            "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [agent]\nmodel=\"m\"\nbase_url=\"http://127.0.0.1:9/v1\"\n\
             api_key={env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}\n",
        )
        .unwrap();
        let loaded = config::load(&path).unwrap();
        let meter = fiddle_runtime::journal::ModelMeter::new();

        let Ok(built) = build_capability(
            Selection::Mark,
            &loaded,
            &path,
            &CancellationToken::new(),
            &a_reference(),
            Resolved {
                forge: None,
                transcripts: None,
                workflow: None,
                qualification: None,
                pull_request: None,
                meter: &meter,
            },
        ) else {
            panic!("the deterministic capability needs nothing but the document")
        };
        assert_eq!(built.id(), fiddle_core::STUB_MARK);
    }

    fn a_reference() -> InvocationRef {
        "beans:fiddle-m0-demo".parse().unwrap()
    }

    #[test]
    fn an_observed_request_that_is_not_a_ledger_ref_leaves_the_run_unexported_and_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let document = "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [agent]\nmodel=\"m\"\nbase_url=\"http://127.0.0.1:9\"\n\
             api_key={env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}\n\
             [workspace]\nfixture=\"/nonexistent\"\n\
             check={program=\"true\",args=[]}\n";
        let unconfigured = dir.path().join("unconfigured.toml");
        std::fs::write(&unconfigured, document).unwrap();
        let ledgered = dir.path().join("ledgered.toml");
        std::fs::write(
            &ledgered,
            format!(
                "{document}[ledger]\nendpoint=\"http://127.0.0.1:9\"\n\
                 token={{env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}}\n\
                 actor=\"fiddle-lane-agent\"\nspool={:?}\n\
                 [ledger.outcomes]\nfinished={{outcome=\"done\"}}\n",
                dir.path().join("spool").join("fiddle.ndjson"),
            ),
        )
        .unwrap();
        let unnamed = "advisory:CVE-2026\n1111".to_string();
        let log = factory::RunLog::new();
        log.named(Ok(vec![
            "advisory:CVE-2026-2222".to_string(),
            unnamed.clone(),
        ]));
        let reference: InvocationRef = "cve".parse().unwrap();
        let exported = |path: &Path| {
            let config = config::load(path).unwrap();
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(observed_export(
                    &config,
                    "fiddle.cve",
                    &reference,
                    &RunOutcome::Completed,
                    &log,
                ))
        };
        let refused = exported(&ledgered);
        assert_eq!(
            refused.status,
            fiddle_runtime::ledger::ExportStatus::Unexported,
            "{refused:?}"
        );
        assert_eq!(
            refused.reason,
            Some(format!(
                "request {unnamed} is not a ledger ref: {}",
                fiddle_runtime::ledger::Ref::parse(&unnamed).unwrap_err()
            )),
            "{refused:?}"
        );
        let unread = factory::RunLog::new();
        unread.named(Err(
            "the input is not a CVE request: missing field `scan`".to_string()
        ));
        let config = config::load(&ledgered).unwrap();
        let refused = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(observed_export(
                &config,
                "fiddle.cve",
                &reference,
                &RunOutcome::Completed,
                &unread,
            ));
        assert_eq!(
            refused.reason.as_deref(),
            Some(
                "the run's requests could not be named: the input is not a CVE request: \
                 missing field `scan`"
            ),
            "{refused:?}"
        );
        let quiet = exported(&unconfigured);
        assert_eq!(
            quiet.status,
            fiddle_runtime::ledger::ExportStatus::Unconfigured,
            "{quiet:?}"
        );
    }

    #[test]
    fn the_sweep_takes_the_model_s_check_from_the_list_it_already_requires() {
        let sweep = "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [github]\nrepo=\"peel/fiddle\"\nbase=\"main\"\n\
             token={env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}\n\
             [scanner]\n\
             [orchestration.cve]\nimage=\"ghcr.io/acme/icecube:latest\"\n\
             [agent]\nmodel=\"m\"\nbase_url=\"http://127.0.0.1:9/v1\"\n\
             api_key={env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}\n\
             [workspace]\nfixture=\"/nonexistent\"\n\
             [[workspace.checks]]\nprogram=\"true\"\nargs=[]\nsuccess=\"exit-zero\"\n";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(&path, sweep).unwrap();
        let loaded = config::load(&path).unwrap();

        let Err(error) = build_capability(
            Selection::Mitigate,
            &loaded,
            &path,
            &CancellationToken::new(),
            &a_reference(),
            Resolved {
                forge: None,
                transcripts: None,
                workflow: None,
                qualification: None,
                pull_request: None,
                meter: &fiddle_runtime::journal::ModelMeter::new(),
            },
        ) else {
            panic!("no forge was supplied, so nothing can be built")
        };
        match error {
            CliError::Unconfigured(unconfigured) => assert_eq!(
                unconfigured.missing, "[github]",
                "the sweep must get past the check question without a \
                 `[workspace] check`, and be refused for the next thing instead"
            ),
            other => panic!("expected the forge to be named, got {other:?}"),
        }

        let both = dir.path().join("both.toml");
        std::fs::write(
            &both,
            format!("{sweep}[workspace]\ncheck={{ program = \"true\", args = [] }}\n"),
        )
        .unwrap();
        assert!(
            config::load(&both).is_err(),
            "a document naming both check shapes must not load, or the arm above \
             could have gone on reading the singular one"
        );
    }

    #[test]
    fn a_publication_over_a_document_with_no_forge_names_the_missing_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(
            &path,
            "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n",
        )
        .unwrap();
        let loaded = config::load(&path).unwrap();

        let Err(error) = build_capability(
            Selection::Publish,
            &loaded,
            &path,
            &CancellationToken::new(),
            &a_reference(),
            Resolved {
                forge: None,
                transcripts: None,
                workflow: None,
                qualification: None,
                pull_request: None,
                meter: &fiddle_runtime::journal::ModelMeter::new(),
            },
        ) else {
            panic!("a publication needs a forge to publish to")
        };
        match error {
            CliError::Unconfigured(unconfigured) => {
                assert_eq!(unconfigured.missing, "[github]");
                assert_eq!(unconfigured.capability, fiddle_core::PUBLISH_CHANGE);
            }
            other => panic!("expected a missing-table refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_forge_names_each_key_it_cannot_invent_before_the_credential() {
        let forge = "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [github]\nrepo=\"peel/fiddle\"\nbase=\"main\"\n\
             token={env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}\n";
        let reference: InvocationRef = "beans:m3-demo".parse().unwrap();
        for (selection, extra, expected) in [
            (Selection::Publish, "", "github.work"),
            (
                Selection::Publish,
                "work=\"/nonexistent\"\n",
                "github.workflow",
            ),
            (Selection::Propose, "", "[workspace]"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fiddle.toml");
            std::fs::write(&path, format!("{forge}{extra}")).unwrap();
            let loaded = config::load(&path).unwrap();

            let Err(error) = resolve_forge(
                &loaded,
                &path,
                &CancellationToken::new(),
                selection,
                &reference,
            )
            .await
            else {
                panic!("the document is incomplete and must be refused");
            };
            match error {
                CliError::Unconfigured(unconfigured) => {
                    assert_eq!(unconfigured.missing, expected);
                    assert_eq!(unconfigured.capability, selection.id());
                }
                other => panic!("expected {expected} to be named, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_proposal_reads_no_head_off_the_tree_its_attempt_has_yet_to_create() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(
            &path,
            "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [github]\nrepo=\"peel/fiddle\"\nbase=\"main\"\n\
             token={env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}\n\
             [workspace]\nroot=\"/nonexistent/workspaces\"\n",
        )
        .unwrap();
        let loaded = config::load(&path).unwrap();
        let reference: InvocationRef = "beans:m3-demo".parse().unwrap();

        let Err(error) = resolve_forge(
            &loaded,
            &path,
            &CancellationToken::new(),
            Selection::Propose,
            &reference,
        )
        .await
        else {
            panic!("nothing exports that variable and it must be refused");
        };
        match error {
            CliError::CredentialAbsent(absent) => {
                assert_eq!(absent.variable, "FIDDLE_A_VARIABLE_NOTHING_EXPORTS");
            }
            other => panic!("expected the variable to be named, got {other:?}"),
        }
    }

    #[test]
    fn a_proposals_worktree_is_derived_from_the_runs_own_two_names() {
        let root = Path::new("/w");
        let derived = fiddle_runtime::attempt_worktree(root, "icecube", "beans:m3-demo");

        assert_eq!(derived.parent(), Some(root), "under the configured root");
        assert_ne!(
            derived,
            fiddle_runtime::attempt_worktree(root, "icecube", "beans:m3-demo-again")
        );
        assert_ne!(
            derived,
            fiddle_runtime::attempt_worktree(root, "another-project", "beans:m3-demo")
        );
        assert_eq!(
            derived,
            fiddle_runtime::attempt_worktree(root, "icecube", "beans:m3-demo")
        );
    }

    #[tokio::test]
    async fn a_complete_forge_without_its_credential_names_the_variable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(
            &path,
            "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [github]\nrepo=\"peel/fiddle\"\nbase=\"main\"\n\
             token={env=\"FIDDLE_A_VARIABLE_NOTHING_EXPORTS\"}\n\
             work=\"/nonexistent\"\nworkflow=\"verify.yml\"\n",
        )
        .unwrap();
        let loaded = config::load(&path).unwrap();
        let reference: InvocationRef = "beans:m3-demo".parse().unwrap();

        let Err(error) = resolve_forge(
            &loaded,
            &path,
            &CancellationToken::new(),
            Selection::Publish,
            &reference,
        )
        .await
        else {
            panic!("nothing exports that variable and it must be refused");
        };
        match error {
            CliError::CredentialAbsent(absent) => {
                assert_eq!(absent.variable, "FIDDLE_A_VARIABLE_NOTHING_EXPORTS");
            }
            other => panic!("expected the variable to be named, got {other:?}"),
        }
    }

    #[test]
    fn a_repair_over_an_m0_document_names_the_missing_table_not_the_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(
            &path,
            "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n",
        )
        .unwrap();
        let loaded = config::load(&path).unwrap();

        let Err(error) = build_capability(
            Selection::Repair,
            &loaded,
            &path,
            &CancellationToken::new(),
            &a_reference(),
            Resolved {
                forge: None,
                transcripts: None,
                workflow: None,
                qualification: None,
                pull_request: None,
                meter: &fiddle_runtime::journal::ModelMeter::new(),
            },
        ) else {
            panic!("a repair needs a model and somewhere to work")
        };
        match error {
            CliError::Unconfigured(unconfigured) => {
                assert_eq!(unconfigured.missing, "[agent]");
                assert_eq!(unconfigured.capability, fiddle_core::FIXTURE_REPAIR);
            }
            other => panic!("expected a missing-table refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_race_after_executing_still_exits_on_the_table() {
        let root = tempfile::tempdir().unwrap();
        let stub_root = root.path().join("stub-state");
        std::fs::create_dir_all(stub_root.join("work")).unwrap();
        std::fs::create_dir_all(stub_root.join("changes")).unwrap();
        std::fs::write(
            stub_root.join("work/fiddle-m0-demo.json"),
            r#"{"id":"fiddle-m0-demo","status":"open"}"#,
        )
        .unwrap();

        let reference: InvocationRef = "beans:fiddle-m0-demo".parse().unwrap();
        let work_items = StubWorkItemPort::new(&stub_root);
        let changes = OvertakenAfterTheFirstLook {
            inner: StubChangePort::new(&stub_root),
            change_set: stub_root.join("changes/fiddle-m0-demo.json"),
            looks: AtomicUsize::new(0),
        };
        let marking = StubMark::new(&stub_root, "icecube");
        let record = fiddle_runtime::attempt(&AttemptContext {
            project: "icecube",
            reference: &reference,
            mode: fiddle_core::Mode::Unattended,
            build: build_identity(),
            report_dir: &root.path().join("reports"),
            work_items: &work_items,
            changes: &changes,
            capability: &marking as &dyn Capability,
            trace: None,
            meter: None,
            cancel: &CancellationToken::new(),
        })
        .await;

        assert!(
            matches!(record.bundle.next_action, NextAction::Blocked { .. }),
            "the race must have produced a blocked re-derivation, got {:?}",
            record.bundle.next_action
        );
        assert!(
            matches!(record.bundle.outcome, RunOutcome::Failed { .. }),
            "a blocked re-derivation is not a completed run, got {:?}",
            record.bundle.outcome
        );
        assert_eq!(
            exit_code_for(&Termination::Ran(record.bundle.outcome)),
            20,
            "the same row an unobservable world exits on, because the world it \
             leaves behind is the same one a later invocation will block on"
        );
    }

    struct OvertakenAfterTheFirstLook {
        inner: StubChangePort,
        change_set: PathBuf,
        looks: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ChangePort for OvertakenAfterTheFirstLook {
        async fn observe(
            &self,
            work_id: &str,
            cancel: &CancellationToken,
        ) -> Observation<ChangeSetState> {
            if self.looks.fetch_add(1, Ordering::Relaxed) == 1 {
                std::fs::write(&self.change_set, r#"{"marker":"0123456789abcdef"}"#).unwrap();
            }
            self.inner.observe(work_id, cancel).await
        }
    }

    fn a_document_without_jira() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(
            &path,
            "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n",
        )
        .unwrap();
        (dir, path)
    }

    fn a_jira_reference() -> InvocationRef {
        "jira:IDENT-1".parse().unwrap()
    }

    fn a_beans_reference() -> InvocationRef {
        "beans:fiddle-1".parse().unwrap()
    }

    #[test]
    fn every_scheme_names_the_port_it_uses_and_none_falls_through_to_the_stub() {
        let pinned: [(InvocationScheme, PortKind); 6] = [
            (InvocationScheme::Beans, PortKind::Stub),
            (InvocationScheme::Jira, PortKind::Jira),
            (InvocationScheme::Scheduled, PortKind::Stub),
            (InvocationScheme::Scanner, PortKind::Stub),
            (InvocationScheme::Cve, PortKind::Stub),
            (InvocationScheme::Pr, PortKind::Stub),
        ];
        for (scheme, expected) in pinned {
            assert_eq!(
                port_kind_for(scheme),
                expected,
                "{scheme:?} must reach {expected:?} and nothing else"
            );
        }
        let uncovered: Vec<InvocationScheme> = InvocationScheme::ALL
            .into_iter()
            .filter(|scheme| !pinned.iter().any(|(named, _)| named == scheme))
            .collect();
        assert!(
            uncovered.is_empty(),
            "{uncovered:?} reaches a port no case above pins, so a new scheme \
             would be scored by whatever arm caught it"
        );
    }

    #[test]
    fn a_jira_reference_without_a_jira_table_refuses_and_says_what_is_missing() {
        let (_dir, path) = a_document_without_jira();
        let config = config::load(&path).unwrap();

        let Err(error) = ports(&config, &path, &a_jira_reference()) else {
            panic!("a jira reference cannot be observed without a [jira] table")
        };
        let said = format!("{error}");
        assert!(
            said.contains("[jira]"),
            "the refusal names the missing table: {said}"
        );
        match error {
            CliError::Unconfigured(unconfigured) => {
                assert_eq!(unconfigured.missing, "a [jira] table");
                assert_eq!(unconfigured.capability, OBSERVE);
            }
            other => panic!("expected a missing-table refusal, got {other:?}"),
        }
    }

    #[test]
    fn the_same_document_serves_a_beans_reference_so_the_refusal_is_the_scheme_s() {
        let (_dir, path) = a_document_without_jira();
        let config = config::load(&path).unwrap();

        assert!(
            ports(&config, &path, &a_reference()).is_ok(),
            "a beans reference needs no [jira] table, so the refusal above \
             cannot be the minimal document's"
        );
    }

    #[test]
    fn a_jira_table_naming_an_unexported_credential_is_refused_for_the_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(
            &path,
            "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [jira]\nsite=\"https://icecube.atlassian.net\"\nproject=\"IDENT\"\n\
             user={env=\"FIDDLE_A_JIRA_USER_NOTHING_EXPORTS\"}\n\
             token={env=\"FIDDLE_A_JIRA_TOKEN_NOTHING_EXPORTS\"}\n",
        )
        .unwrap();
        let config = config::load(&path).unwrap();

        let Err(error) = ports(&config, &path, &a_jira_reference()) else {
            panic!("nothing exports the variables the table names")
        };
        match error {
            CliError::CredentialAbsent(absent) => {
                assert_eq!(absent.purpose, CredentialPurpose::Jira);
                assert_eq!(absent.variable, "FIDDLE_A_JIRA_USER_NOTHING_EXPORTS");
            }
            other => panic!("with the table present the credential is next, got {other:?}"),
        }
    }

    fn a_tracker_document(dir: &Path, filing: &str) -> PathBuf {
        let path = dir.join("fiddle.toml");
        std::fs::write(
            &path,
            format!(
                "[project]\nname=\"icecube\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
                 [jira]\nsite=\"https://icecube.atlassian.net\"\nproject=\"IDENT\"\n\
                 user={{env=\"FIDDLE_A_JIRA_USER_NOTHING_EXPORTS\"}}\n\
                 token={{env=\"FIDDLE_A_JIRA_TOKEN_NOTHING_EXPORTS\"}}\n{filing}"
            ),
        )
        .unwrap();
        path
    }

    #[test]
    fn a_tracker_that_files_nothing_asks_for_no_credential_to_file_with() {
        let dir = tempfile::tempdir().unwrap();
        let path = a_tracker_document(dir.path(), "");
        let config = config::load(&path).unwrap();

        assert!(
            tracker_client(&config, &path, &a_beans_reference())
                .expect("a deployment that files nowhere needs no client")
                .is_none(),
            "nothing exports either variable, and a run that files nothing must not be \
             refused for a credential it never sends"
        );
    }

    #[test]
    fn a_tracker_that_files_nothing_still_holds_a_client_for_a_run_over_a_ticket() {
        let dir = tempfile::tempdir().unwrap();
        let path = a_tracker_document(dir.path(), "");
        let config = config::load(&path).unwrap();

        let Err(error) = tracker_client(&config, &path, &a_jira_reference()) else {
            panic!(
                "a run over a ticket links its pull request onto that ticket and asks its \
                 question there, so it needs a tracker client whether or not the deployment \
                 files anything, and without one the link step would refuse after the pull \
                 request is open"
            )
        };
        assert!(
            matches!(error, CliError::CredentialAbsent(_)),
            "nothing exports the tracker credential here, so the refusal is the \
             credential and not the absent filing table: {error:?}"
        );
    }

    #[test]
    fn a_tracker_that_files_is_refused_when_nothing_exports_its_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = a_tracker_document(
            dir.path(),
            "[jira.filing]\nproject=\"SEC\"\nissue_type=\"Task\"\nledger_issue=\"SEC-1\"\n",
        );
        let config = config::load(&path).unwrap();

        let Err(error) = tracker_client(&config, &path, &a_beans_reference()) else {
            panic!(
                "a deployment that asked to file and exported no credential would file \
                 nothing on every run and say so only in the filing report"
            )
        };
        match error {
            CliError::CredentialAbsent(absent) => {
                assert_eq!(absent.purpose, CredentialPurpose::Jira);
                assert_eq!(absent.variable, "FIDDLE_A_JIRA_USER_NOTHING_EXPORTS");
            }
            other => panic!("the missing variable is what a person fixes, got {other:?}"),
        }
    }

    const THE_CONTEXT_HOLDS_NO_CLIENT: &str =
        "no jira client is attached to this run's effect context, so no request was sent";

    fn a_reference_for(scheme: InvocationScheme) -> InvocationRef {
        let spelled = match scheme {
            InvocationScheme::Beans => "beans:fiddle-1",
            InvocationScheme::Jira => "jira:IDENT-1",
            InvocationScheme::Scheduled => "scheduled:nightly",
            InvocationScheme::Scanner => "scanner:s-1",
            InvocationScheme::Cve => "cve",
            InvocationScheme::Pr => "pr:acme/icecube#7",
        };
        let parsed: InvocationRef = spelled.parse().unwrap_or_else(|error| {
            panic!("`{spelled}` is a reference this build parses: {error:?}")
        });
        assert_eq!(
            parsed.scheme(),
            scheme,
            "`{spelled}` is the reference for {scheme:?} and not for another scheme"
        );
        parsed
    }

    fn the_tracker_is_wanted(
        config: &config::Config,
        path: &Path,
        reference: &InvocationRef,
    ) -> bool {
        match tracker_client(config, path, reference) {
            Ok(client) => client.is_some(),
            Err(CliError::CredentialAbsent(_)) => true,
            Err(other) => panic!(
                "this document holds a `[jira]` table whose credential nothing exports, so \
                 the only refusal it can raise is the credential: {other:?}"
            ),
        }
    }

    fn an_observed_issue() -> fiddle_core::WorkItemState {
        fiddle_core::WorkItemState {
            id: "IDENT-1".to_string(),
            status: "In Progress".to_string(),
            projected_status: None,
            revision: Some("2026-08-30T10:00:00.000+0000".to_string()),
            labels: None,
            description: None,
            comments: None,
            issue_type: None,
            summary: None,
        }
    }

    #[test]
    fn the_tracker_attaches_for_exactly_the_schemes_whose_question_the_issue_carries() {
        let dir = tempfile::tempdir().unwrap();
        let path = a_tracker_document(dir.path(), "");
        let config = config::load(&path).unwrap();
        let observed = an_observed_issue();

        let mut attaching: Vec<InvocationScheme> = Vec::new();
        let mut asking_on_the_issue: Vec<InvocationScheme> = Vec::new();
        for scheme in InvocationScheme::ALL {
            let reference = a_reference_for(scheme);
            if the_tracker_is_wanted(&config, &path, &reference) {
                attaching.push(scheme);
            }
            let named = DecisionChannel::named_by(
                &reference.as_str(),
                Some(&observed),
                Some(("acme/icecube", 7)),
            );
            if named
                .iter()
                .any(|channel| matches!(channel, DecisionChannel::JiraIssue { .. }))
            {
                asking_on_the_issue.push(scheme);
            }
        }

        assert_eq!(
            attaching, asking_on_the_issue,
            "a deployment that files nothing attaches the tracker client for exactly the \
             schemes whose question `DecisionChannel::named_by` sends to the issue. These \
             two lists are read from the two conditions separately, so moving either one \
             alone reds this row"
        );
        assert_eq!(
            asking_on_the_issue,
            vec![InvocationScheme::Jira],
            "and the agreement is not the empty agreement of two conditions that never \
             fire: one of the {} schemes asks on the issue and the rest do not",
            InvocationScheme::ALL.len()
        );
    }

    #[test]
    fn a_context_with_no_client_names_the_context_although_the_document_holds_the_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = a_tracker_document(dir.path(), "");
        let config = config::load(&path).unwrap();
        assert!(
            config.jira.is_some(),
            "this document holds a `[jira]` table, which is what makes the refusal below \
             a claim a reader can check rather than one they must take on trust"
        );

        let attached = tracker_client(&config, &path, &a_beans_reference())
            .expect("a run that files nothing and asks on no issue needs no client");
        assert!(
            attached.is_none(),
            "so the context this run builds holds no tracker client"
        );

        let timeout = std::time::Duration::from_secs(1);
        let ctx = EffectContext::new(
            GhCli::new(
                PathBuf::from("gh"),
                Vec::new(),
                "a-forge-token".to_string(),
                "FIDDLE_A_FORGE_TOKEN_NOTHING_EXPORTS",
                dir.path().join("gh-config"),
                timeout,
            ),
            GitCli::new(
                PathBuf::from("git"),
                "a-forge-token".to_string(),
                "FIDDLE_A_FORGE_TOKEN_NOTHING_EXPORTS",
                timeout,
            ),
            dir.path().to_path_buf(),
            CancellationToken::new(),
        );
        let refused = ctx
            .jira_client()
            .err()
            .expect("a context holding no client hands one to nobody");
        let said = format!("{refused}");
        assert_eq!(
            said, THE_CONTEXT_HOLDS_NO_CLIENT,
            "the refusal names the client this run's effect context does not hold"
        );
        assert!(
            !said.contains("[jira]"),
            "and it does not say the deployment holds no `[jira]` configuration, because \
             this deployment does: {said}"
        );
    }

    const HOST_PROSE: &str = "an upstream detail the ticket never carried";

    const REVIEW_ANSWERED: &str = "the ambiguity review answered";

    const TICKET_PROSE: &str = "the helper is renamed in src/lib.rs";

    fn a_refusal_quoting(quoted: fiddle_runtime::toil::Quoted) -> Refusal {
        Refusal {
            work_item: "ISP-42".to_string(),
            failed_rule: REVIEW_ANSWERED,
            evidence_class: fiddle_runtime::toil::EvidenceClass::Measured,
            found: "the ambiguity review of ISP-42 did not answer".to_string(),
            remedy: "run the qualification of ISP-42 again".to_string(),
            quoted: Some(quoted),
            ledger: Vec::new(),
        }
    }

    #[test]
    fn the_rule_these_two_notes_are_built_from_is_one_this_build_gates_on() {
        assert!(
            fiddle_runtime::toil::RULES.contains(&REVIEW_ANSWERED),
            "the fixture below names a rule the gate holds, and not a string written \
             here to agree with itself: {:?}",
            fiddle_runtime::toil::RULES
        );
    }

    #[test]
    fn a_refusal_note_quotes_the_ticket_back_onto_the_ticket_it_came_from() {
        let note = refusal_note(&a_refusal_quoting(fiddle_runtime::toil::Quoted::of(
            TICKET_PROSE,
        )));

        assert!(
            note.contains(TICKET_PROSE),
            "text the issue already holds is quoted back onto that issue, because a \
             reader of the issue can already read it: {note}"
        );
    }

    #[test]
    fn a_refusal_note_leaves_out_what_the_model_host_said() {
        let note = refusal_note(&a_refusal_quoting(
            fiddle_runtime::toil::Quoted::reported_by_the_model_host(HOST_PROSE),
        ));

        assert!(
            !note.contains(HOST_PROSE),
            "a model host's message is not text the issue holds, so publishing it onto \
             the issue would disclose it and not restate it: {note}"
        );
        assert!(
            note.contains(REVIEW_ANSWERED) && note.contains("did not answer"),
            "and the note still names the rule that failed and what the gate found, so \
             the line above is one omitted quote and not an empty note: {note}"
        );
    }

    fn capability_help() -> String {
        let command = <cli::Cli as clap::CommandFactory>::command();
        let run = command
            .find_subcommand("run")
            .expect("this build has a `run` subcommand");
        let help = run
            .get_arguments()
            .find(|argument| argument.get_id() == "capability")
            .and_then(clap::Arg::get_help)
            .expect("`--capability` carries help text")
            .to_string();
        help.split_whitespace().collect::<Vec<&str>>().join(" ")
    }

    #[test]
    fn the_capability_help_names_what_an_absent_flag_selects_for_every_scheme() {
        let help = capability_help();
        for scheme in InvocationScheme::ALL {
            let row = format!(
                "`{}` -> `{}`",
                scheme.as_str(),
                Selection::default_for(scheme).id()
            );
            assert!(
                help.contains(&row),
                "an operator reading `--capability` is told what an absent flag selects, \
                 and this build resolves {row} while the help text says: {help}"
            );
        }
        assert!(
            !help.contains("every other scheme marks"),
            "the retired claim is gone, so a reverted help text cannot pass this row by \
             naming the jira default beside a sentence that contradicts it: {help}"
        );
    }

    #[test]
    fn the_help_rows_are_the_only_place_the_defaults_are_written_down() {
        let help = capability_help();
        let rows = InvocationScheme::ALL
            .into_iter()
            .filter(|scheme| help.contains(&format!("`{}` ->", scheme.as_str())))
            .count();
        assert_eq!(
            rows,
            InvocationScheme::ALL.len(),
            "the row above passes by matching every scheme this build has, so a help \
             text that names one scheme fewer than this build has must red: {help}"
        );
    }

    #[test]
    fn neither_surface_announces_a_quotation_it_does_not_print() {
        let announcements = [Source::Ticket, Source::ModelHost].map(announcement_for);
        let cases = [
            (
                "a refusal resting on the ticket",
                fiddle_runtime::toil::Quoted::of(TICKET_PROSE),
                TICKET_PROSE,
                announcement_for(Source::Ticket),
            ),
            (
                "a refusal resting on what the model host said",
                fiddle_runtime::toil::Quoted::reported_by_the_model_host(HOST_PROSE),
                HOST_PROSE,
                announcement_for(Source::ModelHost),
            ),
        ];
        for (named, quoted, prose, belongs_to) in cases {
            let refusal = a_refusal_quoting(quoted);
            let mut printed_by: Vec<&str> = Vec::new();
            for (surface, rendered) in [
                ("the comment on the ticket", refusal_note(&refusal)),
                (
                    "the operator's line",
                    not_work_this_build_takes_on(&refusal),
                ),
            ] {
                let announced: Vec<&str> = announcements
                    .into_iter()
                    .filter(|announcement| rendered.contains(announcement))
                    .collect();
                let prints = rendered.contains(prose);
                assert_eq!(
                    !announced.is_empty(),
                    prints,
                    "{named}: {surface} announces a quotation exactly when it prints one, \
                     and it announced {announced:?}: {rendered}"
                );
                assert!(
                    announced
                        .iter()
                        .all(|announcement| *announcement == belongs_to),
                    "{named}: {surface} announced {announced:?}, which names a source this \
                     refusal does not rest on: {rendered}"
                );
                assert!(
                    rendered.contains(&what_the_gate_found(&refusal.found)),
                    "{named}: {surface} still says what the gate found, so the line above \
                     is one announcement withheld and not an empty surface: {rendered}"
                );
                if prints {
                    printed_by.push(surface);
                }
            }
            assert_eq!(
                printed_by.len(),
                1,
                "{named}: one of the two surfaces prints this quotation and the other does \
                 not, and these printed it: {printed_by:?}"
            );
        }
    }

    #[test]
    fn the_operators_line_carries_the_message_the_ticket_is_not_told() {
        let refusal = a_refusal_quoting(fiddle_runtime::toil::Quoted::reported_by_the_model_host(
            HOST_PROSE,
        ));

        let printed = not_work_this_build_takes_on(&refusal);
        let published = refusal_note(&refusal);

        assert!(
            printed.contains(HOST_PROSE),
            "the operator asked for this run and can act on what its model host said: {printed}"
        );
        assert!(
            !published.contains(HOST_PROSE),
            "and the issue is told the rule and not the host's message, which is the \
             divergence this build chose: {published}"
        );
    }

    #[test]
    fn the_command_line_and_the_ticket_comment_state_one_refusal_the_same_way() {
        let refusal = a_refusal_quoting(fiddle_runtime::toil::Quoted::of(TICKET_PROSE));

        let printed = Ineligible::of(&refusal).to_string();
        let published = refusal_note(&refusal);

        assert!(
            printed.contains(&rule_that_failed(REVIEW_ANSWERED)),
            "the command line frames the rule as the one that failed rather than \
             asserting it held: {printed}"
        );
        assert!(
            published.contains(&rule_that_failed(REVIEW_ANSWERED)),
            "and the comment on the ticket says the same sentence: {published}"
        );
        assert!(
            printed.contains(&what_the_gate_found(&refusal.found))
                && published.contains(&what_the_gate_found(&refusal.found)),
            "both surfaces name the finding the same way: {printed} / {published}"
        );
        assert!(
            !printed.contains(&format!(": {REVIEW_ANSWERED} — ")),
            "and the old rendering, which spliced the failed rule into a bare failure \
             sentence and so asserted the opposite of its own finding, is gone: {printed}"
        );
    }
}
