use std::path::Path;
use std::sync::Arc;

use fiddle_runtime::evaluate::{Check, Success};
use fiddle_runtime::factory::artifact::{ArtifactKind, ObjectReader, ResolvedArtifact};
use fiddle_runtime::factory::claim::ClaimPhase;
use fiddle_runtime::factory::completion::Completion;
use fiddle_runtime::factory::evaluation::{EvaluationBinding, SemanticReview, Validator, Verdict};
use fiddle_runtime::factory::record::RecordHead;
use fiddle_runtime::factory::registry::Registration;
use fiddle_runtime::factory::runner::{Ran, Stage};
use fiddle_runtime::factory::sources::{self, Facts};
use fiddle_runtime::github::factory::{
    self as github, CompletionRefused, Forge, PullRequestInput, PullRequestWork, Settled,
};
use tokio_util::sync::CancellationToken;

use super::clients::{ClientRefusal, Clients};
use super::FactoryError;

pub const CAPABILITY: &str = github::PULL_REQUEST;

const ORACLE_CHECK: &str = "fiddle/acceptance/pull_request.sh";

const ACCEPTANCE: &str = "the answer states what the authorized directions on the pull request ask";

pub fn registration(clients: &Arc<Clients>) -> Registration {
    let clients = Arc::clone(clients);
    Registration::new(move || connected(&clients))
}

fn connected(clients: &Arc<Clients>) -> Result<PullRequestWork, String> {
    let refused = |refusal: ClientRefusal| refusal.to_string();
    let forge = Forge {
        repo: clients.repository().map_err(refused)?.to_string(),
        handle: clients.handle().map_err(refused)?.to_string(),
        account: clients.account().map_err(refused)?.map(str::to_string),
        model: clients.model_name().map_err(refused)?.to_string(),
    };
    let held = Arc::clone(clients);
    Ok(PullRequestWork::new(
        forge,
        Arc::new(move || held.model().map_err(|refusal| refusal.to_string())),
    ))
}

pub fn validator() -> Validator {
    Validator {
        checks: vec![Check {
            program: "sh".to_string(),
            args: vec![ORACLE_CHECK.to_string()],
            success: Success::ExitZero,
        }],
        review: SemanticReview::Required {
            clauses: vec![ACCEPTANCE.to_string()],
        },
    }
}

fn numbered(input: &serde_json::Value) -> Result<PullRequestInput, FactoryError> {
    serde_json::from_value(input.clone()).map_err(|error| FactoryError::InputUnreadable {
        reason: error.to_string(),
    })
}

pub async fn sourced(
    capability: &str,
    clients: &Clients,
    input: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<Option<Facts>, FactoryError> {
    if capability != CAPABILITY {
        return Ok(None);
    }
    let input = numbered(input)?;
    let gh = clients.github().map_err(FactoryError::ClientUnresolved)?;
    let repo = clients
        .repository()
        .map_err(FactoryError::ClientUnresolved)?;
    let handle = clients.handle().map_err(FactoryError::ClientUnresolved)?;
    let source = github::conversation(&gh, repo, input.pull_request, handle);
    sources::observe(&[&source], cancel)
        .await
        .map(Some)
        .map_err(|refused| FactoryError::FactsUnavailable {
            reasons: vec![refused.to_string()],
        })
}

fn evaluated(
    reader: &ObjectReader,
    head: &RecordHead,
    ran: &Ran,
    candidate: &fiddle_runtime::factory::artifact::ArtifactRef,
) -> Option<(EvaluationBinding, Verdict)> {
    #[derive(serde::Deserialize)]
    struct Held {
        binding: EvaluationBinding,
        verdict: Verdict,
    }
    let node = &ran.evaluation.as_ref()?.node;
    head.record()
        .outputs
        .iter()
        .filter(|output| output.key.generation == ran.generation && &output.key.node == node)
        .filter(|output| output.artifacts.contains(candidate))
        .flat_map(|output| output.artifacts.iter())
        .filter(|artifact| artifact.kind == ArtifactKind::Evidence)
        .find_map(|artifact| match reader.resolve(artifact) {
            Ok(ResolvedArtifact::Evidence(bytes)) => serde_json::from_slice::<Held>(&bytes).ok(),
            _ => None,
        })
        .map(|held| (held.binding, held.verdict))
}

fn retained_committed(reader: &ObjectReader, head: &RecordHead, ran: &Ran, stage: &Stage) -> bool {
    head.record()
        .outputs
        .iter()
        .filter(|output| output.key.generation == ran.generation && output.key.node == stage.node)
        .flat_map(|output| output.artifacts.iter())
        .filter(|artifact| artifact.kind == ArtifactKind::Evidence)
        .any(|artifact| match reader.resolve(artifact) {
            Ok(ResolvedArtifact::Evidence(bytes)) => {
                serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|receipt| {
                    serde_json::to_value(ClaimPhase::Committed)
                        .is_ok_and(|committed| receipt["phase"] == committed)
                })
            }
            _ => false,
        })
}

fn published(reader: Option<&ObjectReader>, head: Option<&RecordHead>, ran: &Ran) -> bool {
    !ran.effects.is_empty()
        && ran
            .effects
            .iter()
            .all(|stage| match (&stage.claim, stage.reused) {
                (Some(claim), _) => claim.phase == ClaimPhase::Committed,
                (None, true) => reader
                    .zip(head)
                    .is_some_and(|(reader, head)| retained_committed(reader, head, ran, stage)),
                (None, false) => false,
            })
}

pub struct Assessing<'a> {
    pub clients: &'a Clients,
    pub required: &'a [String],
    pub repository: &'a Path,
    pub head: Option<&'a RecordHead>,
    pub ran: &'a Ran,
    pub input: &'a serde_json::Value,
}

pub async fn completion(
    assessing: &Assessing<'_>,
    cancel: &CancellationToken,
) -> Result<Option<Completion>, FactoryError> {
    let ran = assessing.ran;
    if ran.suspended.is_some() || ran.evaluation.is_none() {
        return Ok(None);
    }
    let Some(candidate) = ran.outputs.last().and_then(|output| {
        output
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == ArtifactKind::Candidate)
    }) else {
        return Ok(None);
    };
    let input = numbered(assessing.input)?;
    let reader = ObjectReader::new(assessing.repository).ok();
    let evaluation = reader
        .as_ref()
        .zip(assessing.head)
        .and_then(|(reader, head)| evaluated(reader, head, ran, candidate));
    let published = published(reader.as_ref(), assessing.head, ran);
    let gh = assessing
        .clients
        .github()
        .map_err(FactoryError::ClientUnresolved)?;
    let repo = assessing
        .clients
        .repository()
        .map_err(FactoryError::ClientUnresolved)?;
    github::completion(
        &gh,
        repo,
        input.pull_request,
        assessing.required,
        &Settled {
            candidate,
            evaluation: evaluation
                .as_ref()
                .map(|(binding, verdict)| (binding, verdict)),
            published,
        },
        cancel,
    )
    .await
    .map(Some)
    .map_err(|refused| match refused {
        CompletionRefused::Declaration(_) => FactoryError::Unready {
            reasons: vec![refused.to_string()],
        },
        CompletionRefused::Unread { .. } => FactoryError::FactsUnavailable {
            reasons: vec![refused.to_string()],
        },
    })
}
