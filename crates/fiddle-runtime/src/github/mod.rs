pub mod answer;
pub mod checks;
pub mod cli;
pub mod comments;
pub mod editor;
pub mod factory;
pub mod mentions;
pub mod pulls;
pub mod ready;
pub mod references;
pub mod refs;

pub use crate::effect::RetryAdvice;
pub use answer::{
    already_answered, answering, unanswered, without_fiddle, AnswerPullRequest, Answered,
    AnsweredComment, Earlier,
};
pub use checks::{
    behind_base, check_request_target, checks_task, classify, failing_checks, failing_section,
    observe_checks, observe_genuine_failure, run_name, BlamedCheck, CheckState,
    EnsureCheckRequested, FailedCheck, GenuineFailure, Settlement, WorkflowRun,
};
pub use cli::{GhCli, GhError, GhResponse};
pub use comments::{
    read_conversation, read_line_comments, read_one_comment, read_reviews, Annotated, AuthorKind,
    HumanResponse, Reviewed, APPROVED, CHANGES_REQUESTED,
};
pub use mentions::{directing, mentioning, mentions, with_the_bots_they_cite};
pub use pulls::{
    find_labelled_pull_request, open_pull_request_on, pull_request_body_target,
    pull_request_target, read_pull_request, read_pull_request_body, EnsurePullRequest,
    EnsurePullRequestBody, PullRequest, PullRequestBody, PullRequestFacts, SharedPullRequest,
    SteerablePullRequest,
};
pub use ready::{pull_request_ready_target, EnsurePullRequestReady, ReadyPullRequest};
pub use refs::{branch_name, branch_target, BranchRef, EnsureBranchPublished};

pub(crate) fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}
