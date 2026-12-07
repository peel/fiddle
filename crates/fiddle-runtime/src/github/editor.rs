use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::factory::{answered as marked, Addressed, Assessment, Committed, Forge, Unchanged};
use super::{behind_base, failing_checks, GhCli, PullRequestFacts};
use crate::agent::exchange::Recorder;
use crate::factory::artifact::ObjectId;
use crate::factory::runner::{Edit, Editor};
use crate::gateway::GatewayModel;
use crate::toil::factory::{answered, shown, unfenced, wrote};

pub const PROMPT: &str = "Change the pull request's branch so it does what the directions below \
     ask. When checks fail, fix what their failing steps name.";

pub const ANSWER: &str = "Answer with one JSON object and nothing else. When you changed files, \
     answer {\"terminal\":\"finished\",\"payload\":{\"summary\":\"...\",\"files\":[{\"path\":\"...\",\
     \"contents\":\"...\"}]}} and give the whole new contents of each file you change. When no \
     change to the branch's files does what the directions ask, answer \
     {\"terminal\":\"no_change\",\"payload\":{\"reason\":\"...\"}}.";

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct Said {
    pub id: String,
    pub body: String,
}

pub fn prompt(
    repo: &str,
    number: u64,
    directions: &[Said],
    checks: &str,
    repository: &str,
) -> String {
    let said: Vec<&str> = directions.iter().map(|said| said.body.as_str()).collect();
    format!(
        "{PROMPT}\n\nPull request {repo}#{number}. Directions:\n{}\n\n{checks}\n\nRepository:\n\
         {repository}\n{ANSWER}",
        said.join("\n---\n")
    )
}

fn addressed(
    forge: &Forge,
    head: &PullRequestFacts,
    directions: &[Said],
    summary: &str,
    committed: Option<Committed>,
) -> Result<Addressed, String> {
    let ids: Vec<String> = directions.iter().map(|said| said.id.clone()).collect();
    let marked = marked(&ids)?;
    Ok(Addressed {
        repo: forge.repo.clone(),
        pull_request: head.number,
        handle: forge.handle.clone(),
        account: forge.account.clone(),
        directions: ids,
        reviews: marked.reviews.into_iter().collect(),
        comments: marked.comments.into_iter().collect(),
        summary: summary.to_string(),
        committed,
    })
}

fn encoded(assessment: Assessment) -> Result<Value, String> {
    serde_json::to_value(assessment).map_err(|_| "the assessment does not encode".to_string())
}

pub fn committed_answer(
    forge: &Forge,
    head: &PullRequestFacts,
    directions: &[Said],
    summary: &str,
) -> Result<Value, String> {
    let committed = Committed {
        branch: head.head_ref.clone(),
        head_sha: head.head_sha.clone(),
        base: head.base_ref.clone(),
    };
    let addressed = addressed(forge, head, directions, summary, Some(committed))?;
    encoded(Assessment::Finished(Box::new(addressed)))
}

pub fn unchanged_answer(
    forge: &Forge,
    head: &PullRequestFacts,
    directions: &[Said],
    reason: &str,
) -> Result<Value, String> {
    if reason.trim().is_empty() {
        return Err("the model changed nothing and said not why".to_string());
    }
    let addressed = addressed(forge, head, directions, reason, None)?;
    encoded(Assessment::NoChange(Unchanged::Explained(Box::new(
        addressed,
    ))))
}

pub struct PullRequestEditor {
    model: GatewayModel,
    gh: GhCli,
    forge: Forge,
    head: PullRequestFacts,
    extends: ObjectId,
    directions: Vec<Said>,
    cancel: CancellationToken,
    recorder: Recorder,
}

impl PullRequestEditor {
    pub fn new(
        model: GatewayModel,
        gh: GhCli,
        forge: Forge,
        head: PullRequestFacts,
        directions: Vec<Said>,
        cancel: CancellationToken,
    ) -> Result<PullRequestEditor, String> {
        let extends = ObjectId::parse(&head.head_sha).map_err(|_| {
            format!(
                "the head of pull request #{} is not a commit name",
                head.number
            )
        })?;
        Ok(PullRequestEditor {
            model,
            gh,
            forge,
            head,
            extends,
            directions,
            cancel,
            recorder: Recorder::off(),
        })
    }

    pub fn recorded(mut self, recorder: Recorder) -> PullRequestEditor {
        self.recorder = recorder;
        self
    }
}

#[async_trait::async_trait]
impl Editor for PullRequestEditor {
    fn debits_account(&self) -> bool {
        true
    }

    fn extends(&self) -> Option<&ObjectId> {
        Some(&self.extends)
    }

    async fn edit(&self, edit: &Edit<'_>) -> Result<Value, String> {
        let account = edit.account.ok_or_else(|| {
            "the pull-request editor runs only under an attempt envelope, so it sent no request"
                .to_string()
        })?;
        let repo = &self.forge.repo;
        let head = &self.head.head_sha;
        let base = &self.head.base_ref;
        let failed = failing_checks(&self.gh, repo, head, &self.cancel)
            .await
            .map_err(|_| {
                "the check runs of the pull request's head could not be read".to_string()
            })?;
        let behind = behind_base(&self.gh, repo, base, head, &self.cancel)
            .await
            .ok();
        let checks = crate::github::checks::checks_task(head, &failed, base, behind);
        let told = prompt(
            repo,
            self.head.number,
            &self.directions,
            &checks,
            &shown(edit.workspace)?,
        );
        let answer = answered(&self.model, &self.recorder, account, told).await?;
        let concluded: Value = serde_json::from_str(unfenced(&answer))
            .map_err(|_| "the model answered no JSON terminal value".to_string())?;
        let payload = &concluded["payload"];
        let (forge, head, directions) = (&self.forge, &self.head, &self.directions);
        match concluded["terminal"].as_str() {
            Some("finished") => {
                let files = wrote(edit.workspace, &payload["files"])?;
                let summary = payload["summary"].as_str().unwrap_or_default();
                match files.is_empty() {
                    true => unchanged_answer(forge, head, directions, summary),
                    false => committed_answer(forge, head, directions, summary),
                }
            }
            Some("no_change") => unchanged_answer(
                forge,
                head,
                directions,
                payload["reason"].as_str().unwrap_or_default(),
            ),
            _ => Err("the model answered no terminal value this step knows".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::factory::Committing;
    use crate::github::FailedCheck;

    fn forge() -> Forge {
        Forge {
            repo: "acme/icecube".to_string(),
            handle: "fiddle-ai".to_string(),
            account: None,
            model: "a-model".to_string(),
        }
    }

    fn head() -> PullRequestFacts {
        PullRequestFacts {
            number: 7,
            title: "Rename the helper".to_string(),
            body: String::new(),
            open: true,
            merged: false,
            head_ref: "feature/rename".to_string(),
            head_sha: "1111111111111111111111111111111111111111".to_string(),
            head_repo: Some("acme/icecube".to_string()),
            base_ref: "main".to_string(),
        }
    }

    fn directions() -> Vec<Said> {
        vec![Said {
            id: "github.conversation:comment/4401/abc".to_string(),
            body: "@fiddle-ai fix the build".to_string(),
        }]
    }

    #[test]
    fn the_prompt_quotes_the_directions_and_the_failing_step() {
        let failed = [FailedCheck {
            name: "build".to_string(),
            app: "github-actions".to_string(),
            summary: None,
            log: Some(
                "##[group]Run cargo build\nerror[E0425]: cannot find value `len`\n##[error]Process completed with exit code 101."
                    .to_string(),
            ),
        }];
        let checks = crate::github::checks::checks_task("abc123", &failed, "main", Some(0));
        let told = prompt(
            "acme/icecube",
            7,
            &directions(),
            &checks,
            "=== src/lib.rs ===\n",
        );
        assert!(told.contains("@fiddle-ai fix the build"), "{told}");
        assert!(told.contains("cannot find value `len`"), "{told}");
        assert!(told.contains("=== src/lib.rs ==="), "{told}");
        assert!(told.contains(ANSWER), "{told}");
    }

    #[test]
    fn a_finished_answer_commits_onto_the_head_branch() {
        let value = committed_answer(&forge(), &head(), &directions(), "renamed it").unwrap();
        let publication = Committing::publication_of(&value).unwrap();
        assert_eq!(publication.branch, "feature/rename");
        assert_eq!(
            publication.extends.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(value["payload"]["comments"], serde_json::json!([4401]));
        let unchanged = unchanged_answer(
            &forge(),
            &head(),
            &directions(),
            "the failing step is a network timeout",
        )
        .unwrap();
        assert_eq!(unchanged["terminal"], "no_change");
        assert_eq!(
            unchanged["payload"]["summary"],
            "the failing step is a network timeout"
        );
        assert!(
            Committing::publication_of(&unchanged).is_err(),
            "an unchanged answer pushes nothing"
        );
        assert!(unchanged_answer(&forge(), &head(), &directions(), " ").is_err());
    }
}
