# 097 — An agent profile changes the producer and never the acceptance

Status: accepted
Cites: crates/fiddle-runtime/src/factory/agent_profile.rs, crates/fiddle-runtime/src/factory/worker.rs, crates/fiddle-runtime/src/cve/factory.rs, crates/fiddle-cli/src/factory.rs, crates/fiddle-cli/src/factory/cve.rs, docs/factory/profile-pilot-results.md, AgentProfile, Approval, Profiles, Selected, ProfileRefusal, DevelopmentFeedback, TerminalKind, IsolationProfile, pilot_profiles, selected_profile, separate_approved_feedback_cadence_from_mandatory_acceptance, model_output_cannot_promote_a_profile_or_move_a_revision, permit_typed_terminal_results_across_supported_transports, the_cve_gate_selects_only_the_pilot_profiles_it_can_run, validate_confined_prerequisites_without_silent_fallback

## Context

`fiddle-cezi`, task 9.g of epic `fiddle-uk8f`. Epic `fiddle-uk8f` compares producer profiles before it chooses a default: guides, and when feedback arrives. A profile that could add a tool, skip a check or weaken the review would make a cheap arm look good by accepting weaker work.

## Decision

**Approve each `AgentProfile` against the acceptance digest of the gate, and refuse a profile that offers a tool, a sensor or a repair the capability does not approve. Keep `IsolationProfile` a separate, required key. Never promote a profile from model output or from a pilot.**

`DevelopmentFeedback` is `FinalGate`, `OnDemand` or `OnFailure`. Only `OnDemand` names sensors (`ProfileRefusal::Withheld`). Only `OnFailure` allows repairs, and it needs at least one (`ProfileRefusal::Cadence`). A profile approved against another gate is refused at registration and at admission (`ProfileRefusal::Gate`, `admit` in `Selected`). An agent ends with one `TerminalKind`: `Finished`, `NoChange`, `NeedsInput` or `Rejected`, each with a typed payload.

## Consequences

- Every profile passes the same final gate. `separate_approved_feedback_cadence_from_mandatory_acceptance` holds that all three cadences run the final gate and that a weaker gate is refused. `model_output_cannot_promote_a_profile_or_move_a_revision` holds that model output changes neither the default profile nor a revision. `permit_typed_terminal_results_across_supported_transports` holds that the four terminal values are accepted and that an invalid payload is refused.
- `selected_profile` refuses a profile with guides or with feedback other than `FinalGate` when the gate links no developer. The `fiddle.cve` gate approves the four pilot arms of `pilot_profiles` and links no developer, so `run` accepts only `current` and `minimal` there (`the_cve_gate_selects_only_the_pilot_profiles_it_can_run`). The `toil`, `github.pull_request` and `fiddle.brief` gates approve only `current`.
- The only measured comparison is paid run 8 in `docs/factory/profile-pilot-results.md`: 2 of 6 case kinds, 16 trials, 15 accepted. Every interval overlaps, so no arm is shown better. No retry ran in that run, so it does not measure `OnFailure`. What was given up: an economic default. The default stays `current`.
- `IsolationProfile::Confined` checks its prerequisites with no fallback to the host (`validate_confined_prerequisites_without_silent_fallback`), and then the run refuses. A profile therefore gets no confinement in this build.
