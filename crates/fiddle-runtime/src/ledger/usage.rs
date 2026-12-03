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
