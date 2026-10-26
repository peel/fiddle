use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard};

use fiddle_core::Digest;
use rig_agent::agent::hook::{AgentHook, CompletionCall, CompletionCallAction, HookContext};

use crate::factory::context::{
    ranged, source_digest, ByteRange, ContextBound, RetrievalRefused, SourceRef,
};

pub const GRANT_DOMAIN: &str = "tool_grant";

pub const RETRIEVE_TOOL: &str = "retrieve_result";

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct NoProgressAllowance {
    pub max_repeated_queries: NonZeroU32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reuse {
    Reference,
    Resend,
}

impl Reuse {
    pub fn as_str(self) -> &'static str {
        match self {
            Reuse::Reference => "reference",
            Reuse::Resend => "resend",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error(
    "the no-progress allowance is exhausted: {allowance} read_file and search_files calls in \
     a row returned only evidence this attempt had already seen, so no further model request \
     is sent. The allowance is a bound on repeated search, and it does not show that the work \
     cannot be done"
)]
pub struct NoProgress {
    pub allowance: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VisibilityGrant(Digest);

impl VisibilityGrant {
    pub fn of(kind: &str, scope: &[u8]) -> VisibilityGrant {
        VisibilityGrant(Digest::of_fields(GRANT_DOMAIN, &[kind.as_bytes(), scope]))
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct CacheKey {
    pub tool: &'static str,
    pub args: String,
    pub grant: VisibilityGrant,
}

impl std::fmt::Debug for CacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheKey")
            .field("tool", &self.tool)
            .field("args", &source_digest(&self.args))
            .field("grant", &self.grant)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct Epoch(u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Observed {
    pub revision: Digest,
    pub epoch: Epoch,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Lookup {
    Fresh(SourceRef),
    Unchanged(SourceRef),
}

struct Answer {
    key: CacheKey,
    observed: Observed,
    source: SourceRef,
    text: String,
}

struct State {
    epoch: Epoch,
    answers: Vec<Answer>,
    retired: HashSet<(VisibilityGrant, Digest)>,
    seen: HashSet<Digest>,
    repeated: u32,
    exhausted: Option<NoProgress>,
}

struct Shared {
    allowance: NoProgressAllowance,
    reuse: Reuse,
    max_result_bytes: u64,
    state: Mutex<State>,
}

#[derive(Clone)]
pub struct ToolCache {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ToolCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state();
        f.debug_struct("ToolCache")
            .field("allowance", &self.shared.allowance)
            .field("reuse", &self.shared.reuse)
            .field("max_result_bytes", &self.shared.max_result_bytes)
            .field(
                "held",
                &state
                    .answers
                    .iter()
                    .map(|answer| answer.source.digest)
                    .collect::<Vec<_>>(),
            )
            .field("repeated", &state.repeated)
            .field("exhausted", &state.exhausted)
            .finish()
    }
}

pub fn unchanged_note(tool: &str, source: &SourceRef) -> String {
    format!(
        "[{tool} gave this same answer to this same call before, and the content it read has \
         not changed since. The answer is not sent again. It is digest `{}`, {} bytes, read at \
         content revision `{}`. Call {RETRIEVE_TOOL} with this digest to receive it, or give a \
         start and an end to receive a range of it. This note is not part of the answer.]",
        source.digest, source.bytes, source.revision
    )
}

impl ToolCache {
    pub fn for_attempt(allowance: NoProgressAllowance, bound: ContextBound) -> ToolCache {
        ToolCache::reusing(allowance, bound, Reuse::Reference)
    }

    pub fn reusing(allowance: NoProgressAllowance, bound: ContextBound, reuse: Reuse) -> ToolCache {
        ToolCache {
            shared: Arc::new(Shared {
                allowance,
                reuse,
                max_result_bytes: bound.max_result_bytes,
                state: Mutex::new(State {
                    epoch: Epoch(0),
                    answers: Vec::new(),
                    retired: HashSet::new(),
                    seen: HashSet::new(),
                    repeated: 0,
                    exhausted: None,
                }),
            }),
        }
    }

    pub fn allowance(&self) -> NoProgressAllowance {
        self.shared.allowance
    }

    pub fn reuse(&self) -> Reuse {
        self.shared.reuse
    }

    pub fn exhausted(&self) -> Option<NoProgress> {
        self.state().exhausted.clone()
    }

    pub fn epoch(&self) -> Epoch {
        self.state().epoch
    }

    pub fn changed(&self) {
        let mut state = self.state();
        state.epoch = Epoch(state.epoch.0.saturating_add(1));
    }

    pub fn answered(
        &self,
        key: CacheKey,
        observed: Observed,
        text: String,
        found_nothing: bool,
    ) -> Lookup {
        let digest = source_digest(&text);
        let grant = key.grant;
        let mut state = self.state();
        let held = state.answers.iter().position(|answer| answer.key == key);
        let lookup = match held {
            Some(at)
                if self.shared.reuse == Reuse::Reference
                    && state.answers[at].observed.revision == observed.revision
                    && state.answers[at].source.digest == digest =>
            {
                let answer = &mut state.answers[at];
                answer.observed.epoch = answer.observed.epoch.max(observed.epoch);
                Lookup::Unchanged(answer.source.clone())
            }
            _ => {
                let source = SourceRef {
                    name: format!("{} {}", key.tool, key.args),
                    revision: observed.revision.to_string(),
                    digest,
                    bytes: text.len() as u64,
                };
                let answer = Answer {
                    key,
                    observed,
                    source: source.clone(),
                    text,
                };
                if let Some(at) = held {
                    let replaced = std::mem::replace(&mut state.answers[at], answer);
                    if replaced.source.digest != digest {
                        state.retired.insert((grant, replaced.source.digest));
                    }
                } else {
                    state.answers.push(answer);
                }
                Lookup::Fresh(source)
            }
        };
        self.tracked(&mut state, digest, found_nothing);
        lookup
    }

    fn tracked(&self, state: &mut State, digest: Digest, found_nothing: bool) {
        if !found_nothing && state.seen.insert(digest) {
            state.repeated = 0;
            return;
        }
        state.repeated = state.repeated.saturating_add(1);
        let allowance = self.shared.allowance.max_repeated_queries.get();
        if state.repeated >= allowance && state.exhausted.is_none() {
            state.exhausted = Some(NoProgress { allowance });
        }
    }

    pub fn retrieve(
        &self,
        digest: Digest,
        grant: VisibilityGrant,
        start: Option<u64>,
        end: Option<u64>,
    ) -> Result<String, RetrievalRefused> {
        let state = self.state();
        let held = state
            .answers
            .iter()
            .filter(|answer| answer.key.grant == grant && answer.source.digest == digest)
            .max_by_key(|answer| answer.observed.epoch);
        let answer = match held {
            Some(answer) if answer.observed.epoch == state.epoch => answer,
            Some(_) => return Err(RetrievalRefused::Stale { digest }),
            None if state.retired.contains(&(grant, digest)) => {
                return Err(RetrievalRefused::Stale { digest })
            }
            None => return Err(RetrievalRefused::Unknown { digest }),
        };
        let range = ByteRange {
            start: start.unwrap_or(0),
            end: end.unwrap_or(answer.source.bytes),
        };
        ranged(
            &answer.source,
            &answer.text,
            range,
            self.shared.max_result_bytes,
        )
        .map(str::to_string)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl AgentHook for ToolCache {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        _event: CompletionCall<'_>,
    ) -> CompletionCallAction {
        match self.exhausted() {
            Some(exhausted) => CompletionCallAction::Stop(exhausted.to_string()),
            None => CompletionCallAction::Continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(allowance: u32) -> ToolCache {
        ToolCache::for_attempt(
            NoProgressAllowance {
                max_repeated_queries: NonZeroU32::new(allowance).unwrap(),
            },
            ContextBound {
                max_prompt_tokens: 1024,
                max_result_bytes: 64,
            },
        )
    }

    fn key(args: &str) -> CacheKey {
        CacheKey {
            tool: "search_files",
            args: args.to_string(),
            grant: VisibilityGrant::of("workspace", b"one"),
        }
    }

    fn revision(text: &str) -> Observed {
        Observed {
            revision: source_digest(text),
            epoch: Epoch(0),
        }
    }

    fn grant() -> VisibilityGrant {
        key("").grant
    }

    #[test]
    fn the_same_key_at_the_same_revision_is_unchanged_and_a_new_revision_is_fresh() {
        let held = cache(5);
        let first = held.answered(key("a"), revision("one"), "answer".to_string(), false);
        let again = held.answered(key("a"), revision("one"), "answer".to_string(), false);
        let moved = held.answered(key("a"), revision("two"), "answer".to_string(), false);
        assert!(matches!(first, Lookup::Fresh(_)));
        assert!(matches!(again, Lookup::Unchanged(_)));
        assert!(
            matches!(moved, Lookup::Fresh(_)),
            "a new content revision is read fresh even when its answer is the same bytes"
        );
    }

    #[test]
    fn a_resending_cache_sends_a_repeat_whole_and_still_counts_it_against_the_allowance() {
        let held = ToolCache::reusing(
            NoProgressAllowance {
                max_repeated_queries: NonZeroU32::new(2).unwrap(),
            },
            ContextBound {
                max_prompt_tokens: 1024,
                max_result_bytes: 64,
            },
            Reuse::Resend,
        );
        let first = held.answered(key("a"), revision("one"), "answer".to_string(), false);
        let again = held.answered(key("a"), revision("one"), "answer".to_string(), false);
        assert!(matches!(first, Lookup::Fresh(_)));
        assert!(
            matches!(again, Lookup::Fresh(_)),
            "a resending cache answers a repeat with the whole result"
        );
        assert_eq!(held.exhausted(), None);
        held.answered(key("a"), revision("one"), "answer".to_string(), false);
        assert_eq!(held.exhausted(), Some(NoProgress { allowance: 2 }));
    }

    #[test]
    fn new_evidence_resets_the_tracker_and_repeats_exhaust_it_at_the_allowance() {
        let held = cache(2);
        held.answered(key("a"), revision("one"), "first".to_string(), false);
        held.answered(key("a"), revision("one"), "first".to_string(), false);
        assert_eq!(held.exhausted(), None);
        held.answered(key("b"), revision("one"), "second".to_string(), false);
        held.answered(key("b"), revision("one"), "second".to_string(), false);
        assert_eq!(held.exhausted(), None, "new evidence reset the tracker");
        held.answered(key("a"), revision("one"), "first".to_string(), false);
        assert_eq!(held.exhausted(), Some(NoProgress { allowance: 2 }));
    }

    #[test]
    fn searches_that_find_nothing_are_no_evidence_even_when_each_asks_for_something_new() {
        let held = cache(3);
        for asked in ["a", "b", "c"] {
            held.answered(
                key(asked),
                revision("one"),
                format!("nothing holds {asked}"),
                true,
            );
        }
        assert_eq!(held.exhausted(), Some(NoProgress { allowance: 3 }));
    }

    #[test]
    fn a_replaced_answer_is_stale_and_a_foreign_digest_is_unknown() {
        let held = cache(5);
        let Lookup::Fresh(old) = held.answered(key("a"), revision("one"), "old".to_string(), false)
        else {
            panic!("the first answer is fresh");
        };
        held.answered(key("a"), revision("two"), "new".to_string(), false);
        assert_eq!(
            held.retrieve(old.digest, grant(), None, None),
            Err(RetrievalRefused::Stale { digest: old.digest })
        );
        let foreign = source_digest("never answered");
        assert_eq!(
            held.retrieve(foreign, grant(), None, None),
            Err(RetrievalRefused::Unknown { digest: foreign })
        );
    }

    #[test]
    fn a_retrieval_over_the_result_bound_is_refused() {
        let held = cache(5);
        let long = "x".repeat(100);
        let Lookup::Fresh(source) = held.answered(key("a"), revision("one"), long, false) else {
            panic!("the first answer is fresh");
        };
        assert!(matches!(
            held.retrieve(source.digest, grant(), None, None),
            Err(RetrievalRefused::OverResultBound { .. })
        ));
        assert_eq!(
            held.retrieve(source.digest, grant(), Some(0), Some(64)),
            Ok("x".repeat(64))
        );
    }

    #[test]
    fn a_change_makes_every_held_answer_stale_until_a_lookup_sees_it_again() {
        let held = cache(5);
        let Lookup::Fresh(source) = held.answered(key("a"), revision("one"), "kept".into(), false)
        else {
            panic!("the first answer is fresh");
        };
        held.changed();
        assert_eq!(
            held.retrieve(source.digest, grant(), None, None),
            Err(RetrievalRefused::Stale {
                digest: source.digest
            })
        );
        let seen_again = Observed {
            epoch: held.epoch(),
            ..revision("one")
        };
        held.answered(key("a"), seen_again, "kept".into(), false);
        assert_eq!(
            held.retrieve(source.digest, grant(), None, None),
            Ok("kept".to_string())
        );
    }
}
