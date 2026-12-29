use std::fmt;

use anthropic::types::beta::messages::{BetaContentBlock, BetaMessage, BetaStopReason};
use serde_json::Value;

use crate::cost::{self, Tariff};
use crate::{Config, Cost, ModelError, ReportedOutput, Usage};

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
    pub(crate) content: Vec<BetaContentBlock>,
    pub stop_reason: StopReason,
    /// The model that answered, which after a fallback is not the one asked for.
    pub model: String,
    /// Whether another model took over from the one asked for. Ask this and not `content`, which
    /// holds no marker after a refusal, or when the API went straight to the other model.
    pub fallback_answered: bool,
    pub usage: Usage,
    pub cost: Cost,
    pub request_id: Option<String>,
    reported_output: Option<ReportedOutput>,
}

impl Reply {
    /// What the model wrote. It cannot be changed here, because `reported_output` belongs to it.
    ///
    /// After a fallback, only the last handover marker and what follows it: everything an earlier
    /// model wrote is dropped, so the text can begin in the middle of a sentence. Empty after a
    /// refusal, markers included: whatever was written before one is not an answer.
    pub fn content(&self) -> &[BetaContentBlock] {
        &self.content
    }

    /// The count to send back with this content, and to keep with it in a durable record, not
    /// `usage.output`. None when the token counts are not known well enough.
    ///
    /// It belongs to `content` as this crate gave it: changing that content, or sending the count
    /// with other content, voids it.
    pub fn reported_output(&self) -> Option<ReportedOutput> {
        self.reported_output
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reply")
            .field("blocks", &self.content.len())
            .field("stop_reason", &self.stop_reason)
            .field("model", &self.model)
            .field("fallback_answered", &self.fallback_answered)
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

// Nothing a model wrote before it declined is kept. The block that marks the handover stays,
// because the API wants it back.
fn after_fallback(mut content: Vec<BetaContentBlock>) -> Vec<BetaContentBlock> {
    let last = content
        .iter()
        .rposition(|block| matches!(block, BetaContentBlock::Fallback(_)));
    content.split_off(last.unwrap_or(0))
}

// serde_json reads an object with one of these keys as something else when a feature that other
// crates switch on is present.
const RESERVED_KEYS: [&str; 2] = [
    "$serde_json::private::RawValue",
    "$serde_json::private::Number",
];

// Iterative, because the value is as deep as the model made it.
fn has_reserved_key(value: &Value) -> bool {
    let mut open = vec![value];
    while let Some(value) = open.pop() {
        match value {
            Value::Array(items) => open.extend(items),
            Value::Object(map) => {
                if map.keys().any(|key| RESERVED_KEYS.contains(&key.as_str())) {
                    return true;
                }
                open.extend(map.values());
            }
            _ => {}
        }
    }
    false
}

// An input that is not an object is also what the SDK makes of a lone number key.
pub(crate) fn unsafe_call(block: &BetaContentBlock) -> bool {
    matches!(block, BetaContentBlock::ToolUse(call)
        if !call.input.is_object() || has_reserved_key(&call.input))
}

pub(crate) fn read(
    message: BetaMessage,
    request_id: Option<String>,
    config: &Config,
    bound: u64,
) -> Result<Reply, ModelError> {
    let tariff = Tariff {
        table: &config.models,
        ceiling: config.ceiling_price,
        asked_global: config.inference_geo == "global",
        fast_factor: config.fast_mode_factor,
        bound,
    };
    let (cost, usage, output) = cost::price(&message.usage, message.model.as_str(), tariff)
        .ok_or(ModelError::CostOverflow)?;
    let Some(reason) = message.stop_reason.as_ref().map(stop_reason) else {
        return Err(ModelError::Unusable {
            cost,
            usage,
            request_id,
        });
    };
    let model = cost::answering_model(&message.usage, message.model.as_str());
    let marked = message
        .content
        .iter()
        .any(|block| matches!(block, BetaContentBlock::Fallback(_)));
    let fallback_answered = marked || cost::fell_back(&message.usage);
    let content = if reason == StopReason::Refusal {
        Vec::new()
    } else {
        after_fallback(message.content)
    };
    if content.iter().any(unsafe_call) {
        return Err(ModelError::UnsafeToolInput {
            cost,
            usage,
            request_id,
        });
    }
    Ok(Reply {
        content,
        stop_reason: reason,
        model,
        fallback_answered,
        usage,
        cost,
        request_id,
        reported_output: output.map(ReportedOutput::of_reply),
    })
}

#[cfg(test)]
mod tests {
    use anthropic::types::beta::messages::BetaMessage;
    use serde_json::json;

    use super::{read, request_id};
    use crate::ModelError;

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
        let error = read(message, None, &config, 1).unwrap_err();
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
