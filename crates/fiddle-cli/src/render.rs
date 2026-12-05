use crate::config::{Config, WrittenOrNamed};
use crate::exit::Exit;
use crate::factory::{
    minimum, BudgetView, ContextView, Fact, Factory, Inspection, Observed, OutputView,
    ProducerView, RaiseReport, RecordView, RunReport, SchedulingView, BUDGET_EXHAUSTED,
    CONTEXT_ESTIMATOR, EXECUTION,
};
use fiddle_core::{
    CapabilityAssessment, CapabilityExecution, InvocationRef, NextAction, Observation,
    ProgressEntry, ReportBundle, WorkItemState, WorkState, WorkStateView, CONFIG_CHECK_SCHEMA,
    INSPECT_SCHEMA, RUN_SCHEMA,
};
use fiddle_runtime::agent::transcript;
use fiddle_runtime::factory::completion::Completion;
use fiddle_runtime::factory::context::{ContextMeasure, TokenEstimator};
use fiddle_runtime::factory::plan::{Arm, Construct, MAX_BOUND, MAX_PLAN_NODES};
use fiddle_runtime::factory::record::{SlotEntry, SlotRecord};
use fiddle_runtime::factory::runner::FanOutView;
use fiddle_runtime::factory::scheduler::Pools;
use fiddle_runtime::factory::validate::EdgeKind;
use fiddle_runtime::ledger::{ActivationReport, ExportReport, FactoryIdentity};
use fiddle_runtime::toil::{Quoted, Refusal, Source};
use fiddle_runtime::{EvidenceError, Transcripts};
use std::path::Path;

#[derive(serde::Serialize)]
struct Payload {
    schema: &'static str,
    #[serde(flatten)]
    body: serde_json::Value,
}

fn payload(schema: &'static str, body: serde_json::Value) -> String {
    serde_json::to_string(&Payload { schema, body })
        .expect("a payload of an object body is always serializable")
}

const ATTEMPT_BOUND_DECISION: &str = "037-the-attempt-bound-is-per-pull-request";

const ATTEMPT_BOUND_STATUS: &str = "enforced-per-pull-request";

const ATTEMPT_BOUND_COUNTED_IN: &str = "pull-request-body";

const OBSERVED_NOT_ENFORCED: &str = "observed-not-enforced";

const REQUIRED_CHECKS_DECISION: &str = "017-required-checks-are-observed-not-enforced";

const AUTHORIZED_MATCHED_ON: &str = "numeric_user_id";

const JIRA_AUTHORIZED_MATCHED_ON: &str = "jira_account_id";

const DECISION_STATUS: &str = "enforced-by-propose-change";

const DECISION_STATUS_PHRASE: &str =
    "enforced by propose-change: a reply from anybody else decides nothing";

const JIRA_DECISION_STATUS: &str = "enforced-by-propose-change-and-by-the-toil-gate";

const JIRA_DECISION_STATUS_PHRASE: &str =
    "enforced by propose-change and by the toil gate: a reply from anybody else decides \
     nothing, and a comment from anybody else is not context the ambiguity review reads";

pub fn config_check_json(config: &Config, identity: Option<&FactoryIdentity>) -> String {
    let toil = crate::config::toil_bounds(config);
    let mut body = serde_json::json!({
        "status": "valid",
        "project": { "name": config.project.name },
        "stub": { "root": config.stub.root },
        "report": { "dir": config.report.dir },
    });
    if let Some(agent) = &config.agent {
        body["agent"] = serde_json::json!({
            "model": agent.model,
            "base_url": written_or_named_json(&agent.base_url),
            "api_key": { "env": agent.api_key.env },
            "max_turns": agent.max_turns,
            "protocol": {
                "configured": agent.protocol.name(),
                "prompt_caching": agent.protocol.caches(),
            },
            "thinking": agent.thinking.name(),
            "max_tokens": agent.max_tokens,
            "max_tokens_total": agent.max_tokens_total,
            "max_changed_files": agent.max_changed_files,
            "deadline": agent.deadline.to_string(),
            "tool_timeout": agent.tool_timeout.to_string(),
            "max_capability_attempts": {
                "configured": agent.max_capability_attempts,
                "status": ATTEMPT_BOUND_STATUS,
                "counted_in": ATTEMPT_BOUND_COUNTED_IN,
                "decision": ATTEMPT_BOUND_DECISION,
            },
        });
    }
    if let Some(workspace) = &config.workspace {
        body["workspace"] = serde_json::json!({
            "root": workspace.root,
            "fixture": workspace.fixture,
            "check": workspace.check.as_ref().map(|check| serde_json::json!({
                "program": check.program,
                "args": check.args,
            })),
            "checks": workspace.checks.iter().map(|check| serde_json::json!({
                "program": check.program,
                "args": check.args,
                "success": success(check.success),
            })).collect::<Vec<_>>(),
            "commands": workspace.commands.iter().map(|command| serde_json::json!({
                "program": command.program,
                "args": command.args,
                "extend": extend(command.extend),
            })).collect::<Vec<_>>(),
            "isolation": isolation(workspace.isolation),
            "command_timeout": workspace.command_timeout.to_string(),
            "cleanup": cleanup(workspace.cleanup),
        });
    }
    if let Some(github) = &config.github {
        body["github"] = serde_json::json!({
            "repo": github.repo.to_string(),
            "base": github.base,
            "token": { "env": github.token.env },
            "cli": { "program": github.cli.program, "args": github.cli.args },
            "git": github.git,
            "work": github.work,
            "workflow": github.workflow,
            "required_checks": {
                "configured": github.required_checks,
                "enforced": Vec::<String>::new(),
                "status": OBSERVED_NOT_ENFORCED,
                "decision": REQUIRED_CHECKS_DECISION,
            },
            "config_dir": github.config_dir,
            "timeout": github.timeout.to_string(),
            "read_retry": {
                "attempts": github.read_retry.attempts,
                "initial": github.read_retry.initial.to_string(),
                "max": github.read_retry.max.to_string(),
            },
            "policy": github.policy.rows()
                .map(|(name, gate)| (name.to_string(), serde_json::Value::from(rule(gate))))
                .collect::<serde_json::Map<String, serde_json::Value>>(),
            "decision": github.decision.as_ref().map(|decision| serde_json::json!({
                "authorized": decision.authorized,
                "matched_on": AUTHORIZED_MATCHED_ON,
                "status": DECISION_STATUS,
            })),
        });
    }
    if let Some(jira) = &config.jira {
        body["jira"] = serde_json::json!({
            "site": jira.site,
            "project": jira.project,
            "user": { "env": jira.user.env },
            "token": { "env": jira.token.env },
            "timeout": jira.timeout.to_string(),
            "base_url": jira.base_url,
            "workflow": {
                "ready": jira.workflow.ready,
                "in_progress": jira.workflow.in_progress,
                "in_review": jira.workflow.in_review,
                "blocked": jira.workflow.blocked,
                "done": jira.workflow.done,
            },
            "labels": { "toil_trigger": toil.eligibility.trigger_label },
            "decision": jira.decision.as_ref().map(|decision| serde_json::json!({
                "authorized": decision.authorized,
                "matched_on": JIRA_AUTHORIZED_MATCHED_ON,
                "status": JIRA_DECISION_STATUS,
            })),
            "filing": jira.filing.as_ref().map(|filing| filing.resolved()).map(|filing| serde_json::json!({
                "project": filing.project_key,
                "issue_type": filing.issue_type,
                "ledger_issue": filing.ledger_issue,
            })),
        });
    }
    if let Some(scanner) = &config.scanner {
        body["scanner"] = serde_json::json!({
            "cli": { "program": scanner.cli.program, "args": scanner.cli.args },
            "timeout": scanner.timeout.to_string(),
        });
    }
    if reports_toil(config) {
        body["orchestration"] = serde_json::json!({
            "toil": {
                "max_files_changed": toil.scope.max_files_changed,
                "max_diff_lines": toil.scope.max_diff_lines,
            },
        });
    }
    if let Some(cve) = config
        .orchestration
        .as_ref()
        .and_then(|orchestration| orchestration.cve.as_ref())
    {
        body["orchestration"]["cve"] = serde_json::json!({
            "image": cve.image,
            "severities": cve.severities.grades().collect::<Vec<_>>(),
            "max_findings": cve.max_findings,
        });
    }
    if let Some(ledger) = &config.ledger {
        body["ledger"] = serde_json::json!({
            "endpoint": written_or_named_json(&ledger.endpoint),
            "token": { "env": ledger.token.env },
            "actor": ledger.actor,
            "harness": ledger.harness,
            "queue": ledger.queue,
            "trigger": ledger.trigger,
            "spool": ledger.spool,
            "timeout": ledger.timeout.to_string(),
            "policy": rule(config.ledger_rule()),
            "outcomes": ledger.outcomes.iter().map(|(class, mapped)| ((*class).to_string(), serde_json::json!({
                "outcome": mapped.outcome,
                "leaves": mapped.leaves,
                "enters": mapped.enters,
            }))).collect::<serde_json::Map<String, serde_json::Value>>(),
            "identity": identity.map(|identity| serde_json::json!({
                "kind": "factory",
                "factory": identity.factory().as_str(),
            })),
        });
    }
    if let Some(factory) = &config.factory {
        body["factory"] = serde_json::json!({
            "mode": "observed",
            "record_prefix": factory.record_prefix,
            "lease": factory.lease.to_string(),
            "isolation_profile": factory.isolation_profile.as_str(),
            "agent_profile": factory.agent_profile.as_str(),
            "budget": budget_json(factory),
            "resources": resources_json(factory),
            "context": context_json(factory),
            "execution": EXECUTION,
        });
    }
    payload(CONFIG_CHECK_SCHEMA, body)
}

fn budget_json(factory: &Factory) -> serde_json::Value {
    let mut budget = serde_json::json!({
        "max_calls": factory.budget.max_calls,
        "max_processed_tokens": factory.budget.max_processed_tokens,
        "deadline": factory.budget.deadline.to_string(),
        "verification_calls": factory.budget.verification_calls,
    });
    for (key, value) in [
        ("max_cost_micros", factory.budget.max_cost_micros),
        ("verification_tokens", factory.budget.verification_tokens),
        (
            "verification_cost_micros",
            factory.budget.verification_cost_micros,
        ),
    ] {
        if let Some(value) = value {
            budget[key] = serde_json::json!(value);
        }
    }
    budget
}

fn spent_json(spent: &fiddle_core::Spent) -> serde_json::Value {
    serde_json::json!({
        "calls": spent.calls,
        "processed_tokens": spent.processed_tokens,
        "cost_micros": spent.cost_micros,
    })
}

fn account_json(view: &BudgetView) -> serde_json::Value {
    serde_json::json!({
        "opened": view.opened,
        "limits": view.limits,
        "verification": spent_json(&view.verification),
        "amendments": view.amendments.iter().map(|amendment| serde_json::json!({
            "operator": amendment.operator,
            "reason": amendment.reason,
            "limits": amendment.limits,
        })).collect::<Vec<_>>(),
        "actual": spent_json(&view.actual),
        "reserved": spent_json(&view.reserved),
        "unknown": spent_json(&view.unknown),
    })
}

fn account_line(view: &BudgetView) -> String {
    format!(
        "{} of {} calls and {} of {} processed tokens charged ({} calls measured, {} unknown, {} \
         reserved), {} amendments",
        view.actual
            .calls
            .saturating_add(view.unknown.calls)
            .saturating_add(view.reserved.calls),
        view.limits.max_calls,
        view.actual
            .processed_tokens
            .saturating_add(view.unknown.processed_tokens)
            .saturating_add(view.reserved.processed_tokens),
        view.limits.max_processed_tokens,
        view.actual.calls,
        view.unknown.calls,
        view.reserved.calls,
        view.amendments.len(),
    )
}

fn producer_json(producer: Option<&ProducerView>) -> serde_json::Value {
    producer.map_or(serde_json::Value::Null, |producer| {
        serde_json::json!({
            "id": producer.id,
            "revision": producer.revision,
            "feedback": producer.feedback,
        })
    })
}

fn resources_json(factory: &Factory) -> serde_json::Value {
    serde_json::json!({
        "model_requests": factory.resources.model_requests,
        "commands": factory.resources.commands,
        "provider_requests": factory.resources.provider_requests,
    })
}

fn context_json(factory: &Factory) -> serde_json::Value {
    serde_json::json!({
        "max_prompt_tokens": factory.context.max_prompt_tokens,
        "max_result_bytes": factory.context.max_result_bytes,
        "max_repeated_queries": factory.context.max_repeated_queries,
        "reuse": factory.context.reuse.as_str(),
        "estimator": estimator_name(CONTEXT_ESTIMATOR),
    })
}

fn estimator_name(estimator: TokenEstimator) -> &'static str {
    match estimator {
        TokenEstimator::ConservativeBytes => "conservative_bytes",
        TokenEstimator::BytesPerToken { .. } => "bytes_per_token",
    }
}

fn pools_json(pools: &Pools) -> serde_json::Value {
    serde_json::json!({
        "model_requests": pools.model,
        "commands": pools.command,
        "provider_requests": pools.provider,
    })
}

fn measured_json(measured: &ContextMeasure) -> serde_json::Value {
    serde_json::json!({
        "attempts": measured.attempts,
        "packs": measured.packs,
        "estimated_prompt_tokens": measured.estimated_prompt_tokens,
        "omitted_bytes": measured.omitted_bytes,
        "lookups": measured.lookups,
        "unchanged": measured.unchanged,
        "withheld_bytes": measured.withheld_bytes,
    })
}

fn run_context_json(context: &ContextView) -> serde_json::Value {
    let settings = &context.settings;
    serde_json::json!({
        "max_prompt_tokens": settings.bound.max_prompt_tokens,
        "max_result_bytes": settings.bound.max_result_bytes,
        "max_repeated_queries": settings.allowance.max_repeated_queries.get(),
        "reuse": settings.reuse.as_str(),
        "estimator": estimator_name(settings.estimator),
        "measured": context.measured.as_ref().map(measured_json),
    })
}

fn fan_out_json(fan_out: &FanOutView) -> serde_json::Value {
    serde_json::json!({
        "at": fan_out.at,
        "bound": fan_out.bound,
        "required": fan_out.required,
        "pools": pools_json(&fan_out.pools),
        "slots": fan_out.slots.iter().map(|slot| serde_json::json!({
            "slot": slot.slot,
            "outcome": slot.outcome,
            "admitted": slot.admitted,
            "demand": pools_json(&slot.demand),
        })).collect::<Vec<_>>(),
    })
}

fn scheduling_json(scheduling: &SchedulingView) -> serde_json::Value {
    serde_json::json!({
        "pools": pools_json(&scheduling.pools),
        "fan_outs": scheduling.fan_outs.iter().map(fan_out_json).collect::<Vec<_>>(),
    })
}

fn slot_json(entry: &SlotEntry) -> serde_json::Value {
    let (outcome, output, reason) = match &entry.outcome {
        SlotRecord::Accepted { output } => ("accepted", Some(output.to_string()), None),
        SlotRecord::Rejected { reason } => ("rejected", None, Some(reason.as_str())),
        SlotRecord::Cancelled { reason } => ("cancelled", None, Some(reason.as_str())),
    };
    serde_json::json!({
        "slot": entry.key.node,
        "epoch": entry.epoch,
        "outcome": outcome,
        "output": output,
        "reason": reason,
    })
}

fn factory_rows(factory: &Factory) -> [(&'static str, String); 6] {
    [
        (
            "budget",
            format!(
                "{} calls, {} processed tokens, {} deadline, {} verification calls",
                factory.budget.max_calls,
                factory.budget.max_processed_tokens,
                factory.budget.deadline,
                factory.budget.verification_calls,
            ),
        ),
        (
            "resources",
            format!(
                "{} model requests, {} commands, {} provider requests",
                factory.resources.model_requests,
                factory.resources.commands,
                factory.resources.provider_requests,
            ),
        ),
        (
            "context",
            format!(
                "{} prompt tokens, {} result bytes, {} repeated queries, reuse {}",
                factory.context.max_prompt_tokens,
                factory.context.max_result_bytes,
                factory.context.max_repeated_queries,
                factory.context.reuse.as_str(),
            ),
        ),
        ("lease", factory.lease.to_string()),
        (
            "isolation_profile",
            factory.isolation_profile.as_str().to_string(),
        ),
        ("agent_profile", factory.agent_profile.as_str().to_string()),
    ]
}

fn reports_toil(config: &Config) -> bool {
    config.jira.is_some()
        || config
            .orchestration
            .as_ref()
            .is_some_and(|orchestration| orchestration.toil.is_some())
}

fn rule(rule: fiddle_core::DeploymentRule) -> &'static str {
    match rule {
        fiddle_core::DeploymentRule::Allow => "allow",
        fiddle_core::DeploymentRule::RequireHuman => "require_human",
        fiddle_core::DeploymentRule::Deny => "deny",
    }
}

fn isolation(isolation: crate::config::Isolation) -> &'static str {
    match isolation {
        crate::config::Isolation::GitWorktree => "git-worktree",
    }
}

fn success(success: crate::config::Success) -> &'static str {
    match success {
        crate::config::Success::ExitZero => "exit-zero",
        crate::config::Success::ExitZeroAndNoOutput => "exit-zero-and-no-output",
        crate::config::Success::ArtefactWritten => "artefact-written",
    }
}

fn extend(extend: crate::config::Extend) -> &'static str {
    match extend {
        crate::config::Extend::None => "none",
        crate::config::Extend::Arguments => "arguments",
    }
}

fn written_or_named_json(value: &WrittenOrNamed) -> serde_json::Value {
    match value {
        WrittenOrNamed::Written(written) => serde_json::json!(written),
        WrittenOrNamed::Named(variable) => serde_json::json!({ "env": variable }),
    }
}

fn written_or_named_line(key: &str, value: &WrittenOrNamed) -> String {
    match value {
        WrittenOrNamed::Written(written) => format!("{key} = {written}"),
        WrittenOrNamed::Named(variable) => format!("{key}.env = {variable}"),
    }
}

fn cleanup(cleanup: crate::config::Cleanup) -> &'static str {
    match cleanup {
        crate::config::Cleanup::Always => "always",
    }
}

pub fn config_check_human(config: &Config, identity: Option<&FactoryIdentity>) -> String {
    let toil = crate::config::toil_bounds(config);
    let mut out = format!(
        "configuration valid\n  project.name = {}\n  stub.root    = {}\n  report.dir   = {}",
        config.project.name,
        config.stub.root.display(),
        config.report.dir.display(),
    );
    if let Some(agent) = &config.agent {
        out.push_str(&format!(
            "\n  agent.model = {}\
             \n  {}\
             \n  agent.protocol = {}\
             \n  agent.thinking = {}\
             \n  agent.api_key.env = {}\
             \n  agent.max_turns = {}\
             \n  agent.max_tokens = {}\
             \n  agent.max_tokens_total = {}\
             \n  agent.max_changed_files = {}\
             \n  agent.deadline = {}\
             \n  agent.tool_timeout = {}\
             \n  agent.max_capability_attempts = {} \
             (enforced per pull request; the count lives in that pull \
             request's body — see decision {})",
            agent.model,
            written_or_named_line("agent.base_url", &agent.base_url),
            match agent.protocol.caches() {
                true => format!(
                    "{} (prompt caching on: the system prompt, the last tool and the last \
                     message carry a cache breakpoint)",
                    agent.protocol.name()
                ),
                false => format!(
                    "{} (prompt caching off: every turn resends and is billed for the whole \
                     history; `messages` caches it)",
                    agent.protocol.name()
                ),
            },
            match agent.thinking {
                fiddle_runtime::Thinking::Default => {
                    "default (the model decides whether to think before it answers)".to_string()
                }
                fiddle_runtime::Thinking::Disabled => {
                    "disabled (every request asks the model to answer without thinking)".to_string()
                }
            },
            agent.api_key.env,
            agent.max_turns,
            agent.max_tokens,
            match agent.max_tokens_total {
                Some(bound) => format!(
                    "{bound} (the attempt stops here whatever the cause; every turn resends \
                     the history, so a run that is not converging costs more per turn)"
                ),
                None => "not configured, so nothing bounds what an attempt spends; \
                         max_turns and deadline do not measure it"
                    .to_string(),
            },
            agent.max_changed_files,
            agent.deadline,
            agent.tool_timeout,
            agent.max_capability_attempts,
            ATTEMPT_BOUND_DECISION,
        ));
    }
    if let Some(workspace) = &config.workspace {
        out.push_str(&format!(
            "\n  workspace.root = {}\
             \n  workspace.fixture = {}\
             \n  workspace.check = {}\
             \n  workspace.isolation = {}\
             \n  workspace.command_timeout = {}\
             \n  workspace.cleanup = {}",
            workspace.root.display(),
            optional(workspace.fixture.as_ref().map(|p| p.display().to_string())),
            optional(
                workspace
                    .check
                    .as_ref()
                    .map(|check| { program_line(check) })
            ),
            isolation(workspace.isolation),
            workspace.command_timeout,
            cleanup(workspace.cleanup),
        ));
        for (index, check) in workspace.checks.iter().enumerate() {
            out.push_str(&format!(
                "\n  workspace.checks[{index}] = {} (success: {})",
                check_line(check),
                success(check.success),
            ));
        }
        for (index, command) in workspace.commands.iter().enumerate() {
            out.push_str(&format!(
                "\n  workspace.commands[{index}] = {} (extend: {})",
                command_line(command),
                extend(command.extend),
            ));
        }
    }
    if let Some(github) = &config.github {
        out.push_str(&format!(
            "\n  github.repo = {}\
             \n  github.base = {}\
             \n  github.token.env = {}\
             \n  github.cli = {}\
             \n  github.git = {}\
             \n  github.work = {}\
             \n  github.workflow = {}\
             \n  github.required_checks = {} \
             (observed, not enforced: no outcome depends on them — see decision {})\
             \n  github.config_dir = {}\
             \n  github.timeout = {}\
             \n  github.read_retry = {} attempts (initial {}, max {})",
            github.repo,
            github.base,
            github.token.env,
            program_line(&github.cli),
            github.git.display(),
            optional(github.work.as_ref().map(|p| p.display().to_string())),
            optional(github.workflow.clone()),
            match github.required_checks.is_empty() {
                true => "none".to_string(),
                false => github
                    .required_checks
                    .iter()
                    .map(|name| format!("{name:?}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            },
            REQUIRED_CHECKS_DECISION,
            github.config_dir.display(),
            github.timeout,
            github.read_retry.attempts,
            github.read_retry.initial,
            github.read_retry.max,
        ));
        for (name, gate) in github.policy.rows() {
            out.push_str(&format!("\n  github.policy.{name} = {}", rule(gate)));
        }
        out.push_str(&format!(
            "\n  github.decision.authorized = {}",
            optional(github.decision.as_ref().map(|decision| {
                format!(
                    "{} (matched on {}; {DECISION_STATUS_PHRASE})",
                    decision
                        .authorized
                        .iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>()
                        .join(" "),
                    AUTHORIZED_MATCHED_ON,
                )
            })),
        ));
    }
    if let Some(jira) = &config.jira {
        out.push_str(&format!(
            "\n  jira.site = {}\
             \n  jira.project = {}\
             \n  jira.user.env = {}\
             \n  jira.token.env = {}\
             \n  jira.timeout = {}\
             \n  jira.base_url = {}\
             \n  jira.workflow.ready = {}\
             \n  jira.workflow.in_progress = {}\
             \n  jira.workflow.in_review = {}\
             \n  jira.workflow.blocked = {}\
             \n  jira.workflow.done = {}\
             \n  jira.labels.toil_trigger = {}\
             \n  jira.decision.authorized = {}\
             \n  jira.filing.project = {}\
             \n  jira.filing.issue_type = {}\
             \n  jira.filing.ledger_issue = {}",
            jira.site,
            jira.project,
            jira.user.env,
            jira.token.env,
            jira.timeout,
            optional(jira.base_url.clone()),
            optional(jira.workflow.ready.clone()),
            optional(jira.workflow.in_progress.clone()),
            optional(jira.workflow.in_review.clone()),
            optional(jira.workflow.blocked.clone()),
            optional(jira.workflow.done.clone()),
            toil.eligibility.trigger_label,
            optional(jira.decision.as_ref().map(|decision| {
                format!(
                    "{} (matched on {JIRA_AUTHORIZED_MATCHED_ON}; \
                     {JIRA_DECISION_STATUS_PHRASE})",
                    decision.authorized.join(" "),
                )
            })),
            optional(
                jira.filing
                    .as_ref()
                    .map(|filing| filing.resolved().project_key)
            ),
            optional(
                jira.filing
                    .as_ref()
                    .map(|filing| filing.resolved().issue_type)
            ),
            optional(
                jira.filing
                    .as_ref()
                    .map(|filing| filing.resolved().ledger_issue)
            ),
        ));
    }
    if let Some(scanner) = &config.scanner {
        out.push_str(&format!(
            "\n  scanner.cli = {}\
             \n  scanner.timeout = {}",
            program_line(&scanner.cli),
            scanner.timeout,
        ));
    }
    if reports_toil(config) {
        out.push_str(&format!(
            "\n  orchestration.toil.max_files_changed = {}\
             \n  orchestration.toil.max_diff_lines = {}",
            toil.scope.max_files_changed, toil.scope.max_diff_lines,
        ));
    }
    if let Some(cve) = config
        .orchestration
        .as_ref()
        .and_then(|orchestration| orchestration.cve.as_ref())
    {
        out.push_str(&format!(
            "\n  orchestration.cve.image = {}\
             \n  orchestration.cve.severities = {}\
             \n  orchestration.cve.max_findings = {}\
             \n  orchestration.cve.title = {}\
             \n  orchestration.cve.settle = {}",
            cve.image,
            cve.severities
                .grades()
                .map(grade)
                .collect::<Vec<_>>()
                .join(" "),
            cve.max_findings,
            cve.title,
            match cve.settle.as_duration().is_zero() {
                true => "0s (a run reports unsettled checks and does not wait)".to_string(),
                false => format!("{:?}", cve.settle.as_duration()),
            },
        ));
    }
    if let Some(ledger) = &config.ledger {
        out.push_str(&format!(
            "\n  {}\
             \n  ledger.token.env = {}\
             \n  ledger.actor = {}\
             \n  ledger.harness = {}\
             \n  ledger.queue = {}\
             \n  ledger.trigger = {}\
             \n  ledger.timeout = {}\
             \n  ledger.policy = {}\
             \n  ledger.outcomes = {}\
             \n  ledger.spool = {}\
             \n  ledger.identity = {}",
            written_or_named_line("ledger.endpoint", &ledger.endpoint),
            ledger.token.env,
            ledger.actor,
            ledger.harness,
            optional(ledger.queue.clone()),
            serde_json::to_value(ledger.trigger)
                .ok()
                .and_then(|trigger| trigger.as_str().map(str::to_string))
                .unwrap_or_default(),
            ledger.timeout,
            rule(config.ledger_rule()),
            match ledger.outcomes.is_empty() {
                true => "none mapped, so no run is exported".to_string(),
                false => ledger
                    .outcomes
                    .iter()
                    .map(|(class, mapped)| format!("{class}:{}", mapped.outcome))
                    .collect::<Vec<_>>()
                    .join(" "),
            },
            ledger
                .spool
                .as_ref()
                .map(|spool| spool.display().to_string())
                .unwrap_or_else(|| "resolved when a batch is spooled".to_string()),
            identity
                .map(|identity| format!("factory {}", identity.factory().as_str()))
                .unwrap_or_else(|| "not asked".to_string()),
        ));
    }
    if let Some(factory) = &config.factory {
        out.push_str(&format!(
            "\n  factory.mode = observed\n  factory.record_prefix = {}",
            factory.record_prefix
        ));
        for (name, value) in factory_rows(factory) {
            out.push_str(&format!("\n  factory.{name} = {value}"));
        }
        out.push_str(&format!("\n  factory.execution = {EXECUTION}"));
    }
    out
}

fn grade(severity: fiddle_core::Severity) -> String {
    serde_json::to_value(severity)
        .ok()
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .expect("a grade serializes as the string its `rename_all` spells")
}

fn program_line(program: &crate::config::ProgramRef) -> String {
    std::iter::once(&program.program)
        .chain(program.args.iter())
        .map(|token| format!("{token:?}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn check_line(check: &crate::config::CheckRef) -> String {
    std::iter::once(&check.program)
        .chain(check.args.iter())
        .map(|token| format!("{token:?}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn command_line(command: &crate::config::CommandRef) -> String {
    std::iter::once(&command.program)
        .chain(command.args.iter())
        .map(|token| format!("{token:?}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn optional(value: Option<String>) -> String {
    value.unwrap_or_else(|| "not configured".to_string())
}

pub fn inspect_json(
    reference: &InvocationRef,
    observed: &WorkStateView,
    assessment: &CapabilityAssessment,
    next_action: &NextAction,
    would_refuse: Option<&str>,
) -> String {
    payload(
        INSPECT_SCHEMA,
        serde_json::json!({
            "invocation_ref": reference.as_str(),
            "scheme": reference.scheme(),
            "observations": observed,
            "assessment": assessment,
            "next_action": next_action,
            "would_refuse": would_refuse,
        }),
    )
}

pub fn inspect_human(
    reference: &InvocationRef,
    observed: &WorkStateView,
    assessment: &CapabilityAssessment,
    next_action: &NextAction,
    would_refuse: Option<&str>,
) -> String {
    let mut out = format!(
        "invocation {}\n  scheme      = {}\n  value       = {}\n  work item   = {}\n  changes     = {}\n  assessment  = {}\n  next action = {}",
        reference.as_str(),
        reference.scheme(),
        reference.value(),
        observation_line(&observed.work_item, work_item_line),
        observation_line(&observed.changes, |state| match &state.marker {
            Some(marker) => format!("marked {marker}"),
            None => "not marked".to_string(),
        }),
        assessment_line(assessment),
        next_action_line(next_action),
    );
    if let Some(refusal) = would_refuse {
        out.push_str(&format!("\n  would refuse = {refusal}"));
    }
    out
}

pub const FACTORY_INSPECT_SCHEMA: &str = "fiddle.inspect.v1";

fn construct_json(construct: Construct) -> serde_json::Value {
    match construct {
        Construct::Branch { arm } => serde_json::json!({
            "construct": "branch",
            "arm": match arm {
                Arm::Then => "then",
                Arm::Else => "else",
            },
        }),
        Construct::Repeat { iteration, bound } => serde_json::json!({
            "construct": "repeat",
            "position": iteration,
            "bound": bound,
        }),
        Construct::FanOut { lane, bound } => serde_json::json!({
            "construct": "fan_out",
            "position": lane,
            "bound": bound,
        }),
    }
}

fn edge_kind(kind: EdgeKind) -> serde_json::Value {
    match kind {
        EdgeKind::Value => serde_json::json!({"kind": "value"}),
        EdgeKind::Element { depth } => serde_json::json!({"kind": "element", "depth": depth}),
        EdgeKind::Collect { depth } => serde_json::json!({"kind": "collect", "depth": depth}),
    }
}

fn fact_json(fact: &Fact) -> serde_json::Value {
    let (state, binding, reason) = match &fact.observed {
        Observed::Bound(binding) => ("bound", serde_json::json!(binding), None),
        Observed::Unavailable(reason) => ("unavailable", serde_json::Value::Null, Some(reason)),
        Observed::Unlinked(reason) => ("unlinked", serde_json::Value::Null, Some(reason)),
    };
    serde_json::json!({
        "fact": fact.fact,
        "required_by": fact.required_by,
        "state": state,
        "binding": binding,
        "reason": reason,
    })
}

pub fn factory_inspect_json(inspection: &Inspection<'_>) -> String {
    let factory = inspection.factory;
    let requirements = inspection.requirements();
    let nodes: Vec<serde_json::Value> = inspection
        .nodes
        .iter()
        .map(|node| {
            serde_json::json!({
                "path": node.path,
                "depends_on": node.depends_on,
                "within": node
                    .within
                    .iter()
                    .map(|enclosure| {
                        let mut within = construct_json(enclosure.construct);
                        within["at"] = serde_json::json!(enclosure.path);
                        within
                    })
                    .collect::<Vec<_>>(),
                "definition": node.definition,
                "producer": node.producer,
                "facts": node.requirements.facts,
                "acceptance": node.requirements.acceptance,
            })
        })
        .collect();
    let (edges, alternatives, plan_contract) = match &inspection.structure {
        Ok(validated) => (
            validated
                .edges
                .iter()
                .map(|edge| {
                    let mut entry = edge_kind(edge.kind);
                    entry["from"] = serde_json::json!(edge.from);
                    entry["to"] = serde_json::json!(edge.to);
                    entry
                })
                .collect::<Vec<_>>(),
            validated
                .alternatives
                .iter()
                .map(|alternative| {
                    serde_json::json!({
                        "at": alternative.at,
                        "then": alternative.then,
                        "otherwise": alternative.otherwise,
                    })
                })
                .collect::<Vec<_>>(),
            Some(validated.contract.0.to_string()),
        ),
        Err(_) => (Vec::new(), Vec::new(), None),
    };
    let authority: Vec<serde_json::Value> = requirements
        .iter()
        .flat_map(|requirement| {
            requirement.requirements.authority.iter().map(|entry| {
                serde_json::json!({
                    "effect": entry.effect.as_str(),
                    "minimum": minimum(entry.minimum),
                    "required_by": requirement.required_by,
                })
            })
        })
        .collect();
    let claims: Vec<serde_json::Value> = requirements
        .iter()
        .flat_map(|requirement| {
            requirement.requirements.resources.iter().map(|claim| {
                serde_json::json!({
                    "resource": claim.resource,
                    "units": claim.units,
                    "required_by": requirement.required_by,
                })
            })
        })
        .collect();
    let capability = inspection.capability;
    payload(
        FACTORY_INSPECT_SCHEMA,
        serde_json::json!({
            "invocation_ref": inspection.reference.as_str(),
            "capability": {
                "id": capability.id.0,
                "revision": capability.revision,
                "contract": inspection.capability_contract,
                "acceptance": capability.requirements.acceptance,
                "input_schema": capability.input_schema,
                "output_schema": capability.output_schema,
            },
            "identities": {
                "work": inspection.work,
                "request": inspection.request,
                "generation": inspection.generation,
                "plan_contract": plan_contract,
            },
            "plan": {
                "nodes": nodes,
                "edges": edges,
                "alternatives": alternatives,
            },
            "facts": inspection.facts.iter().map(fact_json).collect::<Vec<_>>(),
            "validity": {
                "state": match inspection.reasons.is_empty() {
                    true => "valid",
                    false => "invalid",
                },
                "reasons": inspection.reasons,
            },
            "authority": authority,
            "bounds": {
                "plan": {
                    "nodes": inspection.nodes.len(),
                    "max_nodes": MAX_PLAN_NODES,
                    "max_bound": MAX_BOUND,
                },
                "budget": budget_json(factory),
                "resources": resources_json(factory),
                "context": context_json(factory),
                "lease": factory.lease.to_string(),
                "claims": claims,
            },
            "profiles": {
                "isolation": factory.isolation_profile.as_str(),
                "agent": factory.agent_profile.as_str(),
                "producer": producer_json(inspection.producer.as_ref()),
            },
            "record_prefix": factory.record_prefix,
            "record": record_json(&inspection.record),
            "execution": {
                "available": inspection.execution.is_none(),
                "reason": inspection.execution,
            },
        }),
    )
}

pub const FACTORY_RUN_SCHEMA: &str = "fiddle.run.v1";

fn output_json(binding: &fiddle_runtime::factory::record::OutputBinding) -> serde_json::Value {
    serde_json::json!({
        "id": binding.id(),
        "generation": binding.key.generation,
        "node": binding.key.node,
        "definition": binding.key.definition,
        "input": binding.key.input,
        "producer": binding.producer,
        "facts": binding.facts,
        "artifacts": binding.artifacts,
    })
}

fn output_view_json(view: &OutputView) -> serde_json::Value {
    let mut entry = output_json(&view.binding);
    entry["valid"] = serde_json::json!(view.invalid.is_none());
    entry["reason"] = serde_json::json!(view.invalid);
    entry
}

fn record_json(record: &RecordView) -> serde_json::Value {
    let failed = |state: &str, reason: &str| {
        serde_json::json!({
            "state": state,
            "ref": null,
            "revision": null,
            "reason": reason,
            "outputs": null,
        })
    };
    match record {
        RecordView::Unconfigured => serde_json::json!({
            "state": "unconfigured",
            "ref": null,
            "revision": null,
            "reason": null,
            "outputs": null,
        }),
        RecordView::Absent { record_ref } => serde_json::json!({
            "state": "absent",
            "ref": record_ref,
            "revision": null,
            "reason": "the remote holds no record of this work",
            "outputs": null,
        }),
        RecordView::Present {
            record_ref,
            revision,
            outputs,
            slots,
            budget,
        } => serde_json::json!({
            "state": "present",
            "ref": record_ref,
            "revision": revision,
            "reason": null,
            "outputs": outputs.iter().map(output_view_json).collect::<Vec<_>>(),
            "slots": slots.iter().map(slot_json).collect::<Vec<_>>(),
            "budget": budget.as_deref().map(account_json),
        }),
        RecordView::Unavailable { reason } => failed("unavailable", reason),
        RecordView::Refused { reason } => failed("refused", reason),
        RecordView::Corrupt { reason } => failed("corrupt", reason),
    }
}

fn record_human(record: &RecordView) -> String {
    match record {
        RecordView::Unconfigured => "unconfigured".to_string(),
        RecordView::Absent { record_ref } => format!("absent at {record_ref}"),
        RecordView::Present {
            record_ref,
            revision,
            outputs,
            slots,
            budget,
        } => {
            let mut text = format!("present at {record_ref} revision {revision}");
            if let Some(budget) = budget {
                text.push_str(&format!("\n  budget      = {}", account_line(budget)));
            }
            for view in outputs {
                let validity = match &view.invalid {
                    None => "valid".to_string(),
                    Some(reason) => format!("invalid: {reason}"),
                };
                text.push_str(&format!(
                    "\n  output      = {} node {} generation {} {validity}",
                    view.binding.id(),
                    view.binding.key.node.as_str(),
                    view.binding.key.generation.0
                ));
            }
            for entry in slots {
                let described = slot_json(entry);
                text.push_str(&format!(
                    "\n  slot        = {} {} epoch {}",
                    entry.key.node.as_str(),
                    described["outcome"].as_str().unwrap_or_default(),
                    entry.epoch
                ));
            }
            text
        }
        RecordView::Unavailable { reason } => format!("unavailable: {reason}"),
        RecordView::Refused { reason } => format!("refused: {reason}"),
        RecordView::Corrupt { reason } => format!("corrupt: {reason}"),
    }
}

pub fn factory_run_json(report: &RunReport, export: Option<&ExportReport>) -> String {
    let mut body = serde_json::json!({
        "invocation_ref": report.reference,
        "capability": report.capability,
        "outcome": run_outcome(report),
        "identities": {
            "work": report.work,
            "request": report.request,
            "generation": report.generation,
        },
        "record": {
            "ref": report.record_ref,
            "revision": report.revision,
        },
        "executed": report.executed,
        "reused": report.reused,
        "outputs": report.outputs.iter().map(output_json).collect::<Vec<_>>(),
        "evaluation": report.evaluation.as_ref().map(stage_json),
        "effects": report.effects.iter().map(stage_json).collect::<Vec<_>>(),
        "suspension": match &report.exhausted {
            Some(reason) => Some(serde_json::json!({
                "node": null,
                "reason": BUDGET_EXHAUSTED,
                "detail": reason,
                "inspection": [],
            })),
            None => report.suspended.as_ref().map(|suspension| serde_json::json!({
                "node": suspension.node,
                "reason": suspension.reason,
                "detail": suspension.detail,
                "inspection": suspension.inspection,
            })),
        },
        "terminal": report.terminal.map(|kind| kind.as_str()),
        "rejection": match report.outcome() {
            fiddle_core::RunOutcome::Rejected { findings } => Some(fiddle_core::joined(&findings)),
            _ => None,
        },
        "budget": report.budget.as_ref().map(account_json),
        "profiles": {
            "producer": producer_json(report.producer.as_ref()),
            "isolation": report.isolation.as_str(),
        },
        "context": run_context_json(&report.context),
        "scheduling": scheduling_json(&report.scheduling),
        "completion": report.completion.as_ref().map(|completion| {
            serde_json::to_value(completion).unwrap_or(serde_json::Value::Null)
        }),
    });
    if let Some(export) = export {
        body["export"] =
            serde_json::to_value(export).expect("an export report holds no value serde can refuse");
    }
    payload(FACTORY_RUN_SCHEMA, body)
}

pub fn rejection(outcome: &fiddle_core::RunOutcome) {
    if matches!(outcome, fiddle_core::RunOutcome::Rejected { .. }) {
        eprintln!("{}", outcome_line(outcome));
    }
}

fn run_outcome(report: &RunReport) -> &'static str {
    match report.outcome() {
        fiddle_core::RunOutcome::Rejected { .. } => "rejected",
        fiddle_core::RunOutcome::Suspended { .. } => "suspended",
        fiddle_core::RunOutcome::Completed
        | fiddle_core::RunOutcome::Retryable { .. }
        | fiddle_core::RunOutcome::Failed { .. } => "retained",
    }
}

fn stage_json(stage: &fiddle_runtime::factory::runner::Stage) -> serde_json::Value {
    let mut entry = serde_json::json!({
        "node": stage.node,
        "reused": stage.reused,
    });
    if let Some(claim) = &stage.claim {
        entry["claim"] = serde_json::json!({
            "phase": claim.phase,
            "receipt": claim.receipt,
            "dispatched": claim.dispatched,
        });
    }
    entry
}

fn stage_line(label: &str, stage: &fiddle_runtime::factory::runner::Stage) -> String {
    let reused = match stage.reused {
        true => "reused",
        false => "ran",
    };
    let claimed = stage.claim.as_ref().map_or(String::new(), |claim| {
        let phase = serde_json::to_value(claim.phase)
            .ok()
            .and_then(|phase| phase.as_str().map(str::to_string))
            .unwrap_or_default();
        format!(" claim {phase}")
    });
    format!(
        "\n  {label:<11} = {} {reused}{claimed}",
        stage.node.as_str()
    )
}

pub fn factory_run_human(report: &RunReport) -> String {
    let mut out = format!(
        "invocation {}\n  capability  = {}\n  outcome     = {}\n  generation  = {}\n  record      = {} revision {}",
        report.reference,
        report.capability,
        run_outcome(report),
        report.generation.0,
        report.record_ref,
        report.revision,
    );
    for output in &report.outputs {
        out.push_str(&format!(
            "\n  output      = {} node {}",
            output.id(),
            output.key.node.as_str()
        ));
    }
    if let Some(evaluation) = &report.evaluation {
        out.push_str(&stage_line("evaluation", evaluation));
    }
    for effect in &report.effects {
        out.push_str(&stage_line("effect", effect));
    }
    if let Some(completion) = &report.completion {
        out.push_str(&format!(
            "\n  completion  = declared {} reached {}{}",
            completion.declared().as_str(),
            completion
                .reached()
                .map_or("nothing", |reached| reached.as_str()),
            completion
                .reason()
                .map_or(String::new(), |reason| format!(": {}", reason.code()))
        ));
    }
    if let Some(suspension) = &report.suspended {
        out.push_str(&format!(
            "\n  suspended   = {} {}: {}",
            suspension.node.as_str(),
            suspension.reason,
            suspension.detail
        ));
        for reference in &suspension.inspection {
            out.push_str(&format!("\n  inspect     = {reference}"));
        }
    }
    if let Some(reason) = &report.exhausted {
        out.push_str(&format!("\n  suspended   = {BUDGET_EXHAUSTED}: {reason}"));
    }
    if let Some(kind) = report.terminal {
        out.push_str(&format!("\n  terminal    = {kind}"));
    }
    if let Some(budget) = &report.budget {
        out.push_str(&format!("\n  budget      = {}", account_line(budget)));
    }
    if let Some(producer) = &report.producer {
        out.push_str(&format!(
            "\n  producer    = {} revision {} feedback {}",
            producer.id, producer.revision, producer.feedback
        ));
    }
    out.push_str(&format!("\n  isolation   = {}", report.isolation.as_str()));
    if let Some(measured) = &report.context.measured {
        out.push_str(&format!(
            "\n  context     = {} lookups, {} unchanged, {} bytes withheld, {} estimated prompt \
             tokens, reuse {}",
            measured.lookups,
            measured.unchanged,
            measured.withheld_bytes,
            measured.estimated_prompt_tokens,
            report.context.settings.reuse.as_str()
        ));
    }
    for fan_out in &report.scheduling.fan_outs {
        let admitted = fan_out.slots.iter().filter(|slot| slot.admitted).count();
        out.push_str(&format!(
            "\n  fan-out     = {} {} slots, {admitted} ran, {} retained, {} provider slots",
            fan_out.at.as_str(),
            fan_out.slots.len(),
            fan_out.slots.len() - admitted,
            fan_out.pools.provider
        ));
    }
    out
}

pub const SWEEP_SCHEMA: &str = "fiddle.sweep.v1";

pub fn sweep_json(
    report: &crate::factory::sweep::SweepReport,
    export: Option<&ExportReport>,
) -> String {
    let mut body = serde_json::json!({
            "capability": fiddle_runtime::cve::sweep::SWEEP,
            "outcome": report.sweep.outcome,
            "terminal": report.terminal.map(|terminal| terminal.as_str()),
            "selected": report.sweep.advisories.len(),
            "deferred": report.deferred,
            "advisories": report.sweep.advisories.iter().map(|advisory| serde_json::json!({
                "advisory": advisory.finding.cve.as_str(),
                "settled": advisory.state.as_str(),
                "receipt": advisory.receipt,
            })).collect::<Vec<_>>(),
            "unclear": report.sweep.unclear().map(|advisory| serde_json::json!({
                "advisory": advisory.finding.cve.as_str(),
                "outcome": report.sweep.outcome,
            })).collect::<Vec<_>>(),
            "reports": report.written,
    });
    if let Some(export) = export {
        body["export"] =
            serde_json::to_value(export).expect("an export report holds no value serde can refuse");
    }
    payload(SWEEP_SCHEMA, body)
}

pub fn sweep_human(report: &crate::factory::sweep::SweepReport) -> String {
    let mut lines = vec![format!(
        "fiddle.cve_sweep ran one fiddle.cve run over {} advisories ({} deferred past the bound), ended {:?}, and wrote {} of 3 reports",
        report.sweep.advisories.len(),
        report.deferred,
        report.sweep.outcome,
        report.written.len()
    )];
    for advisory in &report.sweep.advisories {
        lines.push(format!(
            "  {} = {}",
            advisory.finding.cve.as_str(),
            advisory.state.as_str()
        ));
    }
    let unclear: Vec<&str> = report
        .sweep
        .unclear()
        .map(|advisory| advisory.finding.cve.as_str())
        .collect();
    if !unclear.is_empty() {
        lines.push(format!(
            "{} of {} advisories ended with a fix state the sweep cannot read, and wrote no row: {}",
            unclear.len(),
            report.sweep.advisories.len(),
            unclear.join(", ")
        ));
    }
    lines.join("\n")
}

pub const FACTORY_BUDGET_SCHEMA: &str = "fiddle.budget.v1";

pub fn factory_raise_json(report: &RaiseReport) -> String {
    payload(
        FACTORY_BUDGET_SCHEMA,
        serde_json::json!({
            "invocation_ref": report.reference,
            "capability": report.capability,
            "identities": {
                "work": report.work,
                "request": report.request,
                "generation": report.generation,
            },
            "record": {
                "ref": report.record_ref,
                "revision": report.revision,
            },
            "budget": report.budget.as_ref().map(account_json),
        }),
    )
}

pub fn factory_raise_human(report: &RaiseReport) -> String {
    let mut out = format!(
        "invocation {}\n  capability  = {}\n  generation  = {}\n  record      = {} revision {}",
        report.reference,
        report.capability,
        report.generation.0,
        report.record_ref,
        report.revision,
    );
    if let Some(budget) = &report.budget {
        out.push_str(&format!("\n  budget      = {}", account_line(budget)));
        if let Some(amendment) = budget.amendments.last() {
            out.push_str(&format!(
                "\n  amended by  = {}: {}",
                amendment.operator, amendment.reason
            ));
        }
    }
    out
}

pub fn completion_json(completion: &Completion) -> serde_json::Value {
    let outcome = completion.outcome();
    let mut body = serde_json::to_value(completion)
        .expect("a completion of milestones, rule names and reason codes is always serializable");
    body["outcome"] = serde_json::to_value(&outcome)
        .expect("a run outcome of published text is always serializable");
    body["exit"] = serde_json::json!(crate::exit::code(Exit::Ran(&outcome)));
    body
}

pub fn completion_line(completion: &Completion) -> String {
    let reached = completion
        .reached()
        .map_or("nothing", |milestone| milestone.as_str());
    format!(
        "declared {}, reached {reached}: {}",
        completion.declared().as_str(),
        outcome_line(&completion.outcome())
    )
}

pub fn factory_inspect_human(inspection: &Inspection<'_>) -> String {
    let factory = inspection.factory;
    let capability = inspection.capability;
    let mut out = format!(
        "invocation {}\n  capability  = {} revision {} contract {}\n  work        = {}\n  generation  = {}",
        inspection.reference.as_str(),
        capability.id.0,
        capability.revision,
        inspection.capability_contract.0,
        inspection.work.as_str(),
        inspection.generation.0,
    );
    for node in inspection.nodes {
        out.push_str(&format!(
            "\n  node        = {} definition {}",
            node.path.as_str(),
            node.definition.0
        ));
    }
    for fact in &inspection.facts {
        let state = match &fact.observed {
            Observed::Bound(binding) => format!("bound {} at {}", binding.source, binding.digest),
            Observed::Unavailable(reason) => format!("unavailable: {reason}"),
            Observed::Unlinked(reason) => format!("unlinked: {reason}"),
        };
        out.push_str(&format!("\n  fact        = {} {state}", fact.fact));
    }
    for requirement in inspection.requirements() {
        for entry in &requirement.requirements.authority {
            out.push_str(&format!(
                "\n  authority   = {} needs {} ({})",
                entry.effect.as_str(),
                minimum(entry.minimum),
                requirement.required_by
            ));
        }
    }
    for (name, value) in factory_rows(factory) {
        out.push_str(&format!("\n  {name:<11} = {value}"));
    }
    match inspection.reasons.is_empty() {
        true => out.push_str("\n  validity    = valid"),
        false => {
            for reason in &inspection.reasons {
                out.push_str(&format!("\n  invalid     = {reason}"));
            }
        }
    }
    out.push_str(&format!(
        "\n  record      = {}",
        record_human(&inspection.record)
    ));
    if let Some(producer) = &inspection.producer {
        out.push_str(&format!(
            "\n  producer    = {} revision {} feedback {}",
            producer.id, producer.revision, producer.feedback
        ));
    }
    match &inspection.execution {
        None => out.push_str("\n  execution   = available"),
        Some(reason) => out.push_str(&format!("\n  execution   = {reason}")),
    }
    out
}

pub struct Reported<'a> {
    pub bundle: &'a ReportBundle,
    pub published: Option<&'a Path>,
    pub activation: Option<ActivationReport<'a>>,
    pub export: &'a ExportReport,
}

pub fn run_json(reported: &Reported<'_>) -> String {
    let Reported {
        bundle, published, ..
    } = *reported;
    let mut body = serde_json::json!({
        "invocation_ref": bundle.invocation_ref,
        "mode": bundle.mode,
        "outcome": bundle.outcome,
        "next_action": bundle.next_action,
        "capability_executions": bundle.capability_executions,
        "progress": bundle.progress,
        "observations": bundle.observations,
    });
    if let Some(path) = published {
        body["report"] = serde_json::Value::String(path.display().to_string());
    }
    if let Some(disposition) = &bundle.disposition {
        body["disposition"] = serde_json::to_value(disposition)
            .expect("a disposition holds no value serde can refuse");
    }
    body["activation"] = serde_json::to_value(&reported.activation)
        .expect("an activation report holds no value serde can refuse");
    body["export"] = serde_json::to_value(reported.export)
        .expect("an export report holds no value serde can refuse");
    payload(RUN_SCHEMA, body)
}

pub fn run_human(reported: &Reported<'_>) -> String {
    let Reported {
        bundle, published, ..
    } = *reported;
    let mut out = format!(
        "run {}\n  mode        = {}\n  outcome     = {}\n  next action = {}",
        bundle.invocation_ref,
        bundle.mode,
        outcome_line(&bundle.outcome),
        next_action_line(&bundle.next_action),
    );
    if bundle.capability_executions.is_empty() {
        out.push_str("\n  executions  = none");
    }
    for execution in &bundle.capability_executions {
        out.push_str(&format!("\n  executed    = {}", execution_line(execution)));
    }
    for entry in &bundle.progress {
        out.push_str(&format!("\n  progress    = {}", progress_line(entry)));
    }
    if let Some(path) = published {
        out.push_str(&format!("\n  report      = {}", path.display()));
    }
    if let Some(disposition) = &bundle.disposition {
        out.push_str(&format!(
            "\n  disposition = {}",
            disposition_line(disposition)
        ));
    }
    if let Some(activation) = &reported.activation {
        let value = serde_json::to_value(activation)
            .expect("an activation report holds no value serde can refuse");
        out.push_str(&format!(
            "\n  activation  = {}",
            value["outcome"]["class"].as_str().unwrap_or("unknown")
        ));
        for line in value["usage"].as_array().into_iter().flatten() {
            out.push_str(&format!(
                "\n  usage       = {} ({} calls, {} unreported, {} input, {} output)",
                line["model"].as_str().unwrap_or(""),
                line["calls"],
                line["unreported_calls"],
                line["input_tokens"],
                line["output_tokens"],
            ));
        }
    }
    out.push_str(&format!(
        "\n  export      = {}",
        export_line(reported.export)
    ));
    out
}

pub fn export_note(export: &ExportReport) -> String {
    format!("export = {}", export_line(export))
}

fn export_line(export: &ExportReport) -> String {
    let status = serde_json::to_value(export.status)
        .ok()
        .and_then(|status| status.as_str().map(str::to_string))
        .unwrap_or_default();
    let mut line = status;
    if let Some(refusal) = export.refusal {
        line.push_str(&format!(" ({refusal})"));
    }
    if let Some(reason) = &export.reason {
        line.push_str(&format!(" — {reason}"));
    }
    for diagnostic in &export.diagnostics {
        line.push_str(&format!(" — {diagnostic}"));
    }
    line
}

fn projected_line(projected: Option<usize>) -> String {
    match projected {
        Some(projected) => format!("{projected} projected"),
        None => "no projection".to_string(),
    }
}

fn disposition_line(disposition: &fiddle_core::RunDisposition) -> String {
    let mut line = format!(
        "{} ({} unfixed of {}, {} already fixed, {} deferred, {} attempted)",
        disposition.reason,
        disposition.verdicts,
        projected_line(disposition.projected),
        disposition.already_fixed.len(),
        disposition.deferred.len(),
        disposition.attempts.len(),
    );
    if let Some(branch) = &disposition.branch {
        line.push_str(&format!(", branch {branch}"));
    }
    if let Some(pull_request) = disposition.pull_request {
        line.push_str(&format!(", pull request #{pull_request}"));
    }
    if let Some(bound) = disposition.attempt_bound {
        line.push_str(&format!(
            ", {} attempts of {} spent",
            bound.spent, bound.bound
        ));
    }
    line
}

pub fn transcript_note(transcripts: &Transcripts) -> Option<String> {
    let wrote = transcripts.wrote();
    if !wrote.began() {
        return None;
    }
    let path = transcripts.path().display();
    let mut note = match &wrote.failure {
        Some(cause) => format!(
            "error: could not write the model transcript\n  transcript  = {path}\n  \
             cause       = {cause}"
        ),
        None => format!(
            "fiddle wrote the model transcript to {path}, as {} records\n\
             the transcript carries the project's content and the model's replies",
            wrote.records,
        ),
    };
    if wrote.dropped > 0 {
        note.push_str(&format!(
            "\nthe transcript reached its bound of {} bytes and dropped {} records",
            transcript::FILE_LIMIT_BYTES,
            wrote.dropped,
        ));
    }
    Some(note)
}

pub fn evidence_failure(report_dir: &Path, error: &EvidenceError) -> String {
    let headline = match error {
        EvidenceError::Journal { .. } => "could not record this attempt before executing it",
        EvidenceError::Write { .. } | EvidenceError::Render { .. } => {
            "could not publish the report bundle"
        }
    };
    format!(
        "error: {headline}\n  report.dir  = {}\n  cause       = {error}",
        report_dir.display(),
    )
}

fn outcome_line(outcome: &fiddle_core::RunOutcome) -> String {
    match outcome {
        fiddle_core::RunOutcome::Completed => "completed".to_string(),
        fiddle_core::RunOutcome::Suspended { reason } => format!("suspended — {reason}"),
        fiddle_core::RunOutcome::Retryable { reason } => format!("retryable — {reason}"),
        fiddle_core::RunOutcome::Rejected { findings } => {
            format!("rejected — {}", fiddle_core::joined(findings))
        }
        fiddle_core::RunOutcome::Failed { error } => format!("failed — {error}"),
    }
}

fn execution_line(execution: &CapabilityExecution) -> String {
    format!(
        "{} {} (evidence {})",
        execution.capability_id,
        execution.status,
        join_evidence(&execution.evidence)
    )
}

fn progress_line(entry: &ProgressEntry) -> String {
    format!(
        "{}/{} {} — {}",
        entry.capability_id, entry.stage, entry.status, entry.summary
    )
}

fn assessment_line(assessment: &CapabilityAssessment) -> String {
    match assessment {
        CapabilityAssessment::NotStarted { evidence } => {
            format!("not started (evidence {})", join_evidence(evidence))
        }
        CapabilityAssessment::Satisfied { evidence } => {
            format!("satisfied (evidence {})", join_evidence(evidence))
        }
        CapabilityAssessment::Blocked { reason, evidence } => {
            format!("blocked — {reason} (evidence {})", join_evidence(evidence))
        }
    }
}

fn next_action_line(next_action: &NextAction) -> String {
    match next_action {
        NextAction::Execute { capability_id } => format!("execute {capability_id}"),
        NextAction::Complete => "complete".to_string(),
        NextAction::Blocked { reason } => format!("blocked — {reason}"),
    }
}

fn join_evidence(evidence: &[fiddle_core::EvidenceRef]) -> String {
    if evidence.is_empty() {
        return "none".to_string();
    }
    evidence
        .iter()
        .map(|reference| reference.0.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn work_item_line(state: &WorkItemState) -> String {
    match &state.projected_status {
        Some(projected) => format!(
            "status \"{}\", state {}",
            state.status,
            work_state_word(&projected.state)
        ),
        None => format!("status \"{}\"", state.status),
    }
}

fn work_state_word(state: &WorkState) -> &'static str {
    match state {
        WorkState::Ready => "ready",
        WorkState::InProgress => "in progress",
        WorkState::InReview => "in review",
        WorkState::Blocked => "blocked",
        WorkState::Done => "done",
        WorkState::Unknown => "unknown",
    }
}

fn observation_line<T>(observed: &Observation<T>, describe: impl Fn(&T) -> String) -> String {
    match observed {
        Observation::Available { value, source, .. } => {
            format!("{} (from {source})", describe(value))
        }
        Observation::Unavailable { source, reason } => {
            format!("unavailable — {reason} (source {source})")
        }
        Observation::NotApplicable { reason } => format!("not applicable — {reason}"),
    }
}

pub fn refusal_published(work_item: &str, effect_id: &str, external_ref: Option<&str>) -> String {
    format!(
        "the refusal below was published on `{work_item}`\n  work_item   = {work_item}\n  \
         effect_id   = {effect_id}\n  comment     = {}",
        external_ref.unwrap_or("unnamed")
    )
}

pub fn refusal_unpublished(work_item: &str, cause: &dyn std::fmt::Display) -> String {
    format!(
        "error: the refusal below was not published on `{work_item}`, so the person who \
         filed it has been told nothing\n  work_item   = {work_item}\n  cause       = {cause}"
    )
}

pub fn diagnostic(error: &dyn miette::Diagnostic) -> String {
    let mut rendered = String::new();
    let handler = miette::GraphicalReportHandler::new()
        .with_theme(miette::GraphicalTheme::unicode_nocolor())
        .with_width(120)
        .with_wrap_lines(false);
    match handler.render_report(&mut rendered, error) {
        Ok(()) => rendered,
        Err(_) => format!("{error}"),
    }
}

const THE_TICKET_TEXT_THE_RULE_READ: &str = "The text on this issue that the rule read:";

const THE_MESSAGE_THE_MODEL_HOST_REPORTED: &str = "The message the model host reported:";

pub fn announcement_for(source: Source) -> &'static str {
    match source {
        Source::Ticket => THE_TICKET_TEXT_THE_RULE_READ,
        Source::ModelHost => THE_MESSAGE_THE_MODEL_HOST_REPORTED,
    }
}

pub fn announcing(quoted: &Quoted) -> String {
    format!("{} {}", announcement_for(quoted.source()), quoted.text())
}

pub fn quoted_from(refusal: &Refusal, source: Source) -> Option<&Quoted> {
    refusal
        .quoted
        .as_ref()
        .filter(|quoted| quoted.source() == source)
}

pub fn rule_that_failed(rule: &str) -> String {
    format!("The rule that failed: {rule}")
}

pub fn what_the_gate_found(found: &str) -> String {
    format!("What the gate found: {found}")
}

pub fn would_change_that(remedy: &str) -> String {
    format!("What would change that: {remedy}")
}

pub fn refusal_note(refusal: &Refusal) -> String {
    let mut told = vec![
        format!(
            "fiddle did not take `{}` on, and this comment is the whole reason.",
            refusal.work_item
        ),
        rule_that_failed(refusal.failed_rule),
        what_the_gate_found(&refusal.found),
        would_change_that(&refusal.remedy),
    ];
    if let Some(quoted) = quoted_from(refusal, Source::Ticket) {
        told.push(announcing(quoted));
    }
    told.join("\n")
}

pub fn opened_by_fiddle(
    reference: &fiddle_core::InvocationRef,
    project: &str,
    document: &Path,
) -> String {
    format!(
        "Opened by fiddle for {} in project {project}.\n\nThe steps this run took are the \
         steps {} names, in the order it names them.\n",
        reference.as_str(),
        document.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fiddle_core::{ProjectedStatus, SourceRef};

    const SOURCE: &str = "jira:IDENT-1";

    #[test]
    fn a_record_names_the_generation_of_each_output_it_lists() {
        use fiddle_core::{
            DefinitionDigest, Digest, GenerationId, NodeId, NodeKey, ProducerDigest,
        };
        use fiddle_runtime::factory::record::OutputBinding;
        let output = |generation: &[u8]| OutputView {
            binding: OutputBinding {
                key: NodeKey {
                    generation: GenerationId(Digest::of_fields("test.generation", &[generation])),
                    node: NodeId::parse("implement").unwrap(),
                    definition: DefinitionDigest(Digest::of_fields("test.definition", &[])),
                    input: Digest::of_fields("test.input", &[]),
                },
                producer: ProducerDigest(Digest::of_fields("test.producer", &[])),
                facts: vec![],
                artifacts: vec![],
                evidence: vec![],
            },
            invalid: None,
        };
        let outputs = vec![output(b"first"), output(b"second")];
        let generations: Vec<String> = outputs
            .iter()
            .map(|view| view.binding.key.generation.0.to_string())
            .collect();
        let text = record_human(&RecordView::Present {
            record_ref: "refs/fiddle/records/fiddle/meta/work".to_string(),
            revision: "0".repeat(40),
            outputs,
            slots: vec![],
            budget: None,
        });
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("node implement"))
            .collect();
        assert_eq!(lines.len(), 2, "{text}");
        for (line, generation) in lines.iter().zip(&generations) {
            assert!(
                line.contains(&format!("generation {generation} valid")),
                "{text}"
            );
        }
    }

    #[test]
    fn each_fact_state_renders_its_own_name() {
        let fact = |observed: Observed| Fact {
            fact: "fixture.text".to_string(),
            required_by: vec!["capability".to_string()],
            observed,
        };
        let bound = fiddle_core::FactBinding::observe("fixture.text", "r1", b"text")
            .expect("the binding derives");
        let rendered = fact_json(&fact(Observed::Bound(bound.clone())));
        assert_eq!(rendered["binding"]["source"], rendered["fact"]);
        let states: Vec<serde_json::Value> = [
            fact(Observed::Bound(bound)),
            fact(Observed::Unavailable("nothing is stored".to_string())),
            fact(Observed::Unlinked("no source".to_string())),
        ]
        .iter()
        .map(|fact| fact_json(fact)["state"].clone())
        .collect();
        assert_eq!(
            states,
            vec![
                serde_json::json!("bound"),
                serde_json::json!("unavailable"),
                serde_json::json!("unlinked"),
            ]
        );
    }

    const VERBATIM_STATUS: &str = "Awaiting Security Review";

    fn reported(work_item: WorkItemState) -> String {
        let reference: InvocationRef = SOURCE.parse().expect("the reference parses");
        let observed = WorkStateView::without_publication(
            Observation::Available {
                value: work_item,
                source: SourceRef(SOURCE.to_string()),
                revision: None,
            },
            Observation::NotApplicable {
                reason: "no tree was read".to_string(),
            },
        );
        let rendered = inspect_human(
            &reference,
            &observed,
            &CapabilityAssessment::NotStarted {
                evidence: Vec::new(),
            },
            &NextAction::Complete,
            None,
        );
        rendered
            .lines()
            .find_map(|line| line.trim_start().strip_prefix("work item   = "))
            .expect("the human rendering carries a work item line")
            .to_string()
    }

    fn projected(state: WorkState) -> WorkItemState {
        WorkItemState {
            id: "IDENT-1".to_string(),
            status: VERBATIM_STATUS.to_string(),
            projected_status: Some(ProjectedStatus {
                state,
                jira_status_id: "10001".to_string(),
                jira_status_name: VERBATIM_STATUS.to_string(),
                jira_status_category: "In Progress".to_string(),
            }),
            revision: None,
            labels: None,
            description: None,
            comments: None,
            issue_type: None,
            summary: None,
        }
    }

    #[test]
    fn the_human_work_item_line_carries_the_typed_state_beside_the_verbatim_status() {
        assert_eq!(
            reported(projected(WorkState::InReview)),
            format!("status \"{VERBATIM_STATUS}\", state in review (from {SOURCE})"),
            "the design asks the human line to print the typed state beside the \
             verbatim status, so a build that prints one without the other reds here"
        );
    }

    #[test]
    fn the_verbatim_status_is_reported_whole_and_is_not_the_typed_state_spelled_over() {
        let line = reported(projected(WorkState::InReview));

        assert!(
            line.contains(VERBATIM_STATUS),
            "ADR 077 asks for the source's own words, and `{VERBATIM_STATUS}` \
             is what the source said: {line}"
        );
        assert_ne!(
            VERBATIM_STATUS.to_lowercase(),
            "in review",
            "this fixture's verbatim status has to differ from the typed state's \
             spelling, or the assertion above holds for a build that prints the \
             typed state alone"
        );
    }

    #[test]
    fn the_human_work_item_line_carries_no_typed_state_when_the_source_projected_none() {
        let line = reported(WorkItemState {
            id: "IDENT-1".to_string(),
            status: VERBATIM_STATUS.to_string(),
            projected_status: None,
            revision: None,
            labels: None,
            description: None,
            comments: None,
            issue_type: None,
            summary: None,
        });

        assert_eq!(
            line,
            format!("status \"{VERBATIM_STATUS}\" (from {SOURCE})"),
            "an observation that carries no projection has no typed state to print, \
             so a build that prints an empty or placeholder one reds here"
        );
        assert!(
            !line.contains("state"),
            "`state` is the word the projected line uses, so its absence is what \
             separates the two cases: {line}"
        );
    }

    #[test]
    fn every_typed_state_reaches_the_human_line_in_a_word_of_its_own() {
        let mut seen: Vec<String> = Vec::new();

        for state in WorkState::ALL {
            let word = work_state_word(&state);
            assert!(
                !word.is_empty(),
                "{state:?} reaches the human line as nothing at all"
            );
            assert!(
                !seen.contains(&word.to_string()),
                "{state:?} reaches the human line as `{word}`, which another state \
                 already claimed, so the line cannot tell them apart"
            );
            seen.push(word.to_string());
        }
    }
}

#[cfg(test)]
mod completion_reports {
    use super::*;
    use fiddle_core::{DefinitionDigest, Digest, SourceRef};
    use fiddle_runtime::factory::artifact::{artifact_digest, ArtifactKind, ArtifactRef, ObjectId};
    use fiddle_runtime::factory::completion::{
        assess, CheckRun, CheckRuns, Declared, Evaluation, Evidence, Milestone, Publication,
        RunState, Verification,
    };
    use fiddle_runtime::factory::evaluation::{EvaluationBinding, Verdict};

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const CANDIDATE: &str = "3333333333333333333333333333333333333333";
    const OTHER: &str = "4444444444444444444444444444444444444444";
    const WORKFLOW: &str = ".github/workflows/ci.yml";

    fn artifact(object: &str) -> ArtifactRef {
        ArtifactRef {
            object: ObjectId::parse(object).unwrap(),
            digest: artifact_digest(ArtifactKind::Candidate, object.as_bytes()),
            kind: ArtifactKind::Candidate,
        }
    }

    fn checks(state: Option<RunState>) -> Observation<CheckRuns> {
        let source = SourceRef("test:workflow-runs".to_string());
        match state {
            None => Observation::Unavailable {
                source,
                reason: "the workflow run's jobs answered with no jobs array".to_string(),
            },
            Some(state) => Observation::Available {
                value: CheckRuns {
                    config: Digest::of_fields("test.ci.config", &[]),
                    runs: vec![CheckRun {
                        name: "build".to_string(),
                        head: ObjectId::parse(HEAD).unwrap(),
                        workflow: WORKFLOW.to_string(),
                        state,
                    }],
                },
                source,
                revision: Some(HEAD.to_string()),
            },
        }
    }

    fn completion(evaluated_object: &str, state: Option<RunState>) -> Completion {
        let candidate = artifact(CANDIDATE);
        let binding = EvaluationBinding {
            candidate: artifact(evaluated_object),
            requirements: Digest::of_fields("test.requirements", &[]),
            rules: Digest::of_fields("test.rules", &[]),
            validator: DefinitionDigest(Digest::of_fields("test.validator", &[])),
            environment: Digest::of_fields("test.environment", &[]),
        };
        let publication = Publication {
            candidate: candidate.clone(),
            head: ObjectId::parse(HEAD).unwrap(),
        };
        let observed = checks(state);
        let declared = Declared::new(
            Milestone::Verified,
            Some(Verification {
                workflow: WORKFLOW.to_string(),
                config: Digest::of_fields("test.ci.config", &[]),
                rules: vec!["build".to_string()],
            }),
        )
        .unwrap();
        assess(
            &declared,
            &Evidence {
                candidate: Some(&candidate),
                evaluation: Some(Evaluation {
                    binding: &binding,
                    verdict: &Verdict::Accepted,
                }),
                publication: Some(&publication),
                checks: Some(&observed),
                integration: None,
            },
        )
    }

    #[test]
    fn a_completion_reports_its_milestones_reason_and_exit_code() {
        let cases = [
            ("passed", completion(CANDIDATE, Some(RunState::Passed))),
            ("pending", completion(CANDIDATE, Some(RunState::Pending))),
            ("unreadable", completion(CANDIDATE, None)),
            ("failed", completion(CANDIDATE, Some(RunState::Failed))),
            ("unbound", completion(OTHER, Some(RunState::Passed))),
        ];
        let measured: serde_json::Map<String, serde_json::Value> = cases
            .iter()
            .map(|(case, completion)| {
                let report = completion_json(completion);
                (
                    case.to_string(),
                    serde_json::json!({
                        "declared": report["declared"],
                        "reached": report["reached"],
                        "code": report["reason"]["code"],
                        "exit": report["exit"],
                    }),
                )
            })
            .collect();
        assert_eq!(
            serde_json::Value::Object(measured),
            serde_json::json!({
                "passed": {"declared": "verified", "reached": "verified", "code": null, "exit": 0},
                "pending": {"declared": "verified", "reached": "published", "code": "awaiting_checks", "exit": 10},
                "unreadable": {"declared": "verified", "reached": "published", "code": "checks_unreadable", "exit": 11},
                "failed": {"declared": "verified", "reached": "published", "code": "checks_failed", "exit": 12},
                "unbound": {"declared": "verified", "reached": "produced", "code": "evaluation_unbound", "exit": 20},
            })
        );
        assert_eq!(
            completion_json(&cases[1].1)["outcome"],
            serde_json::json!({"suspended": {"reason": "awaiting_checks: build"}})
        );
    }

    #[test]
    fn the_human_line_names_the_declared_and_reached_milestones() {
        assert_eq!(
            completion_line(&completion(CANDIDATE, Some(RunState::Pending))),
            "declared verified, reached published: suspended — awaiting_checks: build"
        );
        assert_eq!(
            completion_line(&completion(CANDIDATE, Some(RunState::Passed))),
            "declared verified, reached verified: completed"
        );
    }
}
