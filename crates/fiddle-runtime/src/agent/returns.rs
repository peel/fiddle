use super::{accounting, judged, reported, RepairReport, StructuredOutputError};
use crate::agent::transcript::{Record, Transcripts, RETURNED};
use crate::capability::{breached, DeclarationBreach};
use crate::gateway::Redaction;
use crate::workspace::Workspace;
use rig_agent::agent::hook::{
    AgentHook, HookContext, InvalidToolCallAction, InvalidToolCallContext, ModelTurnAction,
    ModelTurnFinished,
};
use rig_core::completion::message::AssistantContent;
use rig_core::OneOrMany;
use std::sync::{Arc, Mutex};

pub const RETURNS: usize = 2;

pub const ACCOUNTING: &str = "accounting";

pub const DECLARATION: &str = "declaration";

pub const DESCRIPTION: &str = "description";

pub const UNFINISHED: &str = "unfinished";

const MAKE_THE_DECLARED_CHANGE: &str = "Make the change you declared, then send one report \
                                         whose changed_files names every file you changed. If \
                                         a question stops you, name it in \
                                         stopped_by_this_question.";

fn declines_every_finding(report: &RepairReport) -> bool {
    !report.findings.is_empty() && report.findings.iter().all(|finding| !finding.attempted)
}

pub fn unfinished(report: &RepairReport, unmet: &[String]) -> Option<String> {
    (!unmet.is_empty()
        && report.changed_files.is_empty()
        && report.question().is_none()
        && !declines_every_finding(report))
    .then(|| {
        format!(
            "it changes nothing after declaring {} without changing it, names no stopping \
             question, and does not decline every finding",
            unmet.join(", ")
        )
    })
}

const DESCRIBE_THE_WORK: &str = "Send the same report again with a commit_message whose title is \
                                 an imperative phrase of at most 70 characters, whose previously \
                                 opens with Previously, and whose now opens with Now.";

pub fn description(report: &RepairReport) -> Option<String> {
    if report.changed_files.is_empty() {
        return None;
    }
    match &report.commit_message {
        None => Some("it names changed files and carries no commit_message".to_string()),
        Some(message) => message.fault(),
    }
}

pub const UNOFFERED: &str = "unoffered_tool";

const REFUSED: &str = "fiddle refused that report:";

const NO_SUCH_TOOL: &str = "fiddle refused that call:";

const ANSWER_AS_TEXT: &str = "Your answer is the text of your next message, and no tool carries \
                              it.";

pub fn unoffered_tool(tool: &str, offered: &[String]) -> String {
    format!(
        "the model called the tool {tool}, and this run offers {}",
        offered.join(", ")
    )
}

pub fn unoffered_tool_returned(tool: &str, offered: &[String]) -> String {
    format!(
        "{NO_SUCH_TOOL} this run offers no tool named {tool}. It offers {}. {ANSWER_AS_TEXT}",
        offered.join(", ")
    )
}

pub fn invented(tool: &str, offered: &[String], spent: &Spent) -> String {
    after_returns(unoffered_tool(tool, offered), spent)
}

const ACCOUNT_FOR_IT: &str = "Continue the work, then send one report that accounts for every \
                              advisory this task showed you.";

const DO_THE_WORK: &str = "Change every file you declared, then send one report whose \
                           changed_files names every file you changed.";

const DECLARE_THE_WORK: &str = "Send one report whose changed_files names every file you changed.";

pub fn returned_to_the_model(reason: &str) -> String {
    format!("{REFUSED} {reason}. {ACCOUNT_FOR_IT}")
}

pub fn declaration_returned(breach: &DeclarationBreach) -> String {
    let ask = match breach.unmet.is_empty() {
        true => DECLARE_THE_WORK,
        false => DO_THE_WORK,
    };
    format!("{REFUSED} {breach}. {ask}")
}

pub fn report_in(content: &OneOrMany<AssistantContent>) -> Option<RepairReport> {
    let text: String = content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    serde_json::from_str(text.trim()).ok()
}

fn calls_a_tool(content: &OneOrMany<AssistantContent>) -> bool {
    content
        .iter()
        .any(|block| matches!(block, AssistantContent::ToolCall(_)))
}

pub fn declaration(
    excused: &[String],
    report: &RepairReport,
    touched: &[&str],
) -> Option<DeclarationBreach> {
    let declared: Vec<String> = report
        .changed_files
        .iter()
        .cloned()
        .chain(excused.iter().cloned())
        .collect();
    breached(&declared, touched)
}

#[derive(Clone)]
pub enum Declarations {
    Unchecked,

    Held {
        workspace: Arc<Workspace>,
        excused: Arc<Vec<String>>,
    },
}

impl Declarations {
    pub fn held(workspace: &Arc<Workspace>, excused: &[String]) -> Self {
        Declarations::Held {
            workspace: Arc::clone(workspace),
            excused: Arc::new(excused.to_vec()),
        }
    }
}

pub struct Held<'a> {
    pub shown: &'a [&'a str],

    pub declarations: Declarations,

    pub described: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answer {
    Report,
    Verdict,
    Terminal,
}

pub type TerminalCheck = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub const UNREADABLE: &str = "unreadable_answer";

const NOT_AN_ANSWER: &str = "fiddle refused that answer:";

const ONE_VERDICT_OBJECT: &str = "Send one JSON object and nothing else, with `verdict` set to \
                                  `accepted`, or to `rejected` with at least one sentence in \
                                  `findings`.";

const ONE_TERMINAL_OBJECT: &str = "Send one JSON object and nothing else, with `terminal` set \
                                   to `finished`, `no_change`, `needs_input` or `rejected`, \
                                   and with `payload` set to the payload that terminal takes.";

const ONE_REPORT_OBJECT: &str = "Send one JSON object and nothing else, with `changed_files`, \
                                 `summary` and `claimed_complete`.";

pub fn unreadable(answer: Answer, refusal: &str) -> String {
    let ask = match answer {
        Answer::Verdict => ONE_VERDICT_OBJECT,
        Answer::Report => ONE_REPORT_OBJECT,
        Answer::Terminal => ONE_TERMINAL_OBJECT,
    };
    format!("{NOT_AN_ANSWER} {refusal}. {ask}")
}

pub fn after_returns(reason: String, spent: &Spent) -> String {
    let Some(last) = &spent.last else {
        return reason;
    };
    format!(
        "{reason}, after {} of its turns were returned; the last return failed the {} rule",
        spent.count, last.rule
    )
}

fn text_of(content: &OneOrMany<AssistantContent>) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

fn report_refusal(error: StructuredOutputError) -> String {
    match error {
        StructuredOutputError::DeserializationError(source) => {
            format!("the report did not match the schema: {source}")
        }
        StructuredOutputError::EmptyResponse => {
            "the model returned no final content at all".to_string()
        }
        other => other.to_string(),
    }
}

fn verdict_refusal(error: StructuredOutputError) -> String {
    match error {
        StructuredOutputError::DeserializationError(source) => {
            format!("the verdict did not match the schema: {source}")
        }
        StructuredOutputError::EmptyResponse => {
            "the model returned no final content at all".to_string()
        }
        other => other.to_string(),
    }
}

struct Refusal {
    rule: &'static str,
    reason: String,
    sentence: String,
    unmet: Vec<String>,
}

#[derive(Clone)]
pub struct LastReturn {
    pub rule: &'static str,

    pub reason: String,
}

#[derive(Clone, Default)]
pub struct Spent {
    pub count: usize,

    pub last: Option<LastReturn>,

    pub unmet: Vec<String>,
}

pub fn exhausted(max_turns: usize, spent: &Spent) -> String {
    let budget = format!("the turn budget of {max_turns} was exhausted");
    let Some(last) = &spent.last else {
        return budget;
    };
    format!(
        "{budget}, and {} of its turns were returns; the last report failed the {} rule: {}",
        spent.count, last.rule, last.reason
    )
}

#[derive(Clone)]
pub struct ReturnHook {
    answer: Answer,
    terminal: Option<TerminalCheck>,
    shown: Arc<Vec<String>>,
    declarations: Declarations,
    described: bool,
    bound: usize,
    spent: Arc<Mutex<Spent>>,
    transcripts: Option<Transcripts>,
    redaction: Redaction,
}

impl ReturnHook {
    pub fn holding(
        held: &Held<'_>,
        bound: usize,
        redaction: &Redaction,
        transcripts: Option<&Transcripts>,
    ) -> Self {
        ReturnHook {
            answer: Answer::Report,
            terminal: None,
            shown: Arc::new(held.shown.iter().map(|cve| cve.to_string()).collect()),
            declarations: held.declarations.clone(),
            described: held.described,
            bound,
            spent: Arc::new(Mutex::new(Spent::default())),
            transcripts: transcripts.cloned(),
            redaction: redaction.clone(),
        }
    }

    pub fn judging(bound: usize, redaction: &Redaction, transcripts: Option<&Transcripts>) -> Self {
        ReturnHook {
            answer: Answer::Verdict,
            terminal: None,
            shown: Arc::new(Vec::new()),
            declarations: Declarations::Unchecked,
            described: false,
            bound,
            spent: Arc::new(Mutex::new(Spent::default())),
            transcripts: transcripts.cloned(),
            redaction: redaction.clone(),
        }
    }

    pub fn concluding(
        check: TerminalCheck,
        bound: usize,
        redaction: &Redaction,
        transcripts: Option<&Transcripts>,
    ) -> Self {
        ReturnHook {
            answer: Answer::Terminal,
            terminal: Some(check),
            shown: Arc::new(Vec::new()),
            declarations: Declarations::Unchecked,
            described: false,
            bound,
            spent: Arc::new(Mutex::new(Spent::default())),
            transcripts: transcripts.cloned(),
            redaction: redaction.clone(),
        }
    }

    fn unreadable_failure(&self, content: &OneOrMany<AssistantContent>) -> Option<Refusal> {
        let text = text_of(content);
        let refusal = match self.answer {
            Answer::Verdict => verdict_refusal(judged(&text).err()?),
            Answer::Report => report_refusal(reported(&text).err()?),
            Answer::Terminal => (self.terminal.as_ref()?)(&text)?,
        };
        Some(Refusal {
            rule: UNREADABLE,
            sentence: unreadable(self.answer, &refusal),
            reason: refusal,
            unmet: Vec::new(),
        })
    }

    pub fn spent(&self) -> Spent {
        self.locked().clone()
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, Spent> {
        self.spent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(&self, turn: u64, returns: usize, rule: &str, reason: &str) {
        let Some(transcripts) = &self.transcripts else {
            return;
        };
        transcripts.append(
            &self.redaction,
            Record::of(RETURNED)
                .number("turn", turn)
                .number("returns", returns as u64)
                .number("bound", self.bound as u64)
                .text("rule", rule)
                .text("reason", reason),
        );
    }

    fn accounting_failure(&self, report: &RepairReport) -> Option<String> {
        if self.shown.is_empty() {
            return None;
        }
        let shown: Vec<&str> = self.shown.iter().map(String::as_str).collect();
        accounting(&shown, &report.findings)
    }

    fn declaration_failure(&self, report: &RepairReport) -> Option<DeclarationBreach> {
        let Declarations::Held { workspace, excused } = &self.declarations else {
            return None;
        };
        let changed = workspace.changed_files().ok()?;
        let touched: Vec<&str> = changed.iter().map(|path| path.as_str()).collect();
        declaration(excused, report, &touched)
    }

    fn failure(&self, content: &OneOrMany<AssistantContent>) -> Option<Refusal> {
        if let Some(unreadable) = self.unreadable_failure(content) {
            return Some(unreadable);
        }
        if self.answer != Answer::Report {
            return None;
        }
        let report = report_in(content)?;
        if let Some(reason) = self.accounting_failure(&report) {
            let sentence = returned_to_the_model(&reason);
            return Some(Refusal {
                rule: ACCOUNTING,
                reason,
                sentence,
                unmet: Vec::new(),
            });
        }
        if let Some(breach) = self.declaration_failure(&report) {
            return Some(Refusal {
                rule: DECLARATION,
                reason: breach.to_string(),
                sentence: declaration_returned(&breach),
                unmet: breach.unmet.clone(),
            });
        }
        let unmet = self.locked().unmet.clone();
        if let Some(reason) = unfinished(&report, &unmet) {
            let sentence = format!("{REFUSED} {reason}. {MAKE_THE_DECLARED_CHANGE}");
            return Some(Refusal {
                rule: UNFINISHED,
                reason,
                sentence,
                unmet,
            });
        }
        if !self.described {
            return None;
        }
        let reason = description(&report)?;
        let sentence = format!("{REFUSED} {reason}. {DESCRIBE_THE_WORK}");
        Some(Refusal {
            rule: DESCRIPTION,
            reason,
            sentence,
            unmet: Vec::new(),
        })
    }
}

impl AgentHook for ReturnHook {
    async fn on_model_turn_finished(
        &self,
        ctx: &HookContext,
        event: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        if calls_a_tool(event.content) {
            return ModelTurnAction::Continue;
        }
        let Some(failure) = self.failure(event.content) else {
            return ModelTurnAction::Continue;
        };
        let mut spent = self.locked();
        if spent.count >= self.bound {
            return ModelTurnAction::Continue;
        }
        spent.count += 1;
        spent.last = Some(LastReturn {
            rule: failure.rule,
            reason: failure.reason.clone(),
        });
        if !failure.unmet.is_empty() {
            spent.unmet = failure.unmet.clone();
        }
        self.record(
            ctx.turn() as u64,
            spent.count,
            failure.rule,
            &failure.reason,
        );
        ModelTurnAction::retry_with_feedback(failure.sentence)
    }

    async fn on_invalid_tool_call(
        &self,
        ctx: &HookContext,
        event: &InvalidToolCallContext,
    ) -> Option<InvalidToolCallAction> {
        let mut spent = self.locked();
        if spent.count >= self.bound {
            return None;
        }
        let reason = unoffered_tool(&event.tool_name, &event.available_tools);
        spent.count += 1;
        spent.last = Some(LastReturn {
            rule: UNOFFERED,
            reason: reason.clone(),
        });
        self.record(ctx.turn() as u64, spent.count, UNOFFERED, &reason);
        Some(InvalidToolCallAction::retry(unoffered_tool_returned(
            &event.tool_name,
            &event.available_tools,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::FindingDisposition;

    const SHOWN: &str = "CVE-2025-30204";

    fn text(body: &str) -> OneOrMany<AssistantContent> {
        OneOrMany::one(AssistantContent::text(body))
    }

    fn accounted_for(findings: &[&str], changed: &[&str]) -> RepairReport {
        RepairReport {
            changed_files: changed.iter().map(|path| path.to_string()).collect(),
            summary: "bumped the module".to_string(),
            claimed_complete: true,
            findings: findings
                .iter()
                .map(|cve| FindingDisposition {
                    cve: cve.to_string(),
                    attempted: true,
                    note: "bumped it".to_string(),
                })
                .collect(),
            quoted_from_a_comment: None,
            stopped_by_this_question: None,
            commit_message: None,
        }
    }

    fn report(findings: &[&str]) -> String {
        serde_json::to_string(&accounted_for(findings, &["go.mod"])).expect("a report serializes")
    }

    fn shown_only(shown: &[&str]) -> ReturnHook {
        ReturnHook::holding(
            &Held {
                shown,
                declarations: Declarations::Unchecked,
                described: false,
            },
            RETURNS,
            &Redaction::unknown(),
            None,
        )
    }

    #[test]
    fn the_sentence_the_model_receives_names_the_advisory_it_left_out() {
        let reason = accounting(&[SHOWN], &[]).expect("nothing was disposed of");
        let sentence = returned_to_the_model(&reason);

        assert!(
            sentence.contains(SHOWN),
            "a return the model cannot act on is a generic instruction: {sentence}"
        );
        assert!(
            sentence.contains("shown and not reported"),
            "the model gets fiddle's own accounting failure: {sentence}"
        );
        assert!(
            sentence.contains("send one report"),
            "the sentence has to say what to do next: {sentence}"
        );
    }

    #[test]
    fn the_plan_that_ended_run_32634427291_carries_an_accounting_failure() {
        let planning = serde_json::json!({
            "summary": "Let me first check if there are any direct usages",
            "changed_files": [],
            "claimed_complete": false,
            "findings": [],
        })
        .to_string();
        let hook = shown_only(&[SHOWN]);

        let failure = hook
            .failure(&text(&planning))
            .expect("the turn-3 content parses and accounts for nothing");
        assert_eq!(failure.rule, ACCOUNTING);
        assert!(
            failure.reason.contains(SHOWN),
            "the plan that ended the run must return the advisory it left out: {}",
            failure.reason
        );
    }

    #[test]
    fn a_turn_that_is_not_a_report_is_returned_and_a_report_that_accounts_is_not() {
        let hook = shown_only(&[SHOWN]);

        let prose = hook
            .failure(&text("I will look at go.mod next"))
            .expect("prose is not a report, and the model is told so rather than left to guess");
        assert_eq!(prose.rule, UNREADABLE);
        assert!(
            prose
                .reason
                .starts_with("the report did not match the schema:")
                && prose
                    .sentence
                    .contains("Send one JSON object and nothing else"),
            "the return quotes the refusal and asks for the shape: {} / {}",
            prose.reason,
            prose.sentence
        );
        assert!(
            hook.failure(&text(&report(&[SHOWN]))).is_none(),
            "a report that accounts for the advisory is an answer"
        );
        assert!(
            hook.failure(&text(&report(&[]))).is_some(),
            "a report that accounts for nothing is the failure this hook returns"
        );
    }

    #[test]
    fn a_run_shown_no_advisory_has_no_accounting_rule_to_fail() {
        let hook = shown_only(&[]);

        assert!(
            hook.shown.is_empty(),
            "the repair path shows no advisory, so it installs an empty hook"
        );
        assert!(
            hook.failure(&text(&report(&[]))).is_none(),
            "an empty shown set disposes of itself"
        );
    }

    #[test]
    fn a_turn_calling_a_tool_is_never_returned() {
        let call = OneOrMany::one(AssistantContent::tool_call(
            "c1",
            "read_file",
            serde_json::json!({"path": "go.mod"}),
        ));

        assert!(
            calls_a_tool(&call),
            "rig refuses to retry a tool-bearing turn, so this hook must not ask"
        );
        assert!(
            !calls_a_tool(&text(&report(&[]))),
            "a report arriving as text is the turn this hook returns"
        );
    }

    #[test]
    fn a_path_declared_and_not_changed_asks_the_model_for_the_work() {
        let report = accounted_for(&[SHOWN], &["go.mod"]);
        let breach = declaration(&[], &report, &[]).expect("go.mod was declared and not changed");
        let sentence = declaration_returned(&breach);

        assert!(
            sentence.contains("declared without changing: go.mod"),
            "the return carries the same reason the refusal renders: {sentence}"
        );
        assert!(
            sentence.contains(DO_THE_WORK),
            "the model reported work it did not do, so the return asks for the \
             work: {sentence}"
        );
    }

    #[test]
    fn a_path_changed_and_not_declared_asks_the_model_for_a_corrected_report() {
        let report = accounted_for(&[SHOWN], &["go.mod"]);
        let breach = declaration(&[], &report, &["go.mod", "main.go"])
            .expect("main.go was changed and not declared");
        let sentence = declaration_returned(&breach);

        assert!(
            sentence.contains("changed without declaring: main.go"),
            "the return names the file: {sentence}"
        );
        assert!(
            sentence.contains(DECLARE_THE_WORK) && !sentence.contains(DO_THE_WORK),
            "the model did work it did not report, so the return asks for a \
             corrected report and never for more work: {sentence}"
        );
    }

    #[test]
    fn a_report_wrong_in_both_directions_is_asked_for_the_work_it_declared() {
        let report = accounted_for(&[SHOWN], &["go.mod"]);
        let breach =
            declaration(&[], &report, &["main.go"]).expect("one path each way is a breach");
        let sentence = declaration_returned(&breach);

        assert!(
            sentence.contains("changed without declaring: main.go")
                && sentence.contains("declared without changing: go.mod"),
            "both halves reach the model: {sentence}"
        );
        assert!(
            sentence.contains(DO_THE_WORK),
            "the undone work is the larger of the two failures, and the ask for \
             it already asks for a corrected report: {sentence}"
        );
    }

    #[test]
    fn the_two_asks_are_different_sentences() {
        assert_ne!(
            DO_THE_WORK, DECLARE_THE_WORK,
            "a model told to report differently when it should write a file has \
             been told the wrong thing"
        );
    }

    #[test]
    fn a_path_the_run_changed_before_briefing_is_excused() {
        let report = accounted_for(&[SHOWN], &[]);
        let excused = vec!["go.mod".to_string()];

        assert!(
            declaration(&excused, &report, &["go.mod"]).is_none(),
            "the sweep bumped go.mod before the model was briefed, so an empty \
             declaration is the honest report"
        );
        let breach = declaration(&excused, &report, &["go.mod", "main.go"])
            .expect("the attempt's own edit is not excused");
        assert_eq!(breach.unannounced, vec!["main.go".to_string()]);
        assert!(breach.unmet.is_empty(), "{breach:?}");
    }

    #[test]
    fn a_run_whose_declarations_are_unchecked_returns_no_breach() {
        let hook = shown_only(&[SHOWN]);

        assert!(
            hook.declaration_failure(&accounted_for(&[SHOWN], &["go.mod"]))
                .is_none(),
            "the repair path has no post-run declaration check, so a return \
             there would invent a rule nothing enforces"
        );
    }

    fn spent(count: usize, rule: &'static str, reason: &str) -> Spent {
        Spent {
            count,
            last: Some(LastReturn {
                rule,
                reason: reason.to_string(),
            }),
            unmet: Vec::new(),
        }
    }

    #[test]
    fn a_budget_exhausted_after_no_return_names_the_budget_and_nothing_else() {
        assert_eq!(
            exhausted(4, &Spent::default()),
            "the turn budget of 4 was exhausted",
            "a run that returned nothing has no rule to name, and inventing one \
             sends the reader to a check that never ran"
        );
    }

    #[test]
    fn a_budget_a_return_spent_names_the_rule_the_count_and_the_budget() {
        let reason = exhausted(
            4,
            &spent(2, DECLARATION, "declared without changing: go.mod"),
        );

        assert!(
            reason.contains("turn budget of 4 was exhausted"),
            "the budget ended the attempt, and a reader who is not told looks \
             for a bug in the rule: {reason}"
        );
        assert!(
            reason.contains("declared without changing: go.mod"),
            "the rule is why the turns went, and the file is what an operator \
             acts on: {reason}"
        );
        assert!(
            reason.contains("2 of its turns were returns"),
            "the count is what says the returns spent the budget: {reason}"
        );
        assert!(
            reason.contains(DECLARATION),
            "the rule name says which check to read: {reason}"
        );
    }

    #[test]
    fn the_rule_the_sentence_names_is_the_rule_that_spent_the_last_turn() {
        let accounted = exhausted(
            4,
            &spent(1, ACCOUNTING, "shown and not reported: CVE-2025-30204"),
        );

        assert!(
            accounted.contains(ACCOUNTING) && !accounted.contains(DECLARATION),
            "one hook holds two rules, and a sentence naming the wrong one is \
             worse than a sentence naming neither: {accounted}"
        );
        assert!(
            accounted.contains("1 of its turns"),
            "the count is the hook's own, not the bound: {accounted}"
        );
    }

    #[test]
    fn a_report_failing_both_rules_is_returned_on_the_accounting_rule_first() {
        let hook = shown_only(&[SHOWN]);
        let failure = hook
            .failure(&text(&report(&[])))
            .expect("a report accounting for nothing is a failure");

        assert_eq!(
            failure.rule, ACCOUNTING,
            "the post-run check refuses on accounting before it reads the diff, \
             so the return has to agree with it"
        );
    }
}
