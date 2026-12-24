use async_trait::async_trait;
use openai_dive::v1::resources::chat::ChatMessage;
use shai_llm::{LlmClient, ToolCallMethod};
use std::sync::Arc;
use tokio::sync::RwLock;

use super::error::AgentError;
use crate::tools::types::AnyToolBox;

/// ThinkerContext is the agent internal state
pub struct ThinkerContext {
    pub trace: Vec<ChatMessage>,
    pub available_tools: AnyToolBox,
    pub method: ToolCallMethod,
    pub max_trace_chars: usize,
    pub temperature: f32,
    /// Session reasoning effort. `None` means do not send one (`auto`).
    pub reasoning_effort: Option<crate::tools::task::ThinkingLevel>,
    pub is_plan_mode: bool,
    pub active_prompts: Vec<String>,
    pub tool_call_metadata:
        Arc<RwLock<std::collections::HashMap<String, crate::agent::agent::ToolCallInfo>>>,
    /// A note from the session's advisor for this step only, already framed
    /// as advice. It is not part of the trace.
    pub advisor_note: Option<String>,
}

/// Read-only snapshot of tool call budget state, passed to the brain
/// alongside ThinkerContext so it can make budget-aware decisions.
#[derive(Clone, Copy)]
pub struct ToolBudgetRef {
    /// Number of tool calls made in the current turn
    pub count: usize,
    /// Maximum tool calls per turn (None = unlimited)
    pub max_calls: Option<usize>,
    /// Soft budget threshold (max_calls / 2). Warnings and critical notices are based on this.
    pub soft_limit: Option<usize>,
}

/// ThinkerFlowControl drives the agentic flow
#[derive(Debug, Clone)]
pub enum ThinkerFlowControl {
    AgentContinue,
    AgentPause,
}

/// This structure pilot the flow of the Agent
/// If tool_call are present in the chat message, the flow attribute is ignored
/// If no tool_call is present in the chat message, flow will pilot wether the agent pause or continue
#[derive(Debug, Clone)]
pub struct ThinkerDecision {
    pub message: ChatMessage,
    pub flow: ThinkerFlowControl,
    pub token_usage: Option<(u32, u32, u32)>, // (input_tokens, output_tokens, cached_tokens)
}

impl ThinkerDecision {
    pub fn new(message: ChatMessage) -> Self {
        ThinkerDecision {
            message,
            flow: ThinkerFlowControl::AgentPause,
            token_usage: None,
        }
    }

    pub fn agent_continue(message: ChatMessage) -> Self {
        ThinkerDecision {
            message,
            flow: ThinkerFlowControl::AgentContinue,
            token_usage: None,
        }
    }

    pub fn agent_pause(message: ChatMessage) -> Self {
        ThinkerDecision {
            message,
            flow: ThinkerFlowControl::AgentPause,
            token_usage: None,
        }
    }

    pub fn agent_continue_with_tokens(
        message: ChatMessage,
        input_tokens: u32,
        output_tokens: u32,
        cached_tokens: u32,
    ) -> Self {
        ThinkerDecision {
            message,
            flow: ThinkerFlowControl::AgentContinue,
            token_usage: Some((input_tokens, output_tokens, cached_tokens)),
        }
    }

    pub fn agent_pause_with_tokens(
        message: ChatMessage,
        input_tokens: u32,
        output_tokens: u32,
        cached_tokens: u32,
    ) -> Self {
        ThinkerDecision {
            message,
            flow: ThinkerFlowControl::AgentPause,
            token_usage: Some((input_tokens, output_tokens, cached_tokens)),
        }
    }

    pub fn unwrap(self) -> ChatMessage {
        self.message
    }
}

/// Core thinking interface - pure decision making
#[async_trait]
pub trait Brain: Send + Sync {
    /// This method is called at every step of the agent to decide next step
    /// note that if the message contains toolcall, it will always continue
    async fn next_step(
        &mut self,
        context: ThinkerContext,
        budget: ToolBudgetRef,
    ) -> Result<ThinkerDecision, AgentError>;

    /// Continue on another model: replace the client and the model name this
    /// brain sends its requests with, and keep everything else.
    ///
    /// Returns false, and changes nothing, when the brain cannot do that,
    /// which is the default. The agent calls this between two steps, never
    /// while `next_step` is running.
    fn switch_model(&mut self, _llm: Arc<LlmClient>, _model: String) -> bool {
        false
    }

    /// Whether [`Brain::switch_model`] would succeed. Asked before a handoff
    /// is armed, so that one which could never happen is refused up front.
    fn can_switch_model(&self) -> bool {
        false
    }

    /// Whether this brain shows [`ThinkerContext::advisor_note`] to its
    /// model. Asked before an advisor is attached: one whose notes would be
    /// dropped is refused up front.
    fn takes_advisor_notes(&self) -> bool {
        false
    }

    /// The client and model this brain sends its requests with, if it has
    /// one. A subagent that pins no model of its own runs on it.
    fn current_model(&self) -> Option<(Arc<LlmClient>, String)> {
        None
    }
}
