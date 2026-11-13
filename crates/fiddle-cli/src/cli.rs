use clap::builder::TypedValueParser;
use clap::{Parser, Subcommand};
use fiddle_core::Mode;
use std::path::PathBuf;

pub const FIDDLE_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("FIDDLE_SOURCE_REVISION"),
    ")"
);

pub fn fiddle_version() -> &'static str {
    FIDDLE_VERSION
}

#[derive(Parser)]
#[command(name = "fiddle", version = fiddle_version(), disable_version_flag = false)]
pub struct Cli {
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        default_value = "fiddle.toml",
        help = "Path to the fiddle configuration document.",
        long_help = "Path to the fiddle configuration document.\n\nGlobal, because every command \
                     that acts on a project needs the same document; only its default location is \
                     a convention."
    )]
    pub config: PathBuf,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(about = "Work with the fiddle configuration document.")]
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },

    #[command(
        about = "Run a profile pilot on a fixed local corpus, under the operator's approved total.",
        long_about = "Run a profile pilot on a fixed local corpus, under the operator's approved \
                      total.\n\nPaid: every trial sends model requests through [agent]. The \
                      command refuses with exit 2, before any request, unless \
                      FIDDLE_PILOT_MAX_CALLS, FIDDLE_PILOT_MAX_TOKENS and \
                      FIDDLE_PILOT_MAX_COST_MICROS equal the manifest total. It never promotes \
                      a profile."
    )]
    Pilot {
        #[arg(long, value_name = "MANIFEST", help = "The versioned pilot manifest.")]
        manifest: PathBuf,

        #[arg(
            long,
            value_name = "DIR",
            help = "An empty directory that keeps every trial report and the comparison."
        )]
        evidence: PathBuf,

        #[arg(
            long,
            value_name = "DIR",
            help = "The checkout the corpus file's fixture paths are relative to."
        )]
        root: PathBuf,

        #[arg(
            long,
            help = "Keep every model request and response under <evidence>/capture: the status, \
                    the headers but no credential or cookie, and the bodies, with the key \
                    scrubbed."
        )]
        capture: bool,
    },

    #[command(about = "Amend the budget account of an observed factory generation.")]
    Budget {
        #[command(subcommand)]
        action: BudgetCommand,
    },

    #[command(
        about = "Report what fiddle observes about an invocation, without changing it.",
        long_about = "Report what fiddle observes about an invocation, without changing it.\n\n\
                      Read-only by contract: `inspect` never writes fixture state and never \
                      publishes a report bundle."
    )]
    Inspect {
        #[arg(
            value_name = "INVOCATION_REF",
            help = "The work to inspect, as `<scheme>:<value>` — for example \
                    `beans:fiddle-m0-demo`. A scheme that finds its own work stands alone and \
                    takes no value: `cve` scans the configured image and inspects what it finds."
        )]
        invocation_ref: String,

        #[arg(
            long,
            value_name = "CAPABILITY_ID",
            help = "Report the plan for one capability id rather than for the one the reference's \
                    scheme implies. The same ids, the same default and the same refusals as \
                    `run --capability`, so over a `pr` reference only `pull_request` is \
                    reported; an unknown id is a usage error."
        )]
        capability: Option<String>,

        #[arg(
            long,
            value_name = "JSON",
            help = "The boundary input of a factory capability, as one JSON value. Read only \
                    when the document selects `[factory] mode = \"observed\"`; any other \
                    document refuses it."
        )]
        input: Option<String>,

        #[arg(
            long,
            help = "Emit the machine-readable payload instead of the human summary."
        )]
        json: bool,
    },

    #[command(
        about = "Execute the plan fiddle derives for an invocation.",
        long_about = "Execute the plan fiddle derives for an invocation.\n\nThe only command that \
                      changes anything. What it may do is decided by the same derivation \
                      `inspect` reports, so a run over work that is already accounted for \
                      completes without executing."
    )]
    Run {
        #[arg(
            value_name = "INVOCATION_REF",
            help = "The work to run, as `<scheme>:<value>` — for example `beans:fiddle-m0-demo`. \
                    A scheme that finds its own work stands alone and takes no value: `cve` scans \
                    the configured image and runs what it finds."
        )]
        invocation_ref: String,

        #[arg(
            long,
            value_name = "MODE",
            default_value_t = Mode::Unattended,
            value_parser = clap::builder::PossibleValuesParser::new(Mode::NAMES)
                .map(|value| value.parse::<Mode>().expect("clap restricts this to a known mode")),
            help = "Whether a human is available to decide. Nothing branches on the value: the \
                    one decision point this build has is `propose_change`'s, and it asks its \
                    question whether or not a human was declared to be waiting. So both modes \
                    execute identically, and the mode is recorded in what the run publishes \
                    rather than acted on.",
        )]
        mode: Mode,

        #[arg(
            long,
            value_name = "CAPABILITY_ID",
            help = "Restrict execution to one capability id. Absent selects what the \
                    reference's scheme implies, one row per scheme: `beans` -> `stub_mark`, \
                    `jira` -> `toil`, `scheduled` -> `stub_mark`, `scanner` -> `stub_mark`, \
                    `cve` -> `cve_mitigate`, `pr` -> `pull_request`. So a `jira` reference with no flag does not mark: \
                    it qualifies the ticket against the toil gate and, if the gate admits it, \
                    runs a model-driven agent that commits, pushes, opens a pull request, links \
                    it onto the ticket and sets the ticket to In Review. A `pr` reference runs \
                    only `pull_request`, and any other id over it exits 2 before any request. An \
                    unknown id is a usage error, never a silent no-op."
        )]
        capability: Option<String>,

        #[arg(
            long,
            value_name = "JSON",
            help = "The boundary input of a factory capability, as one JSON value. Read only \
                    when the document selects `[factory] mode = \"observed\"`; any other \
                    document refuses it."
        )]
        input: Option<String>,

        #[arg(
            long,
            help = "Emit the machine-readable payload instead of the human summary."
        )]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum BudgetCommand {
    #[command(
        about = "Raise the limits of an observed generation's budget account.",
        long_about = "Raise the limits of an observed generation's budget account.\n\nWrites one \
                      amendment that names its operator and its reason into the record. An \
                      amendment raises at least one limit and lowers none; a run never raises \
                      them itself."
    )]
    Raise {
        #[arg(
            value_name = "INVOCATION_REF",
            help = "The work whose generation account to raise."
        )]
        invocation_ref: String,

        #[arg(
            long,
            value_name = "CAPABILITY_ID",
            help = "The factory capability the generation runs."
        )]
        capability: Option<String>,

        #[arg(
            long,
            value_name = "JSON",
            help = "The boundary input of the generation, as one JSON value."
        )]
        input: Option<String>,

        #[arg(long, value_name = "NAME", help = "Who approves the increase.")]
        operator: String,

        #[arg(long, value_name = "TEXT", help = "Why the increase is approved.")]
        reason: String,

        #[arg(long, value_name = "CALLS", help = "The new call limit.")]
        max_calls: Option<u64>,

        #[arg(long, value_name = "TOKENS", help = "The new processed-token limit.")]
        max_processed_tokens: Option<u64>,

        #[arg(long, value_name = "MICROS", help = "The new money limit, in micros.")]
        max_cost_micros: Option<u64>,

        #[arg(
            long,
            value_name = "DURATION",
            help = "A new deadline, counted from now, such as `2h`."
        )]
        deadline: Option<String>,

        #[arg(
            long,
            help = "Emit the machine-readable payload instead of the human summary."
        )]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    #[command(about = "Load `--config` and report whether it satisfies the strict schema.")]
    Check {
        #[arg(
            long,
            help = "Emit the machine-readable payload instead of the human summary."
        )]
        json: bool,

        #[arg(
            long,
            help = "Also refuse a document the named capability could not run. Without it \
                    this command answers about the schema alone, which is a weaker question \
                    than whether a run would start."
        )]
        capability: Option<String>,
    },
}
