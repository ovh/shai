use super::InternalAgentState;
use crate::agent::{AgentCore, AgentError, InternalAgentEvent};
use crate::tools::fs::verification::run_verification;
use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent};

impl AgentCore {
    pub async fn state_processing_handle_event(
        &mut self,
        event: InternalAgentEvent,
    ) -> Result<(), AgentError> {
        match event {
            InternalAgentEvent::CancelTask => self.cancel_task().await,
            InternalAgentEvent::BrainResult { result } => self.process_next_step(result).await,
            InternalAgentEvent::ToolsCompleted { any_denied } => {
                if !any_denied {
                    let edited_files = self.tool_ctx.fs_operation_log.drain_edited_files().await;
                    if !edited_files.is_empty() {
                        if let Some(diagnostics) = run_verification(
                            &edited_files,
                            &self.tool_ctx.working_dir,
                            &self.tool_ctx.verification_config,
                        )
                        .await
                        {
                            // Inject as a System message: a Tool message would need a
                            // matching assistant tool_call id, which providers validate
                            self.tool_ctx.trace.write().await.push(ChatMessage::System {
                                content: ChatMessageContent::Text(format!(
                                    "Post-edit verification reported diagnostics:\n\n{}",
                                    diagnostics
                                )),
                                name: None,
                            });
                        }
                    }
                }
                if any_denied {
                    self.set_state(InternalAgentState::Paused).await;
                } else if !self.start_advisor_review().await {
                    // No review is due: go straight to the next step.
                    // Otherwise the agent waits for the advisor in a
                    // `Processing` phase of its own.
                    self.set_state(InternalAgentState::Running).await;
                }
                Ok(())
            }
            InternalAgentEvent::AdvisorCompleted { review_id, outcome } => {
                self.finish_advisor_review(review_id, outcome).await
            }
            _ => Ok(()),
        }
    }

    /// cancel all pending tasks
    async fn cancel_task(&mut self) -> Result<(), AgentError> {
        // The turn's token first: from then on a `task` call of this turn
        // can no longer register a background subagent, so the sweep below
        // misses none, even one launched while it is announcing.
        let token = match &self.state {
            InternalAgentState::Processing {
                cancellation_token, ..
            } => Some(cancellation_token.clone()),
            _ => None,
        };
        if let Some(token) = &token {
            token.cancel();
        }
        // Stopping the task stops the subagents it left running too.
        self.stop_background_subagents("the task was stopped").await;
        if token.is_none() {
            return Err(AgentError::InvalidState(format!(
                "state Processing expected but current state is : {:?}",
                self.state.to_public()
            )));
        }
        Ok(())
    }
}
