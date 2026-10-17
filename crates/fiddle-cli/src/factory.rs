use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;

use clap::Parser;
use fiddle_core::{
    DefinitionDigest, Digest, FactBinding, GenerationId, HumanDecisionRequirement, IdentityError,
    InvocationRef, InvocationRefError, RequestKey, RunOutcome, WorkKey,
};
use fiddle_runtime::effect::{install, registered, EffectDescriptor, RegistryError};
use fiddle_runtime::factory::plan::NodeDescriptor;
use fiddle_runtime::factory::registry::{
    AssemblyError, CapabilityDescriptor, CapabilityRegistry, ContractRequirements, DispatchError,
    Registration,
};
use fiddle_runtime::factory::validate::{self, PreflightError, Validated};
use serde::Deserialize;

use crate::cli;
use crate::config::{self, Config, ConfigError, HumanDuration};
use crate::exit::Exit;
use crate::render;

const CAPABILITY: &str = "capability";

const FACTORY_TABLE: &str = "factory";

const STUB_SOURCE: &str = "stub";

const STUB_REVISION: &str = "stub_fact_revision";

pub const EXECUTION_UNAVAILABLE: &str = "observed execution is unavailable in this build: a run \
     needs record, budget and worker preflight, and this build implements none of them";

#[derive(Debug, Deserialize)]
#[serde(try_from = "FactoryDocument")]
pub struct Factory {
    pub record_prefix: String,
    pub lease: HumanDuration,
    pub isolation_profile: IsolationProfile,
    pub agent_profile: AgentProfile,
    pub budget: Budget,
    pub resources: Resources,
    pub context: Context,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FactoryDocument {
    mode: Mode,
    record_prefix: String,
    lease: HumanDuration,
    isolation_profile: IsolationProfile,
    agent_profile: AgentProfile,
    budget: BudgetDocument,
    resources: Resources,
    context: Context,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    Observed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum IsolationProfile {
    TrustedHost,
    Confined,
}

impl IsolationProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            IsolationProfile::TrustedHost => "trusted-host",
            IsolationProfile::Confined => "confined",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum AgentProfile {
    Current,
}

impl AgentProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentProfile::Current => "current",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetDocument {
    max_calls: u64,
    max_processed_tokens: u64,
    deadline: HumanDuration,
    verification_calls: u64,
    max_cost_micros: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Budget {
    pub max_calls: u64,
    pub max_processed_tokens: u64,
    pub deadline: HumanDuration,
    pub verification_calls: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub model_requests: u64,
    pub commands: u64,
    pub provider_requests: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Context {
    pub max_prompt_tokens: u64,
    pub max_result_bytes: u64,
    pub max_repeated_queries: u64,
}

impl TryFrom<FactoryDocument> for Factory {
    type Error = String;

    fn try_from(document: FactoryDocument) -> Result<Factory, String> {
        let FactoryDocument {
            mode: Mode::Observed,
            record_prefix,
            lease,
            isolation_profile,
            agent_profile,
            budget,
            resources,
            context,
        } = document;
        ref_prefix(&record_prefix)?;
        if isolation_profile == IsolationProfile::Confined {
            return Err(
                "factory.isolation_profile = \"confined\" is unavailable in this build: \
                 confinement lands with its own feature, so name \"trusted-host\""
                    .to_string(),
            );
        }
        if budget.max_cost_micros.is_some() {
            return Err(
                "factory.budget.max_cost_micros needs a price profile, and this build \
                 offers none: remove the key"
                    .to_string(),
            );
        }
        for (key, limit) in [
            ("factory.budget.max_calls", budget.max_calls),
            (
                "factory.budget.max_processed_tokens",
                budget.max_processed_tokens,
            ),
            (
                "factory.budget.verification_calls",
                budget.verification_calls,
            ),
            ("factory.resources.model_requests", resources.model_requests),
            ("factory.resources.commands", resources.commands),
            (
                "factory.resources.provider_requests",
                resources.provider_requests,
            ),
            (
                "factory.context.max_prompt_tokens",
                context.max_prompt_tokens,
            ),
            ("factory.context.max_result_bytes", context.max_result_bytes),
            (
                "factory.context.max_repeated_queries",
                context.max_repeated_queries,
            ),
        ] {
            if limit == 0 {
                return Err(format!(
                    "{key} is 0, a bound no work can satisfy: name a positive limit"
                ));
            }
        }
        if budget.verification_calls > budget.max_calls {
            return Err(format!(
                "factory.budget.verification_calls is {} and factory.budget.max_calls is {}: the \
                 verification allowance is withheld from the calls, so it cannot exceed them",
                budget.verification_calls, budget.max_calls
            ));
        }
        Ok(Factory {
            record_prefix,
            lease,
            isolation_profile,
            agent_profile,
            budget: Budget {
                max_calls: budget.max_calls,
                max_processed_tokens: budget.max_processed_tokens,
                deadline: budget.deadline,
                verification_calls: budget.verification_calls,
            },
            resources,
            context,
        })
    }
}

fn ref_prefix(prefix: &str) -> Result<(), String> {
    let legal = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-');
    let segment = |s: &str| !s.is_empty() && s.chars().all(legal);
    match prefix.split('/').all(segment) {
        true => Ok(()),
        false => Err(format!(
            "factory.record_prefix {prefix:?} is not a ref namespace: write segments of \
             lowercase ASCII letters, digits, `_` and `-`, separated by `/`"
        )),
    }
}

pub struct FactSource {
    pub fact: &'static str,
    pub path: &'static str,
}

pub struct Application {
    pub effects: &'static [EffectDescriptor],
    pub registrations: fn() -> Vec<Registration>,
    pub facts: &'static [FactSource],
}

pub const BUILT_IN: Application = Application {
    effects: &[],
    registrations: Vec::new,
    facts: &[],
};

impl Application {
    fn assemble(&self) -> Result<CapabilityRegistry, FactoryError> {
        if !self.effects.is_empty() {
            install(self.effects).map_err(FactoryError::Effects)?;
        }
        CapabilityRegistry::assemble((self.registrations)(), &registered())
            .map_err(FactoryError::Assembly)
    }
}

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum FactoryError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Config(#[from] ConfigError),

    #[error("`{reference}` is not an invocation reference: {source}")]
    #[diagnostic(code(fiddle::invocation_ref::malformed))]
    InvocationRef {
        reference: String,
        source: InvocationRefError,
    },

    #[error(
        "this application serves only factory capabilities, and {path} has no [factory] table"
    )]
    #[diagnostic(
        code(fiddle::factory::unselected),
        help("add a [factory] table with mode = \"observed\", or use the `fiddle` binary for its legacy routes")
    )]
    Unselected { path: String },

    #[error(
        "--input is the boundary input of a factory capability, and {path} has no [factory] table"
    )]
    #[diagnostic(
        code(fiddle::factory::input_without_factory),
        help("remove --input, or select factory capabilities with [factory] mode = \"observed\"")
    )]
    InputWithoutFactory { path: String },

    #[error(
        "an observed inspection names its capability with --capability and its input with --input"
    )]
    #[diagnostic(code(fiddle::factory::unnamed), help("this application {linked}"))]
    Unnamed { linked: String },

    #[error("--input is not one JSON value: {reason}")]
    #[diagnostic(code(fiddle::factory::input_unreadable))]
    InputUnreadable { reason: String },

    #[error("the linked effect descriptors do not install: {0}")]
    #[diagnostic(code(fiddle::factory::effects))]
    Effects(RegistryError),

    #[error("the linked capabilities do not assemble: {0}")]
    #[diagnostic(code(fiddle::factory::assembly))]
    Assembly(AssemblyError),

    #[error("{0}, and this application {1}")]
    #[diagnostic(code(fiddle::factory::dispatch))]
    Dispatch(DispatchError, String),

    #[error("an identity of the inspected work does not derive: {0}")]
    #[diagnostic(code(fiddle::factory::identity))]
    Identity(#[from] IdentityError),

    #[error("{EXECUTION_UNAVAILABLE}")]
    #[diagnostic(
        code(fiddle::factory::execution_unavailable),
        help("`inspect` reports the plan without running it; remove the [factory] table to run the legacy routes")
    )]
    ExecutionUnavailable,

    #[error("this application serves `inspect` and `run`; `config check` belongs to the `fiddle` binary")]
    #[diagnostic(code(fiddle::factory::unserved))]
    Unserved,
}

impl FactoryError {
    pub fn exit(&self) -> Exit<'static> {
        match self {
            FactoryError::Config(_)
            | FactoryError::InvocationRef { .. }
            | FactoryError::Unselected { .. }
            | FactoryError::InputWithoutFactory { .. }
            | FactoryError::Unnamed { .. }
            | FactoryError::InputUnreadable { .. }
            | FactoryError::Effects(_)
            | FactoryError::Assembly(_)
            | FactoryError::Dispatch(..)
            | FactoryError::Identity(_)
            | FactoryError::ExecutionUnavailable
            | FactoryError::Unserved => Exit::InvalidInput,
        }
    }
}

pub enum Observed {
    Bound(FactBinding),
    Unavailable(String),
}

pub struct Fact {
    pub fact: String,
    pub required_by: Vec<String>,
    pub observed: Observed,
}

pub struct Requirement<'a> {
    pub required_by: &'a str,
    pub requirements: &'a ContractRequirements,
}

pub struct Inspection<'a> {
    pub reference: &'a InvocationRef,
    pub capability: &'a CapabilityDescriptor,
    pub capability_contract: &'a DefinitionDigest,
    pub work: WorkKey,
    pub request: RequestKey,
    pub generation: GenerationId,
    pub nodes: &'a [NodeDescriptor],
    pub structure: Result<Validated, PreflightError>,
    pub facts: Vec<Fact>,
    pub reasons: Vec<String>,
    pub factory: &'a Factory,
}

impl Inspection<'_> {
    pub fn requirements(&self) -> Vec<Requirement<'_>> {
        std::iter::once(Requirement {
            required_by: CAPABILITY,
            requirements: &self.capability.requirements,
        })
        .chain(self.nodes.iter().map(|node| Requirement {
            required_by: node.path.as_str(),
            requirements: &node.requirements,
        }))
        .collect()
    }
}

pub fn minimum(requirement: HumanDecisionRequirement) -> &'static str {
    match requirement {
        HumanDecisionRequirement::Automatic => "automatic",
        HumanDecisionRequirement::Human => "human",
    }
}

pub fn inspect(
    application: &Application,
    config: &Config,
    path: &Path,
    reference: &InvocationRef,
    capability: Option<&str>,
    input: Option<&str>,
    json: bool,
) -> Result<String, FactoryError> {
    let factory = selected(config, path)?;
    let registry = application.assemble()?;
    let linked = linked(&registry);
    let (Some(id), Some(input)) = (capability, input) else {
        return Err(FactoryError::Unnamed { linked });
    };
    let input: serde_json::Value =
        serde_json::from_str(input).map_err(|error| FactoryError::InputUnreadable {
            reason: error.to_string(),
        })?;
    let dispatched = |error: DispatchError| FactoryError::Dispatch(error, linked.clone());
    let entry = registry
        .describe(id)
        .ok_or_else(|| dispatched(DispatchError::Unknown { id: id.to_string() }))?;
    let plan = registry.compose(id, input.clone()).map_err(dispatched)?;

    let work = WorkKey::derive(&config.project.name, reference)?;
    let request = RequestKey::derive(&work, &input.to_string(), &[], &[])?;
    let generation = GenerationId::of(&request);

    let mut inspection = Inspection {
        reference,
        capability: entry.descriptor(),
        capability_contract: entry.contract(),
        work,
        request,
        generation,
        nodes: plan.nodes(),
        structure: validate::structure(plan.input_schema(), plan.nodes()),
        facts: Vec::new(),
        reasons: Vec::new(),
        factory,
    };
    inspection.facts = observed(application.facts, &config.stub.root, &inspection)?;
    let bound: BTreeSet<String> = inspection
        .facts
        .iter()
        .filter(|fact| matches!(fact.observed, Observed::Bound(_)))
        .map(|fact| fact.fact.clone())
        .collect();
    if let Err(refusal) = plan.preflight(&bound) {
        inspection.reasons.push(refusal.to_string());
    }
    inspection.reasons.extend(
        entry
            .descriptor()
            .requirements
            .facts
            .iter()
            .filter(|fact| !bound.contains(*fact))
            .map(|fact| {
                format!(
                    "the capability `{id}` requires the fact `{fact}`, and no observation binds it"
                )
            }),
    );
    Ok(match json {
        true => render::factory_inspect_json(&inspection),
        false => render::factory_inspect_human(&inspection),
    })
}

fn linked(registry: &CapabilityRegistry) -> String {
    let ids: Vec<&str> = registry
        .capabilities()
        .map(|entry| entry.descriptor().id.0)
        .collect();
    match ids.is_empty() {
        true => "links no factory capability".to_string(),
        false => format!("links {}", ids.join(", ")),
    }
}

fn observed(
    sources: &[FactSource],
    stub_root: &Path,
    inspection: &Inspection<'_>,
) -> Result<Vec<Fact>, IdentityError> {
    let mut required: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for requirement in inspection.requirements() {
        for fact in &requirement.requirements.facts {
            required
                .entry(fact.as_str())
                .or_default()
                .push(requirement.required_by.to_string());
        }
    }
    required
        .into_iter()
        .map(|(fact, required_by)| {
            let observed = match sources.iter().find(|source| source.fact == fact) {
                None => Observed::Unavailable(
                    "no source this application links observes it".to_string(),
                ),
                Some(source) => read(source, stub_root)?,
            };
            Ok(Fact {
                fact: fact.to_string(),
                required_by,
                observed,
            })
        })
        .collect()
}

fn read(source: &FactSource, stub_root: &Path) -> Result<Observed, IdentityError> {
    match std::fs::read(stub_root.join(source.path)) {
        Ok(content) => {
            let revision = Digest::of_fields(STUB_REVISION, &[&content]).to_string();
            let origin = format!("{STUB_SOURCE}:{}", source.path);
            Ok(Observed::Bound(FactBinding::observe(
                &origin, &revision, &content,
            )?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Observed::Unavailable(
            format!("nothing is stored at {} under the [stub] root", source.path),
        )),
        Err(error) => Ok(Observed::Unavailable(format!(
            "{} under the [stub] root could not be read: {error}",
            source.path
        ))),
    }
}

fn selected<'a>(config: &'a Config, path: &Path) -> Result<&'a Factory, FactoryError> {
    config
        .factory
        .as_ref()
        .ok_or_else(|| FactoryError::Unselected {
            path: path.display().to_string(),
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    Factory,
    Legacy,
    Unparsed,
}

pub fn route(path: &Path) -> Route {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Route::Legacy;
    };
    match text.parse::<toml::Table>() {
        Ok(document) if document.contains_key(FACTORY_TABLE) => Route::Factory,
        Ok(_) => Route::Legacy,
        Err(_) => Route::Unparsed,
    }
}

fn reference(argument: &str) -> Result<InvocationRef, FactoryError> {
    argument
        .parse()
        .map_err(|source| FactoryError::InvocationRef {
            reference: argument.to_string(),
            source,
        })
}

pub fn main(application: &Application) -> ExitCode {
    let cli = cli::Cli::parse();
    match serve(&cli, application) {
        Ok(answer) => {
            println!("{answer}");
            ExitCode::from(crate::exit::code(Exit::Ran(&RunOutcome::Completed)))
        }
        Err(error) => {
            eprintln!("{}", render::diagnostic(&error));
            ExitCode::from(crate::exit::code(error.exit()))
        }
    }
}

fn serve(cli: &cli::Cli, application: &Application) -> Result<String, FactoryError> {
    match &cli.command {
        cli::Command::Inspect {
            invocation_ref,
            capability,
            input,
            json,
        } => {
            let reference = reference(invocation_ref)?;
            let config = config::load(&cli.config)?;
            inspect(
                application,
                &config,
                &cli.config,
                &reference,
                capability.as_deref(),
                input.as_deref(),
                *json,
            )
        }
        cli::Command::Run { invocation_ref, .. } => {
            reference(invocation_ref)?;
            let config = config::load(&cli.config)?;
            selected(&config, &cli.config)?;
            Err(FactoryError::ExecutionUnavailable)
        }
        cli::Command::Config { .. } => Err(FactoryError::Unserved),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENT: &str = "[factory]\n\
        mode = \"observed\"\n\
        record_prefix = \"fiddle/meta\"\n\
        lease = \"5m\"\n\
        isolation_profile = \"trusted-host\"\n\
        agent_profile = \"current\"\n\
        [factory.budget]\n\
        max_calls = 64\n\
        max_processed_tokens = 2000000\n\
        deadline = \"2h\"\n\
        verification_calls = 8\n\
        [factory.resources]\n\
        model_requests = 3\n\
        commands = 2\n\
        provider_requests = 3\n\
        [factory.context]\n\
        max_prompt_tokens = 32000\n\
        max_result_bytes = 16384\n\
        max_repeated_queries = 3\n";

    #[derive(Debug, Deserialize)]
    struct Selected {
        factory: Factory,
    }

    fn parsed(text: &str) -> Result<Factory, String> {
        toml::from_str::<Selected>(text)
            .map(|selected| selected.factory)
            .map_err(|error| error.message().to_string())
    }

    fn routed(text: Option<&str>) -> Route {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fiddle.toml");
        if let Some(text) = text {
            std::fs::write(&path, text).unwrap();
        }
        route(&path)
    }

    #[test]
    fn a_top_level_factory_table_routes_to_the_factory() {
        assert_eq!(routed(Some(DOCUMENT)), Route::Factory);
    }

    #[test]
    fn a_factory_table_nested_under_another_table_routes_to_legacy() {
        assert_eq!(
            routed(Some("[orchestration.factory]\nmode = \"observed\"\n")),
            Route::Legacy
        );
    }

    #[test]
    fn a_document_without_a_factory_table_routes_to_legacy() {
        assert_eq!(
            routed(Some("[project]\nname = \"icecube\"\n")),
            Route::Legacy
        );
    }

    #[test]
    fn a_document_holding_a_factory_table_that_does_not_parse_is_unparsed() {
        let malformed = format!("{DOCUMENT}\n[factory\n");
        assert!(malformed.contains("[factory]\n"));
        assert_eq!(routed(Some(&malformed)), Route::Unparsed);
    }

    #[test]
    fn an_unreadable_path_routes_to_legacy_which_reports_it() {
        assert_eq!(routed(None), Route::Legacy);
    }

    #[test]
    fn the_seeded_document_selects_every_bound_it_names() {
        let factory = parsed(DOCUMENT).unwrap();
        assert_eq!(factory.record_prefix, "fiddle/meta");
        assert_eq!(factory.lease.to_string(), "5m");
        assert_eq!(factory.isolation_profile, IsolationProfile::TrustedHost);
        assert_eq!(factory.agent_profile, AgentProfile::Current);
        assert_eq!(factory.budget.max_calls, 64);
        assert_eq!(factory.budget.max_processed_tokens, 2_000_000);
        assert_eq!(factory.budget.deadline.to_string(), "2h");
        assert_eq!(factory.budget.verification_calls, 8);
        assert_eq!(
            factory.resources,
            Resources {
                model_requests: 3,
                commands: 2,
                provider_requests: 3
            }
        );
        assert_eq!(
            factory.context,
            Context {
                max_prompt_tokens: 32_000,
                max_result_bytes: 16_384,
                max_repeated_queries: 3
            }
        );
    }

    #[test]
    fn each_limit_at_zero_is_refused_by_its_own_key() {
        let keys = [
            ("budget", "max_calls = 64", "factory.budget.max_calls"),
            (
                "budget",
                "max_processed_tokens = 2000000",
                "factory.budget.max_processed_tokens",
            ),
            (
                "budget",
                "verification_calls = 8",
                "factory.budget.verification_calls",
            ),
            (
                "resources",
                "model_requests = 3",
                "factory.resources.model_requests",
            ),
            ("resources", "commands = 2", "factory.resources.commands"),
            (
                "resources",
                "provider_requests = 3",
                "factory.resources.provider_requests",
            ),
            (
                "context",
                "max_prompt_tokens = 32000",
                "factory.context.max_prompt_tokens",
            ),
            (
                "context",
                "max_result_bytes = 16384",
                "factory.context.max_result_bytes",
            ),
            (
                "context",
                "max_repeated_queries = 3",
                "factory.context.max_repeated_queries",
            ),
        ];
        for (table, line, key) in keys {
            let (name, _) = line.split_once(" = ").unwrap();
            let zeroed = DOCUMENT.replace(line, &format!("{name} = 0"));
            assert_ne!(zeroed, DOCUMENT, "{table}: {line} is not in the document");
            let refused = parsed(&zeroed).unwrap_err();
            assert!(
                refused.contains(&format!("{key} is 0, a bound no work can satisfy")),
                "{key}: the refusal must name the key, got {refused}"
            );
        }
    }

    #[test]
    fn verification_calls_equal_to_max_calls_pass_and_one_more_is_refused() {
        let equal = DOCUMENT.replace("verification_calls = 8", "verification_calls = 64");
        assert_eq!(parsed(&equal).unwrap().budget.verification_calls, 64);
        let above = DOCUMENT.replace("verification_calls = 8", "verification_calls = 65");
        let refused = parsed(&above).unwrap_err();
        assert!(
            refused.contains("verification_calls is 65"),
            "got {refused}"
        );
    }

    #[test]
    fn unfinished_forms_and_unknown_spellings_are_refused() {
        let cases = [
            (
                DOCUMENT.replace("mode = \"observed\"", "mode = \"legacy\""),
                "unknown variant `legacy`",
            ),
            (
                DOCUMENT.replace("\"trusted-host\"", "\"confined\""),
                "\"confined\" is unavailable",
            ),
            (
                DOCUMENT.replace(
                    "agent_profile = \"current\"",
                    "agent_profile = \"final-gate\"",
                ),
                "unknown variant `final-gate`",
            ),
            (
                DOCUMENT.replace(
                    "[factory.budget]\n",
                    "[factory.budget]\nmax_cost_micros = 5\n",
                ),
                "max_cost_micros needs a price profile",
            ),
            (
                DOCUMENT.replace("[factory.context]\n", "[factory.context]\nmax_hops = 2\n"),
                "unknown field `max_hops`",
            ),
            (
                DOCUMENT.replace(
                    "record_prefix = \"fiddle/meta\"",
                    "record_prefix = \"fiddle//meta\"",
                ),
                "is not a ref namespace",
            ),
            (
                DOCUMENT.replace(
                    "record_prefix = \"fiddle/meta\"",
                    "record_prefix = \"refs/../meta\"",
                ),
                "is not a ref namespace",
            ),
            (
                DOCUMENT.replace("lease = \"5m\"\n", ""),
                "missing field `lease`",
            ),
        ];
        for (document, refusal) in cases {
            assert_ne!(document, DOCUMENT, "the case `{refusal}` changes nothing");
            let refused = parsed(&document).unwrap_err();
            assert!(
                refused.contains(refusal),
                "expected `{refusal}`, got {refused}"
            );
        }
    }
}
