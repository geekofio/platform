use std::fmt;

use anthropic::types::beta::messages::{BetaContentBlock, BetaMessage, BetaStopReason};

use crate::cost::{self, Floor};
use crate::{Config, Cost, ModelError, Usage};

/// Why the model stopped. `Other` must be handled: it is never a finished answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    StopSequence,
    /// The only reason at which the tool calls in the reply may be run.
    ToolUse,
    PauseTurn,
    Refusal,
    ModelContextWindowExceeded,
    Other(String),
}

fn stop_reason(reason: &BetaStopReason) -> StopReason {
    match reason.as_str() {
        "end_turn" => StopReason::EndTurn,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "tool_use" => StopReason::ToolUse,
        "pause_turn" => StopReason::PauseTurn,
        "refusal" => StopReason::Refusal,
        "model_context_window_exceeded" => StopReason::ModelContextWindowExceeded,
        other => StopReason::Other(other.to_owned()),
    }
}

pub struct Reply {
    /// Empty after a refusal: whatever was written before one is not an answer.
    pub content: Vec<BetaContentBlock>,
    pub stop_reason: StopReason,
    /// The model that answered, which after a fallback is not the one asked for.
    pub model: String,
    pub usage: Usage,
    pub cost: Cost,
    pub request_id: Option<String>,
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reply")
            .field("blocks", &self.content.len())
            .field("stop_reason", &self.stop_reason)
            .field("model", &self.model)
            .field("usage", &self.usage)
            .field("cost", &self.cost)
            .field("request_id", &self.request_id)
            .finish()
    }
}

/// Only the API's own ids, so that nothing else a server sends is carried into logs.
pub(crate) fn request_id(id: Option<&str>) -> Option<String> {
    id.filter(|id| {
        id.len() <= 128
            && id
                .strip_prefix("req_")
                .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    })
    .map(str::to_owned)
}

// What a model wrote before handing over to another is not to be run or sent back.
fn after_fallback(content: Vec<BetaContentBlock>) -> Vec<BetaContentBlock> {
    let last = content
        .iter()
        .rposition(|block| matches!(block, BetaContentBlock::Fallback(_)));
    content
        .into_iter()
        .enumerate()
        .filter(|(index, block)| {
            last.is_none_or(|last| *index >= last)
                || !matches!(
                    block,
                    BetaContentBlock::ToolUse(_)
                        | BetaContentBlock::Thinking(_)
                        | BetaContentBlock::RedactedThinking(_)
                )
        })
        .map(|(_, block)| block)
        .collect()
}

pub(crate) fn read(
    message: BetaMessage,
    request_id: Option<String>,
    config: &Config,
    floor: Floor,
) -> Result<Reply, ModelError> {
    let named = message.model.as_str();
    let (cost, usage) = cost::price(
        &message.usage,
        named,
        &config.models,
        config.ceiling_price,
        floor,
    )
    .ok_or(ModelError::CostOverflow)?;
    let Some(reason) = message.stop_reason.as_ref().map(stop_reason) else {
        return Err(ModelError::Unusable {
            cost,
            usage,
            request_id,
        });
    };
    let model = cost::answering_model(&message.usage, message.model.as_str());
    let content = if reason == StopReason::Refusal {
        Vec::new()
    } else {
        after_fallback(message.content)
    };
    Ok(Reply {
        content,
        stop_reason: reason,
        model,
        usage,
        cost,
        request_id,
    })
}

#[cfg(test)]
mod tests {
    use anthropic::types::beta::messages::BetaMessage;
    use serde_json::json;

    use super::{read, request_id};
    use crate::ModelError;
    use crate::cost::Floor;

    #[test]
    fn a_cost_too_large_to_hold_is_an_error_of_its_own() {
        let mut config = crate::client::tests::config("unread.pem".into());
        config.ceiling_price = u64::MAX;
        config.models[0].prices.input = u64::MAX;
        let message: BetaMessage = serde_json::from_value(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-haiku-5-5",
            "content": [],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {"input_tokens": i64::MAX, "output_tokens": 0},
        }))
        .unwrap();
        let floor = Floor {
            request_bytes: 1,
            max_output: 1,
        };
        let error = read(message, None, &config, floor).unwrap_err();
        assert_eq!(error, ModelError::CostOverflow);
        assert!(error.may_have_been_billed());
    }

    #[test]
    fn only_the_apis_own_request_ids_are_kept() {
        let longest = format!("req_{}", "a".repeat(124));
        for kept in ["req_01Ab_9", "req_", longest.as_str()] {
            assert_eq!(request_id(Some(kept)).as_deref(), Some(kept));
        }
        let long = format!("{longest}a");
        for dropped in [
            "sk-ant-oat01-x",
            "req-1",
            "req_1 x",
            "01_req_",
            long.as_str(),
        ] {
            assert_eq!(request_id(Some(dropped)), None);
        }
        assert_eq!(request_id(None), None);
    }
}
