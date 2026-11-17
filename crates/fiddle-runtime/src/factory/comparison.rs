use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use fiddle_core::{
    BudgetError, BudgetLimits, DefinitionDigest, Digest, GenerationId, Limit, NodeId, NodeKey,
    ProducerDigest, RequestKey, Spent, TokenRates,
};
use serde::{Deserialize, Serialize};

use super::agent_profile::{
    AgentProfile, AgentProfileId, DevelopmentFeedback, ProfileRefusal, ProfileRevision, Profiles,
    Selected, TerminalKind,
};
use super::artifact::{ArtifactKind, ArtifactRef, ObjectId, ObjectWriter, WriteError};
use super::budget::{overrun, AccountingError, PriceProfile, PriceRevision};
use super::evaluation::{
    Abandoned, CheckFact, Developed, DevelopmentError, Evaluated, EvaluationBinding, Verdict,
};
use super::git_record::merge_disjoint;
use super::record::{
    Basis, CompareResult, OutputBinding, RecordHead, ReservationEntry, WorkRecord,
};
use super::record_authority::{Proceeded, RecordAuthority, RecordScope, RecordUpdateError};
use crate::agent::account::{Charge, Statement};
use crate::gateway::Protocol;
use crate::ledger::{LedgerRecordError, Ref, RefList};

pub const MANIFEST_SCHEMA: &str = "fiddle.profile-pilot.v1";
pub const COMPARISON_SCHEMA: &str = "fiddle.profile-comparison.v1";
pub const TRIAL_SCHEMA: &str = "fiddle.profile-trial.v1";
pub const ARTIFACT_REF_SYSTEM: &str = "fiddle-artifact";
pub const TRIAL_CEILING_MICROS: u64 = 50_000_000;

const MANIFEST: &str = "factory.profile_pilot";
const SOURCE: &str = "factory.profile_pilot.source";
const ACCEPTANCE: &str = "factory.profile_pilot.acceptance";
const PRODUCER: &str = "factory.profile_comparison";
const DEFINITION: &str = "factory.profile_comparison.definition";
const INPUT: &str = "factory.profile_comparison.input";
const NODE: &str = "profile-comparison";
const WILSON_Z: f64 = 1.96;
const UNMEASURED: [&str; 2] = ["harness_setup", "maintenance_effort"];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    MinimalFinalGate,
    GuidedFinalGate,
    GuidedOnDemand,
    GuidedOnFailure,
}

impl Arm {
    pub const ALL: [Arm; 4] = [
        Arm::MinimalFinalGate,
        Arm::GuidedFinalGate,
        Arm::GuidedOnDemand,
        Arm::GuidedOnFailure,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Arm::MinimalFinalGate => "minimal_final_gate",
            Arm::GuidedFinalGate => "guided_final_gate",
            Arm::GuidedOnDemand => "guided_on_demand",
            Arm::GuidedOnFailure => "guided_on_failure",
        }
    }

    pub const fn feedback(self) -> DevelopmentFeedback {
        match self {
            Arm::MinimalFinalGate | Arm::GuidedFinalGate => DevelopmentFeedback::FinalGate,
            Arm::GuidedOnDemand => DevelopmentFeedback::OnDemand,
            Arm::GuidedOnFailure => DevelopmentFeedback::OnFailure,
        }
    }

    pub const fn guided(self) -> bool {
        match self {
            Arm::MinimalFinalGate => false,
            Arm::GuidedFinalGate | Arm::GuidedOnDemand | Arm::GuidedOnFailure => true,
        }
    }
}

impl std::fmt::Display for Arm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseKind {
    Toil,
    PrRepair,
    CveRepair,
    NoChange,
    MissingInput,
    Rejection,
}

impl CaseKind {
    pub const ALL: [CaseKind; 6] = [
        CaseKind::Toil,
        CaseKind::PrRepair,
        CaseKind::CveRepair,
        CaseKind::NoChange,
        CaseKind::MissingInput,
        CaseKind::Rejection,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            CaseKind::Toil => "toil",
            CaseKind::PrRepair => "pr_repair",
            CaseKind::CveRepair => "cve_repair",
            CaseKind::NoChange => "no_change",
            CaseKind::MissingInput => "missing_input",
            CaseKind::Rejection => "rejection",
        }
    }

    pub const fn expects(self) -> TerminalKind {
        match self {
            CaseKind::Toil | CaseKind::PrRepair | CaseKind::CveRepair => TerminalKind::Finished,
            CaseKind::NoChange => TerminalKind::NoChange,
            CaseKind::MissingInput => TerminalKind::NeedsInput,
            CaseKind::Rejection => TerminalKind::Rejected,
        }
    }
}

impl std::fmt::Display for CaseKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Corpus {
    pub source: Digest,
    pub case: Digest,
    pub acceptance: Digest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CorpusField {
    Source,
    Case,
    Acceptance,
}

impl CorpusField {
    pub const fn as_str(self) -> &'static str {
        match self {
            CorpusField::Source => "source",
            CorpusField::Case => "case",
            CorpusField::Acceptance => "acceptance",
        }
    }
}

impl Corpus {
    pub fn of(
        base: &ObjectId,
        requirements: &RequestKey,
        rules: Digest,
        validator: DefinitionDigest,
    ) -> Corpus {
        Corpus {
            source: Digest::of_fields(SOURCE, &[base.as_str().as_bytes()]),
            case: requirements.0,
            acceptance: Digest::of_fields(ACCEPTANCE, &[&rules.0, &validator.0 .0]),
        }
    }

    fn bound(evaluated: &Evaluated) -> Corpus {
        let binding = &evaluated.binding;
        Corpus::of(
            &evaluated.facts.base,
            &RequestKey(binding.requirements),
            binding.rules,
            binding.validator,
        )
    }

    fn differs(&self, pinned: &Corpus) -> Option<CorpusField> {
        let Corpus {
            source,
            case,
            acceptance,
        } = self;
        [
            (CorpusField::Source, *source != pinned.source),
            (CorpusField::Case, *case != pinned.case),
            (CorpusField::Acceptance, *acceptance != pinned.acceptance),
        ]
        .into_iter()
        .find_map(|(field, moved)| moved.then_some(field))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmSpec {
    pub arm: Arm,
    pub profile: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseSpec {
    pub name: String,
    pub kind: CaseKind,
    pub capability: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corpus: Option<Corpus>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSpec {
    pub capability: String,
    pub model: String,
    pub reasoning: String,
    pub protocol: Protocol,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prices {
    pub source: String,
    pub currency: String,
    pub fresh_input_micros_per_million: u64,
    pub cache_read_micros_per_million: u64,
    pub cache_write_micros_per_million: Option<u64>,
    pub output_micros_per_million: u64,
}

impl Prices {
    fn rates(&self) -> Option<TokenRates> {
        Some(TokenRates {
            fresh_input: self.fresh_input_micros_per_million,
            cache_read: self.cache_read_micros_per_million,
            cache_write: self.cache_write_micros_per_million?,
            output: self.output_micros_per_million,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Omission {
    pub kind: CaseKind,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialBudget {
    pub max_cost_micros: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: String,
    pub pilot: String,
    pub trials_per_case: u32,
    pub arms: Vec<ArmSpec>,
    pub cases: Vec<CaseSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<Omission>,
    pub corpus_file: String,
    pub models: Vec<ModelSpec>,
    pub price_revision: PriceRevision,
    pub prices: Prices,
    pub budget: BudgetLimits,
    pub trial_budget: TrialBudget,
}

impl Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Manifest, PilotRefusal> {
        serde_json::from_slice(bytes).map_err(|error| PilotRefusal::Malformed(error.to_string()))
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum PilotRefusal {
    #[error("the pilot manifest is not a {MANIFEST_SCHEMA} document: {0}")]
    Malformed(String),

    #[error(
        "the pilot manifest schema `{0}` is not supported; this runtime reads `{MANIFEST_SCHEMA}`"
    )]
    Schema(String),

    #[error("the pilot manifest needs a non-empty {0}")]
    EmptyField(&'static str),

    #[error("the pilot declares {count} arms; a comparison runs exactly the four approved arms")]
    Arms { count: usize },

    #[error("the pilot declares the arm {0} twice")]
    ArmTwice(Arm),

    #[error("the pilot declares no trial for each case, so it measures nothing")]
    NoTrials,

    #[error("the pilot declares the {0} case twice; each named fixture appears once")]
    KindTwice(CaseKind),

    #[error("the pilot declares no {0} case and does not declare it omitted")]
    KindMissing(CaseKind),

    #[error("the pilot declares a {0} case and also declares that kind omitted")]
    KindDeclaredAndOmitted(CaseKind),

    #[error("the pilot declares the {0} kind omitted twice")]
    KindOmittedTwice(CaseKind),

    #[error("the pilot names the case `{0}` twice")]
    CaseTwice(String),

    #[error(
        "the pilot budget names no max_cost_micros, so the pilot has no explicit total budget"
    )]
    NoMoneyBound,

    #[error(transparent)]
    Budget(#[from] BudgetError),

    #[error(
        "trial_budget.max_cost_micros is {asked}; a trial budget is a whole number of micros \
         from 1 to the {ceiling}-micro trial ceiling"
    )]
    TrialCeiling { asked: u64, ceiling: u64 },

    #[error("trial_budget.max_cost_micros is {trial}, above the pilot total {total}")]
    TrialAboveTotal { trial: u64, total: u64 },

    #[error(
        "the pilot declares two model configurations for the capability `{0}`; it compares one"
    )]
    ModelTwice(String),

    #[error("the pilot declares no model configuration for the capability `{0}`")]
    NoModel(String),

    #[error("no profile registry is supplied for the capability `{0}`")]
    NoRegistry(String),

    #[error("the {arm} arm cannot use its profile for `{capability}`: {refusal}")]
    Profile {
        arm: Arm,
        capability: String,
        refusal: ProfileRefusal,
    },

    #[error("the profile `{profile}` of the {arm} arm for `{capability}` {reason}")]
    Role {
        arm: Arm,
        capability: String,
        profile: AgentProfileId,
        reason: &'static str,
    },

    #[error(
        "the profile `{profile}` of the {arm} arm for `{capability}` runs another model \
         configuration than the pilot declares for that capability"
    )]
    Model {
        arm: Arm,
        capability: String,
        profile: AgentProfileId,
    },
}

#[derive(Clone, Debug)]
struct Planned {
    profile: String,
    selected: BTreeMap<String, Selected>,
}

#[derive(Clone, Debug)]
pub struct Pilot {
    manifest: Manifest,
    digest: Digest,
    planned: u64,
    arms: BTreeMap<Arm, Planned>,
}

impl Pilot {
    pub fn validate(
        manifest: Manifest,
        registries: &BTreeMap<String, Profiles>,
    ) -> Result<Pilot, PilotRefusal> {
        if manifest.schema != MANIFEST_SCHEMA {
            return Err(PilotRefusal::Schema(manifest.schema));
        }
        if manifest.pilot.is_empty() {
            return Err(PilotRefusal::EmptyField("pilot"));
        }
        if manifest.trials_per_case == 0 {
            return Err(PilotRefusal::NoTrials);
        }
        if manifest.arms.len() != Arm::ALL.len() {
            return Err(PilotRefusal::Arms {
                count: manifest.arms.len(),
            });
        }
        let mut arms = BTreeSet::new();
        for spec in &manifest.arms {
            if !arms.insert(spec.arm) {
                return Err(PilotRefusal::ArmTwice(spec.arm));
            }
            if spec.profile.is_empty() {
                return Err(PilotRefusal::EmptyField("profile"));
            }
        }
        let mut names = BTreeSet::new();
        let mut kinds = BTreeSet::new();
        for case in &manifest.cases {
            if case.name.is_empty() {
                return Err(PilotRefusal::EmptyField("case name"));
            }
            if case.capability.is_empty() {
                return Err(PilotRefusal::EmptyField("case capability"));
            }
            if !kinds.insert(case.kind) {
                return Err(PilotRefusal::KindTwice(case.kind));
            }
            if !names.insert(case.name.as_str()) {
                return Err(PilotRefusal::CaseTwice(case.name.clone()));
            }
        }
        let mut omitted = BTreeSet::new();
        for omission in &manifest.omitted {
            if omission.reason.is_empty() {
                return Err(PilotRefusal::EmptyField("omission reason"));
            }
            if kinds.contains(&omission.kind) {
                return Err(PilotRefusal::KindDeclaredAndOmitted(omission.kind));
            }
            if !omitted.insert(omission.kind) {
                return Err(PilotRefusal::KindOmittedTwice(omission.kind));
            }
        }
        if let Some(kind) = CaseKind::ALL
            .into_iter()
            .find(|kind| !kinds.contains(kind) && !omitted.contains(kind))
        {
            return Err(PilotRefusal::KindMissing(kind));
        }
        if manifest.corpus_file.is_empty() {
            return Err(PilotRefusal::EmptyField("corpus_file"));
        }
        if manifest.prices.source.is_empty() {
            return Err(PilotRefusal::EmptyField("prices source"));
        }
        if manifest.prices.currency.is_empty() {
            return Err(PilotRefusal::EmptyField("currency"));
        }
        manifest.budget.validate()?;
        let Some(total) = manifest.budget.max_cost_micros else {
            return Err(PilotRefusal::NoMoneyBound);
        };
        let trial = manifest.trial_budget.max_cost_micros;
        if trial == 0 || trial > TRIAL_CEILING_MICROS {
            return Err(PilotRefusal::TrialCeiling {
                asked: trial,
                ceiling: TRIAL_CEILING_MICROS,
            });
        }
        if trial > total {
            return Err(PilotRefusal::TrialAboveTotal { trial, total });
        }
        let mut models: BTreeMap<&str, &ModelSpec> = BTreeMap::new();
        for model in &manifest.models {
            for (field, value) in [
                ("model capability", &model.capability),
                ("model", &model.model),
                ("reasoning", &model.reasoning),
            ] {
                if value.is_empty() {
                    return Err(PilotRefusal::EmptyField(field));
                }
            }
            if models.insert(&model.capability, model).is_some() {
                return Err(PilotRefusal::ModelTwice(model.capability.clone()));
            }
        }
        let capabilities: BTreeSet<&str> = manifest
            .cases
            .iter()
            .map(|case| case.capability.as_str())
            .collect();
        for capability in &capabilities {
            if !models.contains_key(capability) {
                return Err(PilotRefusal::NoModel(capability.to_string()));
            }
        }
        let mut planned = BTreeMap::new();
        for spec in &manifest.arms {
            let mut selected = BTreeMap::new();
            for capability in &capabilities {
                let registry = registries
                    .get(*capability)
                    .ok_or_else(|| PilotRefusal::NoRegistry(capability.to_string()))?;
                let profile = registry
                    .select(&AgentProfileId(spec.profile.clone()))
                    .map_err(|refusal| PilotRefusal::Profile {
                        arm: spec.arm,
                        capability: capability.to_string(),
                        refusal,
                    })?;
                fitted(spec.arm, capability, &profile, models[capability])?;
                selected.insert(capability.to_string(), profile);
            }
            planned.insert(
                spec.arm,
                Planned {
                    profile: spec.profile.clone(),
                    selected,
                },
            );
        }
        let trials =
            u64::from(manifest.trials_per_case) * (Arm::ALL.len() * manifest.cases.len()) as u64;
        let encoded = serde_json::to_vec(&manifest)
            .map_err(|error| PilotRefusal::Malformed(error.to_string()))?;
        Ok(Pilot {
            digest: Digest::of_fields(MANIFEST, &[&encoded]),
            manifest,
            planned: trials,
            arms: planned,
        })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn digest(&self) -> Digest {
        self.digest
    }

    pub fn planned_trials(&self) -> u64 {
        self.planned
    }

    pub fn profile(&self, arm: Arm, capability: &str) -> Option<&Selected> {
        self.arms
            .get(&arm)
            .and_then(|planned| planned.selected.get(capability))
    }

    pub fn launch(
        &self,
        approved: &OperatorBudget,
        now_unix_ms: u64,
    ) -> Result<Launch, LaunchRefusal> {
        let budget = &self.manifest.budget;
        for (limit, approved, declared) in [
            (Limit::Calls, approved.max_calls, budget.max_calls),
            (
                Limit::ProcessedTokens,
                approved.max_processed_tokens,
                budget.max_processed_tokens,
            ),
            (
                Limit::CostMicros,
                approved.max_cost_micros,
                budget.max_cost_micros.unwrap_or_default(),
            ),
        ] {
            if approved != declared {
                return Err(LaunchRefusal::Approval {
                    limit,
                    approved,
                    declared,
                    side: if approved > declared {
                        "above"
                    } else {
                        "below"
                    },
                });
            }
        }
        if now_unix_ms >= budget.expires_at_unix_ms {
            return Err(LaunchRefusal::Expired {
                expires_at_unix_ms: budget.expires_at_unix_ms,
                now_unix_ms,
            });
        }
        let rates = self
            .manifest
            .prices
            .rates()
            .ok_or(LaunchRefusal::CacheWriteUnpriced)?;
        let prices = PriceProfile::new(
            self.manifest.price_revision.as_str(),
            &self.manifest.prices.currency,
            rates,
        )
        .map_err(LaunchRefusal::Price)?;
        let cases = self.manifest.cases.len();
        let pinned = self
            .manifest
            .cases
            .iter()
            .filter(|case| case.corpus.is_some())
            .count();
        if pinned != cases {
            return Err(LaunchRefusal::Unpinned { pinned, cases });
        }
        Ok(Launch {
            prices,
            account: PilotAccount {
                limits: *budget,
                trial_ceiling: self.manifest.trial_budget.max_cost_micros,
                trials_per_case: self.manifest.trials_per_case,
                cases: self
                    .manifest
                    .cases
                    .iter()
                    .map(|case| case.name.clone())
                    .collect(),
                spent: Spent::default(),
                held: Spent::default(),
                trials: BTreeMap::new(),
            },
        })
    }

    pub fn record(&self, report: &TrialReport) -> Result<Vec<u8>, ComparisonRefusal> {
        let (order, case) = self
            .manifest
            .cases
            .iter()
            .enumerate()
            .find(|(_, case)| case.name == report.case)
            .ok_or_else(|| ComparisonRefusal::Unplanned {
                arm: report.arm,
                case: report.case.clone(),
                trial: report.trial,
            })?;
        if report.envelope.settlement.is_none() {
            let unsettled = Trial {
                report,
                case,
                order,
                accepted: false,
                attempts: count(report.produced.attempts().len())?,
                calls: count(
                    report
                        .statement
                        .requests
                        .iter()
                        .filter(|request| request.charge != Charge::Released)
                        .count(),
                )?,
                tokens: None,
                estimated: None,
                charged: report.statement.used(),
            };
            return raw(&self.manifest.pilot, &unsettled);
        }
        raw(&self.manifest.pilot, &self.measured(report, case, order)?)
    }

    pub fn compare(&self, reports: &[TrialReport]) -> Result<Comparison, ComparisonRefusal> {
        let mut pins: BTreeMap<&str, (usize, &CaseSpec, Corpus)> = BTreeMap::new();
        for (index, case) in self.manifest.cases.iter().enumerate() {
            let corpus = case.corpus.ok_or_else(|| ComparisonRefusal::Unpinned {
                case: case.name.clone(),
            })?;
            pins.insert(&case.name, (index, case, corpus));
        }
        let mut held = BTreeSet::new();
        let mut envelopes = BTreeSet::new();
        let mut trials = Vec::with_capacity(reports.len());
        for report in reports {
            let unplanned = || ComparisonRefusal::Unplanned {
                arm: report.arm,
                case: report.case.clone(),
                trial: report.trial,
            };
            let (order, case, pinned) = pins
                .get(report.case.as_str())
                .filter(|_| report.trial < self.manifest.trials_per_case)
                .copied()
                .ok_or_else(unplanned)?;
            if let Produced::Faulted(fault) = &report.produced {
                return Err(ComparisonRefusal::Faulted {
                    arm: report.arm,
                    case: report.case.clone(),
                    trial: report.trial,
                    fault: fault.clone(),
                });
            }
            if !held.insert((report.arm, order, report.trial)) {
                return Err(ComparisonRefusal::TrialTwice {
                    arm: report.arm,
                    case: report.case.clone(),
                    trial: report.trial,
                });
            }
            if !envelopes.insert(report.envelope.id) {
                return Err(ComparisonRefusal::EnvelopeTwice {
                    envelope: report.envelope.id,
                });
            }
            let selected = self
                .profile(report.arm, &case.capability)
                .ok_or_else(unplanned)?;
            if selected.revision() != report.profile {
                return Err(ComparisonRefusal::Profile {
                    arm: report.arm,
                    case: report.case.clone(),
                    trial: report.trial,
                    ran: report.profile,
                    selected: selected.revision(),
                });
            }
            let moved = report.corpus.differs(&pinned).or_else(|| {
                report
                    .produced
                    .attempts()
                    .iter()
                    .find_map(|evaluated| Corpus::bound(evaluated).differs(&pinned))
            });
            if let Some(field) = moved {
                return Err(ComparisonRefusal::Corpus {
                    case: report.case.clone(),
                    field,
                });
            }
            trials.push(self.measured(report, case, order)?);
        }
        let count = count(reports.len())?;
        if count != self.planned {
            return Err(ComparisonRefusal::Incomplete {
                held: count,
                planned: self.planned,
            });
        }
        trials.sort_by_key(|trial| (trial.report.arm, trial.order, trial.report.trial));
        self.compared(&trials, pins.values().copied().collect())
    }

    fn measured<'a>(
        &self,
        report: &'a TrialReport,
        case: &'a CaseSpec,
        order: usize,
    ) -> Result<Trial<'a>, ComparisonRefusal> {
        let envelope = &report.envelope;
        let settlement = envelope
            .settlement
            .as_ref()
            .ok_or(ComparisonRefusal::Unsettled {
                envelope: envelope.id,
            })?;
        let statement = &report.statement;
        if statement.envelope != envelope.id {
            return Err(ComparisonRefusal::Statement {
                envelope: envelope.id,
                reason: "names another envelope",
            });
        }
        if settlement.basis == Basis::Measured && settlement.charged != statement.used() {
            return Err(ComparisonRefusal::Statement {
                envelope: envelope.id,
                reason: "does not add up to the measured settlement",
            });
        }
        if let Some(cost) = &envelope.allowance.cost {
            if cost.revision != self.manifest.price_revision {
                return Err(ComparisonRefusal::PriceRevision {
                    envelope: envelope.id,
                    found: cost.revision.as_str().to_string(),
                    pinned: self.manifest.price_revision.as_str().to_string(),
                });
            }
        }
        let accepted = match (&report.produced, case.kind.expects()) {
            (Produced::Terminal(TerminalKind::Finished), _) => {
                return Err(ComparisonRefusal::UnevaluatedFinish {
                    arm: report.arm,
                    case: report.case.clone(),
                    trial: report.trial,
                })
            }
            (Produced::Terminal(kind), expected) => *kind == expected,
            (Produced::Developed(developed), TerminalKind::Finished) => {
                developed.accepted().is_some()
            }
            (
                Produced::Developed(_)
                | Produced::Abandoned { .. }
                | Produced::ModelFailed { .. }
                | Produced::Faulted(_),
                _,
            ) => false,
        };
        let measured = settlement.basis == Basis::Measured
            && statement.held == Spent::default()
            && statement
                .requests
                .iter()
                .all(|request| measured_charge(request.charge));
        let calls = statement
            .requests
            .iter()
            .filter(|request| request.charge != Charge::Released)
            .count();
        Ok(Trial {
            report,
            case,
            order,
            accepted,
            attempts: count(report.produced.attempts().len())?,
            calls: count(calls)?,
            tokens: measured.then_some(statement.charged.processed_tokens),
            estimated: (measured && envelope.allowance.cost.is_some())
                .then_some(statement.charged.cost_micros),
            charged: Spent {
                cost_micros: settlement.charged.cost_micros.max(
                    report
                        .reported_charges
                        .map_or(0, |reported| reported.micros),
                ),
                ..settlement.charged
            },
        })
    }

    fn compared(
        &self,
        trials: &[Trial<'_>],
        mut pins: Vec<(usize, &CaseSpec, Corpus)>,
    ) -> Result<Comparison, ComparisonRefusal> {
        pins.sort_by_key(|(order, _, _)| *order);
        let mut arms = Vec::with_capacity(Arm::ALL.len());
        let mut cells = Vec::new();
        for arm in Arm::ALL {
            let within: Vec<&Trial<'_>> = trials.iter().filter(|t| t.report.arm == arm).collect();
            arms.push(ArmSummary {
                arm,
                profile: self.arms[&arm].profile.clone(),
                profiles: self.provenance(arm),
                tally: tally(&within)?,
            });
            for (order, case, _) in &pins {
                let cell: Vec<&Trial<'_>> = within
                    .iter()
                    .copied()
                    .filter(|trial| trial.order == *order)
                    .collect();
                cells.push(CellSummary {
                    arm,
                    case: case.name.clone(),
                    tally: tally(&cell)?,
                });
            }
        }
        let charged = trials.iter().try_fold(Spent::default(), |total, trial| {
            total
                .checked_add(&trial.charged)
                .map_err(|_| ComparisonRefusal::Overflow("charged"))
        })?;
        let limits = self.manifest.budget;
        let within = charged.calls <= limits.max_calls
            && charged.processed_tokens <= limits.max_processed_tokens
            && match limits.max_cost_micros {
                Some(max) => charged.cost_micros <= max,
                None => true,
            };
        let summary = Summary {
            schema: COMPARISON_SCHEMA,
            pilot: self.manifest.pilot.clone(),
            manifest: self.digest,
            price_revision: self.manifest.price_revision.clone(),
            trials_per_case: self.manifest.trials_per_case,
            planned_trials: self.planned,
            held_trials: count(trials.len())?,
            omitted: self.manifest.omitted.clone(),
            corpus: pins
                .iter()
                .map(|(_, case, corpus)| PinnedCase {
                    name: case.name.clone(),
                    kind: case.kind,
                    capability: case.capability.clone(),
                    expects: case.kind.expects(),
                    corpus: *corpus,
                })
                .collect(),
            models: self.manifest.models.clone(),
            budget: BudgetUse {
                limits,
                charged,
                within,
            },
            arms,
            cells,
            maintenance_effort: "unmeasured",
            economy: Economy {
                claimed: false,
                unmeasured: UNMEASURED,
            },
            promotion: "none",
        };
        let reports = trials
            .iter()
            .map(|trial| raw(&self.manifest.pilot, trial))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Comparison { summary, reports })
    }

    fn provenance(&self, arm: Arm) -> BTreeMap<String, ArmProfile> {
        let minimal = &self.arms[&Arm::MinimalFinalGate].selected;
        self.arms[&arm]
            .selected
            .iter()
            .map(|(capability, selected)| {
                let profile = selected.profile();
                let changed = minimal
                    .get(capability)
                    .map(|baseline| changes(profile, baseline.profile()))
                    .unwrap_or_default();
                (
                    capability.clone(),
                    ArmProfile {
                        id: profile.id.0.clone(),
                        revision: selected.revision(),
                        model: profile.model.clone(),
                        reasoning: profile.reasoning.clone(),
                        context_policy: profile.context_policy.clone(),
                        feedback: profile.feedback,
                        guides: profile.guides.clone(),
                        sensors: profile.sensors.clone(),
                        tools: profile.tools.iter().map(|tool| tool.name()).collect(),
                        repairs: profile.repairs,
                        acceptance: profile.acceptance,
                        changed,
                    },
                )
            })
            .collect()
    }
}

fn fitted(
    arm: Arm,
    capability: &str,
    selected: &Selected,
    model: &ModelSpec,
) -> Result<(), PilotRefusal> {
    let profile = selected.profile();
    let reason = if profile.feedback != arm.feedback() {
        Some("selects another development feedback than its arm compares")
    } else if arm.guided() && profile.guides.is_empty() {
        Some("names no guide, and its arm is guided")
    } else if !arm.guided() && !profile.guides.is_empty() {
        Some("names guides, and its arm is the minimal one")
    } else {
        None
    };
    if let Some(reason) = reason {
        return Err(PilotRefusal::Role {
            arm,
            capability: capability.to_string(),
            profile: profile.id.clone(),
            reason,
        });
    }
    if profile.model != model.model || profile.reasoning != model.reasoning {
        return Err(PilotRefusal::Model {
            arm,
            capability: capability.to_string(),
            profile: profile.id.clone(),
        });
    }
    Ok(())
}

fn changes(profile: &AgentProfile, baseline: &AgentProfile) -> Vec<&'static str> {
    let AgentProfile {
        id: _,
        model,
        reasoning,
        guides,
        context_policy,
        feedback,
        tools,
        sensors,
        repairs,
        acceptance,
    } = profile;
    [
        ("model", *model != baseline.model),
        ("reasoning", *reasoning != baseline.reasoning),
        ("guides", *guides != baseline.guides),
        ("context_policy", *context_policy != baseline.context_policy),
        ("feedback", *feedback != baseline.feedback),
        ("tools", *tools != baseline.tools),
        ("sensors", *sensors != baseline.sensors),
        ("repairs", *repairs != baseline.repairs),
        ("acceptance", *acceptance != baseline.acceptance),
    ]
    .into_iter()
    .filter_map(|(field, moved)| moved.then_some(field))
    .collect()
}

fn measured_charge(charge: Charge) -> bool {
    match charge {
        Charge::Reported | Charge::Released => true,
        Charge::Open | Charge::Unreported | Charge::Retained => false,
    }
}

fn count(items: usize) -> Result<u64, ComparisonRefusal> {
    u64::try_from(items).map_err(|_| ComparisonRefusal::Overflow("count"))
}

#[derive(Clone, Debug)]
pub enum Produced {
    Developed(Developed),
    Abandoned {
        attempts: Vec<Evaluated>,
        error: DevelopmentError,
    },
    Terminal(TerminalKind),
    ModelFailed {
        attempts: Vec<Evaluated>,
        reason: String,
    },
    Faulted(Fault),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Fault {
    #[error("no request reached the provider: {reason}")]
    Unreached { reason: String },

    #[error("the provider failed a sent request: {reason}")]
    Provider { status: Option<u16>, reason: String },

    #[error("the provider answered 200 without running the model, saying: {reason}")]
    Intercepted { reason: String },

    #[error("the provider answered 200 with a response fiddle could not read: {reason}")]
    Unreadable { reason: String },

    #[error("the trial budget refused a request before it was sent: {reason}")]
    Budget { reason: String },

    #[error("the semantic review could not run: {reason}")]
    Review { reason: String },

    #[error("the trial was cancelled: {reason}")]
    Cancelled { reason: String },

    #[error("the trial failed on this host: {reason}")]
    Local { reason: String },
}

impl Produced {
    pub fn attempts(&self) -> &[Evaluated] {
        match self {
            Produced::Developed(developed) => &developed.attempts,
            Produced::Abandoned { attempts, .. } => attempts,
            Produced::ModelFailed { attempts, .. } => attempts,
            Produced::Terminal(_) | Produced::Faulted(_) => &[],
        }
    }
}

impl From<Result<Developed, Abandoned>> for Produced {
    fn from(developed: Result<Developed, Abandoned>) -> Produced {
        match developed {
            Ok(developed) => Produced::Developed(developed),
            Err(Abandoned { attempts, error }) => Produced::Abandoned { attempts, error },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OperatorBudget {
    pub max_calls: u64,
    pub max_processed_tokens: u64,
    pub max_cost_micros: u64,
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum LaunchRefusal {
    #[error(
        "{limit}: the operator approves {approved}, {side} the manifest total {declared}; a \
         pilot launches only on the total the operator approved"
    )]
    Approval {
        limit: Limit,
        approved: u64,
        declared: u64,
        side: &'static str,
    },

    #[error("the pilot budget expired at {expires_at_unix_ms} ms; the time is {now_unix_ms} ms")]
    Expired {
        expires_at_unix_ms: u64,
        now_unix_ms: u64,
    },

    #[error(
        "prices.cache_write_micros_per_million is unverified, so a money limit cannot bound a \
         request that writes the cache; supply the verified cache-write price before a paid \
         launch"
    )]
    CacheWriteUnpriced,

    #[error("the pilot prices are not a price profile: {0}")]
    Price(AccountingError),

    #[error("corpus pinned for {pinned} of {cases} cases; a paid pilot runs only on a fully pinned corpus")]
    Unpinned { pinned: usize, cases: usize },
}

#[derive(Debug)]
pub struct Launch {
    prices: PriceProfile,
    account: PilotAccount,
}

impl Launch {
    pub fn prices(&self) -> &PriceProfile {
        &self.prices
    }

    pub fn account(&self) -> &PilotAccount {
        &self.account
    }

    pub fn into_account(self) -> PilotAccount {
        self.account
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct TrialKey {
    pub arm: Arm,
    pub case: String,
    pub trial: u32,
}

impl TrialKey {
    pub fn new(arm: Arm, case: &str, trial: u32) -> TrialKey {
        TrialKey {
            arm,
            case: case.to_string(),
            trial,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Hold {
    trial: TrialKey,
    amount: Spent,
}

impl Hold {
    pub fn trial(&self) -> &TrialKey {
        &self.trial
    }

    pub fn amount(&self) -> Spent {
        self.amount
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum AdmissionRefusal {
    #[error("the pilot total admits no more: {0}")]
    Total(BudgetError),

    #[error(
        "trial {trial} of the {arm} arm on `{case}` would hold {wanted} micros, above its \
         {ceiling}-micro trial budget"
    )]
    TrialCeiling {
        arm: Arm,
        case: String,
        trial: u32,
        wanted: u64,
        ceiling: u64,
    },

    #[error("trial {trial} of the {arm} arm on `{case}` is not part of the pilot")]
    Unplanned { arm: Arm, case: String, trial: u32 },

    #[error(transparent)]
    Overflow(BudgetError),
}

#[derive(Clone, Debug)]
pub struct PilotAccount {
    limits: BudgetLimits,
    trial_ceiling: u64,
    trials_per_case: u32,
    cases: BTreeSet<String>,
    spent: Spent,
    held: Spent,
    trials: BTreeMap<TrialKey, Spent>,
}

impl PilotAccount {
    pub fn reserve(
        &mut self,
        trial: &TrialKey,
        request: Spent,
        now_unix_ms: u64,
    ) -> Result<Hold, AdmissionRefusal> {
        if !self.cases.contains(&trial.case) || trial.trial >= self.trials_per_case {
            return Err(AdmissionRefusal::Unplanned {
                arm: trial.arm,
                case: trial.case.clone(),
                trial: trial.trial,
            });
        }
        let committed = self
            .spent
            .checked_add(&self.held)
            .map_err(AdmissionRefusal::Overflow)?;
        self.limits
            .admit(&committed, &request, now_unix_ms)
            .map_err(AdmissionRefusal::Total)?;
        let wanted = self
            .trial(trial)
            .checked_add(&request)
            .map_err(AdmissionRefusal::Overflow)?;
        if wanted.cost_micros > self.trial_ceiling {
            return Err(AdmissionRefusal::TrialCeiling {
                arm: trial.arm,
                case: trial.case.clone(),
                trial: trial.trial,
                wanted: wanted.cost_micros,
                ceiling: self.trial_ceiling,
            });
        }
        self.held = self
            .held
            .checked_add(&request)
            .map_err(AdmissionRefusal::Overflow)?;
        self.trials.insert(trial.clone(), wanted);
        Ok(Hold {
            trial: trial.clone(),
            amount: request,
        })
    }

    pub fn settle(
        &mut self,
        hold: Hold,
        charged: Option<Spent>,
    ) -> Result<Option<Spent>, AdmissionRefusal> {
        let charged = charged.unwrap_or(hold.amount);
        self.held = less(&self.held, &hold.amount);
        let trial = less(&self.trial(&hold.trial), &hold.amount)
            .checked_add(&charged)
            .map_err(AdmissionRefusal::Overflow)?;
        self.spent = self
            .spent
            .checked_add(&charged)
            .map_err(AdmissionRefusal::Overflow)?;
        self.trials.insert(hold.trial, trial);
        Ok(overrun(&charged, &hold.amount))
    }

    pub fn spent(&self) -> Spent {
        self.spent
    }

    pub fn limits(&self) -> BudgetLimits {
        self.limits
    }

    pub fn held(&self) -> Spent {
        self.held
    }

    pub fn committed(&self) -> Spent {
        Spent {
            calls: self.spent.calls.saturating_add(self.held.calls),
            processed_tokens: self
                .spent
                .processed_tokens
                .saturating_add(self.held.processed_tokens),
            cost_micros: self.spent.cost_micros.saturating_add(self.held.cost_micros),
        }
    }

    pub fn trial(&self, trial: &TrialKey) -> Spent {
        self.trials.get(trial).copied().unwrap_or_default()
    }
}

fn less(from: &Spent, amount: &Spent) -> Spent {
    Spent {
        calls: from.calls.saturating_sub(amount.calls),
        processed_tokens: from
            .processed_tokens
            .saturating_sub(amount.processed_tokens),
        cost_micros: from.cost_micros.saturating_sub(amount.cost_micros),
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct ReportedCharges {
    pub micros: u64,
    pub reported: u64,
    pub requests: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SensorReadings {
    pub source: String,
    pub reads: u64,
    pub ms: u64,
}

#[derive(Clone, Debug)]
pub struct TrialReport {
    pub arm: Arm,
    pub case: String,
    pub trial: u32,
    pub profile: ProfileRevision,
    pub corpus: Corpus,
    pub produced: Produced,
    pub envelope: ReservationEntry,
    pub statement: Statement,
    pub reported_charge_micros: Option<u64>,
    pub elapsed_ms: Option<u64>,
    pub sensor_ms: Option<u64>,
    pub interventions: Option<u64>,
    pub review: Option<Spent>,
    pub sensors: Option<SensorReadings>,
    pub reported_charges: Option<ReportedCharges>,
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum ComparisonRefusal {
    #[error(
        "trial {trial} of the {arm} arm on `{case}` stopped on a fault outside its profile \
         ({fault}), so the pilot measured nothing about that profile there"
    )]
    Faulted {
        arm: Arm,
        case: String,
        trial: u32,
        fault: Fault,
    },

    #[error("the case `{case}` pins no corpus, so no trial of it can be compared")]
    Unpinned { case: String },

    #[error("trial {trial} of the {arm} arm on `{case}` is not part of the pilot")]
    Unplanned { arm: Arm, case: String, trial: u32 },

    #[error("trial {trial} of the {arm} arm on `{case}` is reported twice")]
    TrialTwice { arm: Arm, case: String, trial: u32 },

    #[error(
        "the reports hold {held} of {planned} planned trials; a partial pilot is not compared"
    )]
    Incomplete { held: u64, planned: u64 },

    #[error(
        "trial {trial} of the {arm} arm on `{case}` ran under profile revision {ran}, and the \
         pilot selects revision {selected}"
    )]
    Profile {
        arm: Arm,
        case: String,
        trial: u32,
        ran: ProfileRevision,
        selected: ProfileRevision,
    },

    #[error("a trial on `{case}` holds another {} digest than the pinned corpus", .field.as_str())]
    Corpus { case: String, field: CorpusField },

    #[error("the envelope {envelope} is not settled, so its trial has no settled charge")]
    Unsettled { envelope: Digest },

    #[error("the envelope {envelope} pays for two trials")]
    EnvelopeTwice { envelope: Digest },

    #[error("the request statement of the envelope {envelope} {reason}")]
    Statement {
        envelope: Digest,
        reason: &'static str,
    },

    #[error(
        "the envelope {envelope} prices requests at revision `{found}`, and the pilot pins \
         revision `{pinned}`"
    )]
    PriceRevision {
        envelope: Digest,
        found: String,
        pinned: String,
    },

    #[error(
        "trial {trial} of the {arm} arm on `{case}` reports a finished terminal and no \
         evaluated candidate"
    )]
    UnevaluatedFinish { arm: Arm, case: String, trial: u32 },

    #[error("the {0} total does not fit in 64 bits")]
    Overflow(&'static str),

    #[error("a trial report does not serialize: {0}")]
    Encode(String),
}

struct Trial<'a> {
    report: &'a TrialReport,
    case: &'a CaseSpec,
    order: usize,
    accepted: bool,
    attempts: u64,
    calls: u64,
    tokens: Option<u64>,
    estimated: Option<u64>,
    charged: Spent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Measure {
    Known { total: u64, of: u64 },
    Unknown { measured: u64, of: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unanswered {
    UnknownTotal,
    NoAcceptedOutcome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PerAccepted {
    Known {
        quotient: u64,
        remainder: u64,
        accepted: u64,
    },
    Refused {
        reason: Unanswered,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Interval {
    pub lower: u64,
    pub upper: u64,
    pub method: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Tally {
    pub trials: u64,
    pub accepted: u64,
    pub rejected: u64,
    pub attempts: u64,
    pub retries: u64,
    pub acceptance_per_mille: Interval,
    pub calls: u64,
    pub processed_tokens: Measure,
    pub estimated_cost_micros: Measure,
    pub estimated_per_accepted: PerAccepted,
    pub reported_charge_micros: Measure,
    pub reported_per_accepted: PerAccepted,
    pub elapsed_ms: Measure,
    pub sensor_ms: Measure,
    pub interventions: Measure,
}

fn tally(trials: &[&Trial<'_>]) -> Result<Tally, ComparisonRefusal> {
    let held = count(trials.len())?;
    let accepted = count(trials.iter().filter(|trial| trial.accepted).count())?;
    let attempts = sum("attempt", trials.iter().map(|trial| trial.attempts))?;
    let retries = sum(
        "retry",
        trials.iter().map(|trial| trial.attempts.saturating_sub(1)),
    )?;
    let calls = sum("call", trials.iter().map(|trial| trial.calls))?;
    let estimated = measure("estimated cost", trials.iter().map(|trial| trial.estimated))?;
    let reported = measure(
        "reported charge",
        trials
            .iter()
            .map(|trial| trial.report.reported_charge_micros),
    )?;
    Ok(Tally {
        trials: held,
        accepted,
        rejected: held.saturating_sub(accepted),
        attempts,
        retries,
        acceptance_per_mille: wilson(accepted, held),
        calls,
        processed_tokens: measure("processed token", trials.iter().map(|trial| trial.tokens))?,
        estimated_cost_micros: estimated,
        estimated_per_accepted: per_accepted(estimated, accepted),
        reported_charge_micros: reported,
        reported_per_accepted: per_accepted(reported, accepted),
        elapsed_ms: measure(
            "elapsed time",
            trials.iter().map(|trial| trial.report.elapsed_ms),
        )?,
        sensor_ms: measure(
            "sensor time",
            trials.iter().map(|trial| trial.report.sensor_ms),
        )?,
        interventions: measure(
            "intervention",
            trials.iter().map(|trial| trial.report.interventions),
        )?,
    })
}

fn sum(
    name: &'static str,
    mut values: impl Iterator<Item = u64>,
) -> Result<u64, ComparisonRefusal> {
    values.try_fold(0u64, |total, value| {
        total
            .checked_add(value)
            .ok_or(ComparisonRefusal::Overflow(name))
    })
}

fn measure(
    name: &'static str,
    values: impl Iterator<Item = Option<u64>>,
) -> Result<Measure, ComparisonRefusal> {
    let (mut total, mut measured, mut of) = (0u64, 0u64, 0u64);
    for value in values {
        of = of.checked_add(1).ok_or(ComparisonRefusal::Overflow(name))?;
        if let Some(value) = value {
            measured = measured
                .checked_add(1)
                .ok_or(ComparisonRefusal::Overflow(name))?;
            total = total
                .checked_add(value)
                .ok_or(ComparisonRefusal::Overflow(name))?;
        }
    }
    Ok(match measured == of {
        true => Measure::Known { total, of },
        false => Measure::Unknown { measured, of },
    })
}

fn per_accepted(total: Measure, accepted: u64) -> PerAccepted {
    match total {
        Measure::Unknown { .. } => PerAccepted::Refused {
            reason: Unanswered::UnknownTotal,
        },
        Measure::Known { total, .. } => {
            match (total.checked_div(accepted), total.checked_rem(accepted)) {
                (Some(quotient), Some(remainder)) => PerAccepted::Known {
                    quotient,
                    remainder,
                    accepted,
                },
                _ => PerAccepted::Refused {
                    reason: Unanswered::NoAcceptedOutcome,
                },
            }
        }
    }
}

fn wilson(accepted: u64, trials: u64) -> Interval {
    let method = "wilson_95";
    if trials == 0 {
        return Interval {
            lower: 0,
            upper: 1000,
            method,
        };
    }
    let n = trials as f64;
    let p = accepted as f64 / n;
    let z2 = WILSON_Z * WILSON_Z;
    let denominator = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denominator;
    let half = WILSON_Z * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt() / denominator;
    Interval {
        lower: (((center - half).max(0.0)) * 1000.0).floor() as u64,
        upper: ((((center + half).min(1.0)) * 1000.0).ceil() as u64).min(1000),
        method,
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PinnedCase {
    pub name: String,
    pub kind: CaseKind,
    pub capability: String,
    pub expects: TerminalKind,
    pub corpus: Corpus,
}

#[derive(Clone, Debug, Serialize)]
pub struct BudgetUse {
    pub limits: BudgetLimits,
    pub charged: Spent,
    pub within: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ArmProfile {
    pub id: String,
    pub revision: ProfileRevision,
    pub model: String,
    pub reasoning: String,
    pub context_policy: String,
    pub feedback: DevelopmentFeedback,
    pub guides: Vec<String>,
    pub sensors: Vec<String>,
    pub tools: Vec<&'static str>,
    pub repairs: u32,
    pub acceptance: DefinitionDigest,
    pub changed: Vec<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ArmSummary {
    pub arm: Arm,
    pub profile: String,
    pub profiles: BTreeMap<String, ArmProfile>,
    pub tally: Tally,
}

#[derive(Clone, Debug, Serialize)]
pub struct CellSummary {
    pub arm: Arm,
    pub case: String,
    pub tally: Tally,
}

#[derive(Clone, Debug, Serialize)]
pub struct Economy {
    pub claimed: bool,
    pub unmeasured: [&'static str; 2],
}

#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub schema: &'static str,
    pub pilot: String,
    pub manifest: Digest,
    pub price_revision: PriceRevision,
    pub trials_per_case: u32,
    pub planned_trials: u64,
    pub held_trials: u64,
    pub omitted: Vec<Omission>,
    pub corpus: Vec<PinnedCase>,
    pub models: Vec<ModelSpec>,
    pub budget: BudgetUse,
    pub arms: Vec<ArmSummary>,
    pub cells: Vec<CellSummary>,
    pub maintenance_effort: &'static str,
    pub economy: Economy,
    pub promotion: &'static str,
}

#[derive(Clone, Debug)]
pub struct Comparison {
    summary: Summary,
    reports: Vec<Vec<u8>>,
}

impl Comparison {
    pub fn summary(&self) -> &Summary {
        &self.summary
    }

    pub fn raw_reports(&self) -> &[Vec<u8>] {
        &self.reports
    }
}

#[derive(Serialize)]
struct RawTrial<'a> {
    schema: &'static str,
    pilot: &'a str,
    arm: Arm,
    case: &'a str,
    capability: &'a str,
    trial: u32,
    profile: ProfileRevision,
    corpus: Corpus,
    accepted: bool,
    outcome: RawOutcome<'a>,
    envelope: &'a ReservationEntry,
    statement: RawStatement,
    requests: Vec<RawRequest>,
    reported_charge_micros: Option<u64>,
    elapsed_ms: Option<u64>,
    sensor_ms: Option<u64>,
    interventions: Option<u64>,
    review: Option<Spent>,
    sensors: Option<&'a SensorReadings>,
    reported_charges: Option<ReportedCharges>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawOutcome<'a> {
    Developed {
        attempts: Vec<RawAttempt<'a>>,
    },
    Abandoned {
        attempts: Vec<RawAttempt<'a>>,
        error: &'static str,
    },
    Terminal {
        terminal: TerminalKind,
        attempts: Vec<RawAttempt<'a>>,
    },
    ModelFailed {
        attempts: Vec<RawAttempt<'a>>,
        reason: &'a str,
    },
    Faulted {
        fault: &'a Fault,
    },
}

#[derive(Serialize)]
struct RawAttempt<'a> {
    verdict: &'a Verdict,
    binding: &'a EvaluationBinding,
    base: &'a ObjectId,
    checks: &'a [CheckFact],
}

#[derive(Serialize)]
struct RawStatement {
    allowance: Spent,
    charged: Spent,
    held: Spent,
}

#[derive(Serialize)]
struct RawRequest {
    reserved: Spent,
    charged: Spent,
    charge: &'static str,
}

fn raw(pilot: &str, trial: &Trial<'_>) -> Result<Vec<u8>, ComparisonRefusal> {
    let report = trial.report;
    let attempts = || {
        report
            .produced
            .attempts()
            .iter()
            .map(|evaluated| RawAttempt {
                verdict: &evaluated.verdict,
                binding: &evaluated.binding,
                base: &evaluated.facts.base,
                checks: &evaluated.facts.checks,
            })
            .collect()
    };
    let outcome = match &report.produced {
        Produced::Developed(_) => RawOutcome::Developed {
            attempts: attempts(),
        },
        Produced::Abandoned { error, .. } => RawOutcome::Abandoned {
            attempts: attempts(),
            error: abandoned(error),
        },
        Produced::Terminal(terminal) => RawOutcome::Terminal {
            terminal: *terminal,
            attempts: attempts(),
        },
        Produced::ModelFailed { reason, .. } => RawOutcome::ModelFailed {
            attempts: attempts(),
            reason,
        },
        Produced::Faulted(fault) => RawOutcome::Faulted { fault },
    };
    let statement = &report.statement;
    serde_json::to_vec(&RawTrial {
        schema: TRIAL_SCHEMA,
        pilot,
        arm: report.arm,
        case: &report.case,
        capability: &trial.case.capability,
        trial: report.trial,
        profile: report.profile,
        corpus: report.corpus,
        accepted: trial.accepted,
        outcome,
        envelope: &report.envelope,
        statement: RawStatement {
            allowance: statement.allowance,
            charged: statement.charged,
            held: statement.held,
        },
        requests: statement
            .requests
            .iter()
            .map(|request| RawRequest {
                reserved: request.reserved,
                charged: request.charged,
                charge: charge_name(request.charge),
            })
            .collect(),
        reported_charge_micros: report.reported_charge_micros,
        elapsed_ms: report.elapsed_ms,
        sensor_ms: report.sensor_ms,
        interventions: report.interventions,
        review: report.review,
        sensors: report.sensors.as_ref(),
        reported_charges: report.reported_charges,
    })
    .map_err(|error| ComparisonRefusal::Encode(error.to_string()))
}

fn abandoned(error: &DevelopmentError) -> &'static str {
    match error {
        DevelopmentError::Profile(_) => "profile",
        DevelopmentError::Undebited(_) => "undebited",
        DevelopmentError::NoCandidate(_) => "no_candidate",
        DevelopmentError::Acceptance(_) => "acceptance",
    }
}

fn charge_name(charge: Charge) -> &'static str {
    match charge {
        Charge::Open => "open",
        Charge::Reported => "reported",
        Charge::Unreported => "unreported",
        Charge::Retained => "retained",
        Charge::Released => "released",
    }
}

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum PublishError {
    #[error("the record repository cannot be opened for artifact writes")]
    Repository,

    #[error("a comparison artifact holds {size} bytes; the limit is {limit} bytes")]
    Oversize { size: usize, limit: usize },

    #[error("git {operation} did not write the comparison artifacts")]
    Unwritable { operation: &'static str },

    #[error("the comparison does not serialize: {0}")]
    Encode(String),

    #[error("the comparison output has no legal node identity")]
    Identity,

    #[error("the record already holds this comparison output with other content")]
    Conflicting,

    #[error("the record write was not stored: {state}")]
    Update { state: &'static str },

    #[error("the stored record {revision} does not retain {}", .missing.join(", "))]
    NotRetained {
        revision: String,
        missing: Vec<String>,
    },
}

impl From<WriteError> for PublishError {
    fn from(error: WriteError) -> PublishError {
        match error {
            WriteError::Oversize { size, limit, .. } => PublishError::Oversize { size, limit },
            WriteError::Unwritable { operation, .. } => PublishError::Unwritable { operation },
            WriteError::NotABlob { .. } | WriteError::FileName(_) | WriteError::NotAFile { .. } => {
                PublishError::Unwritable {
                    operation: "hash-object",
                }
            }
        }
    }
}

fn update_state(error: &RecordUpdateError) -> &'static str {
    match error {
        RecordUpdateError::Denied { .. } => "denied",
        RecordUpdateError::AwaitingDecision { .. } => "awaiting_decision",
        RecordUpdateError::GrantDiverged { .. } => "grant_diverged",
        RecordUpdateError::Unauthorized { .. } => "unauthorized",
        RecordUpdateError::Record(_) => "record",
        RecordUpdateError::Store(_) => "store",
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Published {
    revision: String,
    comparison: ArtifactRef,
    reports: Vec<ArtifactRef>,
}

impl Published {
    pub fn revision(&self) -> &str {
        &self.revision
    }

    pub fn comparison(&self) -> &ArtifactRef {
        &self.comparison
    }

    pub fn reports(&self) -> &[ArtifactRef] {
        &self.reports
    }

    pub fn ledger_refs(&self) -> Result<RefList, LedgerRecordError> {
        RefList::new(vec![Ref::parse(&format!(
            "{ARTIFACT_REF_SYSTEM}:{}",
            self.comparison.object
        ))?])
    }
}

#[derive(Serialize)]
struct Document<'a> {
    #[serde(flatten)]
    summary: &'a Summary,
    reports: &'a [ArtifactRef],
}

pub async fn publish(
    authority: &RecordAuthority,
    scope: &RecordScope<'_>,
    repository: &Path,
    observed: Option<&RecordHead>,
    comparison: &Comparison,
) -> Result<Proceeded<Published>, PublishError> {
    let writer = ObjectWriter::new(repository).map_err(|_| PublishError::Repository)?;
    let reports = comparison
        .reports
        .iter()
        .map(|raw| writer.blob(ArtifactKind::Json, raw))
        .collect::<Result<Vec<_>, _>>()?;
    let document = serde_json::to_vec(&Document {
        summary: &comparison.summary,
        reports: &reports,
    })
    .map_err(|error| PublishError::Encode(error.to_string()))?;
    let artifact = writer.blob(ArtifactKind::Json, &document)?;
    let output = OutputBinding {
        key: node(&comparison.summary, &reports)?,
        producer: ProducerDigest(Digest::of_fields(PRODUCER, &[])),
        facts: vec![],
        artifacts: std::iter::once(artifact.clone())
            .chain(reports.iter().cloned())
            .collect(),
        evidence: vec![],
    };
    let empty = WorkRecord::empty(authority.work().clone());
    let base = observed.map_or(&empty, RecordHead::record);
    let offered = WorkRecord {
        outputs: vec![output.clone()],
        ..empty.clone()
    };
    let merged = merge_disjoint(base, &offered).map_err(|_| PublishError::Conflicting)?;
    let stored = authority
        .update(scope, observed.map(RecordHead::revision), &merged)
        .await
        .map_err(|error| PublishError::Update {
            state: update_state(&error),
        })?;
    let head = match stored {
        CompareResult::Stored(head) => head,
        CompareResult::Conflict { current } => return Ok(Proceeded::Conflict { current }),
    };
    let missing = authority
        .unretained(head.revision(), &output.artifacts, scope.cancel)
        .await
        .map_err(|_| PublishError::Update { state: "store" })?;
    if !missing.is_empty() {
        return Err(PublishError::NotRetained {
            revision: head.revision().to_string(),
            missing: missing
                .iter()
                .map(|artifact| format!("{} {}", artifact.kind.as_str(), artifact.object))
                .collect(),
        });
    }
    Ok(Proceeded::Ran(Published {
        revision: head.revision().to_string(),
        comparison: artifact,
        reports,
    }))
}

fn node(summary: &Summary, reports: &[ArtifactRef]) -> Result<NodeKey, PublishError> {
    let digests: Vec<&[u8]> = reports
        .iter()
        .map(|report| report.digest.0.as_slice())
        .collect();
    Ok(NodeKey {
        generation: GenerationId::of(&RequestKey(summary.manifest)),
        node: NodeId::parse(NODE).map_err(|_| PublishError::Identity)?,
        definition: DefinitionDigest(Digest::of_fields(
            DEFINITION,
            &[COMPARISON_SCHEMA.as_bytes(), TRIAL_SCHEMA.as_bytes()],
        )),
        input: Digest::of_fields(INPUT, &digests),
    })
}
