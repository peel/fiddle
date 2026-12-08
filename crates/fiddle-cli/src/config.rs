use fiddle_core::{DeploymentRule, EffectName, Severities};
use fiddle_runtime::effect::{registry, DeploymentPolicy};
use fiddle_runtime::human::validate::Decider;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub project: Project,
    pub stub: Stub,
    pub report: Report,
    #[serde(default)]
    pub agent: Option<Agent>,
    #[serde(default)]
    pub workspace: Option<Workspace>,
    #[serde(default)]
    pub github: Option<GitHub>,
    #[serde(default)]
    pub jira: Option<Jira>,
    #[serde(default)]
    pub scanner: Option<Scanner>,
    #[serde(default)]
    pub orchestration: Option<Orchestration>,
    #[serde(default)]
    pub ledger: Option<Ledger>,
    #[serde(default)]
    pub factory: Option<crate::factory::Factory>,
}

pub const LEDGER_URL_ENV: &str = "FACTORY_LEDGER_URL";

pub const LEDGER_TOKEN_ENV: &str = "FACTORY_LEDGER_TOKEN";

#[derive(Debug, Deserialize)]
#[serde(try_from = "LedgerDocument")]
pub struct Ledger {
    pub endpoint: WrittenOrNamed,
    pub token: EnvRef,
    pub declaration: fiddle_runtime::ledger::Declaration,
    pub actor: String,
    pub harness: String,
    pub queue: Option<String>,
    pub trigger: fiddle_runtime::ledger::Trigger,
    pub spool: Option<PathBuf>,
    pub timeout: HumanDuration,
    pub policy: DeploymentRule,
    pub outcomes: Vec<(&'static str, OutcomeDocument)>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerDocument {
    #[serde(default)]
    endpoint: Option<WrittenOrNamed>,
    #[serde(default)]
    token: Option<EnvRef>,
    actor: String,
    #[serde(default = "default_ledger_harness")]
    harness: String,
    #[serde(default)]
    queue: Option<String>,
    #[serde(default = "default_ledger_trigger")]
    trigger: fiddle_runtime::ledger::Trigger,
    #[serde(default)]
    spool: Option<PathBuf>,
    #[serde(default = "default_ledger_timeout")]
    timeout: HumanDuration,
    #[serde(default = "default_ledger_policy")]
    policy: DeploymentRule,
    #[serde(default)]
    outcomes: OutcomesDocument,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutcomesDocument {
    finished: Option<OutcomeDocument>,
    no_change: Option<OutcomeDocument>,
    nothing_selected: Option<OutcomeDocument>,
    waiting: Option<OutcomeDocument>,
    handed_off: Option<OutcomeDocument>,
    broken: Option<OutcomeDocument>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutcomeDocument {
    pub outcome: String,
    #[serde(default)]
    pub leaves: Option<String>,
    #[serde(default)]
    pub enters: Option<String>,
}

fn default_ledger_harness() -> String {
    "fiddle".to_string()
}

fn default_ledger_trigger() -> fiddle_runtime::ledger::Trigger {
    fiddle_runtime::ledger::Trigger::Manual
}

fn default_ledger_timeout() -> HumanDuration {
    HumanDuration::secs(30)
}

fn default_ledger_policy() -> DeploymentRule {
    DeploymentRule::Allow
}

fn ledger_name(key: &str, value: &str) -> Result<fiddle_runtime::ledger::Name, String> {
    fiddle_runtime::ledger::Name::parse(value).map_err(|_| {
        format!(
            "`ledger.{key}` is not a declared name: lowercase letters, digits and hyphens, \
             starting with a letter, at most {} characters",
            fiddle_runtime::ledger::MAX_NAME_CHARS
        )
    })
}

fn mapped_outcome(key: &str, error: fiddle_runtime::ledger::DeclarationError) -> String {
    match error {
        fiddle_runtime::ledger::DeclarationError::EmptyRunRenamed { .. } => format!(
            "`ledger.outcomes.{key}`: a run that selected no work keeps the reserved outcome {}",
            fiddle_runtime::ledger::NOTHING_TO_DO
        ),
        other => format!("`ledger.outcomes.{key}`: {other}"),
    }
}

pub fn names_userinfo_refusal(field: &str) -> String {
    format!(
        "`{field}` names a user name or a password in the URL. A credential is always named, \
         never written: write the URL without them"
    )
}

impl TryFrom<LedgerDocument> for Ledger {
    type Error = Rule;

    fn try_from(document: LedgerDocument) -> Result<Self, Rule> {
        use fiddle_runtime::ledger::{Declaration, DeclaredOutcome, Harness, OutcomeClass};
        let actor = ledger_name("actor", &document.actor)?;
        let harness = Harness::new(document.harness.clone())
            .map_err(|error| format!("`ledger.harness`: {error}"))?;
        let queue = document
            .queue
            .as_deref()
            .map(|queue| ledger_name("queue", queue))
            .transpose()?;
        let mut declaration = Declaration::new(actor, harness, queue);
        let OutcomesDocument {
            finished,
            no_change,
            nothing_selected,
            waiting,
            handed_off,
            broken,
        } = document.outcomes;
        let mut outcomes = Vec::new();
        for (key, class, mapped) in [
            ("finished", OutcomeClass::Finished, finished),
            ("no_change", OutcomeClass::NoChange, no_change),
            (
                "nothing_selected",
                OutcomeClass::NothingSelected,
                nothing_selected,
            ),
            ("waiting", OutcomeClass::Waiting, waiting),
            ("handed_off", OutcomeClass::HandedOff, handed_off),
            ("broken", OutcomeClass::Broken, broken),
        ] {
            let Some(mapped) = mapped else { continue };
            let field = |name: &str| format!("outcomes.{key}.{name}");
            let mut declared =
                DeclaredOutcome::named(ledger_name(&field("outcome"), &mapped.outcome)?);
            if let Some(queue) = &mapped.leaves {
                declared = declared.leaving(ledger_name(&field("leaves"), queue)?);
            }
            if let Some(queue) = &mapped.enters {
                declared = declared.entering(ledger_name(&field("enters"), queue)?);
            }
            declaration = declaration
                .map(class, declared)
                .map_err(|error| mapped_outcome(key, error))?;
            outcomes.push((key, mapped));
        }
        Ok(Ledger {
            endpoint: document
                .endpoint
                .unwrap_or_else(|| WrittenOrNamed::Named(LEDGER_URL_ENV.to_string())),
            token: document.token.unwrap_or_else(|| EnvRef {
                env: LEDGER_TOKEN_ENV.to_string(),
            }),
            declaration,
            actor: document.actor,
            harness: document.harness,
            queue: document.queue,
            trigger: document.trigger,
            spool: document.spool,
            timeout: document.timeout,
            policy: document.policy,
            outcomes,
        })
    }
}

impl Config {
    pub fn ledger_rule(&self) -> DeploymentRule {
        let kind = EffectName::shipped(fiddle_runtime::ledger::RECORDS_APPENDED);
        let rules = [
            self.ledger.as_ref().map(|ledger| ledger.policy),
            self.github
                .as_ref()
                .map(|github| github.policy.rule_for(&kind)),
        ];
        let strictest = |rule: &DeploymentRule| match rule {
            DeploymentRule::Allow => 0,
            DeploymentRule::RequireHuman => 1,
            DeploymentRule::Deny => 2,
        };
        rules
            .into_iter()
            .flatten()
            .max_by_key(strictest)
            .unwrap_or(DeploymentRule::Allow)
    }
}

impl Ledger {
    pub fn resolved_spool(&self) -> Option<(PathBuf, &'static str)> {
        if let Some(path) = &self.spool {
            return Some((path.clone(), "ledger.spool"));
        }
        if let Some(path) =
            std::env::var_os(fiddle_runtime::ledger::SPOOL_ENV).filter(|path| !path.is_empty())
        {
            return Some((
                std::path::absolute(PathBuf::from(&path)).unwrap_or_else(|_| PathBuf::from(path)),
                fiddle_runtime::ledger::SPOOL_ENV,
            ));
        }
        None
    }
}

fn lexical(path: &Path) -> PathBuf {
    let mut held = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                held.pop();
            }
            std::path::Component::CurDir => {}
            other => held.push(other),
        }
    }
    held
}

fn through_links(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (
            existing.file_name().map(|name| name.to_os_string()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
    let mut resolved = existing.canonicalize().unwrap_or(existing);
    for name in rest.into_iter().rev() {
        resolved.push(name);
    }
    resolved
}

fn inside(path: &Path, root: &Path) -> bool {
    let (path, root) = (lexical(path), lexical(root));
    path.starts_with(&root) || through_links(&path).starts_with(through_links(&root))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpoolRefusal {
    Unnamed,
    InsideTheWorkspace { source: &'static str },
}

impl std::fmt::Display for SpoolRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpoolRefusal::Unnamed => write!(
                f,
                "the [ledger] table names no spool, and {} is unset, so a batch the ledger cannot \
                 take has nowhere to go: write `spool` in [ledger], or set {} to a path outside \
                 the workspace",
                fiddle_runtime::ledger::SPOOL_ENV,
                fiddle_runtime::ledger::SPOOL_ENV,
            ),
            SpoolRefusal::InsideTheWorkspace { source } => write!(
                f,
                "the ledger spool ({source}) is inside the agent workspace root. The agent's \
                 workspace tools could read or rewrite spooled records there, so the spool must \
                 be outside it: name another `spool` in [ledger], or set {} to a path outside \
                 the workspace",
                fiddle_runtime::ledger::SPOOL_ENV,
            ),
        }
    }
}

pub fn spool_outside_workspace(config: &Config) -> Result<(), SpoolRefusal> {
    let Some(ledger) = &config.ledger else {
        return Ok(());
    };
    let Some((spool, source)) = ledger.resolved_spool() else {
        return Err(SpoolRefusal::Unnamed);
    };
    let Some(workspace) = &config.workspace else {
        return Ok(());
    };
    match inside(&spool, &workspace.root) {
        false => Ok(()),
        true => Err(SpoolRefusal::InsideTheWorkspace { source }),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scanner {
    #[serde(default = "default_wizcli")]
    pub cli: ProgramRef,

    #[serde(default = "default_scan_timeout")]
    pub timeout: HumanDuration,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Orchestration {
    #[serde(default)]
    pub cve: Option<OrchestrationCve>,

    #[serde(default)]
    pub toil: Option<OrchestrationToil>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrchestrationToil {
    #[serde(default = "default_max_files_changed")]
    pub max_files_changed: usize,

    #[serde(default = "default_max_diff_lines")]
    pub max_diff_lines: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrchestrationCve {
    pub image: String,

    #[serde(default, deserialize_with = "severities")]
    pub severities: Severities,

    #[serde(default = "default_max_findings")]
    pub max_findings: usize,

    #[serde(default = "default_cve_title")]
    pub title: String,

    #[serde(default)]
    pub settle: HumanDuration,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stub {
    pub root: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub dir: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub model: String,

    pub base_url: WrittenOrNamed,

    #[serde(default)]
    pub protocol: fiddle_runtime::Protocol,

    #[serde(default)]
    pub thinking: fiddle_runtime::Thinking,

    pub api_key: EnvRef,

    #[serde(default = "default_max_turns")]
    pub max_turns: usize,

    #[serde(default = "default_max_capability_attempts")]
    pub max_capability_attempts: usize,

    #[serde(default = "default_max_tokens")]
    pub max_tokens: u64,

    #[serde(default)]
    pub max_tokens_total: Option<u64>,

    #[serde(default = "default_max_changed_files")]
    pub max_changed_files: usize,

    #[serde(default = "default_deadline")]
    pub deadline: HumanDuration,

    #[serde(default = "default_tool_timeout")]
    pub tool_timeout: HumanDuration,
}

#[derive(Debug)]
pub struct EnvRef {
    pub env: String,
}

const RULE_MARK: char = '\u{1f}';

#[derive(Debug)]
pub struct Rule(String);

impl From<String> for Rule {
    fn from(text: String) -> Self {
        Rule(text)
    }
}

impl From<&str> for Rule {
    fn from(text: &str) -> Self {
        Rule(text.to_string())
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{RULE_MARK}{}", self.0)
    }
}

const CREDENTIAL_MUST_BE_NAMED: &str = "a credential must be named here, never written here: use \
     `{ env = \"VARIABLE_NAME\" }` and export the value instead";

impl<'de> Deserialize<'de> for EnvRef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(EnvRefVisitor)
    }
}

struct EnvRefVisitor;

impl<'de> serde::de::Visitor<'de> for EnvRefVisitor {
    type Value = EnvRef;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a table naming an environment variable, as `{ env = \"NAME\" }`")
    }

    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<EnvRef, E> {
        Err(E::custom(Rule::from(CREDENTIAL_MUST_BE_NAMED)))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<EnvRef, A::Error> {
        Ok(EnvRef {
            env: named_variable(map)?,
        })
    }
}

fn named_variable<'de, A: serde::de::MapAccess<'de>>(mut map: A) -> Result<String, A::Error> {
    use serde::de::Error;
    let mut env: Option<String> = None;
    while let Some(key) = map.next_key::<String>()? {
        if key != "env" {
            return Err(A::Error::unknown_field(&key, &["env"]));
        }
        if env.is_some() {
            return Err(A::Error::duplicate_field("env"));
        }
        env = Some(map.next_value()?);
    }
    let env = env.ok_or_else(|| A::Error::missing_field("env"))?;
    if env.trim().is_empty() {
        return Err(A::Error::custom(Rule::from(
            "the name of an environment variable cannot be empty",
        )));
    }
    let named = env
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !named {
        return Err(A::Error::custom(Rule::from(
            "the name of an environment variable holds only ASCII letters, digits and \
             underscores, and does not start with a digit",
        )));
    }
    Ok(env)
}

#[derive(Debug)]
pub enum WrittenOrNamed {
    Written(String),
    Named(String),
}

impl<'de> Deserialize<'de> for WrittenOrNamed {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(WrittenOrNamedVisitor)
    }
}

struct WrittenOrNamedVisitor;

impl<'de> serde::de::Visitor<'de> for WrittenOrNamedVisitor {
    type Value = WrittenOrNamed;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(
            "a value written as a string, or a table naming an environment \
             variable, as `{ env = \"NAME\" }`",
        )
    }

    fn visit_str<E: serde::de::Error>(self, written: &str) -> Result<WrittenOrNamed, E> {
        Ok(WrittenOrNamed::Written(written.to_string()))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<WrittenOrNamed, A::Error> {
        Ok(WrittenOrNamed::Named(named_variable(map)?))
    }
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "WorkspaceDocument")]
pub struct Workspace {
    pub root: PathBuf,

    pub fixture: Option<PathBuf>,

    pub check: Option<ProgramRef>,

    pub checks: Vec<CheckRef>,

    pub commands: Vec<CommandRef>,

    pub isolation: Isolation,

    pub command_timeout: HumanDuration,

    pub cleanup: Cleanup,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceDocument {
    #[serde(default = "default_workspace_root")]
    root: PathBuf,
    #[serde(default)]
    fixture: Option<PathBuf>,
    #[serde(default)]
    check: Option<ProgramRef>,
    #[serde(default)]
    checks: Vec<CheckRef>,
    #[serde(default)]
    commands: Vec<CommandRef>,
    #[serde(default)]
    isolation: Isolation,
    #[serde(default = "default_command_timeout")]
    command_timeout: HumanDuration,
    #[serde(default)]
    cleanup: Cleanup,
}

impl TryFrom<WorkspaceDocument> for Workspace {
    type Error = Rule;

    fn try_from(document: WorkspaceDocument) -> Result<Self, Rule> {
        if document.check.is_some() && !document.checks.is_empty() {
            return Err(Rule::from(
                "`[workspace] check` and `[[workspace.checks]]` are two answers \
                 to one question — what judges a repair — and this document \
                 gives both. There is no precedence between them, because \
                 quietly running one and ignoring the other would be wrong for \
                 whichever deployment meant the other. Keep `check` for a single \
                 check whose success is exit zero, or move it into the list as \
                 an entry declaring its own `success`, but not both"
                    .to_string(),
            ));
        }
        if declared_twice(&document.commands) {
            return Err(Rule::from(
                "`[[workspace.commands]]` declares one program with the same arguments \
                 twice. A declaration is what an attempt may run and how much of it the \
                 attempt may vary, and two entries spelling the same program and the same \
                 arguments answer that twice. Keep the one that says what this deployment \
                 means"
                    .to_string(),
            ));
        }
        Ok(Self {
            root: document.root,
            fixture: document.fixture,
            check: document.check,
            checks: document.checks,
            commands: document.commands,
            isolation: document.isolation,
            command_timeout: document.command_timeout,
            cleanup: document.cleanup,
        })
    }
}

fn declared_twice(commands: &[CommandRef]) -> bool {
    let mut seen: Vec<(&str, &[String])> = Vec::new();
    for command in commands {
        let spelled = (command.program.as_str(), command.args.as_slice());
        if seen.contains(&spelled) {
            return true;
        }
        seen.push(spelled);
    }
    false
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandRef {
    pub program: String,

    #[serde(default)]
    pub args: Vec<String>,

    #[serde(default)]
    pub extend: Extend,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Extend {
    #[default]
    None,

    Arguments,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRef {
    pub program: String,

    #[serde(default)]
    pub args: Vec<String>,

    pub success: Success,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Success {
    ExitZero,

    ExitZeroAndNoOutput,

    ArtefactWritten,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramRef {
    pub program: String,

    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHub {
    pub repo: Repo,

    pub base: String,

    pub token: EnvRef,

    #[serde(
        default = "default_branch_prefix",
        deserialize_with = "reference_prefix"
    )]
    pub branch_prefix: String,

    #[serde(default = "default_gh")]
    pub cli: ProgramRef,

    #[serde(default = "default_git")]
    pub git: PathBuf,

    #[serde(default)]
    pub work: Option<PathBuf>,

    #[serde(default)]
    pub workflow: Option<String>,

    #[serde(default)]
    pub required_checks: Vec<String>,

    #[serde(default = "default_gh_config_dir")]
    pub config_dir: PathBuf,

    #[serde(default = "default_effect_timeout")]
    pub timeout: HumanDuration,

    #[serde(default)]
    pub read_retry: ReadRetryTable,

    #[serde(default)]
    pub policy: PolicyTable,

    #[serde(default)]
    pub decision: Option<Decision>,

    #[serde(default)]
    pub account: Option<String>,

    #[serde(default)]
    pub author: Option<Author>,
}

impl GitHub {
    pub fn handle(&self) -> Option<&str> {
        self.account
            .as_deref()
            .map(|account| account.strip_suffix("[bot]").unwrap_or(account))
    }
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "AuthorDocument")]
pub struct Author {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthorDocument {
    name: String,
    email: String,
}

impl TryFrom<AuthorDocument> for Author {
    type Error = Rule;

    fn try_from(document: AuthorDocument) -> Result<Self, Rule> {
        if document.name.trim().is_empty() {
            return Err(Rule::from(
                "`[github.author] name` is empty, and git refuses a commit whose \
                 author has no name. Name the author fiddle commits as, or leave \
                 `[github.author]` out so fiddle commits as itself"
                    .to_string(),
            ));
        }
        if !document.email.contains('@') {
            return Err(Rule::from(
                "`[github.author] email` holds no `@`, so it is not an email address and \
                 the forge links the commit to no account. Write the address the author's \
                 account verified, or leave `[github.author]` out so fiddle commits as itself"
                    .to_string(),
            ));
        }
        Ok(Self {
            name: document.name,
            email: document.email,
        })
    }
}

impl Author {
    pub fn resolved(&self) -> fiddle_runtime::CommitAuthor {
        fiddle_runtime::CommitAuthor {
            name: self.name.clone(),
            email: self.email.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "ReadRetryDocument")]
pub struct ReadRetryTable {
    pub attempts: u32,
    pub initial: HumanDuration,
    pub max: HumanDuration,
}

impl Default for ReadRetryTable {
    fn default() -> Self {
        Self {
            attempts: default_read_attempts(),
            initial: default_read_initial(),
            max: default_read_max(),
        }
    }
}

impl ReadRetryTable {
    pub fn as_read_retry(&self) -> fiddle_runtime::effect::ReadRetry {
        fiddle_runtime::effect::ReadRetry::bounded(
            self.attempts,
            self.initial.as_duration(),
            self.max.as_duration(),
        )
    }
}

const DEFAULT_READ_ATTEMPTS: u32 = 4;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRetryDocument {
    #[serde(default = "default_read_attempts")]
    attempts: u32,
    #[serde(default = "default_read_initial")]
    initial: HumanDuration,
    #[serde(default = "default_read_max")]
    max: HumanDuration,
}

impl TryFrom<ReadRetryDocument> for ReadRetryTable {
    type Error = Rule;

    fn try_from(document: ReadRetryDocument) -> Result<Self, Rule> {
        if document.attempts == 0 {
            return Err(Rule::from(
                "a postcondition read must happen at least once; `attempts = 0` \
                 would leave every effect unobserved, and `attempts = 1` is how \
                 a document asks for no waiting"
                    .to_string(),
            ));
        }
        if document.initial.as_duration() > document.max.as_duration() {
            return Err(Rule::from(
                "`initial` is longer than the ceiling on any wait, `max`, so `initial` could \
                 never be honoured — raise `max` or lower `initial`",
            ));
        }
        Ok(Self {
            attempts: document.attempts,
            initial: document.initial,
            max: document.max,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Repo {
    pub owner: String,
    pub name: String,
}

impl std::fmt::Display for Repo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

impl std::str::FromStr for Repo {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let malformed = || "expected a repository as owner/name, as in \"peel/fiddle\"".to_string();
        let (owner, name) = text.split_once('/').ok_or_else(malformed)?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return Err(malformed());
        }
        Ok(Repo {
            owner: owner.to_string(),
            name: name.to_string(),
        })
    }
}

impl<'de> Deserialize<'de> for Repo {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse()
            .map_err(|refused: String| serde::de::Error::custom(Rule::from(refused)))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(try_from = "PolicyDocument")]
pub struct PolicyTable(HashMap<EffectName, DeploymentRule>);

#[derive(Debug, Deserialize)]
#[serde(transparent)]
struct PolicyDocument(BTreeMap<String, DeploymentRule>);

impl TryFrom<PolicyDocument> for PolicyTable {
    type Error = Rule;

    fn try_from(document: PolicyDocument) -> Result<Self, Rule> {
        let mut rules = HashMap::new();
        let mut ungoverned = false;
        for (key, rule) in document.0 {
            match governed(&key) {
                Some(name) => {
                    rules.insert(name, rule);
                }
                None => ungoverned = true,
            }
        }
        if ungoverned {
            return Err(Rule::from(format!(
                "a rule gates an effect this build performs, and a key of \
                 `[github.policy]` names none. A rule written there gates nothing, \
                 and the effect it was meant for stays ungated, so the document is \
                 refused rather than read as the silence it would otherwise become. \
                 Write a rule for one of: {}",
                registry::registered()
                    .iter()
                    .map(|descriptor| descriptor.name)
                    .collect::<Vec<_>>()
                    .join(", "),
            )));
        }
        Ok(Self(rules))
    }
}

fn governed(key: &str) -> Option<EffectName> {
    EffectName::parse(key)
        .ok()
        .filter(|name| registry::describe(name).is_some())
}

impl PolicyTable {
    pub fn rows(&self) -> impl Iterator<Item = (&'static str, DeploymentRule)> + '_ {
        registry::registered().into_iter().map(|descriptor| {
            (
                descriptor.name,
                self.rule_for(&EffectName::shipped(descriptor.name)),
            )
        })
    }
}

impl DeploymentPolicy for PolicyTable {
    fn rule_for(&self, kind: &EffectName) -> DeploymentRule {
        self.0.get(kind).copied().unwrap_or(DeploymentRule::Allow)
    }
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "DecisionDocument")]
pub struct Decision {
    pub authorized: Vec<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionDocument {
    authorized: Vec<u64>,
}

impl TryFrom<DecisionDocument> for Decision {
    type Error = Rule;

    fn try_from(document: DecisionDocument) -> Result<Self, Rule> {
        if document.authorized.is_empty() {
            return Err(Rule::from(
                "`authorized = []` names nobody, and nobody is not the permissive \
                 reading: a deployment that can publish a question and can never \
                 accept an answer suspends every run for ever. Name the numeric \
                 user ids that may decide, or leave `[github.decision]` out of the \
                 document altogether"
                    .to_string(),
            ));
        }
        Ok(Self {
            authorized: document.authorized,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Jira {
    pub site: String,

    pub project: String,

    pub user: EnvRef,

    pub token: EnvRef,

    #[serde(default = "default_effect_timeout")]
    pub timeout: HumanDuration,

    #[serde(default)]
    pub base_url: Option<String>,

    #[serde(default)]
    pub workflow: JiraWorkflow,

    #[serde(default)]
    pub labels: JiraLabels,

    #[serde(default)]
    pub decision: Option<JiraDecision>,

    #[serde(default)]
    pub filing: Option<JiraFiling>,
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "JiraDecisionDocument")]
pub struct JiraDecision {
    pub authorized: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JiraDecisionDocument {
    authorized: Vec<String>,
}

impl TryFrom<JiraDecisionDocument> for JiraDecision {
    type Error = Rule;

    fn try_from(document: JiraDecisionDocument) -> Result<Self, Rule> {
        if document.authorized.is_empty() {
            return Err(Rule::from(
                "`authorized = []` names nobody, and nobody is not the permissive \
                 reading: a run that asks on the issue and can never accept an answer \
                 suspends for ever. Name the Jira account ids that may decide, or \
                 leave `[jira.decision]` out of the document altogether"
                    .to_string(),
            ));
        }
        for account in &document.authorized {
            if account.trim().is_empty()
                || account.contains('@')
                || account.contains(char::is_whitespace)
            {
                return Err(Rule::from(
                    "an entry of `[jira.decision] authorized` is not a Jira account id. A \
                     reply is matched on the `accountId` the site reports, which is an opaque \
                     token such as `70121:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee`, and never an \
                     email address or a display name. An address written here matches no \
                     reply, so every run suspends for ever"
                        .to_string(),
                ));
            }
        }
        Ok(Self {
            authorized: document.authorized,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JiraLabels {
    #[serde(default = "default_toil_trigger")]
    pub toil_trigger: String,
}

impl Default for JiraLabels {
    fn default() -> Self {
        Self {
            toil_trigger: default_toil_trigger(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "JiraFilingDocument")]
pub struct JiraFiling {
    pub project: String,

    pub issue_type: String,

    pub ledger_issue: String,
}

impl JiraFiling {
    pub fn resolved(&self) -> fiddle_runtime::cve::verdict::TicketFiling {
        fiddle_runtime::cve::verdict::TicketFiling {
            project_key: self.project.clone(),
            issue_type: self.issue_type.clone(),
            ledger_issue: self.ledger_issue.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JiraFilingDocument {
    project: String,

    issue_type: String,

    ledger_issue: String,
}

impl TryFrom<JiraFilingDocument> for JiraFiling {
    type Error = Rule;

    fn try_from(document: JiraFilingDocument) -> Result<Self, Rule> {
        if document.project.is_empty()
            || !document
                .project
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
        {
            return Err(Rule::from(
                "`[jira.filing] project` is not a bare Jira project key. This table names the \
                 project fiddle files advisories into, which is a key such as `SEC`, and never \
                 a name or a URL"
                    .to_string(),
            ));
        }
        if document.issue_type.trim().is_empty() {
            return Err(Rule::from(
                "`issue_type` names the type a created issue is given, such as `Task`. \
                        A create that omits it is refused by the site before it files anything"
                    .to_string(),
            ));
        }
        if document.ledger_issue.split_once('-').map(|(key, _)| key) != Some(&document.project) {
            return Err(Rule::from(
                "`[jira.filing] ledger_issue` is not an issue in the `project` this table \
                 names. The claim ledger holds one property for every ticket this deployment \
                 files, and it is read with the same credential in the same project. One \
                 naming another project would hold the claims for tickets nobody files there"
                    .to_string(),
            ));
        }
        Ok(JiraFiling {
            project: document.project,
            issue_type: document.issue_type,
            ledger_issue: document.ledger_issue,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JiraWorkflow {
    #[serde(default)]
    pub ready: Option<String>,

    #[serde(default)]
    pub in_progress: Option<String>,

    #[serde(default)]
    pub in_review: Option<String>,

    #[serde(default)]
    pub blocked: Option<String>,

    #[serde(default)]
    pub done: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Isolation {
    #[default]
    GitWorktree,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Cleanup {
    #[default]
    Always,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HumanDuration(Duration);

impl HumanDuration {
    pub const fn as_duration(self) -> Duration {
        self.0
    }

    const fn secs(secs: u64) -> Self {
        Self(Duration::from_secs(secs))
    }
}

impl std::fmt::Display for HumanDuration {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let seconds = self.0.as_secs();
        if seconds.is_multiple_of(3600) {
            write!(f, "{}h", seconds / 3600)
        } else if seconds.is_multiple_of(60) {
            write!(f, "{}m", seconds / 60)
        } else {
            write!(f, "{seconds}s")
        }
    }
}

impl std::str::FromStr for HumanDuration {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let malformed = || {
            "expected a duration with a unit — a whole number followed by `s`, `m` or `h`, \
             as in \"45m\""
                .to_string()
        };
        let split = text
            .find(|c: char| !c.is_ascii_digit())
            .ok_or_else(malformed)?;
        let (digits, unit) = text.split_at(split);
        let count: u64 = digits.parse().map_err(|_| malformed())?;
        let seconds = match unit {
            "s" => Some(count),
            "m" => count.checked_mul(60),
            "h" => count.checked_mul(3600),
            _ => return Err(malformed()),
        }
        .ok_or_else(|| "the duration is longer than this program can express".to_string())?;
        if seconds == 0 {
            return Err(
                "a bound of zero can never be satisfied; leave the key out to take the default"
                    .to_string(),
            );
        }
        Ok(Self::secs(seconds))
    }
}

impl<'de> Deserialize<'de> for HumanDuration {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse()
            .map_err(|refused: String| serde::de::Error::custom(Rule::from(refused)))
    }
}

fn severities<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Severities, D::Error> {
    let grades = Vec::<fiddle_core::Severity>::deserialize(deserializer)?;
    Severities::of(&grades)
        .map_err(|refused| serde::de::Error::custom(Rule::from(refused.to_string())))
}

fn default_max_turns() -> usize {
    40
}

fn default_max_capability_attempts() -> usize {
    3
}

fn default_max_tokens() -> u64 {
    8192
}

fn default_max_changed_files() -> usize {
    16
}

fn default_deadline() -> HumanDuration {
    HumanDuration::secs(45 * 60)
}

fn default_tool_timeout() -> HumanDuration {
    HumanDuration::secs(15 * 60)
}

fn default_command_timeout() -> HumanDuration {
    HumanDuration::secs(15 * 60)
}

fn default_workspace_root() -> PathBuf {
    PathBuf::from(".fiddle/workspaces")
}

fn default_wizcli() -> ProgramRef {
    ProgramRef {
        program: "wizcli".to_string(),
        args: Vec::new(),
    }
}

fn default_scan_timeout() -> HumanDuration {
    HumanDuration::secs(20 * 60)
}

fn default_max_findings() -> usize {
    5
}

fn default_max_files_changed() -> usize {
    10
}

fn default_max_diff_lines() -> usize {
    500
}

fn default_branch_prefix() -> String {
    fiddle_runtime::toil::DEFAULT_BRANCH_PREFIX.to_string()
}

fn reference_prefix<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let prefix = String::deserialize(deserializer)?;
    match fiddle_runtime::toil::prefix_is_a_ref(&prefix) {
        true => Ok(prefix),
        false => Err(serde::de::Error::custom(Rule::from(
            fiddle_runtime::toil::BRANCH_PREFIX_MUST_BE_A_REF,
        ))),
    }
}

fn default_toil_trigger() -> String {
    "fiddle/toil".to_string()
}

const TOIL_WORKED_ISSUE_TYPES: [&str; 2] = ["Task", "Bug"];

const TOIL_SHORTEST_DESCRIPTION: usize = 20;

pub fn deciders(config: &Config) -> Vec<Decider> {
    let github = config
        .github
        .as_ref()
        .and_then(|github| github.decision.as_ref())
        .into_iter()
        .flat_map(|decision| {
            decision
                .authorized
                .iter()
                .copied()
                .map(Decider::GitHubAuthor)
        });
    let jira = config
        .jira
        .as_ref()
        .and_then(|jira| jira.decision.as_ref())
        .into_iter()
        .flat_map(|decision| {
            decision
                .authorized
                .iter()
                .cloned()
                .map(Decider::JiraAccount)
        });
    github.chain(jira).collect()
}

pub struct ToilBounds {
    pub eligibility: fiddle_runtime::toil::Eligibility,
    pub scope: fiddle_runtime::toil::Scope,
}

pub fn toil_bounds(config: &Config) -> ToilBounds {
    let toil = config
        .orchestration
        .as_ref()
        .and_then(|orchestration| orchestration.toil.as_ref());
    ToilBounds {
        eligibility: fiddle_runtime::toil::Eligibility {
            trigger_label: config
                .jira
                .as_ref()
                .map_or_else(default_toil_trigger, |jira| {
                    jira.labels.toil_trigger.clone()
                }),
            worked_issue_types: TOIL_WORKED_ISSUE_TYPES
                .iter()
                .map(|worked| (*worked).to_string())
                .collect(),
            bounded_repositories: config
                .github
                .as_ref()
                .map(|github| vec![github.repo.to_string()])
                .unwrap_or_default(),
            shortest_description: TOIL_SHORTEST_DESCRIPTION,
            authorized_commenters: deciders(config),
        },
        scope: fiddle_runtime::toil::Scope {
            max_files_changed: toil
                .map_or_else(default_max_files_changed, |toil| toil.max_files_changed),
            max_diff_lines: toil.map_or_else(default_max_diff_lines, |toil| toil.max_diff_lines),
        },
    }
}

fn default_cve_title() -> String {
    DEFAULT_CVE_TITLE.to_string()
}

pub const DEFAULT_CVE_TITLE: &str = "{project}: dependency advisories";

fn default_gh() -> ProgramRef {
    ProgramRef {
        program: "gh".to_string(),
        args: Vec::new(),
    }
}

fn default_git() -> PathBuf {
    PathBuf::from("git")
}

fn default_gh_config_dir() -> PathBuf {
    PathBuf::from(".fiddle/gh-config")
}

fn default_effect_timeout() -> HumanDuration {
    HumanDuration::secs(5 * 60)
}

fn default_read_attempts() -> u32 {
    DEFAULT_READ_ATTEMPTS
}

fn default_read_initial() -> HumanDuration {
    HumanDuration::secs(1)
}

fn default_read_max() -> HumanDuration {
    HumanDuration::secs(4)
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum ConfigError {
    #[error("configuration file not found: {0}")]
    #[diagnostic(code(fiddle::config::not_found))]
    NotFound(PathBuf),

    #[error("invalid configuration in {}{at}: {message}", path.display())]
    #[diagnostic(
        code(fiddle::config::invalid),
        help("no excerpt of the file is shown, because any line of it can hold a credential")
    )]
    Invalid {
        path: PathBuf,
        at: String,
        message: String,
    },

    #[error(
        "the configuration names a relative path at `{key}`, and fiddle cannot read its working \
         directory to resolve it: {reason}"
    )]
    #[diagnostic(code(fiddle::config::unresolvable))]
    Unresolvable { key: &'static str, reason: String },
}

pub const THINKING_NEEDS_MESSAGES: &str = "`thinking = \"disabled\"` is sent as a field of the \
     messages protocol, and `protocol` is not `messages`, so nothing would turn thinking off: set \
     `protocol = \"messages\"` or remove `thinking`";

const MASKED_KEY: &str = "<key>";

const SCHEMA_KEYS: &[&str] = &[
    "acceptance",
    "account",
    "actor",
    "agent",
    "agent_profile",
    "api_key",
    "args",
    "attempts",
    "author",
    "authorized",
    "base",
    "base_url",
    "blocked",
    "branch_prefix",
    "broken",
    "budget",
    "cache_read",
    "cache_write",
    "caches",
    "caps_output",
    "check",
    "checks",
    "cleanup",
    "cli",
    "command_timeout",
    "commands",
    "config_dir",
    "confined",
    "context",
    "cpus",
    "currency",
    "cve",
    "deadline",
    "decision",
    "dir",
    "done",
    "email",
    "endpoint",
    "enters",
    "env",
    "extend",
    "factory",
    "filing",
    "finished",
    "fixture",
    "fresh_input",
    "git",
    "github",
    "handed_off",
    "harness",
    "image",
    "in_progress",
    "in_review",
    "initial",
    "isolation",
    "isolation_profile",
    "issue_type",
    "jira",
    "labels",
    "lease",
    "leaves",
    "ledger",
    "ledger_issue",
    "max",
    "max_calls",
    "max_capability_attempts",
    "max_changed_files",
    "max_cost_micros",
    "max_diff_lines",
    "max_files_changed",
    "max_findings",
    "max_processed_tokens",
    "max_prompt_tokens",
    "max_repeated_queries",
    "max_result_bytes",
    "max_tokens",
    "max_tokens_total",
    "max_turns",
    "memory_bytes",
    "mode",
    "model",
    "model_requests",
    "name",
    "no_change",
    "nothing_selected",
    "orchestration",
    "outcome",
    "outcomes",
    "output",
    "pids",
    "policy",
    "prices",
    "program",
    "project",
    "protocol",
    "provider",
    "provider_requests",
    "queue",
    "read_retry",
    "ready",
    "record",
    "record_prefix",
    "remote",
    "repo",
    "report",
    "reports_usage",
    "repository",
    "required_checks",
    "resources",
    "reuse",
    "revision",
    "root",
    "scanner",
    "settle",
    "severities",
    "site",
    "spool",
    "stub",
    "success",
    "thinking",
    "timeout",
    "title",
    "tmp_bytes",
    "toil",
    "toil_trigger",
    "token",
    "tool_timeout",
    "trigger",
    "user",
    "verification_calls",
    "verification_cost_micros",
    "verification_tokens",
    "waiting",
    "work",
    "workflow",
    "workspace",
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Segment {
    Key(String),
    Index(usize),
}

pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text =
        std::fs::read_to_string(path).map_err(|_| ConfigError::NotFound(path.to_path_buf()))?;
    let document = toml_edit::ImDocument::parse(text.as_str())
        .map_err(|error| malformed(path, &text, &error))?;
    let config = toml::from_str::<Config>(&text)
        .map_err(|error| schema_refusal(path, &text, document.as_table(), &error))?;
    let config = absolutized(config)?;
    validated(path, &text, document.as_table(), &config)?;
    Ok(config)
}

fn url_fields(config: &Config) -> Vec<(&'static str, &[&'static str], &str)> {
    let mut fields: Vec<(&'static str, &[&'static str], &str)> = Vec::new();
    if let Some(WrittenOrNamed::Written(url)) = config.agent.as_ref().map(|agent| &agent.base_url) {
        fields.push(("agent.base_url", &["agent", "base_url"], url));
    }
    if let Some(jira) = &config.jira {
        fields.push(("jira.site", &["jira", "site"], &jira.site));
        if let Some(url) = &jira.base_url {
            fields.push(("jira.base_url", &["jira", "base_url"], url));
        }
    }
    if let Some(WrittenOrNamed::Written(url)) =
        config.ledger.as_ref().map(|ledger| &ledger.endpoint)
    {
        fields.push(("ledger.endpoint", &["ledger", "endpoint"], url));
    }
    fields
}

fn validated(
    path: &Path,
    text: &str,
    document: &toml_edit::Table,
    config: &Config,
) -> Result<(), ConfigError> {
    for (field, keys, url) in url_fields(config) {
        if fiddle_runtime::ledger::names_userinfo(url) {
            return Err(refusal(
                path,
                text,
                span_of(document, keys),
                names_userinfo_refusal(field),
            ));
        }
    }
    let refused = config.agent.as_ref().is_some_and(|agent| {
        agent.thinking == fiddle_runtime::Thinking::Disabled
            && agent.protocol != fiddle_runtime::Protocol::Messages
    });
    if refused {
        return Err(refusal(
            path,
            text,
            span_of(document, &["agent", "thinking"]),
            THINKING_NEEDS_MESSAGES.to_string(),
        ));
    }
    let limit = fiddle_runtime::cve::factory::GROUP_LIMIT;
    let bound = config
        .orchestration
        .as_ref()
        .and_then(|orchestration| orchestration.cve.as_ref())
        .map(|cve| cve.max_findings);
    if let Some(bound) = bound.filter(|bound| *bound > limit) {
        return Err(refusal(
            path,
            text,
            span_of(document, &["orchestration", "cve", "max_findings"]),
            format!(
                "`[orchestration.cve] max_findings` is {bound}, and one fiddle.cve run takes at \
                 most {limit} advisories; name {limit} or fewer"
            ),
        ));
    }
    if let Err(refused) = spool_outside_workspace(config) {
        let span = match refused {
            SpoolRefusal::InsideTheWorkspace {
                source: "ledger.spool",
            } => span_of(document, &["ledger", "spool"]),
            _ => None,
        };
        return Err(refusal(path, text, span, refused.to_string()));
    }
    Ok(())
}

fn refusal(
    path: &Path,
    text: &str,
    span: Option<std::ops::Range<usize>>,
    message: String,
) -> ConfigError {
    ConfigError::Invalid {
        path: path.to_path_buf(),
        at: span
            .filter(|span| span.start <= text.len())
            .map(|span| {
                let (line, column) = line_and_column(text, span.start);
                format!(":{line}:{column}")
            })
            .unwrap_or_default(),
        message,
    }
}

fn span_of(table: &toml_edit::Table, keys: &[&str]) -> Option<std::ops::Range<usize>> {
    let (first, rest) = keys.split_first()?;
    let item = table.get(first)?;
    match (rest.is_empty(), item) {
        (true, item) => item.span(),
        (false, toml_edit::Item::Table(inner)) => span_of(inner, rest),
        (false, toml_edit::Item::Value(toml_edit::Value::InlineTable(inline))) => {
            inline_span_of(inline, rest)
        }
        _ => None,
    }
}

fn inline_span_of(table: &toml_edit::InlineTable, keys: &[&str]) -> Option<std::ops::Range<usize>> {
    let (first, rest) = keys.split_first()?;
    let value = table.get(first)?;
    match (rest.is_empty(), value) {
        (true, value) => value.span(),
        (false, toml_edit::Value::InlineTable(inner)) => inline_span_of(inner, rest),
        _ => None,
    }
}

fn schema_refusal(
    path: &Path,
    text: &str,
    document: &toml_edit::Table,
    error: &toml::de::Error,
) -> ConfigError {
    let span = error.span();
    let field = key_path_at(document, span.as_ref().map_or(0, |span| span.start));
    refusal(path, text, span, described(error.message(), &field))
}

pub fn shown_key(segment: &str) -> &str {
    match SCHEMA_KEYS.contains(&segment) || governed(segment).is_some() {
        true => segment,
        false => MASKED_KEY,
    }
}

fn shown_path(field: &[Segment]) -> String {
    field
        .iter()
        .map(|segment| match segment {
            Segment::Key(key) => shown_key(key).to_string(),
            Segment::Index(index) => index.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn at_path(field: &[Segment]) -> String {
    match field.is_empty() {
        true => "the top of the document".to_string(),
        false => format!("`{}`", shown_path(field)),
    }
}

fn expected_after(rest: &str) -> Option<&str> {
    rest.rsplit_once(", expected ")
        .map(|(_, expected)| expected)
}

fn unknown_key(rest: &str) -> Option<&str> {
    rest.rsplit_once("`, expected ")
        .or_else(|| rest.rsplit_once("`, there are no fields"))
        .map(|(key, _)| key)
}

fn described(message: &str, field: &[Segment]) -> String {
    let at = at_path(field);
    if let Some(rest) = message.strip_prefix("unknown field `") {
        let parent = match (unknown_key(rest), field.split_last()) {
            (Some(key), Some((Segment::Key(last), parent))) if key == last => parent,
            _ => field,
        };
        let table = at_path(parent);
        return match expected_after(rest) {
            Some(expected) => format!(
                "unknown field in {table}: the table holds a key the schema does not name, \
                 expected {expected}"
            ),
            None => format!(
                "unknown field in {table}: the table holds a key, and the schema names no key \
                 there"
            ),
        };
    }
    if let Some(rest) = message.strip_prefix("unknown variant `") {
        return match expected_after(rest) {
            Some(expected) => format!("unknown variant at {at}, expected {expected}"),
            None => format!("unknown variant at {at}; this value takes no variant"),
        };
    }
    for (prefix, kind) in [
        ("missing field `", "missing field"),
        ("duplicate field `", "duplicate field"),
    ] {
        if let Some(rest) = message.strip_prefix(prefix) {
            let mut named = field.to_vec();
            if let Some(name) = rest.strip_suffix('`') {
                named.push(Segment::Key(name.to_string()));
            }
            return format!("{kind} {}", at_path(&named));
        }
    }
    for (prefix, kind) in [
        ("invalid type: ", "wrong type"),
        ("invalid value: ", "invalid value"),
        ("invalid length ", "invalid length"),
    ] {
        if let Some(rest) = message.strip_prefix(prefix) {
            return match expected_after(rest) {
                Some(expected) => format!("{kind} at {at}, expected {expected}"),
                None => format!("{kind} at {at}"),
            };
        }
    }
    match message.strip_prefix(RULE_MARK) {
        Some(rule) => rule.to_string(),
        None => format!("the value at {at} does not fit the schema"),
    }
}

fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let before = text.get(..offset.min(text.len())).unwrap_or("");
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    (line, column)
}

fn covers(span: Option<std::ops::Range<usize>>, offset: usize) -> bool {
    span.is_some_and(|span| span.start <= offset && offset < span.end.max(span.start + 1))
}

fn key_path_at(table: &toml_edit::Table, offset: usize) -> Vec<Segment> {
    let mut best = Vec::new();
    descend_table(table, offset, &mut Vec::new(), &mut best);
    best
}

fn keep_deepest(path: &[Segment], best: &mut Vec<Segment>) {
    if path.len() > best.len() {
        *best = path.to_vec();
    }
}

fn descend_table(
    table: &toml_edit::Table,
    offset: usize,
    path: &mut Vec<Segment>,
    best: &mut Vec<Segment>,
) {
    if covers(table.span(), offset) {
        keep_deepest(path, best);
    }
    for (key, item) in table.iter() {
        path.push(Segment::Key(key.to_string()));
        if covers(table.key(key).and_then(|key| key.span()), offset) || covers(item.span(), offset)
        {
            keep_deepest(path, best);
        }
        match item {
            toml_edit::Item::Table(table) => descend_table(table, offset, path, best),
            toml_edit::Item::ArrayOfTables(tables) => {
                for table in tables.iter() {
                    descend_table(table, offset, path, best);
                }
            }
            toml_edit::Item::Value(value) => descend_value(value, offset, path, best),
            toml_edit::Item::None => {}
        }
        path.pop();
    }
}

fn descend_value(
    value: &toml_edit::Value,
    offset: usize,
    path: &mut Vec<Segment>,
    best: &mut Vec<Segment>,
) {
    match value {
        toml_edit::Value::InlineTable(table) => {
            for (key, value) in table.iter() {
                path.push(Segment::Key(key.to_string()));
                if covers(table.key(key).and_then(|key| key.span()), offset)
                    || covers(value.span(), offset)
                {
                    keep_deepest(path, best);
                }
                descend_value(value, offset, path, best);
                path.pop();
            }
        }
        toml_edit::Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                path.push(Segment::Index(index));
                if covers(value.span(), offset) {
                    keep_deepest(path, best);
                }
                descend_value(value, offset, path, best);
                path.pop();
            }
        }
        _ => {}
    }
}

fn malformed(path: &Path, text: &str, error: &toml_edit::TomlError) -> ConfigError {
    let message = match error.message().trim_start().starts_with("duplicate key") {
        true => "the TOML defines a key twice",
        false => "the TOML is malformed",
    };
    refusal(path, text, error.span(), message.to_string())
}

fn absolutized(mut config: Config) -> Result<Config, ConfigError> {
    absolute("stub.root", &mut config.stub.root)?;
    absolute("report.dir", &mut config.report.dir)?;
    if let Some(workspace) = config.workspace.as_mut() {
        absolute("workspace.root", &mut workspace.root)?;
        if let Some(fixture) = workspace.fixture.as_mut() {
            absolute("workspace.fixture", fixture)?;
        }
    }
    if let Some(record) = config
        .factory
        .as_mut()
        .and_then(|factory| factory.record.as_mut())
    {
        absolute("factory.record.repository", &mut record.repository)?;
    }
    if let Some(spool) = config
        .ledger
        .as_mut()
        .and_then(|ledger| ledger.spool.as_mut())
    {
        absolute("ledger.spool", spool)?;
    }
    if let Some(github) = config.github.as_mut() {
        absolute("github.config_dir", &mut github.config_dir)?;
        if let Some(work) = github.work.as_mut() {
            absolute("github.work", work)?;
        }
    }
    Ok(config)
}

fn absolute(key: &'static str, path: &mut PathBuf) -> Result<(), ConfigError> {
    let resolved = std::path::absolute(&*path).map_err(|error| ConfigError::Unresolvable {
        key,
        reason: error.to_string(),
    })?;
    *path = resolved;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use fiddle_core::{
        ENSURE_BRANCH_PUBLISHED, ENSURE_CHECK_REQUESTED, ENSURE_PULL_REQUEST,
        ENSURE_PULL_REQUEST_BODY, ENSURE_PULL_REQUEST_READY, JIRA_COMMENT_ADDED, JIRA_ISSUE_FILED,
        JIRA_ISSUE_TRANSITIONED, JIRA_PULL_REQUEST_LINKED, PUBLISH_DECISION_REQUEST,
        PULL_REQUEST_ANSWERED,
    };

    const VALID: &str = r#"
[project]
name = "p"

[stub]
root = "s"

[report]
dir = "r"

[agent]
model = "claude-sonnet-5"
base_url = "https://litellm.firn.snplow.net/v1"
api_key = { env = "LITELLM_API_KEY" }
max_turns = 12

[workspace]
root = ".fiddle/workspaces"
isolation = "git-worktree"
fixture = "fixtures/m1-demo"
check = { program = "cargo", args = ["test", "--offline"] }
"#;

    #[test]
    fn the_agent_and_workspace_tables_load() {
        let cfg: Config = toml::from_str(VALID).unwrap();
        let agent = cfg.agent.unwrap();
        assert_eq!(agent.model, "claude-sonnet-5");
        assert_eq!(agent.api_key.env, "LITELLM_API_KEY");
        assert_eq!(agent.max_turns, 12);
        assert_eq!(cfg.workspace.unwrap().isolation, Isolation::GitWorktree);
    }

    #[test]
    fn the_repository_under_repair_and_its_check_are_configured() {
        let workspace = toml::from_str::<Config>(VALID).unwrap().workspace.unwrap();
        assert_eq!(workspace.fixture, Some(PathBuf::from("fixtures/m1-demo")));
        let check = workspace.check.expect("the check is part of the document");
        assert_eq!(check.program, "cargo");
        assert_eq!(check.args, ["test", "--offline"]);
    }

    #[test]
    fn an_unconfigured_fixture_and_check_are_absent_rather_than_guessed() {
        let cfg: Config = toml::from_str(
            "[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n[workspace]\n",
        )
        .unwrap();
        let workspace = cfg.workspace.unwrap();
        assert_eq!(workspace.fixture, None);
        assert!(workspace.check.is_none());
    }

    #[test]
    fn a_check_may_take_no_arguments_and_is_still_strict() {
        let with = |check: &str| {
            toml::from_str::<Config>(&VALID.replace(
                r#"check = { program = "cargo", args = ["test", "--offline"] }"#,
                check,
            ))
        };
        let workspace = with(r#"check = { program = "make" }"#)
            .unwrap()
            .workspace
            .unwrap();
        assert!(workspace.check.unwrap().args.is_empty());

        assert!(
            with(r#"check = { program = "make", timeout = "5m" }"#).is_err(),
            "the check is bounded by workspace.command_timeout; a second place \
             to write that down is a second place for the two to disagree"
        );
        assert!(
            with(r#"check = { args = ["test"] }"#).is_err(),
            "a check with no program names nothing to run"
        );
    }

    const WORKSPACE_ONLY: &str = "[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n\
                                  [report]\ndir=\"r\"\n[workspace]\n";

    #[test]
    fn a_deployment_declares_the_programs_an_attempt_may_run() {
        let workspace = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}\
             [[workspace.commands]]\nprogram = \"go\"\nargs = [\"mod\", \"tidy\"]\n\n\
             [[workspace.commands]]\nprogram = \"go\"\nargs = [\"mod\", \"edit\"]\n\
             extend = \"arguments\"\n"
        ))
        .expect("a deployment that repairs an ecosystem declares that ecosystem")
        .workspace
        .unwrap();

        assert_eq!(workspace.commands.len(), 2);
        assert_eq!(workspace.commands[0].program, "go");
        assert_eq!(workspace.commands[0].args, ["mod", "tidy"]);
        assert_eq!(
            workspace.commands[0].extend,
            Extend::None,
            "a declaration that says nothing about extension takes no argument \
             from the model"
        );
        assert_eq!(workspace.commands[1].extend, Extend::Arguments);
    }

    #[test]
    fn a_declaration_needs_no_argument_and_no_extension_key() {
        let workspace = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}[[workspace.commands]]\nprogram = \"tidy\"\n"
        ))
        .expect("a program with no argument is a whole declaration")
        .workspace
        .unwrap();
        assert!(workspace.commands[0].args.is_empty());
        assert_eq!(workspace.commands[0].extend, Extend::None);
    }

    #[test]
    fn a_declaration_naming_no_program_is_refused() {
        let error = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}[[workspace.commands]]\nargs = [\"tidy\"]\n"
        ))
        .expect_err("arguments without a program name nothing to run");
        assert!(error.message().contains("program"), "{error}");
    }

    #[test]
    fn a_declaration_carries_no_bound_of_its_own() {
        let error = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}[[workspace.commands]]\nprogram = \"tidy\"\n\
             timeout = \"5m\"\n"
        ))
        .expect_err("a declared command is bounded by workspace.command_timeout, not by itself");
        assert!(error.message().contains("timeout"), "{error}");
    }

    #[test]
    fn an_unknown_extension_value_is_refused_rather_than_read_as_permission() {
        let error = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}[[workspace.commands]]\nprogram = \"tidy\"\n\
             extend = \"anything\"\n"
        ))
        .expect_err("a value the schema does not admit must not become the permissive one");
        assert!(
            error.message().contains("none") && error.message().contains("arguments"),
            "the refusal must name the two answers this key takes: {error}"
        );
    }

    #[test]
    fn one_command_declared_twice_is_refused_because_it_answers_one_question_twice() {
        let error = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}\
             [[workspace.commands]]\nprogram = \"go\"\nargs = [\"mod\", \"edit\"]\n\n\
             [[workspace.commands]]\nprogram = \"go\"\nargs = [\"mod\", \"edit\"]\n\
             extend = \"arguments\"\n"
        ))
        .expect_err("two entries for one command say two things about what may vary");
        assert!(
            error.message().contains("`[[workspace.commands]]`")
                && error.message().contains("same arguments twice")
                && !error.message().contains("mod edit"),
            "the refusal names the table and the rule, and no value: {error}"
        );
    }

    #[test]
    fn two_declarations_sharing_a_program_and_differing_in_arguments_both_stand() {
        let workspace = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}\
             [[workspace.commands]]\nprogram = \"go\"\nargs = [\"mod\", \"tidy\"]\n\n\
             [[workspace.commands]]\nprogram = \"go\"\nargs = [\"mod\", \"edit\"]\n\
             extend = \"arguments\"\n"
        ))
        .expect("one program with two argument lists is two declarations")
        .workspace
        .unwrap();
        assert_eq!(workspace.commands.len(), 2);
    }

    #[test]
    fn a_document_declaring_no_command_declares_none_rather_than_a_default() {
        let workspace = toml::from_str::<Config>(WORKSPACE_ONLY)
            .unwrap()
            .workspace
            .unwrap();
        assert!(
            workspace.commands.is_empty(),
            "a default program name would put an ecosystem back into Rust"
        );
    }

    const THREE_CHECKS: &str = r#"
[[workspace.checks]]
program = "go"
args = ["build", "./..."]
success = "exit-zero"

[[workspace.checks]]
program = "go"
args = ["fmt", "./..."]
success = "exit-zero-and-no-output"

[[workspace.checks]]
program = "wizcli"
args = ["scan"]
success = "artefact-written"
"#;

    #[test]
    fn checks_declare_their_own_success_criterion() {
        let workspace = toml::from_str::<Config>(&format!("{WORKSPACE_ONLY}{THREE_CHECKS}"))
            .unwrap()
            .workspace
            .unwrap();
        assert_eq!(workspace.checks.len(), 3);
        assert_eq!(workspace.checks[0].success, Success::ExitZero);
        assert_eq!(workspace.checks[1].success, Success::ExitZeroAndNoOutput);
        assert_eq!(workspace.checks[2].success, Success::ArtefactWritten);
        assert_eq!(
            workspace
                .checks
                .iter()
                .map(|c| (c.program.as_str(), c.args.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("go", vec!["build".to_string(), "./...".to_string()]),
                ("go", vec!["fmt".to_string(), "./...".to_string()]),
                ("wizcli", vec!["scan".to_string()]),
            ]
        );
    }

    #[test]
    fn one_command_declared_two_ways_keeps_both_meanings() {
        let checks = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}\n\
             [[workspace.checks]]\nprogram = \"go\"\nargs = [\"fmt\", \"./...\"]\n\
             success = \"exit-zero\"\n\n\
             [[workspace.checks]]\nprogram = \"go\"\nargs = [\"fmt\", \"./...\"]\n\
             success = \"exit-zero-and-no-output\"\n"
        ))
        .unwrap()
        .workspace
        .unwrap()
        .checks;
        assert_eq!(checks[0].success, Success::ExitZero);
        assert_eq!(
            checks[1].success,
            Success::ExitZeroAndNoOutput,
            "one command, two declarations, two meanings"
        );
    }

    #[test]
    fn every_check_must_declare_a_criterion_however_familiar_its_program() {
        for entry in [
            "program = \"go\"\nargs = [\"fmt\", \"./...\"]\n",
            "program = \"wizcli\"\nargs = [\"scan\"]\n",
        ] {
            let error =
                toml::from_str::<Config>(&format!("{WORKSPACE_ONLY}[[workspace.checks]]\n{entry}"))
                    .expect_err("a check that declares nothing must be refused");
            assert!(
                error.message().contains("success"),
                "the diagnostic must name the missing key, got: {}",
                error.message()
            );
        }
    }

    #[test]
    fn a_criterion_outside_the_closed_set_is_refused_with_the_set() {
        let error = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}[[workspace.checks]]\nprogram = \"go\"\nsuccess = \"no-output\"\n"
        ))
        .expect_err("`no-output` is not a criterion this deployment can honour");
        let message = error.message();
        assert!(
            message.contains("no-output") && message.contains("artefact-written"),
            "the diagnostic must name what was written and what was available, \
             got: {message}"
        );
    }

    #[test]
    fn an_unknown_key_inside_a_check_is_refused() {
        let error = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}[[workspace.checks]]\nprogram = \"go\"\n\
             success = \"exit-zero\"\ntimeout = \"5m\"\n"
        ))
        .expect_err("a check is bounded by workspace.command_timeout, not by itself");
        assert!(
            error.message().contains("timeout"),
            "got: {}",
            error.message()
        );
    }

    #[test]
    fn the_singular_check_still_loads_for_the_m1_capability() {
        let workspace = toml::from_str::<Config>(&format!(
            "{WORKSPACE_ONLY}check = {{ program = \"cargo\", args = [\"test\"] }}\n"
        ))
        .expect("every document written against M1 keeps loading")
        .workspace
        .unwrap();
        assert_eq!(workspace.check.expect("the M1 check").program, "cargo");
        assert!(
            workspace.checks.is_empty(),
            "an unwritten list is empty, not invented from the singular check"
        );
    }

    #[test]
    fn naming_both_shapes_is_refused_rather_than_resolved_by_precedence() {
        const SINGULAR: &str = "check = { program = \"cargo\", args = [\"test\"] }\n";
        let both = format!("{WORKSPACE_ONLY}{SINGULAR}{THREE_CHECKS}");

        toml::from_str::<toml::Table>(&both)
            .expect("the document must be well-formed TOML for its refusal to mean anything");

        assert!(toml::from_str::<Config>(&both.replace(SINGULAR, "")).is_ok());
        assert!(toml::from_str::<Config>(&both.replace(THREE_CHECKS, "")).is_ok());

        let error = toml::from_str::<Config>(&both)
            .expect_err("a contradiction is refused, never silently ranked");
        let message = error.message().to_string();
        assert!(
            message.contains("`[workspace] check`") && message.contains("`[[workspace.checks]]`"),
            "the diagnostic must name both shapes so the operator knows which \
             two lines conflict: {message}"
        );
        assert!(
            message.contains("no precedence"),
            "and must say that neither wins, since a reader's first guess is \
             that one of them quietly does: {message}"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(&path, &both).unwrap();
        let ConfigError::Invalid { at, .. } = load(&path).unwrap_err() else {
            panic!("a document naming both shapes is an invalid document");
        };
        let line = both
            .lines()
            .position(|line| line.starts_with("[workspace]"))
            .unwrap()
            + 1;
        assert!(
            at.starts_with(&format!(":{line}:")),
            "the location belongs on the table holding the contradiction, got {at}"
        );
    }

    #[test]
    fn a_resolved_secret_in_configuration_is_refused() {
        let bad = VALID.replace(
            r#"api_key = { env = "LITELLM_API_KEY" }"#,
            r#"api_key = "sk-literal-secret""#,
        );
        assert!(toml::from_str::<Config>(&bad).is_err());
    }

    #[test]
    fn a_written_base_url_is_the_value_the_document_carries() {
        let agent = toml::from_str::<Config>(VALID).unwrap().agent.unwrap();
        let WrittenOrNamed::Written(written) = agent.base_url else {
            panic!("the document writes the endpoint, so it must load as written")
        };
        assert_eq!(written, "https://litellm.firn.snplow.net/v1");
    }

    #[test]
    fn a_named_base_url_is_the_variable_the_document_names() {
        let text = VALID.replace(
            r#"base_url = "https://litellm.firn.snplow.net/v1""#,
            r#"base_url = { env = "FIDDLE_MODEL_BASE_URL" }"#,
        );
        let agent = toml::from_str::<Config>(&text).unwrap().agent.unwrap();
        let WrittenOrNamed::Named(variable) = agent.base_url else {
            panic!("the document names the endpoint, so it must load as named")
        };
        assert_eq!(variable, "FIDDLE_MODEL_BASE_URL");
    }

    #[test]
    fn a_base_url_naming_no_variable_is_refused() {
        for table in [
            r#"{ env = "" }"#,
            r#"{ env = "  " }"#,
            "{ }",
            r#"{ name = "V" }"#,
        ] {
            let text = VALID.replace(r#""https://litellm.firn.snplow.net/v1""#, table);
            assert!(
                toml::from_str::<Config>(&text).is_err(),
                "`base_url = {table}` names no variable and must be refused"
            );
        }
    }

    #[test]
    fn a_credential_is_still_refused_in_the_form_base_url_now_accepts() {
        let bad = VALID.replace(
            r#"api_key = { env = "LITELLM_API_KEY" }"#,
            r#"api_key = "sk-literal-secret""#,
        );
        let error = toml::from_str::<Config>(&bad).unwrap_err();
        assert_eq!(
            error.message(),
            Rule::from(CREDENTIAL_MUST_BE_NAMED).to_string(),
            "a written endpoint must not make a written credential legal"
        );
    }

    #[test]
    fn an_m0_shaped_document_still_loads() {
        let cfg: Config =
            toml::from_str("[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n")
                .unwrap();
        assert!(cfg.agent.is_none() && cfg.workspace.is_none());
    }

    #[test]
    fn forty_turns_of_the_largest_tool_result_stay_inside_the_measured_context() {
        const CONTEXT_TOKENS: usize = 262_144;
        const BYTES_PER_TOKEN: usize = 4;
        const REFUSED_REQUEST_BYTES: usize = 1_527_171;

        let per_turn =
            fiddle_runtime::agent::RESULT_CAP_BYTES + fiddle_runtime::agent::NOTE_ALLOWANCE_BYTES;
        let worst = default_max_turns() * per_turn;

        assert!(
            worst < CONTEXT_TOKENS * BYTES_PER_TOKEN,
            "{} turns of {per_turn} bytes reach {worst} bytes, and the context holds {} bytes",
            default_max_turns(),
            CONTEXT_TOKENS * BYTES_PER_TOKEN
        );
        assert!(
            worst < REFUSED_REQUEST_BYTES,
            "the gateway refused a request of {REFUSED_REQUEST_BYTES} bytes, and this bound \
             permits {worst}"
        );
    }

    fn agent_with(line: &str) -> Result<Config, toml::de::Error> {
        toml::from_str(&format!(
            "[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [agent]\nmodel=\"m\"\nbase_url=\"u\"\napi_key={{env=\"K\"}}\n{line}\n[workspace]\n"
        ))
    }

    #[test]
    fn a_document_can_ask_for_the_messages_protocol() {
        let agent = agent_with("protocol = \"messages\"")
            .unwrap()
            .agent
            .unwrap();
        assert_eq!(agent.protocol, fiddle_runtime::Protocol::Messages);
        assert!(agent.protocol.caches());
    }

    fn loaded_with(lines: &str) -> Result<Config, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deployment.toml");
        std::fs::write(
            &path,
            format!(
                "[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
                 [agent]\nmodel=\"m\"\nbase_url=\"u\"\napi_key={{env=\"K\"}}\n{lines}\n\
                 [workspace]\n"
            ),
        )
        .unwrap();
        load(&path)
    }

    #[test]
    fn a_sweep_bound_above_one_run_s_group_limit_is_refused_when_the_document_loads() {
        let limit = fiddle_runtime::cve::factory::GROUP_LIMIT;
        let bounded = |bound: usize| {
            loaded_with(&format!(
                "[orchestration.cve]\nimage = \"i\"\nmax_findings = {bound}"
            ))
        };
        assert!(bounded(limit).is_ok(), "{limit} advisories fit one run");
        let ConfigError::Invalid { at, message, .. } = bounded(limit + 1).unwrap_err() else {
            panic!("a bound above {limit} is an invalid document");
        };
        assert!(!at.is_empty(), "the refusal names the line of max_findings");
        assert!(
            message.contains(&limit.to_string()) && message.contains("max_findings"),
            "{message}"
        );
    }

    #[test]
    fn thinking_can_be_turned_off_on_the_messages_protocol() {
        let agent = loaded_with("protocol = \"messages\"\nthinking = \"disabled\"")
            .expect("both settings belong together")
            .agent
            .unwrap();
        assert_eq!(agent.thinking, fiddle_runtime::Thinking::Disabled);
        assert_eq!(
            loaded_with("protocol = \"messages\"")
                .unwrap()
                .agent
                .unwrap()
                .thinking,
            fiddle_runtime::Thinking::Default,
            "a document that names no thinking leaves the model to decide"
        );
    }

    #[test]
    fn turning_thinking_off_without_the_messages_protocol_is_refused() {
        let ConfigError::Invalid { at, message, .. } = loaded_with("thinking = \"disabled\"")
            .expect_err("a setting nothing would send is refused, not ignored")
        else {
            panic!("a setting nothing would send is an invalid document");
        };
        assert_eq!(message, THINKING_NEEDS_MESSAGES);
        assert_eq!(
            at, ":11:12",
            "the refusal points at the value of `thinking`"
        );
    }

    #[test]
    fn a_protocol_this_build_does_not_speak_is_refused() {
        let refused = agent_with("protocol = \"anthropic\"")
            .expect_err("a misspelt protocol must not fall back to the default silently");
        let said = refused.to_string();
        assert!(
            said.contains("chat-completions") && said.contains("messages"),
            "the refusal names the protocols this build speaks: {said}"
        );
    }

    #[test]
    fn the_defaults_are_the_ones_documented() {
        let cfg: Config = toml::from_str(
            "[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [agent]\nmodel=\"m\"\nbase_url=\"u\"\napi_key={env=\"K\"}\n[workspace]\n",
        )
        .unwrap();

        let agent = cfg.agent.unwrap();
        assert_eq!(agent.max_turns, 40, "the inner bound Rig enforces");
        assert_eq!(
            agent.max_capability_attempts, 3,
            "the outer bound, which is parsed and not consumed — ADR 013"
        );
        assert_eq!(agent.max_tokens, 8192);
        assert_eq!(
            agent.protocol,
            fiddle_runtime::Protocol::ChatCompletions,
            "a document that names no protocol keeps the route ADR 012 chose"
        );
        assert_eq!(agent.max_changed_files, 16);
        assert_eq!(agent.deadline.as_duration(), Duration::from_secs(45 * 60));
        assert_eq!(
            agent.tool_timeout.as_duration(),
            Duration::from_secs(15 * 60),
            "equal to the workspace command timeout, so neither tightens the \
             other until an operator asks for it"
        );

        let workspace = cfg.workspace.unwrap();
        assert_eq!(workspace.root, PathBuf::from(".fiddle/workspaces"));
        assert_eq!(workspace.isolation, Isolation::GitWorktree);
        assert_eq!(
            workspace.command_timeout.as_duration(),
            Duration::from_secs(15 * 60)
        );
        assert_eq!(workspace.cleanup, Cleanup::Always);
    }

    #[test]
    fn the_two_attempt_bounds_are_set_separately() {
        let cfg: Config = toml::from_str(
            "[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n\
             [agent]\nmodel=\"m\"\nbase_url=\"u\"\napi_key={env=\"K\"}\n\
             max_turns=7\nmax_capability_attempts=2\n",
        )
        .unwrap();
        let agent = cfg.agent.unwrap();
        assert_eq!(agent.max_turns, 7);
        assert_eq!(agent.max_capability_attempts, 2);
    }

    #[test]
    fn an_unknown_key_inside_the_agent_table_is_refused_at_its_line() {
        let text = VALID.replace("max_turns = 12", "temperature = 0.7");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(&path, &text).unwrap();

        let ConfigError::Invalid { at, message, .. } = load(&path).unwrap_err() else {
            panic!("an unknown key is an invalid document");
        };
        assert!(
            message.starts_with(
                "unknown field in `agent`: the table holds a key the schema does not name, \
                 expected one of `model`"
            ) && !message.contains("temperature"),
            "the message names the table and the fields it takes, and not the key, got {message}"
        );
        let line = text
            .lines()
            .position(|l| l.starts_with("temperature"))
            .unwrap()
            + 1;
        assert!(
            at.starts_with(&format!(":{line}:")),
            "the location is the offending line, got {at}"
        );
    }

    #[test]
    fn an_unknown_key_inside_the_workspace_table_is_refused() {
        let bad = VALID.replace("isolation = \"git-worktree\"", "network = \"open\"");
        let err = toml::from_str::<Config>(&bad).unwrap_err();
        assert!(err.message().contains("network"), "got {}", err.message());
    }

    #[test]
    fn an_unsupported_isolation_or_cleanup_is_refused() {
        let bad = VALID.replace("isolation = \"git-worktree\"", "isolation = \"none\"");
        assert!(toml::from_str::<Config>(&bad).is_err());
        let bad = VALID.replace("isolation = \"git-worktree\"", "cleanup = \"never\"");
        assert!(toml::from_str::<Config>(&bad).is_err());
    }

    #[test]
    fn a_duration_is_written_with_its_unit() {
        let with = |text: &str| {
            toml::from_str::<Config>(&VALID.replace(
                "max_turns = 12",
                &format!("max_turns = 12\ndeadline = \"{text}\""),
            ))
            .map(|c| c.agent.unwrap().deadline.as_duration())
        };
        assert_eq!(with("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(with("45m").unwrap(), Duration::from_secs(2700));
        assert_eq!(with("2h").unwrap(), Duration::from_secs(7200));

        assert!(with("45").is_err(), "a unit-free number must not parse");
        assert!(with("45 minutes").is_err(), "unknown unit");
        assert!(with("-5m").is_err(), "a negative bound is not a bound");
        assert!(with("0s").is_err(), "a zero bound is a typo, not a policy");
    }

    #[test]
    fn a_rendered_duration_parses_back_to_itself() {
        for (seconds, expected) in [
            (45 * 60, "45m"),
            (15 * 60, "15m"),
            (2 * 3600, "2h"),
            (90, "90s"),
            (1, "1s"),
        ] {
            let rendered = HumanDuration::secs(seconds).to_string();
            assert_eq!(rendered, expected);
            assert_eq!(
                rendered.parse::<HumanDuration>().unwrap().as_duration(),
                Duration::from_secs(seconds),
                "a reported duration must be one this schema accepts: {rendered}"
            );
        }
    }

    #[test]
    fn the_refusal_of_a_credential_does_not_repeat_it() {
        let text = VALID.replace(
            r#"api_key = { env = "LITELLM_API_KEY" }"#,
            r#"api_key = "sk-literal-secret""#,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(&path, &text).unwrap();

        let refused = load(&path).unwrap_err();
        assert!(
            miette::Diagnostic::source_code(&refused).is_none(),
            "no configuration error carries the source: {refused:?}"
        );
        let said = refused.to_string();
        let rendered = format!("{:?}", miette::Report::new(refused));
        assert!(
            !rendered.contains("sk-literal-secret"),
            "the rendered diagnostic quoted the credential: {rendered}"
        );
        assert!(
            rendered.contains("fiddle.toml:14:"),
            "showing no excerpt must not cost the location: {rendered}"
        );
        assert!(
            said.contains(CREDENTIAL_MUST_BE_NAMED),
            "the refusal rule is fiddle's own message, so it is shown: {said}"
        );
    }

    #[test]
    fn every_schema_message_is_built_from_its_kind_and_its_key_path() {
        let path = |keys: &[&str]| {
            keys.iter()
                .map(|key| match key.parse::<usize>() {
                    Ok(index) => Segment::Index(index),
                    Err(_) => Segment::Key(key.to_string()),
                })
                .collect::<Vec<_>>()
        };
        let rule = Rule::from(CREDENTIAL_MUST_BE_NAMED).to_string();
        for (written, keys, built) in [
            (
                "invalid type: string \"SECRET, expected nothing\", expected usize",
                path(&["agent", "max_turns"]),
                "wrong type at `agent.max_turns`, expected usize",
            ),
            (
                "invalid value: integer `-1`, expected u32",
                path(&["github", "read_retry", "attempts"]),
                "invalid value at `github.read_retry.attempts`, expected u32",
            ),
            (
                "invalid length 3, expected a pair",
                path(&["workspace", "checks", "0", "args"]),
                "invalid length at `workspace.checks.0.args`, expected a pair",
            ),
            (
                "unknown variant `SECRET`, expected one of `allow`, `deny`",
                path(&["ledger", "policy"]),
                "unknown variant at `ledger.policy`, expected one of `allow`, `deny`",
            ),
            (
                "unknown variant `SECRETB`, expected one of `schedule`, `event`, `manual`",
                path(&["ledger", "trigger", "SECRETB"]),
                "unknown variant at `ledger.trigger.<key>`, expected one of `schedule`, `event`, \
                 `manual`",
            ),
            (
                "unknown field `SECRET`, expected `env`",
                path(&["ledger", "token", "SECRET"]),
                "unknown field in `ledger.token`: the table holds a key the schema does not name, \
                 expected `env`",
            ),
            (
                "unknown field `https://u:SECRET@h`, expected one of `dir`",
                path(&["report", "https://u:SECRET@h"]),
                "unknown field in `report`: the table holds a key the schema does not name, \
                 expected one of `dir`",
            ),
            (
                "unknown field `colour`, expected one of `project`",
                path(&["colour"]),
                "unknown field in the top of the document: the table holds a key the schema does \
                 not name, expected one of `project`",
            ),
            (
                "unknown field `x`, there are no fields",
                path(&["ledger", "x"]),
                "unknown field in `ledger`: the table holds a key, and the schema names no key \
                 there",
            ),
            (
                "missing field `base_url`",
                path(&["agent"]),
                "missing field `agent.base_url`",
            ),
            (
                "missing field `project`",
                path(&[]),
                "missing field `project`",
            ),
            (
                "duplicate field `env`",
                path(&["ledger", "token"]),
                "duplicate field `ledger.token.env`",
            ),
            (
                "invalid value: string \"maybe\", expected one of `allow`",
                path(&["github", "policy", "ledger.records_appended"]),
                "invalid value at `github.policy.ledger.records_appended`, expected one of `allow`",
            ),
            (
                "invalid value: string \"maybe\", expected one of `allow`",
                path(&["github", "policy", "sk-ant-SECRETD"]),
                "invalid value at `github.policy.<key>`, expected one of `allow`",
            ),
            (
                rule.as_str(),
                path(&["agent", "api_key"]),
                CREDENTIAL_MUST_BE_NAMED,
            ),
            (
                CREDENTIAL_MUST_BE_NAMED,
                path(&["agent", "api_key"]),
                "the value at `agent.api_key` does not fit the schema",
            ),
            (
                "wanted string or table",
                path(&["workspace", "isolation"]),
                "the value at `workspace.isolation` does not fit the schema",
            ),
        ] {
            assert_eq!(described(written, &keys), built, "from {written:?}");
        }
    }

    #[test]
    fn a_key_path_segment_is_shown_only_when_the_schema_defines_it() {
        for shown in [
            "agent",
            "api_key",
            "max_tokens_total",
            "nothing_selected",
            "env",
            "ledger.records_appended",
            "ensure_pull_request",
        ] {
            assert_eq!(shown_key(shown), shown);
        }
        for masked in [
            "SECRETB",
            "sk-ant-SECRETD",
            "api_kye",
            "api-key",
            "Token",
            "https://u:p@h",
            "ledger.records_appended_x",
        ] {
            assert_eq!(shown_key(masked), "<key>", "{masked}");
        }
    }

    fn fields_under(path: &[String]) -> Option<Vec<String>> {
        let probe = "zz_probe";
        let base: String = [
            ("project", "[project]\nname=\"p\"\n"),
            ("stub", "[stub]\nroot=\"s\"\n"),
            ("report", "[report]\ndir=\"r\"\n"),
        ]
        .iter()
        .filter(|(table, _)| path.first().map(String::as_str) != Some(*table))
        .map(|(_, text)| *text)
        .collect();
        let quoted = path
            .iter()
            .map(|key| format!("\"{key}\""))
            .collect::<Vec<_>>()
            .join(".");
        let documents = match path.is_empty() {
            true => vec![format!("{probe} = 1\n{base}")],
            false => vec![
                format!("{base}[{quoted}]\n{probe} = 1\n"),
                format!("{base}[[{quoted}]]\n{probe} = 1\n"),
            ],
        };
        documents.iter().find_map(|document| {
            let error = toml::from_str::<Config>(document).err()?;
            let listed = error
                .message()
                .strip_prefix(&format!("unknown field `{probe}`, expected "))?
                .to_string();
            Some(
                listed
                    .split('`')
                    .skip(1)
                    .step_by(2)
                    .map(str::to_string)
                    .collect(),
            )
        })
    }

    fn schema_keys_under(path: &mut Vec<String>, found: &mut std::collections::BTreeSet<String>) {
        let Some(fields) = fields_under(path) else {
            return;
        };
        for field in fields {
            found.insert(field.clone());
            path.push(field);
            schema_keys_under(path, found);
            path.pop();
        }
    }

    #[test]
    fn the_schema_keys_are_every_field_the_config_schema_defines() {
        let mut found = std::collections::BTreeSet::new();
        schema_keys_under(&mut Vec::new(), &mut found);
        let listed: std::collections::BTreeSet<String> =
            SCHEMA_KEYS.iter().map(|key| key.to_string()).collect();
        assert!(
            found.contains("ledger") && found.contains("nothing_selected") && found.contains("env")
        );
        assert_eq!(
            listed, found,
            "SCHEMA_KEYS must be the field names the schema reports: {found:?}"
        );
    }

    const FORGE: &str = r#"
[project]
name = "p"

[stub]
root = "s"

[report]
dir = "r"

[github]
repo = "peel/fiddle"
base = "main"
token = { env = "FIDDLE_GITHUB_TOKEN" }
"#;

    fn github(text: &str) -> GitHub {
        toml::from_str::<Config>(text).unwrap().github.unwrap()
    }

    #[test]
    fn the_github_table_loads_and_names_its_credential() {
        let github = github(FORGE);
        assert_eq!(github.repo.to_string(), "peel/fiddle");
        assert_eq!(github.repo.owner, "peel");
        assert_eq!(github.repo.name, "fiddle");
        assert_eq!(github.base, "main");
        assert_eq!(github.token.env, "FIDDLE_GITHUB_TOKEN");
    }

    #[test]
    fn the_forge_defaults_are_the_ones_documented() {
        let github = github(FORGE);
        assert_eq!(github.cli.program, "gh");
        assert!(github.cli.args.is_empty());
        assert_eq!(github.git, PathBuf::from("git"));
        assert_eq!(github.config_dir, PathBuf::from(".fiddle/gh-config"));
        assert_eq!(github.timeout.as_duration(), Duration::from_secs(5 * 60));
        assert!(github.required_checks.is_empty());
        assert_eq!(github.work, None);
        assert_eq!(github.workflow, None);
    }

    #[test]
    fn the_author_fiddle_commits_as_is_read_when_written_and_absent_otherwise() {
        assert!(
            github(FORGE).author.is_none(),
            "a table that names no author leaves fiddle committing as itself"
        );
        let author = github(&format!(
            "{FORGE}\n[github.author]\nname = \"fiddle-ai[bot]\"\nemail = \"1+fiddle-ai[bot]@users.noreply.github.com\"\n"
        ))
        .author
        .expect("a written author reaches the deployment");
        assert_eq!(
            author.resolved(),
            fiddle_runtime::CommitAuthor {
                name: "fiddle-ai[bot]".to_string(),
                email: "1+fiddle-ai[bot]@users.noreply.github.com".to_string(),
            },
            "the author reaches the runtime as written"
        );
    }

    fn refusal_of_author(table: &str) -> String {
        toml::from_str::<Config>(&format!("{FORGE}\n[github.author]\n{table}"))
            .expect_err("the author table is refused")
            .message()
            .to_string()
    }

    #[test]
    fn an_author_with_an_empty_name_is_refused_naming_the_key() {
        let refused = refusal_of_author("name = \" \"\nemail = \"bot@example.com\"\n");
        assert!(
            refused.contains("`[github.author] name`"),
            "the refusal names the key it refuses: {refused}"
        );
        assert!(
            toml::from_str::<Config>(&format!(
                "{FORGE}\n[github.author]\nname = \"bot\"\nemail = \"bot@example.com\"\n"
            ))
            .is_ok(),
            "and the same table with a name loads, so the refusal is about the name"
        );
    }

    #[test]
    fn an_author_email_without_an_at_sign_is_refused_naming_the_key() {
        let refused = refusal_of_author("name = \"bot\"\nemail = \"bot.example.com\"\n");
        assert!(
            refused.contains("`[github.author] email"),
            "the refusal names the key it refuses: {refused}"
        );
        assert!(
            !refused.contains("bot.example.com"),
            "and not the value it refuses: {refused}"
        );
    }

    #[test]
    fn an_author_table_refuses_a_key_it_does_not_read() {
        let refused =
            refusal_of_author("name = \"bot\"\nemail = \"bot@example.com\"\nlogin = \"bot\"\n");
        assert!(
            refused.contains("unknown field `login`"),
            "a key nothing reads is refused, not ignored: {refused}"
        );
    }

    #[test]
    fn the_account_fiddle_writes_as_is_read_when_written_and_absent_otherwise() {
        assert_eq!(
            github(FORGE).account,
            None,
            "a table that names no account leaves today's rule in force"
        );
        assert_eq!(
            github(&format!("{FORGE}account = \"fiddle-ai[bot]\"\n")).account,
            Some("fiddle-ai[bot]".to_string()),
            "a written account reaches the deployment as written"
        );
    }

    #[test]
    fn the_handle_is_the_account_without_its_bot_suffix_and_absent_without_one() {
        assert_eq!(github(FORGE).handle(), None, "no account names no handle");
        assert_eq!(
            github(&format!(
                "{FORGE}account = \"snowplow-identities-ai[bot]\"\n"
            ))
            .handle(),
            Some("snowplow-identities-ai"),
            "an App's login names the handle people mention"
        );
        assert_eq!(
            github(&format!(
                "{FORGE}account = \"Snowplow-Identities-AI[bot]\"\n"
            ))
            .handle(),
            Some("Snowplow-Identities-AI"),
            "the case is kept as written"
        );
        assert_eq!(
            github(&format!("{FORGE}account = \"a-person\"\n")).handle(),
            Some("a-person"),
            "a login without the suffix is the handle as written"
        );
    }

    #[test]
    fn the_read_retry_defaults_are_the_ones_documented() {
        let github = github(FORGE);
        assert_eq!(github.read_retry.attempts, 4);
        assert_eq!(
            github.read_retry.initial.as_duration(),
            Duration::from_secs(1)
        );
        assert_eq!(github.read_retry.max.as_duration(), Duration::from_secs(4));
    }

    #[test]
    fn a_written_read_retry_reaches_the_runtime_type() {
        let github = github(&format!(
            "{FORGE}read_retry = {{ attempts = 3, initial = \"2s\", max = \"1m\" }}\n"
        ));
        assert_eq!(github.read_retry.attempts, 3);

        let retry = github.read_retry.as_read_retry();
        assert_eq!(retry.attempts(), 3);
        assert_eq!(
            retry.delay(
                1,
                fiddle_runtime::RetryAdvice {
                    retry_after: Some(Duration::from_secs(3600)),
                    rate_limit_remaining: None,
                },
                &fiddle_core::EffectId("0".repeat(16)),
            ),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn an_unknown_key_inside_the_read_retry_table_is_refused() {
        let bad = format!("{FORGE}read_retry = {{ attempt = 8 }}\n");
        assert!(toml::from_str::<Config>(&bad)
            .unwrap_err()
            .message()
            .contains("attempt"));
    }

    #[test]
    fn a_budget_of_no_reads_at_all_is_refused() {
        let bad = format!("{FORGE}read_retry = {{ attempts = 0 }}\n");
        let message = toml::from_str::<Config>(&bad)
            .unwrap_err()
            .message()
            .to_string();
        assert!(
            message.contains("at least once"),
            "the refusal must say what is wrong, got {message}"
        );

        let fine = format!("{FORGE}read_retry = {{ attempts = 1 }}\n");
        assert_eq!(github(&fine).read_retry.attempts, 1);
    }

    #[test]
    fn a_first_wait_above_the_ceiling_is_refused() {
        let bad = format!("{FORGE}read_retry = {{ initial = \"30s\", max = \"4s\" }}\n");
        let message = toml::from_str::<Config>(&bad)
            .unwrap_err()
            .message()
            .to_string();
        assert!(message.contains("longer than the ceiling"), "got {message}");
    }

    #[tokio::test]
    async fn the_document_decides_how_many_times_the_postcondition_is_read() {
        async fn reads_under(document: &str) -> usize {
            let github = github(&format!("{FORGE}{document}"));
            let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let ctx = unreachable_effect_context();
            let deployment = AllowEverything;
            let executor = fiddle_runtime::effect::Executor::new(
                fiddle_core::PUBLISH_CHANGE,
                "p".to_string(),
                "beans:w-1".to_string(),
                &deployment,
                &ctx,
                &DiscardTheWalk,
                github.read_retry.as_read_retry(),
            );
            let proposed = fiddle_core::ProposedEffect {
                capability: fiddle_core::PUBLISH_CHANGE,
                kind: EffectName::shipped(fiddle_core::ENSURE_BRANCH_PUBLISHED),
                target: "refs/heads/fiddle/abc".to_string(),
                payload: "{}".to_string(),
            };
            executor
                .execute(proposed, NeverSettles(counter.clone()))
                .await
                .expect_err("a postcondition that never appears is never a success");
            counter.load(std::sync::atomic::Ordering::SeqCst)
        }

        assert_eq!(
            reads_under("read_retry = { attempts = 1 }\n").await,
            2,
            "one attempt is one post-mutation read"
        );
        assert_eq!(
            reads_under("read_retry = { attempts = 3, initial = \"1s\", max = \"1s\" }\n").await,
            4,
            "and three is three — the document, not a constant in the executor"
        );
    }

    struct NeverSettles(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    struct NeverObserved;

    impl fiddle_runtime::effect::ObservedState for NeverObserved {
        type Value = ();
        fn describe(&self) -> String {
            unreachable!("this postcondition is never observed")
        }
        fn reference(&self) -> Option<String> {
            None
        }
        fn into_value(self) {}
    }

    #[async_trait::async_trait]
    impl fiddle_runtime::effect::IntegrationOperation for NeverSettles {
        type State = NeverObserved;

        type Error = fiddle_runtime::GhError;

        fn kind(&self) -> fiddle_core::EffectName {
            fiddle_core::EffectName::shipped(fiddle_core::ENSURE_BRANCH_PUBLISHED)
        }

        fn target(&self) -> String {
            "refs/heads/fiddle/abc".to_string()
        }

        fn minimum(&self) -> fiddle_core::HumanDecisionRequirement {
            fiddle_core::HumanDecisionRequirement::Automatic
        }

        fn payload(&self) -> String {
            "{}".to_string()
        }

        async fn inspect(
            &self,
            _ctx: &fiddle_runtime::effect::EffectContext,
        ) -> Result<Option<NeverObserved>, fiddle_runtime::GhError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(None)
        }

        async fn apply(
            &self,
            _ctx: &fiddle_runtime::effect::EffectContext,
            _authorized: &fiddle_runtime::effect::AuthorizedEffect<Self>,
        ) -> Result<(), fiddle_runtime::GhError> {
            Ok(())
        }
    }

    struct AllowEverything;

    impl fiddle_runtime::effect::DeploymentPolicy for AllowEverything {
        fn rule_for(&self, _kind: &EffectName) -> fiddle_core::DeploymentRule {
            fiddle_core::DeploymentRule::Allow
        }
    }

    struct DiscardTheWalk;

    impl fiddle_runtime::effect::EffectTrace for DiscardTheWalk {
        fn step(
            &self,
            _kind: &fiddle_core::EffectName,
            _step: fiddle_runtime::effect::ExecutionStep,
        ) {
        }
    }

    fn unreachable_effect_context() -> fiddle_runtime::effect::EffectContext {
        fiddle_runtime::effect::EffectContext::new(
            fiddle_runtime::GhCli::new(
                PathBuf::from("/nonexistent/gh"),
                Vec::new(),
                String::new(),
                "GH_TOKEN",
                PathBuf::from("/nonexistent"),
                Duration::from_secs(1),
            ),
            fiddle_runtime::git::GitCli::new(
                PathBuf::from("/nonexistent/git"),
                String::new(),
                "FIDDLE_GITHUB_TOKEN",
                Duration::from_secs(1),
            ),
            PathBuf::from("/nonexistent"),
            tokio_util::sync::CancellationToken::new(),
        )
    }

    #[test]
    fn a_literal_forge_token_is_refused() {
        let bad = FORGE.replace(
            r#"token = { env = "FIDDLE_GITHUB_TOKEN" }"#,
            r#"token = "ghp_a_literal_secret""#,
        );
        let error = toml::from_str::<Config>(&bad).unwrap_err();
        assert_eq!(
            error.message(),
            Rule::from(CREDENTIAL_MUST_BE_NAMED).to_string(),
            "the refusal is the rule `load` prints as fiddle wrote it"
        );
    }

    #[test]
    fn an_unknown_key_inside_the_github_or_policy_table_is_refused() {
        let bad = FORGE.replace("base = \"main\"", "reviewers = [\"someone\"]");
        assert!(toml::from_str::<Config>(&bad)
            .unwrap_err()
            .message()
            .contains("reviewers"));

        let bad = format!("{FORGE}\n[github.policy]\nensure_everything = \"deny\"\n");
        let refused = toml::from_str::<Config>(&bad)
            .unwrap_err()
            .message()
            .to_string();
        assert!(
            refused.contains("`[github.policy]`") && !refused.contains("ensure_everything"),
            "{refused}"
        );
    }

    #[test]
    fn a_repository_is_an_owner_and_a_name() {
        assert_eq!(
            "peel/fiddle".parse::<Repo>().unwrap(),
            Repo {
                owner: "peel".to_string(),
                name: "fiddle".to_string()
            }
        );
        for bad in ["fiddle", "peel/", "/fiddle", "peel/fiddle/extra", ""] {
            assert!(
                bad.parse::<Repo>().is_err(),
                "{bad:?} is not owner/name and must not parse"
            );
        }
        assert_eq!(
            "peel/fiddle-effects.acceptance"
                .parse::<Repo>()
                .unwrap()
                .name,
            "fiddle-effects.acceptance"
        );
        assert_eq!(
            "peel/fiddle".parse::<Repo>().unwrap().to_string(),
            "peel/fiddle"
        );
    }

    const RULE_KEYS: [&str; 13] = [
        ENSURE_BRANCH_PUBLISHED,
        ENSURE_PULL_REQUEST,
        ENSURE_CHECK_REQUESTED,
        PUBLISH_DECISION_REQUEST,
        ENSURE_PULL_REQUEST_READY,
        ENSURE_PULL_REQUEST_BODY,
        PULL_REQUEST_ANSWERED,
        JIRA_ISSUE_FILED,
        JIRA_COMMENT_ADDED,
        JIRA_ISSUE_TRANSITIONED,
        JIRA_PULL_REQUEST_LINKED,
        fiddle_runtime::ledger::RECORDS_APPENDED,
        fiddle_runtime::factory::record_authority::RECORD_UPDATED,
    ];

    fn row(key: &str, rule: &str) -> String {
        format!("\"{key}\" = \"{rule}\"\n")
    }

    #[test]
    fn every_effect_this_build_performs_has_a_rule_key_here() {
        let held: Vec<&str> = fiddle_runtime::effect::registry::registered()
            .iter()
            .map(|descriptor| descriptor.name)
            .collect();
        assert_eq!(
            RULE_KEYS.to_vec(),
            held,
            "a registered effect absent from RULE_KEYS is gated by no case below, so a rule an \
             operator writes for it is covered by nothing"
        );
    }

    #[test]
    fn every_rule_key_is_a_distinct_name_a_document_can_spell() {
        let named: std::collections::BTreeSet<_> = RULE_KEYS.iter().collect();
        assert_eq!(named.len(), RULE_KEYS.len(), "a key is listed twice");
        for key in RULE_KEYS {
            assert!(
                EffectName::parse(key).is_ok(),
                "{key} is not a name the grammar admits"
            );
            assert!(
                toml::from_str::<Config>(&format!(
                    "{FORGE}\n[github.policy]\n{}",
                    row(key, "deny")
                ))
                .is_ok(),
                "{key} names no field of the policy table, so no document can gate it"
            );
        }
    }

    #[test]
    fn every_rule_key_governs_the_effect_name_it_is_named_after() {
        for key in RULE_KEYS {
            let table = github(&format!("{FORGE}\n[github.policy]\n{}", row(key, "deny"))).policy;
            for other_key in RULE_KEYS {
                let expected = match other_key == key {
                    true => DeploymentRule::Deny,
                    false => DeploymentRule::Allow,
                };
                assert_eq!(
                    table.rule_for(&EffectName::shipped(other_key)),
                    expected,
                    "with only {key} denied, {other_key} must be {expected:?}"
                );
            }
        }
    }

    #[test]
    fn a_dotted_effect_name_is_gated_only_when_the_document_quotes_it() {
        let quoted = github(&format!(
            "{FORGE}\n[github.policy]\n\"jira.issue_filed\" = \"deny\"\n"
        ))
        .policy;
        assert_eq!(
            quoted.rule_for(&EffectName::shipped(JIRA_ISSUE_FILED)),
            DeploymentRule::Deny,
            "a quoted key is one toml key, so it names the effect it spells"
        );
        let refusal = toml::from_str::<Config>(&format!(
            "{FORGE}\n[github.policy]\njira.issue_filed = \"deny\"\n"
        ))
        .expect_err("an unquoted dotted key is a `jira` table and not a rule")
        .message()
        .to_string();
        assert_eq!(
            refusal,
            "unknown variant `issue_filed`, expected one of `allow`, `require_human`, `deny`",
            "an unquoted dotted key becomes a `jira` table, so toml offers `issue_filed` where \
             a rule belongs. The document is refused, which is what matters: no effect is left \
             ungated in silence. The refusal names the value and not the key, so it reads as a \
             misspelled rule rather than a misspelled name"
        );
    }

    #[test]
    fn a_name_no_rule_key_spells_is_left_ungated() {
        let table = github(&format!(
            "{FORGE}\n[github.policy]\nensure_pull_request = \"deny\"\n"
        ))
        .policy;
        assert_eq!(
            table.rule_for(&EffectName::parse("jira.transition").unwrap()),
            DeploymentRule::Allow,
            "a row this document does not write adds no gate of its own"
        );
    }

    #[test]
    fn a_policy_key_naming_no_registered_effect_is_refused_at_load() {
        let misspelled = [
            "ensure_pull_requst",
            "ensure-pull-request",
            "ensure_chek_requested",
        ];
        let document = format!(
            "{FORGE}\n[github.policy]\nensure_pull_request = \"allow\"\n{}",
            misspelled
                .iter()
                .map(|key| format!("{key} = \"deny\"\n"))
                .collect::<String>()
        );
        let refusal = toml::from_str::<Config>(&document)
            .expect_err("a key naming no effect is not a rule")
            .message()
            .to_string();
        for key in misspelled {
            assert!(
                !refusal.contains(key),
                "a key the schema does not define is never named, so {key} is not: {refusal}"
            );
        }
        for descriptor in fiddle_runtime::effect::registry::registered() {
            assert!(
                refusal.contains(descriptor.name),
                "and must offer {}, which the registry holds: {refusal}",
                descriptor.name
            );
        }
    }

    #[test]
    fn a_missing_row_and_an_unknown_name_are_different_states() {
        let table = github(&format!(
            "{FORGE}\n[github.policy]\nensure_pull_request = \"deny\"\n"
        ))
        .policy;
        assert_eq!(
            table.rule_for(&EffectName::shipped(ENSURE_PULL_REQUEST)),
            DeploymentRule::Deny,
            "the row the document wrote gates the effect it names"
        );
        assert_eq!(
            table.rule_for(&EffectName::shipped(ENSURE_BRANCH_PUBLISHED)),
            DeploymentRule::Allow,
            "a registered effect the document leaves out is left ungated"
        );
        assert!(
            toml::from_str::<Config>(&format!(
                "{FORGE}\n[github.policy]\nensure_branch_publishd = \"deny\"\n"
            ))
            .is_err(),
            "while a key naming no effect never reaches the table, where it \
             would be indistinguishable from the row above"
        );
    }

    #[test]
    fn the_rules_a_document_may_write_are_the_three_that_exist() {
        let written: [(&str, DeploymentRule); DeploymentRule::VARIANT_COUNT] = [
            ("allow", DeploymentRule::Allow),
            ("require_human", DeploymentRule::RequireHuman),
            ("deny", DeploymentRule::Deny),
        ];
        for (written, expected) in written {
            let policy = github(&format!(
                "{FORGE}\n[github.policy]\nensure_pull_request = \"{written}\"\n"
            ))
            .policy;
            assert_eq!(
                policy.rule_for(&EffectName::shipped(ENSURE_PULL_REQUEST)),
                expected
            );
        }
        assert!(
            toml::from_str::<Config>(&format!(
                "{FORGE}\n[github.policy]\nensure_pull_request = \"probably\"\n"
            ))
            .is_err(),
            "a rule nothing can honour must not load"
        );
    }

    #[test]
    fn an_absent_policy_table_adds_no_gate() {
        let absent = github(FORGE).policy;
        let spelled = github(&format!(
            "{FORGE}\n[github.policy]\n{}",
            RULE_KEYS
                .iter()
                .map(|key| row(key, "allow"))
                .collect::<String>()
        ))
        .policy;
        for key in RULE_KEYS {
            let kind = EffectName::shipped(key);
            assert_eq!(absent.rule_for(&kind), DeploymentRule::Allow, "{key}");
            assert_eq!(absent.rule_for(&kind), spelled.rule_for(&kind), "{key}");
        }
    }

    #[test]
    fn a_silent_policy_table_still_requires_a_human_for_the_ready_transition() {
        let table = github(FORGE).policy;
        assert_eq!(
            table.rule_for(&EffectName::shipped(ENSURE_PULL_REQUEST_READY)),
            DeploymentRule::Allow,
            "a document that says nothing must not be stricter than one saying so"
        );
        assert!(
            matches!(
                fiddle_core::combine(
                    fiddle_core::HumanDecisionRequirement::Human,
                    table.rule_for(&EffectName::shipped(ENSURE_PULL_REQUEST_READY))
                ),
                fiddle_core::PolicyDecision::RequireHumanDecision { .. }
            ),
            "the human gate must survive a document that names neither new kind"
        );
        assert_eq!(
            fiddle_core::combine(
                fiddle_core::HumanDecisionRequirement::Automatic,
                table.rule_for(&EffectName::shipped(PUBLISH_DECISION_REQUEST))
            ),
            fiddle_core::PolicyDecision::Allow,
            "publishing a question cannot itself require a question"
        );
    }

    #[test]
    fn a_denied_ready_transition_is_a_denial_and_not_a_question() {
        let table = github(&format!(
            "{FORGE}\n[github.policy]\nensure_pull_request_ready = \"deny\"\n"
        ))
        .policy;
        assert_eq!(
            table.rule_for(&EffectName::shipped(ENSURE_PULL_REQUEST_READY)),
            DeploymentRule::Deny
        );
        assert!(
            matches!(
                fiddle_core::combine(
                    fiddle_core::HumanDecisionRequirement::Human,
                    table.rule_for(&EffectName::shipped(ENSURE_PULL_REQUEST_READY))
                ),
                fiddle_core::PolicyDecision::Deny { .. }
            ),
            "a settled refusal is not a wait, even against a Human minimum"
        );
    }

    fn with_decision(body: &str) -> String {
        format!("{FORGE}\n[github.decision]\n{body}\n")
    }

    fn decision(body: &str) -> Result<Decision, toml::de::Error> {
        toml::from_str::<Config>(&with_decision(body)).map(|config| {
            config
                .github
                .expect("the forge table is there")
                .decision
                .expect("the decision table is there")
        })
    }

    #[test]
    fn the_decision_table_names_who_may_decide() {
        let decision = decision("authorized = [505401, 42]").unwrap();
        assert_eq!(decision.authorized, [505401, 42]);
    }

    #[test]
    fn an_empty_authorized_list_is_refused_at_the_table_it_was_written_in() {
        let text = with_decision("authorized = []");
        let error = toml::from_str::<Config>(&text).unwrap_err();
        let message = error.message().to_string();
        assert!(message.contains("authorized"), "got {message}");
        assert!(
            message.contains("nobody"),
            "the reason must be stated: {message}"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(&path, &text).unwrap();
        let ConfigError::Invalid { at, .. } = load(&path).unwrap_err() else {
            panic!("a table that names nobody is an invalid document");
        };
        let line = text
            .lines()
            .position(|line| line.starts_with("[github.decision]"))
            .unwrap()
            + 1;
        assert!(
            at.starts_with(&format!(":{line}:")),
            "the location is the table that named nobody, got {at}"
        );
    }

    #[test]
    fn an_absent_authorized_list_is_refused() {
        let error = toml::from_str::<Config>(&with_decision("")).unwrap_err();
        assert!(
            error.message().contains("authorized"),
            "the refusal must name the missing key, got {}",
            error.message()
        );
        assert!(
            !error.message().contains("nobody"),
            "a forgotten key and an emptied one must not read alike: {}",
            error.message()
        );
    }

    #[test]
    fn a_mistyped_key_in_the_decision_table_is_refused() {
        let error =
            toml::from_str::<Config>(&with_decision("authorized = [505401]\nauthorised = [42]"))
                .unwrap_err();
        assert!(
            error.message().contains("authorised"),
            "the diagnostic must name the key that will do nothing, got {}",
            error.message()
        );
        assert_eq!(
            decision("authorized = [505401]").unwrap().authorized,
            [505401],
            "the same document without the misspelling has to load"
        );
    }

    #[test]
    fn the_authorized_list_takes_ids_and_refuses_logins() {
        assert!(decision(r#"authorized = ["peel"]"#).is_err());
        assert!(
            decision(r#"authorized = [505401, "peel"]"#).is_err(),
            "one login among the ids is still a login"
        );
    }

    #[test]
    fn a_document_naming_no_decision_channel_still_loads() {
        assert!(github(FORGE).decision.is_none());
    }

    #[test]
    fn a_document_naming_no_forge_still_loads() {
        let cfg: Config =
            toml::from_str("[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n")
                .unwrap();
        assert!(cfg.github.is_none());
    }

    const TRACKER: &str = r#"
[project]
name = "p"

[stub]
root = "s"

[report]
dir = "r"

[jira]
site = "https://example.atlassian.net"
project = "IDENT"
user = { env = "JIRA_USER_EMAIL" }
token = { env = "JIRA_API_TOKEN" }
"#;

    fn jira(text: &str) -> Jira {
        toml::from_str::<Config>(text).unwrap().jira.unwrap()
    }

    #[test]
    fn a_written_jira_token_is_refused() {
        let bad = TRACKER.replace(
            r#"token = { env = "JIRA_API_TOKEN" }"#,
            r#"token = "a-real-token""#,
        );
        let error = toml::from_str::<Config>(&bad).expect_err("a written credential is refused");
        assert_eq!(
            error.message(),
            Rule::from(CREDENTIAL_MUST_BE_NAMED).to_string(),
            "the refusal is the rule `load` prints as fiddle wrote it"
        );
    }

    #[test]
    fn a_written_jira_user_is_refused_because_it_is_half_the_credential() {
        let bad = TRACKER.replace(
            r#"user = { env = "JIRA_USER_EMAIL" }"#,
            r#"user = "someone@example.com""#,
        );
        let error = toml::from_str::<Config>(&bad)
            .expect_err("basic authentication signs with both halves");
        assert_eq!(
            error.message(),
            Rule::from(CREDENTIAL_MUST_BE_NAMED).to_string()
        );
    }

    #[test]
    fn a_jira_table_names_its_credential_and_its_site() {
        let jira = jira(TRACKER);
        assert_eq!(jira.site, "https://example.atlassian.net");
        assert_eq!(jira.project, "IDENT");
        assert_eq!(jira.token.env, "JIRA_API_TOKEN");
        assert_eq!(jira.user.env, "JIRA_USER_EMAIL");
        assert_eq!(jira.base_url, None, "a deployment sets no base_url");
        assert_eq!(jira.timeout.as_duration(), Duration::from_secs(5 * 60));
    }

    #[test]
    fn the_deterministic_suite_points_the_table_at_a_loopback_server() {
        let jira = jira(&format!("{TRACKER}base_url = \"http://127.0.0.1:8421\"\n"));
        assert_eq!(jira.base_url.as_deref(), Some("http://127.0.0.1:8421"));
    }

    #[test]
    fn a_document_naming_no_tracker_still_loads() {
        let cfg: Config =
            toml::from_str("[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n")
                .unwrap();
        assert!(
            cfg.jira.is_none(),
            "a repository that receives no jira reference writes no [jira] table"
        );
        assert!(
            toml::from_str::<Config>(TRACKER).unwrap().jira.is_some(),
            "and the absence must be the document's, not this parser refusing every table"
        );
        assert!(toml::from_str::<Config>(FORGE).unwrap().jira.is_none());
    }

    #[test]
    fn a_jira_table_naming_neither_half_of_its_credential_is_refused() {
        for absent in [
            r#"user = { env = "JIRA_USER_EMAIL" }
"#,
            r#"token = { env = "JIRA_API_TOKEN" }
"#,
            r#"site = "https://example.atlassian.net"
"#,
            r#"project = "IDENT"
"#,
        ] {
            let bad = TRACKER.replace(absent, "");
            assert!(
                toml::from_str::<Config>(&bad).is_err(),
                "a table missing {absent:?} names an incomplete reader and must be refused"
            );
        }
    }

    #[test]
    fn the_workflow_names_the_statuses_this_site_uses() {
        let jira = jira(&format!(
            "{TRACKER}\n[jira.workflow]\nready = \"Ready\"\n\
             in_progress = \"In Progress\"\nin_review = \"In Review\"\n\
             blocked = \"Blocked\"\ndone = \"Done\"\n"
        ));
        assert_eq!(jira.workflow.ready.as_deref(), Some("Ready"));
        assert_eq!(jira.workflow.in_progress.as_deref(), Some("In Progress"));
        assert_eq!(jira.workflow.in_review.as_deref(), Some("In Review"));
        assert_eq!(jira.workflow.blocked.as_deref(), Some("Blocked"));
        assert_eq!(jira.workflow.done.as_deref(), Some("Done"));
    }

    #[test]
    fn a_table_naming_no_workflow_guesses_no_status_name() {
        let workflow = jira(TRACKER).workflow;
        assert_eq!(
            (
                workflow.ready,
                workflow.in_progress,
                workflow.in_review,
                workflow.blocked,
                workflow.done
            ),
            (None, None, None, None, None)
        );
    }

    #[test]
    fn an_unknown_key_inside_the_jira_or_workflow_table_is_refused() {
        let bad = format!("{TRACKER}reviewers = [\"someone\"]\n");
        assert!(
            toml::from_str::<Config>(&bad)
                .unwrap_err()
                .message()
                .contains("reviewers"),
            "an unknown key in [jira] must be refused rather than ignored"
        );

        let bad = format!("{TRACKER}\n[jira.workflow]\nin_flight = \"In Progress\"\n");
        assert!(
            toml::from_str::<Config>(&bad)
                .unwrap_err()
                .message()
                .contains("in_flight"),
            "an unknown key in [jira.workflow] would silently map no status"
        );
    }

    const FILES_INTO: &str = "\n[jira.filing]\nproject = \"SEC\"\nissue_type = \"Task\"\n\
                              ledger_issue = \"SEC-1\"\n";

    #[test]
    fn a_tracker_that_names_no_filing_table_files_nothing() {
        assert!(
            jira(TRACKER).filing.is_none(),
            "a deployment observes work items in [jira].project. Filing advisories is a \
             write it has to ask for, and a table that never asked must not start creating \
             tickets"
        );
        assert!(jira(&format!("{TRACKER}{FILES_INTO}")).filing.is_some());
    }

    #[test]
    fn the_filing_table_names_its_own_project_and_never_borrows_the_observed_one() {
        let jira = jira(&format!("{TRACKER}{FILES_INTO}"));
        assert_eq!(
            jira.project, "IDENT",
            "the project work items are read from"
        );
        let filing = jira.filing.expect("this deployment files");
        assert_eq!(
            filing.project, "SEC",
            "and the project advisories are filed into, which is a separate key"
        );
        assert_eq!(filing.issue_type, "Task");
        assert_eq!(filing.ledger_issue, "SEC-1");
    }

    #[test]
    fn a_ledger_issue_in_another_project_is_refused() {
        let bad = format!(
            "{TRACKER}\n[jira.filing]\nproject = \"SEC\"\nissue_type = \"Task\"\n\
             ledger_issue = \"IDENT-1\"\n"
        );
        let refusal = toml::from_str::<Config>(&bad)
            .expect_err("a ledger outside the filing project is refused")
            .message()
            .to_string();
        assert!(
            refusal.contains("`[jira.filing] ledger_issue`")
                && refusal.contains("`project`")
                && !refusal.contains("IDENT-1"),
            "the refusal names both keys, because a reader has to see which one is wrong, \
             and no value: {refusal}"
        );
        assert!(
            toml::from_str::<Config>(&format!("{TRACKER}{FILES_INTO}")).is_ok(),
            "and the same document with the ledger inside the filing project is accepted, \
             so this case cannot be passing because every filing table is refused"
        );
    }

    #[test]
    fn a_filing_table_missing_a_key_is_refused_rather_than_defaulted() {
        for (omitted, remainder) in [
            (
                "project",
                "issue_type = \"Task\"\nledger_issue = \"SEC-1\"\n",
            ),
            (
                "issue_type",
                "project = \"SEC\"\nledger_issue = \"SEC-1\"\n",
            ),
            ("ledger_issue", "project = \"SEC\"\nissue_type = \"Task\"\n"),
        ] {
            let bad = format!("{TRACKER}\n[jira.filing]\n{remainder}");
            assert!(
                toml::from_str::<Config>(&bad).is_err(),
                "`{omitted}` has no answer this build could invent: a default project would \
                 file into a project nobody named, a default issue type is refused by the \
                 site, and a default ledger issue does not exist"
            );
        }
    }

    #[test]
    fn a_project_written_as_a_name_or_a_url_is_refused() {
        for written in ["", "SEC-1", "https://example.atlassian.net/browse/SEC"] {
            let bad = format!(
                "{TRACKER}\n[jira.filing]\nproject = \"{written}\"\nissue_type = \"Task\"\n\
                 ledger_issue = \"SEC-1\"\n"
            );
            assert!(
                toml::from_str::<Config>(&bad).is_err(),
                "`{written}` is not a bare project key, and a create naming one is refused by \
                 the site after the claim has already been written"
            );
        }
    }

    #[test]
    fn an_unknown_key_inside_the_filing_table_is_refused() {
        let bad = format!("{TRACKER}{FILES_INTO}anchor = \"SEC-2\"\n");
        assert!(
            toml::from_str::<Config>(&bad)
                .unwrap_err()
                .message()
                .contains("anchor"),
            "an unknown key in [jira.filing] would name a ledger nothing reads"
        );
    }

    const TOILING: &str = r#"
[project]
name = "p"

[stub]
root = "s"

[report]
dir = "r"

[github]
repo = "peel/fiddle"
base = "main"
token = { env = "FIDDLE_GITHUB_TOKEN" }

[jira]
site = "https://example.atlassian.net"
project = "IDENT"
user = { env = "JIRA_USER_EMAIL" }
token = { env = "JIRA_API_TOKEN" }
"#;

    fn resolved(text: &str) -> ToilBounds {
        toil_bounds(&toml::from_str::<Config>(text).unwrap())
    }

    const NAMING_BOTH: &str = "\n[orchestration.toil]\nmax_files_changed = 3\n\
                               max_diff_lines = 30\n";

    #[test]
    fn an_absent_toil_table_resolves_to_the_documented_bounds() {
        let bounds = resolved(TOILING);
        assert_eq!(
            (bounds.scope.max_files_changed, bounds.scope.max_diff_lines),
            (10, 500),
            "a document that names no [orchestration.toil] table resolves to the \
             documented 10 files and 500 lines, and never to no bound at all"
        );

        let named = resolved(&format!("{TOILING}{NAMING_BOTH}"));
        assert_eq!(
            (named.scope.max_files_changed, named.scope.max_diff_lines),
            (3, 30),
            "and the same resolver returns the values a table does name, so the \
             defaults above are it reading an absent table rather than a constant \
             it returns for every document"
        );
    }

    #[test]
    fn an_orchestration_table_that_names_no_toil_table_still_resolves_to_both() {
        let sweeping = format!(
            "{TOILING}\n[scanner]\ncli = {{ program = \"wizcli\" }}\n\
             \n[orchestration.cve]\nimage = \"acme/i:latest\"\n"
        );
        let bounds = resolved(&sweeping);
        assert_eq!(
            (bounds.scope.max_files_changed, bounds.scope.max_diff_lines),
            (10, 500),
            "[orchestration] is present and its toil table is not, which is the \
             case a resolver that stops at the first absent table gets wrong"
        );
        assert_eq!(
            resolved(&format!("{sweeping}{NAMING_BOTH}"))
                .scope
                .max_files_changed,
            3,
            "and a toil table beside a cve table is still read, so the case above \
             cannot be passing because [orchestration.cve] hides the toil table"
        );
    }

    #[test]
    fn a_toil_table_that_names_one_bound_defaults_the_other() {
        for (named, expected) in [
            ("max_files_changed = 3", (3, 500)),
            ("max_diff_lines = 30", (10, 30)),
        ] {
            let bounds = resolved(&format!("{TOILING}\n[orchestration.toil]\n{named}\n"));
            assert_eq!(
                (bounds.scope.max_files_changed, bounds.scope.max_diff_lines),
                expected,
                "`{named}` alone leaves the other bound at its default, and a \
                 resolver that reads only one key cannot satisfy both rows"
            );
        }
    }

    #[test]
    fn an_unknown_key_in_the_toil_table_is_refused() {
        let bad = format!("{TOILING}\n[orchestration.toil]\nmax_diff = 30\n");
        let message = toml::from_str::<Config>(&bad)
            .expect_err("a bound spelled another way is a bound nothing enforces")
            .message()
            .to_string();
        assert!(
            message.contains("max_diff_lines"),
            "the refusal must name the key an operator would write instead, got {message}"
        );
        assert!(
            toml::from_str::<Config>(&format!("{TOILING}{NAMING_BOTH}")).is_ok(),
            "and the documented spelling is accepted, so this case cannot be \
             passing because every toil table is refused"
        );
    }

    fn prefix_of(text: &str) -> String {
        toml::from_str::<Config>(text)
            .expect("a document this build reads")
            .github
            .expect("this document names a github table")
            .branch_prefix
    }

    #[test]
    fn an_absent_branch_prefix_resolves_to_the_documented_default() {
        assert_eq!(
            prefix_of(TOILING),
            "fiddle",
            "a github table that names no branch prefix resolves to the documented \
             `fiddle`, which is the namespace the testbed cleanup and the \
             effects-repository residue invariants read"
        );
        assert_eq!(
            fiddle_runtime::toil::branch(&prefix_of(TOILING), "ISP-263"),
            "fiddle/ISP-263",
            "and the default carries through to the branch a toil run publishes"
        );
    }

    #[test]
    fn the_branch_prefix_the_document_names_reaches_the_branch() {
        let prefix = prefix_of(&TOILING.replace(
            "base = \"main\"",
            "base = \"main\"\nbranch_prefix = \"toil\"",
        ));
        assert_eq!(prefix, "toil");
        assert_eq!(
            fiddle_runtime::toil::branch(&prefix, "ISP-263"),
            "toil/ISP-263",
            "the prefix the document names reaches the branch, so an operator who wants \
             toil branches outside `fiddle/` can say so"
        );
    }

    #[test]
    fn a_branch_prefix_git_would_refuse_is_refused_by_the_document() {
        for bad in [
            "fiddle//toil",
            "/fiddle",
            "fiddle/",
            "fid dle",
            "fiddle:toil",
            "",
        ] {
            let text = TOILING.replace(
                "base = \"main\"",
                &format!("base = \"main\"\nbranch_prefix = \"{bad}\""),
            );
            let message = toml::from_str::<Config>(&text)
                .err()
                .map(|e| e.message().to_string())
                .unwrap_or_else(|| {
                    panic!("{bad:?} cannot be part of a ref, so the document must refuse it")
                });
            assert!(
                message.contains("git ref"),
                "the refusal must say why the prefix cannot be used, got {message}"
            );
        }
        assert_eq!(
            prefix_of(&TOILING.replace(
                "base = \"main\"",
                "base = \"main\"\nbranch_prefix = \"fiddle/toil\"",
            )),
            "fiddle/toil",
            "and a multi-segment prefix is accepted, so this case cannot be passing \
             because every prefix is refused"
        );
    }

    #[test]
    fn the_trigger_label_is_read_from_the_jira_labels_table() {
        assert_eq!(
            resolved(TOILING).eligibility.trigger_label,
            "fiddle/toil",
            "a tracker table that names no labels table resolves to the \
             documented label"
        );
        assert_eq!(
            resolved(&format!(
                "{TOILING}\n[jira.labels]\ntoil_trigger = \"fiddle/chore\"\n"
            ))
            .eligibility
            .trigger_label,
            "fiddle/chore",
            "and the label the document names reaches the gate's bounds"
        );
    }

    #[test]
    fn the_trigger_label_has_one_spelling_in_the_document() {
        let message = toml::from_str::<Config>(&format!(
            "{TOILING}\n[jira.labels]\ntrigger = \"fiddle/chore\"\n"
        ))
        .expect_err("a second spelling of the trigger label is a label nothing reads")
        .message()
        .to_string();
        assert!(
            message.contains("toil_trigger"),
            "the refusal must name the one key that carries the trigger label, got {message}"
        );
    }

    const JIRA_ACCOUNT: &str = "70121:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    fn deciding(named: &str) -> Vec<Decider> {
        deciders(&toml::from_str::<Config>(&format!("{TOILING}{named}")).unwrap())
    }

    const NAMING_A_GITHUB_DECIDER: &str = "\n[github.decision]\nauthorized = [505401]\n";

    #[test]
    fn a_jira_account_the_document_names_reaches_the_allowlist_as_a_jira_decider() {
        assert_eq!(
            deciding(&format!(
                "{NAMING_A_GITHUB_DECIDER}\n[jira.decision]\nauthorized = [\"{JIRA_ACCOUNT}\"]\n"
            )),
            vec![
                Decider::GitHubAuthor(505401),
                Decider::JiraAccount(JIRA_ACCOUNT.to_string()),
            ],
            "the allowlist a propose run is given must carry the Jira account the \
             document nominated, or a jira run reads its reply and declines it"
        );
        assert_eq!(
            deciding(NAMING_A_GITHUB_DECIDER),
            vec![Decider::GitHubAuthor(505401)],
            "and a document naming no jira decision table names no Jira account, \
             so the row above cannot be passing on a resolver that appends one to \
             every document"
        );
    }

    #[test]
    fn one_number_written_in_both_decision_tables_resolves_to_two_deciders() {
        let both = deciding(
            "\n[github.decision]\nauthorized = [70121]\n\
             \n[jira.decision]\nauthorized = [\"70121\"]\n",
        );
        assert_eq!(
            both,
            vec![
                Decider::GitHubAuthor(70121),
                Decider::JiraAccount("70121".to_string()),
            ],
            "one number in two tables is two deciders in two namespaces"
        );
        assert_ne!(
            both[0], both[1],
            "and the document cannot collapse them into one allowlist entry: {both:?}"
        );
    }

    #[test]
    fn a_jira_decision_table_that_names_nobody_is_refused() {
        let message =
            toml::from_str::<Config>(&format!("{TOILING}\n[jira.decision]\nauthorized = []\n"))
                .expect_err("a table naming nobody suspends every run for ever")
                .message()
                .to_string();
        assert!(
            message.contains("authorized") && message.contains("nobody"),
            "the refusal must name the key and say why, got {message}"
        );
    }

    #[test]
    fn an_email_address_is_not_a_jira_account_id() {
        let message = toml::from_str::<Config>(&format!(
            "{TOILING}\n[jira.decision]\nauthorized = [\"peel@example.com\"]\n"
        ))
        .expect_err("a reply is matched on the accountId the site reports")
        .message()
        .to_string();
        assert!(
            message.contains("accountId"),
            "the refusal must name what the site matches on, got {message}"
        );
        assert_eq!(
            deciding(&format!(
                "\n[jira.decision]\nauthorized = [\"{JIRA_ACCOUNT}\"]\n"
            )),
            vec![Decider::JiraAccount(JIRA_ACCOUNT.to_string())],
            "and an account id is accepted, so the refusal above is about the \
             address and not about the table"
        );
    }

    #[test]
    fn a_mistyped_key_in_the_jira_decision_table_is_refused() {
        let message = toml::from_str::<Config>(&format!(
            "{TOILING}\n[jira.decision]\nauthorised = [\"{JIRA_ACCOUNT}\"]\n"
        ))
        .expect_err("an account written under a second key is an account nothing reads")
        .message()
        .to_string();
        assert!(
            message.contains("authorised"),
            "the refusal must name the offending key, got {message}"
        );
    }

    struct AsksForAChange;

    #[async_trait::async_trait]
    impl fiddle_runtime::toil::AmbiguityReview for AsksForAChange {
        async fn review(
            &self,
            quoted: &fiddle_runtime::toil::Quoted,
        ) -> Result<fiddle_runtime::toil::Judgement, fiddle_runtime::toil::ReviewError> {
            Ok(fiddle_runtime::toil::Judgement {
                verdict: fiddle_runtime::toil::Verdict::AsksForAChange,
                quoting: quoted.text().to_string(),
                certainty: 0.9,
            })
        }
    }

    fn labelled_ticket() -> fiddle_runtime::toil::TicketFacts {
        fiddle_runtime::toil::TicketFacts {
            id: "IDENT-7".to_string(),
            revision: Some("2026-08-30T10:00:00Z".to_string()),
            issue_type: "Task".to_string(),
            labels: Some(vec!["fiddle/toil".to_string()]),
            repository: Some("peel/fiddle".to_string()),
            summary: "Rename the deprecated helper".to_string(),
            description: Some(
                "Rename the deprecated helper in workspace.rs and its one caller.".to_string(),
            ),
            comments: None,
        }
    }

    #[tokio::test]
    async fn one_trigger_label_moves_both_the_reported_value_and_the_gate() {
        let document = |named: &str| {
            toml::from_str::<Config>(&format!(
                "{TOILING}\n[jira.labels]\ntoil_trigger = \"{named}\"\n"
            ))
            .unwrap()
        };
        let ticket = labelled_ticket();

        let triggering = document("fiddle/toil");
        assert!(
            crate::render::config_check_human(&triggering, None)
                .contains("jira.labels.toil_trigger = fiddle/toil"),
            "the command reports the label it resolved: {}",
            crate::render::config_check_human(&triggering, None)
        );
        let admitted = fiddle_runtime::toil::qualify(
            &ticket,
            &toil_bounds(&triggering).eligibility,
            &AsksForAChange,
        )
        .await;
        assert!(
            admitted.eligible().is_some(),
            "the ticket carries the label the document names, so the gate admits \
             it: {admitted:?}"
        );

        let other = document("fiddle/chore");
        assert!(
            crate::render::config_check_human(&other, None)
                .contains("jira.labels.toil_trigger = fiddle/chore"),
            "one field changed and the reported value moved with it: {}",
            crate::render::config_check_human(&other, None)
        );
        let refusal = fiddle_runtime::toil::qualify(
            &ticket,
            &toil_bounds(&other).eligibility,
            &AsksForAChange,
        )
        .await;
        let refusal = refusal
            .refused()
            .expect("the same ticket no longer carries the label the document names");
        assert_eq!(
            refusal.failed_rule, "the trigger label is present",
            "and the enforced value moved with it: the gate failed on the trigger \
             label and on nothing else: {refusal:?}"
        );
        assert!(
            refusal.remedy.contains("fiddle/chore"),
            "the remedy names the label the document now says, and not the one it \
             said before: {refusal:?}"
        );
    }

    #[tokio::test]
    async fn the_gate_works_a_task_and_a_bug_and_refuses_every_other_issue_type() {
        let bounds = resolved(TOILING).eligibility;
        for worked in ["Task", "Bug"] {
            let ticket = fiddle_runtime::toil::TicketFacts {
                issue_type: worked.to_string(),
                ..labelled_ticket()
            };
            let outcome = fiddle_runtime::toil::qualify(&ticket, &bounds, &AsksForAChange).await;
            assert!(
                outcome.eligible().is_some(),
                "a {worked} with the trigger label and a long enough description is a \
                 ticket the toil agent works: {outcome:?}"
            );
        }
        for unworked in ["Epic", "Story", "Sub-task", "bug"] {
            let ticket = fiddle_runtime::toil::TicketFacts {
                issue_type: unworked.to_string(),
                ..labelled_ticket()
            };
            let outcome = fiddle_runtime::toil::qualify(&ticket, &bounds, &AsksForAChange).await;
            let refusal = outcome.refused().unwrap_or_else(|| {
                panic!("a {unworked} is not a type the toil agent works: {outcome:?}")
            });
            assert_eq!(
                refusal.failed_rule, "the issue type is one the toil agent works",
                "the {unworked} ticket differs from an admitted one only in its issue \
                 type, so the gate fails on that rule and on nothing else: {refusal:?}"
            );
            assert_eq!(
                refusal.remedy, "change the issue type of IDENT-7 to one of: Task, Bug",
                "the remedy names exactly the two types the toil agent works: {refusal:?}"
            );
        }
    }

    #[test]
    fn the_command_reports_the_bounds_the_resolver_returns() {
        for (document, files, lines) in [
            (TOILING.to_string(), 10, 500),
            (format!("{TOILING}{NAMING_BOTH}"), 3, 30),
        ] {
            let config = toml::from_str::<Config>(&document).unwrap();
            let bounds = toil_bounds(&config);
            assert_eq!(
                (bounds.scope.max_files_changed, bounds.scope.max_diff_lines),
                (files, lines),
                "the row's own premise: the resolver returns what the document names"
            );
            let said = crate::render::config_check_human(&config, None);
            for line in [
                format!("orchestration.toil.max_files_changed = {files}"),
                format!("orchestration.toil.max_diff_lines = {lines}"),
            ] {
                assert!(
                    said.contains(&line),
                    "an operator reads the bound back from the resolver that \
                     returns it, and `{line}` is not in what the command said: \
                     {said}"
                );
            }
        }
    }

    fn scope_the_document_resolves(named: &str, value: usize) -> fiddle_runtime::toil::Scope {
        let config = toml::from_str::<Config>(&format!(
            "{TOILING}\n[orchestration.toil]\n{named} = {value}\n"
        ))
        .unwrap();
        let said = crate::render::config_check_human(&config, None);
        let line = format!("orchestration.toil.{named} = {value}");
        assert!(
            said.contains(&line),
            "the row's own premise: the command reports the bound it resolved, \
             and `{line}` is not in {said}"
        );
        toil_bounds(&config).scope
    }

    fn git_in(at: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(at)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} in {}: {}",
            at.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn a_committed_tree_at(dir: &Path) -> PathBuf {
        let repo = dir.join("fixture");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main", "."]);
        git_in(&repo, &["config", "user.email", "toil@example.invalid"]);
        git_in(&repo, &["config", "user.name", "toil"]);
        std::fs::write(repo.join("README.md"), "the tree a workspace is cut from\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-q", "-m", "the baseline"]);
        repo
    }

    const A_WORKFLOW_ATTEMPT: &str = "01JQZX0000000000000000000";

    async fn the_workflow_guard_on(
        scope: Option<fiddle_runtime::toil::Scope>,
        files: usize,
        lines: usize,
    ) -> (
        (usize, usize),
        Result<fiddle_runtime::capability::Executed, fiddle_runtime::capability::CapabilityError>,
    ) {
        use fiddle_runtime::capability::workflow::{
            Step, Workflow, WorkflowCapability, WorkflowPorts,
        };
        use fiddle_runtime::capability::{Capability, ExecutionGrant, ExecutionInput};

        let dir = tempfile::TempDir::new().unwrap();
        let fixture = a_committed_tree_at(dir.path());
        let attempt = fiddle_core::AttemptId(A_WORKFLOW_ATTEMPT.to_string());
        let cancel = tokio_util::sync::CancellationToken::new();
        let workspace = std::sync::Arc::new(
            fiddle_runtime::workspace::Workspace::create(
                &fixture,
                &dir.path().join("ws"),
                &attempt,
                cancel.clone(),
            )
            .expect("a workspace cut from the committed tree"),
        );
        for file in 1..=files {
            std::fs::write(
                workspace.root().join(format!("changed_{file}.txt")),
                "change\n".repeat(lines),
            )
            .unwrap();
        }
        let measured = (
            workspace.changed_files().unwrap().len(),
            workspace.changed_lines().unwrap(),
        );

        let prompts = dir.path().join("prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(
            prompts.join("change.md"),
            "make the change the ticket asks for\n",
        )
        .unwrap();

        let ctx = unreachable_effect_context();
        let deployment = AllowEverything;
        let executor = fiddle_runtime::effect::Executor::new(
            fiddle_core::TOIL,
            "p".to_string(),
            "beans:w-1".to_string(),
            &deployment,
            &ctx,
            &DiscardTheWalk,
            fiddle_runtime::effect::ReadRetry::none(),
        );
        let built = WorkflowCapability::new(
            fiddle_core::TOIL,
            "toil",
            Workflow::new(
                "toil".to_string(),
                "toil".to_string(),
                vec![Step::Agent {
                    prompt: PathBuf::from("change.md"),
                    max_turns: 2,
                    max_turns_when_steered: None,
                }],
            )
            .unwrap(),
            executor,
            fiddle_runtime::effect::StepParams::for_capability(fiddle_core::TOIL),
            WorkflowPorts {
                model: rig_core::test_utils::MockCompletionModel::new([
                    rig_core::test_utils::MockTurn::text(
                        serde_json::json!({
                            "changed_files": [],
                            "summary": "the change this row plants is already in the workspace",
                            "claimed_complete": true
                        })
                        .to_string(),
                    ),
                ]),
                host: fiddle_runtime::agent::ToolHost {
                    workspace: std::sync::Arc::clone(&workspace),
                    cancel: cancel.clone(),
                    check: fiddle_runtime::workspace::WorkspaceCommand {
                        program: "true".to_string(),
                        args: Vec::new(),
                        timeout: Duration::from_secs(30),
                    },
                    commands: std::sync::Arc::new(Vec::new()),
                    command_timeout: Duration::from_secs(30),
                    receipts: std::sync::Arc::new(std::sync::Mutex::new(
                        fiddle_runtime::agent::ToolReceipts::default(),
                    )),
                },
                budget: fiddle_runtime::agent::AgentBudget {
                    max_turns: 2,
                    max_tokens: 4096,
                    max_tokens_total: None,
                    deadline: Duration::from_secs(60),
                    max_changed_files: 64,
                    tool_timeout: Duration::from_secs(30),
                },
                redaction: fiddle_runtime::Redaction::of("sk-mock-must-not-appear-0d1e"),
                transcripts: None,
                prompts,
                stub_root: dir.path().join("stub-state"),
            },
        )
        .expect("a one-step workflow this build reads");
        let capability = match scope {
            Some(scope) => built.bounded_by(scope),
            None => built,
        };
        let ran = capability
            .execute(ExecutionInput::unobserved(
                ExecutionGrant::authorise(
                    &fiddle_core::NextAction::Execute {
                        capability_id: fiddle_core::TOIL,
                    },
                    &attempt,
                )
                .expect("an Execute derivation authorises"),
                "p",
                "beans:w-1",
            ))
            .await;
        (measured, ran)
    }

    #[tokio::test]
    async fn one_scope_bound_moves_both_the_reported_value_and_the_guard() {
        for (named, unbroken, files, lines) in [
            ("max_files_changed", "max_diff_lines", 4, 0),
            ("max_diff_lines", "max_files_changed", 1, 4),
        ] {
            let (measured, refused) =
                the_workflow_guard_on(Some(scope_the_document_resolves(named, 3)), files, lines)
                    .await;
            assert_eq!(
                measured,
                (files, files * lines),
                "the row's own premise: the workspace the guard measures holds \
                 {files} changed files and {} changed lines",
                files * lines
            );
            let refusal = refused
                .expect_err("the workflow guard refuses a change past the bound the document names")
                .to_string();
            assert!(
                refusal.contains(named),
                "the guard the workflow runs took its bound from the document, and its \
                 refusal must name the bound the document moved: {refusal}"
            );
            assert!(
                !refusal.contains(unbroken),
                "this change is inside `{unbroken}`, and the workflow refused naming it \
                 anyway: {refusal}"
            );

            let (_, admitted) =
                the_workflow_guard_on(Some(scope_the_document_resolves(named, 5)), files, lines)
                    .await;
            assert!(
                matches!(
                    admitted,
                    Ok(fiddle_runtime::capability::Executed::Earned(_))
                ),
                "one number changed in the document, and the same change the tighter \
                 bound refused is admitted by the same workflow, so the value \
                 `config check` reports and the value the guard enforces moved \
                 together: {admitted:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_unbounded_workflow_admits_the_change_the_resolved_bound_refuses() {
        let (measured, ran) = the_workflow_guard_on(None, 4, 0).await;
        assert_eq!(measured, (4, 0));
        assert!(
            matches!(ran, Ok(fiddle_runtime::capability::Executed::Earned(_))),
            "a workflow given no scope has no bound to read, so the refusal the row \
             above reads is the resolved scope biting and not the workflow refusing \
             every change: {ran:?}"
        );
    }
}

#[cfg(test)]
mod refusals {
    use super::*;

    fn refused(text: &str) -> ConfigError {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        std::fs::write(&path, text).unwrap();
        load(&path).unwrap_err()
    }

    fn located(error: ConfigError) -> (String, String) {
        let ConfigError::Invalid { at, message, .. } = error else {
            panic!("a document fiddle refuses is an invalid document: {error:?}");
        };
        (at, message)
    }

    const BASE: &str = "[project]\nname=\"p\"\n[stub]\nroot=\"s\"\n[report]\ndir=\"r\"\n";

    #[test]
    fn no_configuration_error_carries_the_source() {
        for (label, table) in [
            ("no credential key", "[ledger]\nactor = \"a\"\ncolour = 1\n"),
            (
                "a credential key",
                "[agent]\napi_key = { env = \"K\" }\ncolour = 1\n",
            ),
            ("malformed", "[ledger]\ncolour = = 1\n"),
            (
                "a refusal rule",
                "[agent]\nmodel = \"m\"\nbase_url = \"https://x\"\napi_key = { env = \"K\" }\nthinking = \"disabled\"\n",
            ),
        ] {
            let error = refused(&format!("{BASE}{table}"));
            assert!(
                miette::Diagnostic::source_code(&error).is_none(),
                "{label}: {error:?}"
            );
        }
    }

    #[test]
    fn a_written_integer_token_gets_the_wrong_type_message_and_no_value() {
        let (at, message) = located(refused(&format!(
            "{BASE}[ledger]\nactor = \"a\"\ntoken = 123456789\n"
        )));
        assert_eq!(
            message,
            "wrong type at `ledger.token`, expected a table naming an environment variable, as \
             `{ env = \"NAME\" }`"
        );
        assert_eq!(at, ":9:9");
    }

    #[test]
    fn a_malformed_document_gets_a_message_built_from_its_kind() {
        let (at, message) = located(refused(&format!(
            "{BASE}[ledger]\nactor = \"a\"\n\"u:SECRET@h\" = 1\n\"u:SECRET@h\" = 2\n"
        )));
        assert_eq!(message, "the TOML defines a key twice");
        assert_eq!(at, ":10:1");
        let (at, message) = located(refused(&format!(
            "{BASE}[ledger]\ntoken = \"SECRET\nactor = \"a\"\n"
        )));
        assert_eq!(message, "the TOML is malformed");
        assert!(at.starts_with(":8:"), "{at}");
    }

    #[test]
    fn every_url_field_refuses_userinfo_at_its_value() {
        for (field, table, at) in [
            (
                "agent.base_url",
                "[agent]\nmodel = \"m\"\nbase_url = \"https://u:p@h\"\napi_key = { env = \"K\" }\n",
                ":9:12",
            ),
            (
                "jira.site",
                "[jira]\nsite = \"u:p@h\"\nproject = \"P\"\nuser = { env = \"U\" }\ntoken = { env = \"T\" }\n",
                ":8:8",
            ),
            (
                "jira.base_url",
                "[jira]\nsite = \"https://h\"\nbase_url = \"https://u@h\"\nproject = \"P\"\nuser = { env = \"U\" }\ntoken = { env = \"T\" }\n",
                ":9:12",
            ),
            (
                "ledger.endpoint",
                "[ledger]\nendpoint = \"https://:p@h\"\nactor = \"a\"\nspool = \"/var/tmp/s.ndjson\"\n",
                ":8:12",
            ),
        ] {
            assert_eq!(
                located(refused(&format!("{BASE}{table}"))),
                (at.to_string(), names_userinfo_refusal(field)),
                "{field}"
            );
        }
    }

    #[test]
    fn a_spool_refusal_with_no_key_at_fault_names_no_line() {
        let (at, message) = located(refused(&format!(
            "{BASE}[ledger]\nendpoint = \"https://h\"\nactor = \"a\"\n"
        )));
        assert_eq!(at, "");
        assert_eq!(message, SpoolRefusal::Unnamed.to_string());
    }
}
