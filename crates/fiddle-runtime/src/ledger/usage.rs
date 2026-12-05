#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallTokens {
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCall {
    pub agent: String,
    pub model: String,
    pub tokens: Option<CallTokens>,
    pub reported_usd: Option<f64>,
}

impl ModelCall {
    pub fn observed(
        agent: &str,
        model: &str,
        usage: &rig_core::completion::Usage,
        reported_usd: Option<f64>,
    ) -> Self {
        let counted = [
            usage.input_tokens,
            usage.output_tokens,
            usage.cached_input_tokens,
            usage.cache_creation_input_tokens,
            usage.reasoning_tokens,
        ]
        .iter()
        .any(|count| *count != 0);
        ModelCall {
            agent: agent.to_string(),
            model: model.to_string(),
            tokens: counted.then_some(CallTokens {
                input: usage.input_tokens,
                output: usage.output_tokens,
                reasoning: usage.reasoning_tokens,
                cache_read: usage.cached_input_tokens,
                cache_write: usage.cache_creation_input_tokens,
            }),
            reported_usd,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Calls {
    agent: String,
    model: String,
    held: std::sync::Arc<std::sync::Mutex<Held>>,
}

#[derive(Debug, Default)]
struct Held {
    calls: Vec<ModelCall>,
    envelopes: Vec<fiddle_core::Digest>,
}

impl Calls {
    pub fn new(agent: &str, model: &str) -> Option<Calls> {
        (!agent.is_empty() && !model.is_empty()).then(|| Calls {
            agent: agent.to_string(),
            model: model.to_string(),
            held: Default::default(),
        })
    }

    pub fn record(&self, usage: &rig_core::completion::Usage) {
        self.locked()
            .calls
            .push(ModelCall::observed(&self.agent, &self.model, usage, None));
    }

    pub fn opened(&self, envelope: fiddle_core::Digest) {
        self.locked().envelopes.push(envelope);
    }

    pub fn taken(&self) -> Vec<ModelCall> {
        self.locked().calls.clone()
    }

    pub fn envelopes(&self) -> Vec<fiddle_core::Digest> {
        self.locked().envelopes.clone()
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
