use anthropic::types::beta::AnthropicBeta;
use anthropic::types::beta::messages::{
    BetaContentBlock, BetaContentBlockParam, BetaEffortLevel, BetaFallbacksParam, BetaMessageParam,
    BetaOutputConfig, BetaTextBlockParam, BetaTool, BetaToolInputSchema, BetaToolResultBlockParam,
    BetaToolUnion, MessageCreateParams, MessageCreateServiceTier, MessageCreateSystem,
};
use anthropic::{Nullable, types::messages::Model};
use serde_json::Value;

use crate::reply::unsafe_call;
use crate::{Config, Refused, Reply, ServiceTier};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

/// A tool the caller runs. Tools that the API runs cannot be asked for.
#[derive(Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// A JSON schema for an object.
    pub input_schema: Value,
}

#[derive(Clone)]
pub enum UserBlock {
    Text(String),
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
}

/// The output tokens a reply reported, which its thinking is part of. It lowers
/// [`Client::cost_bound`](crate::Client::cost_bound), so it is not a bare number.
///
/// ```
/// use geekofio_model::{Message, ReportedOutput};
///
/// let kept = ReportedOutput::from_own_record(700);
/// let _ = Message::Assistant { content: Vec::new(), output_tokens: Some(kept) };
/// ```
///
/// ```compile_fail,E0308
/// use geekofio_model::Message;
///
/// let _ = Message::Assistant { content: Vec::new(), output_tokens: Some(700) };
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReportedOutput(u64);

impl ReportedOutput {
    /// For a caller restoring a conversation from its own durable record.
    ///
    /// It must be the value this crate gave for this exact content, kept in the caller's own
    /// record and never taken from an agent or anything an agent can write. A lower number lowers
    /// the bound and can break a cap. When in doubt pass none.
    pub fn from_own_record(tokens: u64) -> Self {
        Self(tokens)
    }

    /// The number to keep in that record.
    pub fn tokens(self) -> u64 {
        self.0
    }

    pub(crate) fn of_reply(tokens: u64) -> Self {
        Self(tokens)
    }
}

#[derive(Clone)]
pub enum Message {
    User(Vec<UserBlock>),
    /// An earlier reply. `Message::from(reply)` fills it in.
    Assistant {
        /// The reply's content, unchanged.
        content: Vec<BetaContentBlock>,
        /// [`Reply::reported_output`] for this content. Without it,
        /// [`Client::cost_bound`](crate::Client::cost_bound) allows the largest output there is.
        output_tokens: Option<ReportedOutput>,
    },
}

impl From<Reply> for Message {
    fn from(reply: Reply) -> Self {
        Self::Assistant {
            output_tokens: reply.reported_output(),
            content: reply.content,
        }
    }
}

/// One call. It has no `Debug`, because it holds what an agent wrote.
#[derive(Clone)]
pub struct Request {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    pub effort: Effort,
    pub tools: Vec<Tool>,
}

const MAX_SCHEMA_DEPTH: usize = 32;

// Iterative, because serializing a value nested without bound overflows the stack.
fn too_deep(value: &Value) -> bool {
    let mut open = vec![(value, 0)];
    while let Some((value, depth)) = open.pop() {
        if depth > MAX_SCHEMA_DEPTH {
            return true;
        }
        match value {
            Value::Array(items) => open.extend(items.iter().map(|item| (item, depth + 1))),
            Value::Object(map) => open.extend(map.values().map(|item| (item, depth + 1))),
            _ => {}
        }
    }
    false
}

// Only blocks that are billed by the bytes sent: nothing the API would fetch or expand.
fn replayable(block: &BetaContentBlock) -> bool {
    matches!(
        block,
        BetaContentBlock::Text(_)
            | BetaContentBlock::Thinking(_)
            | BetaContentBlock::RedactedThinking(_)
            | BetaContentBlock::ToolUse(_)
            | BetaContentBlock::Fallback(_)
    )
}

fn check_messages(messages: &[Message]) -> Result<(), Refused> {
    // An assistant message at the end is a prefill, which the current models reject.
    if !matches!(messages.last(), Some(Message::User(_))) {
        return Err(Refused::LastMessage);
    }
    let foreign = messages.iter().any(|message| match message {
        Message::User(_) => false,
        Message::Assistant { content, .. } => {
            !content.iter().all(replayable) || content.iter().any(unsafe_call)
        }
    });
    if foreign {
        return Err(Refused::Content);
    }
    Ok(())
}

fn tool(tool: &Tool) -> Result<BetaToolUnion, Refused> {
    if !tool.input_schema.is_object() || too_deep(&tool.input_schema) {
        return Err(Refused::ToolSchema);
    }
    if tool.input_schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err(Refused::ToolSchema);
    }
    let schema = BetaToolInputSchema::try_from(tool.input_schema.clone())
        .map_err(|_| Refused::ToolSchema)?;
    let built = BetaTool::new(tool.name.clone(), schema).description(tool.description.clone());
    Ok(BetaToolUnion::Custom(built))
}

fn message(message: &Message) -> BetaMessageParam {
    match message {
        Message::User(blocks) => BetaMessageParam::user(
            blocks
                .iter()
                .map(|block| match block {
                    UserBlock::Text(text) => {
                        BetaContentBlockParam::Text(BetaTextBlockParam::new(text.clone()))
                    }
                    UserBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => BetaContentBlockParam::ToolResult(
                        BetaToolResultBlockParam::new(tool_use_id.clone())
                            .content(content.clone())
                            .is_error(*is_error),
                    ),
                })
                .collect::<Vec<_>>(),
        ),
        Message::Assistant { content, .. } => BetaMessageParam::assistant(
            content
                .iter()
                .cloned()
                .map(BetaContentBlockParam::from)
                .collect::<Vec<_>>(),
        ),
    }
}

impl Request {
    /// The tokens to allow for the thinking sent back: for each earlier reply that holds any, the
    /// output it reported, and never more than `largest`.
    pub(crate) fn replayed_thinking(&self, largest: u64) -> u64 {
        let thinks = |block: &BetaContentBlock| {
            matches!(
                block,
                BetaContentBlock::Thinking(_) | BetaContentBlock::RedactedThinking(_)
            )
        };
        let allowed = |message: &Message| match message {
            Message::Assistant {
                content,
                output_tokens,
            } if content.iter().any(thinks) => {
                // A reply that thought wrote something, so a count of zero is not one.
                let reported = output_tokens
                    .map(ReportedOutput::tokens)
                    .filter(|&tokens| tokens > 0);
                reported.map_or(largest, |tokens| tokens.min(largest))
            }
            _ => 0,
        };
        self.messages
            .iter()
            .map(allowed)
            .fold(0, u64::saturating_add)
    }

    pub(crate) fn params(&self, config: &Config) -> Result<MessageCreateParams, Refused> {
        check_messages(&self.messages)?;
        let mut params = MessageCreateParams::new(
            Model::from(self.model.clone()),
            self.messages.iter().map(message),
            i64::from(self.max_tokens),
        );
        params.system = self.system.clone().map(MessageCreateSystem::Text);
        let effort = match self.effort {
            Effort::Low => BetaEffortLevel::Low,
            Effort::Medium => BetaEffortLevel::Medium,
            Effort::High => BetaEffortLevel::High,
            Effort::XHigh => BetaEffortLevel::XHigh,
            Effort::Max => BetaEffortLevel::Max,
        };
        let mut output = BetaOutputConfig::default();
        output.effort = Nullable::Some(effort);
        params.output_config = Some(output);
        if !self.tools.is_empty() {
            params.tools = Some(self.tools.iter().map(tool).collect::<Result<_, _>>()?);
        }
        params.service_tier = Some(match config.service_tier {
            ServiceTier::StandardOnly => MessageCreateServiceTier::StandardOnly,
            ServiceTier::Auto => MessageCreateServiceTier::Auto,
        });
        params.inference_geo = Nullable::Some(config.inference_geo.clone());
        if config.fallbacks {
            params.fallbacks = Nullable::Some(BetaFallbacksParam::Default);
            params.betas = Some(vec![AnthropicBeta::ServerSideFallback2026_07_01]);
        }
        Ok(params)
    }
}
