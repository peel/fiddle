use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::factory::{answered as marked, Addressed, Assessment, Committed, Forge, Unchanged};
use super::{behind_base, failing_checks, GhCli, PullRequestFacts};
use crate::agent::exchange::Recorder;
use crate::factory::artifact::ObjectId;
use crate::factory::runner::{Edit, Editor};
use crate::gateway::GatewayModel;
use crate::toil::factory::{answered, shown, unfenced, wrote};
use crate::workspace::Workspace;

pub(crate) const PROMPT: &str =
    "Change the pull request's branch so it does what the directions below \
     ask. When checks fail, fix what their failing steps name.";

pub(crate) const ANSWER: &str = "Answer with one JSON object and nothing else. When you changed files, \
     answer {\"terminal\":\"finished\",\"payload\":{\"summary\":\"...\",\"files\":[{\"path\":\"...\",\
     \"contents\":\"...\"}]}} and give the whole new contents of each file you change. When no \
     change to the branch's files does what the directions ask, answer \
     {\"terminal\":\"no_change\",\"payload\":{\"reason\":\"...\"}}.";

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct Said {
    pub id: String,
    pub body: String,
}

pub(crate) fn prompt(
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

pub(crate) fn committed_answer(
    forge: &Forge,
    head: &PullRequestFacts,
    directions: &[Said],
    summary: &str,
) -> Result<Value, String> {
    if summary.trim().is_empty() {
        return Err("the model changed files and said not what it changed".to_string());
    }
    let committed = Committed {
        branch: head.head_ref.clone(),
        head_sha: head.head_sha.clone(),
        base: head.base_ref.clone(),
    };
    let addressed = addressed(forge, head, directions, summary, Some(committed))?;
    encoded(Assessment::Finished(Box::new(addressed)))
}

pub(crate) fn unchanged_answer(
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Concluded {
    Finished { summary: String, files: Value },
    Unchanged { reason: String },
}

pub(crate) fn concluded(answer: &str) -> Result<Concluded, String> {
    let concluded: Value = serde_json::from_str(unfenced(answer))
        .map_err(|_| "the model answered no JSON terminal value".to_string())?;
    let payload = &concluded["payload"];
    let text = |field: &str| payload[field].as_str().unwrap_or_default().to_string();
    match concluded["terminal"].as_str() {
        Some("finished") => Ok(Concluded::Finished {
            summary: text("summary"),
            files: payload["files"].clone(),
        }),
        Some("no_change") => Ok(Concluded::Unchanged {
            reason: text("reason"),
        }),
        _ => Err("the model answered no terminal value this step knows".to_string()),
    }
}

pub(crate) fn settled(
    forge: &Forge,
    head: &PullRequestFacts,
    directions: &[Said],
    concluded: Concluded,
    workspace: &Workspace,
) -> Result<Value, String> {
    match concluded {
        Concluded::Finished { summary, files } => {
            wrote(workspace, &files)?;
            let changed = workspace
                .changed_files()
                .map_err(|_| "the changed files could not be counted".to_string())?;
            match changed.is_empty() {
                true => unchanged_answer(forge, head, directions, &summary),
                false => committed_answer(forge, head, directions, &summary),
            }
        }
        Concluded::Unchanged { reason } => unchanged_answer(forge, head, directions, &reason),
    }
}

pub(crate) fn head_commit(head: &PullRequestFacts) -> Result<ObjectId, String> {
    ObjectId::parse(&head.head_sha).map_err(|_| {
        format!(
            "the head of pull request #{} is not a commit name",
            head.number
        )
    })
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
        let extends = head_commit(&head)?;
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
        settled(
            &self.forge,
            &self.head,
            &self.directions,
            concluded(&answer)?,
            edit.workspace,
        )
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
        assert_eq!(
            unchanged_answer(&forge(), &head(), &directions(), " ").unwrap_err(),
            "the model changed nothing and said not why"
        );
    }

    #[test]
    fn a_terminal_this_step_does_not_know_or_no_json_is_refused() {
        assert_eq!(
            concluded("I fixed it").unwrap_err(),
            "the model answered no JSON terminal value"
        );
        assert_eq!(
            concluded(r#"{"terminal":"rejected","payload":{"reason":"no"}}"#).unwrap_err(),
            "the model answered no terminal value this step knows"
        );
        assert_eq!(
            concluded("```json\n{\"terminal\":\"finished\",\"payload\":{\"summary\":\"s\",\"files\":[]}}\n```")
                .unwrap(),
            Concluded::Finished {
                summary: "s".to_string(),
                files: serde_json::json!([]),
            }
        );
    }

    #[test]
    fn a_head_that_is_not_a_commit_name_is_refused() {
        let mut named = head();
        named.head_sha = "feature/rename".to_string();
        assert_eq!(
            head_commit(&named).unwrap_err(),
            "the head of pull request #7 is not a commit name"
        );
        assert_eq!(
            head_commit(&head()).unwrap().as_str(),
            "1111111111111111111111111111111111111111"
        );
    }

    fn workspace() -> (Workspace, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("fixture");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        for args in [
            &["init", "-q", "."][..],
            &["add", "-A"][..],
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "fixture",
            ][..],
        ] {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        }
        let workspace = Workspace::create(
            &repo,
            &dir.path().join("ws"),
            &fiddle_core::AttemptId("01JQZX0000000000000000000".to_string()),
            CancellationToken::new(),
        )
        .unwrap();
        (workspace, dir)
    }

    fn finished(summary: &str, contents: &str) -> Concluded {
        Concluded::Finished {
            summary: summary.to_string(),
            files: serde_json::json!([{"path": "src/lib.rs", "contents": contents}]),
        }
    }

    #[test]
    fn the_workspace_diff_decides_whether_an_answer_commits() {
        let (same, _kept) = workspace();
        let rewritten = settled(
            &forge(),
            &head(),
            &directions(),
            finished("rewrote it", "pub fn f() {}\n"),
            &same,
        )
        .unwrap();
        assert_eq!(rewritten["terminal"], "no_change", "{rewritten}");
        assert_eq!(rewritten["payload"]["summary"], "rewrote it");

        let (empty, _kept) = workspace();
        let listed_nothing = settled(
            &forge(),
            &head(),
            &directions(),
            Concluded::Finished {
                summary: "nothing to change".to_string(),
                files: serde_json::json!([]),
            },
            &empty,
        )
        .unwrap();
        assert_eq!(listed_nothing["terminal"], "no_change", "{listed_nothing}");

        let (changed, _kept) = workspace();
        let committed = settled(
            &forge(),
            &head(),
            &directions(),
            finished("renamed it", "pub fn g() {}\n"),
            &changed,
        )
        .unwrap();
        assert_eq!(committed["terminal"], "finished", "{committed}");
        assert_eq!(
            Committing::publication_of(&committed).unwrap().branch,
            "feature/rename"
        );

        let (silent, _kept) = workspace();
        assert_eq!(
            settled(
                &forge(),
                &head(),
                &directions(),
                finished(" ", "pub fn g() {}\n"),
                &silent,
            )
            .unwrap_err(),
            "the model changed files and said not what it changed"
        );
    }
}
