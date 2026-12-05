use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rig_core::completion::message::AssistantContent;
use rig_core::completion::{
    CompletionError, CompletionModel, CompletionRequest, CompletionResponse,
};
use rig_core::streaming::StreamingCompletionResponse;

use crate::agent::transcript::{Record, Transcripts, RECEIVED, SENT, SPENT};
use crate::gateway::{Protocol, Redaction, Transport};

#[derive(Clone, Default)]
pub struct Recorder {
    held: Option<Held>,
}

#[derive(Clone)]
struct Held {
    transcripts: Transcripts,
    redaction: Redaction,
    turns: Arc<AtomicU64>,
}

impl Recorder {
    pub fn off() -> Recorder {
        Recorder::default()
    }

    pub fn into(transcripts: Transcripts, redaction: Redaction) -> Recorder {
        Recorder {
            held: Some(Held {
                transcripts,
                redaction,
                turns: Arc::new(AtomicU64::new(0)),
            }),
        }
    }

    pub fn wrap<M>(&self, model: M) -> Recorded<M> {
        Recorded {
            model,
            recorder: self.clone(),
        }
    }
}

#[derive(Clone)]
pub struct Recorded<M> {
    model: M,
    recorder: Recorder,
}

impl<M: Transport> Transport for Recorded<M> {
    fn protocol(&self) -> Protocol {
        self.model.protocol()
    }
}

fn received(turn: u64, block: &AssistantContent) -> Record {
    let record = Record::of(RECEIVED).number("turn", turn);
    match block {
        AssistantContent::Text(text) => record.text("text", &text.text),
        AssistantContent::ToolCall(call) => record
            .text("tool", &call.function.name)
            .text("args", &call.function.arguments.to_string()),
        AssistantContent::Reasoning(reasoning) => record.text(
            "reasoning",
            &serde_json::to_string(reasoning).unwrap_or_default(),
        ),
        AssistantContent::Image(_) => record.text("image", "an image block"),
    }
}

impl<M> CompletionModel for Recorded<M>
where
    M: CompletionModel,
{
    type Response = M::Response;
    type StreamingResponse = M::StreamingResponse;
    type Client = M::Client;

    fn make(client: &Self::Client, model: impl Into<String>) -> Self {
        Recorder::off().wrap(M::make(client, model))
    }

    async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse<Self::Response>, CompletionError> {
        let Some(Held {
            transcripts,
            redaction,
            turns,
        }) = &self.recorder.held
        else {
            return self.model.completion(request).await;
        };
        let turn = turns.fetch_add(1, Ordering::Relaxed) + 1;
        transcripts.append(
            redaction,
            Record::of(SENT).number("turn", turn).text(
                "request",
                &serde_json::to_string(&request).unwrap_or_default(),
            ),
        );
        let answered = self.model.completion(request).await;
        if let Ok(response) = &answered {
            transcripts.append(
                redaction,
                Record::of(SPENT)
                    .number("turn", turn)
                    .number("input_tokens", response.usage.input_tokens)
                    .number("output_tokens", response.usage.output_tokens)
                    .number("cache_read_tokens", response.usage.cached_input_tokens)
                    .number(
                        "cache_write_tokens",
                        response.usage.cache_creation_input_tokens,
                    ),
            );
            for block in response.choice.iter() {
                transcripts.append(redaction, received(turn, block));
            }
        }
        answered
    }

    async fn stream(
        &self,
        request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse<Self::StreamingResponse>, CompletionError> {
        self.model.stream(request).await
    }

    fn composes_native_output_with_tools(&self) -> bool {
        self.model.composes_native_output_with_tools()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::transcript::tests_support::lines;
    use rig_core::completion::CompletionModel;
    use rig_core::test_utils::{MockCompletionModel, MockTurn};

    const SECRET: &str = "sk-exchange-secret-must-not-appear-71a9";

    #[tokio::test]
    async fn one_request_writes_what_was_sent_spent_and_received() {
        let dir = tempfile::tempdir().unwrap();
        let transcripts = Transcripts::under(dir.path(), "exchange");
        let recorder = Recorder::into(transcripts.clone(), Redaction::of(SECRET));
        let model = recorder.wrap(MockCompletionModel::new([MockTurn::text("the answer")]));
        let request = model
            .completion_request(format!("the question, with {SECRET}"))
            .max_tokens(64)
            .build();
        model.completion(request).await.unwrap();
        let written = lines(transcripts.path());
        let kinds: Vec<&str> = written
            .iter()
            .filter_map(|line| line["record"].as_str())
            .collect();
        assert_eq!(kinds, vec![SENT, SPENT, RECEIVED], "{written:#?}");
        assert_eq!(written[2]["text"], serde_json::json!("the answer"));
        assert!(written[0].to_string().contains("the question, with"));
        assert!(written
            .iter()
            .all(|line| !line.to_string().contains(SECRET)));

        let off = Recorder::off().wrap(MockCompletionModel::new([MockTurn::text("unseen")]));
        let request = off.completion_request("unseen").max_tokens(64).build();
        let answered = off.completion(request).await.unwrap();
        assert!(off.recorder.held.is_none(), "an off recorder holds no file");
        assert_eq!(
            answered.choice.first(),
            AssistantContent::text("unseen"),
            "an off recorder passes the answer through"
        );
    }

    #[tokio::test]
    async fn every_wrapper_of_one_recorder_counts_turns_in_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let transcripts = Transcripts::under(dir.path(), "turns");
        let recorder = Recorder::into(transcripts.clone(), Redaction::of(SECRET));
        for answer in ["first", "second", "third"] {
            let model = recorder.wrap(MockCompletionModel::new([MockTurn::text(answer)]));
            let request = model.completion_request(answer).max_tokens(64).build();
            model.completion(request).await.unwrap();
        }
        let turns: Vec<u64> = lines(transcripts.path())
            .iter()
            .filter(|line| line["record"] == serde_json::json!(SENT))
            .filter_map(|line| line["turn"].as_u64())
            .collect();
        assert_eq!(turns, vec![1, 2, 3], "three wrappers share one count");
    }
}
