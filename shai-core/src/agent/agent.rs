use crate::agent::actions::advisor::AdvisorSession;
use crate::agent::prewalk::{Prewalk, PrewalkSignals};
use crate::agent::ClaimManager;
use crate::tools::fs::operation_log::FsOperationLog;
use crate::tools::AnyTool;
use async_trait::async_trait;
use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent};
use serde::{Deserialize, Serialize};
use shai_llm::ToolCallMethod;
use std::boxed::Box;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, oneshot, RwLock};

// Helper functions to make the main loop more readable

use crate::agent::AgentError;
use crate::agent::InternalAgentState;
use crate::agent::{AgentEvent, AgentRequest};
use crate::agent::{Brain, InternalAgentEvent};
use tracing::debug;

use super::protocol::{AgentController, SentCommand};
use super::{AgentEventHandler, AgentResponse};
use crate::config::agent::{CompactionConfig, VerificationConfig};

/// Trait defining the public interface for agents
#[async_trait]
pub trait Agent: Send + Sync {
    /// Start the agent execution (blocking until completion)
    async fn run(&mut self) -> Result<AgentResult, AgentError>;

    /// Get a controller to send commands to the agent
    fn controller(&mut self) -> AgentController;

    /// Get an event watcher to subscribe to agent events
    fn watch(&mut self) -> broadcast::Receiver<AgentEvent>;

    /// List all available tools (name, description) registered with the agent
    fn list_tools(&self) -> Vec<(String, String)>;

    /// Register an event handler closure
    fn on_event<F>(self, handler: F) -> Self
    where
        F: Fn(AgentEvent) + Send + Sync + 'static,
        Self: Sized;

    /// Register an event handler that implements AgentEventHandler
    fn with_event_handler<H>(self, handler: H) -> Self
    where
        H: AgentEventHandler + 'static,
        Self: Sized;
}

/// Result of a completed agent
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResult {
    pub success: bool,
    pub message: String,
    pub trace: Vec<ChatMessage>,
}

/// Metadata stored for each tool call, used during trace compaction
/// to provide context about what was compacted.
#[derive(Debug, Clone)]
pub struct ToolCallInfo {
    pub tool_name: String,
    pub primary_param: Option<String>,
}

/// Caches tool execution results for duplicate detection and smart compaction.
/// All fields are behind Arc so the struct is cheaply cloneable for sub-agents.
#[derive(Clone)]
pub struct ToolCache {
    /// Cache of recently executed bash commands for duplicate detection
    pub command_cache: Arc<RwLock<Vec<(String, String)>>>,
    /// Cache of recently read files for duplicate detection
    pub read_cache: Arc<RwLock<Vec<(String, String)>>>,
    /// Maps tool_call_id → tool call metadata for smart compaction messages
    pub tool_call_metadata: Arc<RwLock<std::collections::HashMap<String, ToolCallInfo>>>,
    pub max_cached_commands: usize,
    pub max_cached_reads: usize,
}

impl ToolCache {
    pub fn new(compaction_config: &CompactionConfig) -> Self {
        Self {
            command_cache: Arc::new(RwLock::new(Vec::new())),
            read_cache: Arc::new(RwLock::new(Vec::new())),
            tool_call_metadata: Arc::new(RwLock::new(std::collections::HashMap::new())),
            max_cached_commands: compaction_config.max_cached_commands,
            max_cached_reads: compaction_config.max_cached_reads,
        }
    }
}

/// Tracks tool call counts and limits for the agent loop.
/// All fields are behind Arc so the struct is cheaply cloneable for sub-agents.
#[derive(Clone)]
pub struct ToolBudget {
    /// Number of tool calls made in the current turn
    pub count: Arc<RwLock<usize>>,
    /// Maximum tool calls per turn (None = unlimited)
    pub max_calls: Option<usize>,
    /// Soft budget threshold (max_calls / 2). Warnings and critical notices are based on this.
    pub soft_limit: Option<usize>,
}

impl ToolBudget {
    pub fn new(max_calls: Option<usize>) -> Self {
        Self {
            count: Arc::new(RwLock::new(0)),
            max_calls,
            soft_limit: max_calls.map(|m| m / 2),
        }
    }

    pub async fn increment(&self, n: usize) {
        *self.count.write().await += n;
    }

    pub async fn reset(&self) {
        *self.count.write().await = 0;
    }

    pub async fn is_at_limit(&self) -> bool {
        match self.max_calls {
            Some(max) => *self.count.read().await >= max,
            None => false,
        }
    }

    /// Atomically checks the limit and increments by `n` if not at limit.
    /// Returns `false` if at limit (count unchanged), `true` if increment succeeded.
    pub async fn try_increment(&self, n: usize) -> bool {
        let mut count = self.count.write().await;
        if let Some(max) = self.max_calls {
            if *count >= max {
                return false;
            }
        }
        *count += n;
        true
    }
}

/// Bundles shared state passed to tool coroutines.
/// All fields are behind Arc/Vec so the struct is cheaply cloneable for sub-agents.
#[derive(Clone)]
pub struct ToolContext {
    // Communication
    pub public_event_tx: Option<broadcast::Sender<AgentEvent>>,
    pub internal_tx: broadcast::Sender<InternalAgentEvent>,
    // Shared state
    pub available_tools: Vec<Arc<dyn AnyTool>>,
    pub trace: Arc<RwLock<Vec<ChatMessage>>>,
    pub claims: Arc<RwLock<ClaimManager>>,
    pub compaction_config: CompactionConfig,
    pub verification_config: VerificationConfig,
    pub working_dir: Option<String>,
    pub todo_storage: Arc<crate::tools::todo::TodoStorage>,
    pub fs_operation_log: Arc<FsOperationLog>,
    /// What tool calls have done so far that matters to a prewalk handoff
    pub(crate) prewalk_signals: Arc<PrewalkSignals>,
    // Caching & budget
    pub tool_cache: ToolCache,
    pub tool_budget: ToolBudget,
}

/// Core agent implementation that orchestrates any Thinker implementation
pub struct AgentCore {
    pub session_id: String,

    /// public controler and event watcher
    pub socket: AgentSocket,

    /// big brain
    pub brain: Arc<RwLock<Box<dyn Brain>>>,
    pub method: ToolCallMethod,
    pub temperature: Arc<RwLock<f32>>,

    pub state: InternalAgentState,

    /// internal event
    pub internal_rx: broadcast::Receiver<InternalAgentEvent>,

    /// shared tool execution context
    pub tool_ctx: ToolContext,

    /// handoff to another model, while one is armed (see `agent::prewalk`)
    pub(crate) prewalk: Option<Prewalk>,

    /// second model reviewing this session's steps, if any
    pub(crate) advisor: Option<AdvisorSession>,

    /// Provider and MCP values this agent was built with, so an advisor can
    /// keep them out of what it is sent. Never logged.
    pub(crate) redaction_secrets: Vec<(String, String)>,

    /// Next advisor review ID, kept at the agent level so that reattaching
    /// the advisor does not reuse IDs of reviews that may still complete.
    pub(crate) next_review_id: u64,

    /// Last provider and model read from the brain while it was free, so
    /// the current model can still be reported while a step holds it.
    pub(crate) last_session_model:
        std::sync::Mutex<Option<crate::config::model_switch::SessionModel>>,

    /// Configured provider values that /model keeps out of what it shows,
    /// seeded at startup from the configured providers and extended by the
    /// switches made in this session, so the current model can be shown
    /// without them too.
    pub(crate) display_secrets: Vec<String>,
}

pub struct AgentSocket {
    pub tx_command: Option<mpsc::UnboundedSender<SentCommand>>, // might have multiple commander
    pub rx_command: Option<mpsc::UnboundedReceiver<SentCommand>>, // self is single consumer of command from main agent loop
}

impl AgentCore {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: String,
        brain: Box<dyn Brain>,
        trace: Vec<ChatMessage>,
        available_tools: Vec<Box<dyn AnyTool>>,
        permissions: ClaimManager,
        compaction_config: CompactionConfig,
        verification_config: VerificationConfig,
        fs_operation_log: Arc<FsOperationLog>,
        working_dir: Option<String>,
        todo_storage: Arc<crate::tools::todo::TodoStorage>,
    ) -> Self {
        let (internal_tx, internal_rx) = broadcast::channel(1024);
        let tool_cache = ToolCache::new(&compaction_config);
        let tool_budget = ToolBudget::new(compaction_config.max_tool_calls_per_turn);
        Self {
            session_id: session_id.clone(),
            socket: AgentSocket {
                tx_command: None,
                rx_command: None,
            },
            brain: Arc::new(RwLock::new(brain)),
            method: ToolCallMethod::FunctionCall,
            temperature: Arc::new(RwLock::new(0.0)),
            state: InternalAgentState::Starting,
            internal_rx,
            tool_ctx: ToolContext {
                public_event_tx: None,
                internal_tx,
                available_tools: available_tools
                    .into_iter()
                    .map(|t| Arc::from(t) as Arc<dyn AnyTool>)
                    .collect(),
                trace: Arc::new(RwLock::new(trace)),
                claims: Arc::new(RwLock::new(permissions)),
                compaction_config,
                verification_config,
                working_dir,
                todo_storage,
                fs_operation_log,
                prewalk_signals: Arc::new(PrewalkSignals::default()),
                tool_cache,
                tool_budget,
            },
            prewalk: None,
            advisor: None,
            redaction_secrets: Vec::new(),
            next_review_id: 0,
            last_session_model: std::sync::Mutex::new(None),
            display_secrets: Vec::new(),
        }
    }

    /// Enable sudo mode - bypasses all permission checks
    pub async fn sudo(&mut self) {
        let mut guard = self.tool_ctx.claims.write().await;
        guard.sudo();
    }

    /// Disable sudo mode - re-enables permission checks  
    pub async fn no_sudo(&mut self) {
        let mut guard = self.tool_ctx.claims.write().await;
        guard.no_sudo();
    }

    /// Check if sudo mode is enabled
    pub async fn is_sudo(&self) -> bool {
        let guard = self.tool_ctx.claims.read().await;
        guard.is_sudo()
    }
}

#[async_trait]
impl Agent for AgentCore {
    /// Start the agent execution (blocking until completion)
    async fn run(&mut self) -> Result<AgentResult, AgentError> {
        self.start().await
    }

    /// Get a controller to send commands to the agent
    fn controller(&mut self) -> AgentController {
        self.controller()
    }

    /// Get an event watcher to subscribe to agent events
    fn watch(&mut self) -> broadcast::Receiver<AgentEvent> {
        self.watch()
    }

    /// Register an event handler closure
    fn on_event<F>(self, handler: F) -> Self
    where
        F: Fn(AgentEvent) + Send + Sync + 'static,
    {
        self.on_event(handler)
    }

    /// Register an event handler that implements AgentEventHandler
    fn with_event_handler<H>(self, handler: H) -> Self
    where
        H: AgentEventHandler + 'static,
    {
        self.with_event_handler(handler)
    }

    fn list_tools(&self) -> Vec<(String, String)> {
        self.tool_ctx
            .available_tools
            .iter()
            .map(|t| (t.name(), t.description()))
            .collect()
    }
}

impl AgentCore {
    /// Get a new controller
    pub fn controller(&mut self) -> AgentController {
        if self.socket.rx_command.is_none() {
            let (tx_command, rx_command) = mpsc::unbounded_channel();
            self.socket.tx_command = Some(tx_command);
            self.socket.rx_command = Some(rx_command);
        }
        if let Ok(brain) = self.brain.try_read() {
            let current = brain.current_model().map(|(llm, model)| {
                self.reported_session_model(llm.provider_name().to_string(), model)
            });
            *self.last_session_model.lock().unwrap() = current;
        }
        AgentController {
            txcmd: self.socket.tx_command.as_ref().unwrap().clone(),
            brain: Some(self.brain.clone()),
        }
    }

    fn assert_socket_created(&mut self) {
        if self.tool_ctx.public_event_tx.is_none() {
            let (tx_event, _rx_event) = broadcast::channel(1024);
            self.tool_ctx.public_event_tx = Some(tx_event);
        }
    }

    /// Get a new event channel
    pub fn watch(&mut self) -> broadcast::Receiver<AgentEvent> {
        self.assert_socket_created();
        self.tool_ctx.public_event_tx.as_ref().unwrap().subscribe()
    }

    /// Register an anonymous closure to process event
    pub fn on_event<F>(mut self, handler: F) -> Self
    where
        F: Fn(AgentEvent) + Send + Sync + 'static,
    {
        self.assert_socket_created();
        let mut rx = self.tool_ctx.public_event_tx.as_ref().unwrap().subscribe();
        _ = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => handler(event),
                    // A handler that fell behind misses the events it was too
                    // slow for, and goes on with the next ones.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        self
    }

    /// Register an event handler that implements AgentEventHandler
    pub fn with_event_handler<H>(mut self, handler: H) -> Self
    where
        H: AgentEventHandler + 'static,
    {
        self.assert_socket_created();
        let mut rx = self.tool_ctx.public_event_tx.as_ref().unwrap().subscribe();
        _ = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => handler.handle_event(event).await,
                    // A handler that fell behind has missed events. That is
                    // no reason to deliver none of the later ones.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        self
    }

    /// Handle WaitTurn command by spawning a task that waits for Paused state
    async fn handle_wait_turn(&mut self, response_channel: oneshot::Sender<AgentResponse>) {
        self.assert_socket_created();
        let mut rx = self.tool_ctx.public_event_tx.as_ref().unwrap().subscribe();
        let current_state = self.state.to_public();

        // Check if already paused
        if matches!(current_state, super::states::PublicAgentState::Paused) {
            let _ = response_channel.send(AgentResponse::Ack);
            return;
        }

        tokio::spawn(async move {
            let response = loop {
                match rx.recv().await {
                    Ok(AgentEvent::StatusChanged { new_status, .. }) => {
                        if matches!(new_status, super::states::PublicAgentState::Paused) {
                            break AgentResponse::Ack;
                        }
                        // If agent completed, failed, or was cancelled, it won't reach Paused
                        if matches!(
                            new_status,
                            super::states::PublicAgentState::Completed { .. }
                                | super::states::PublicAgentState::Failed { .. }
                                | super::states::PublicAgentState::Cancelled
                        ) {
                            break AgentResponse::Error {
                                error: "Agent finished before reaching Paused state".to_string(),
                            };
                        }
                    }
                    Err(_) => {
                        break AgentResponse::Error {
                            error: "Event channel closed".to_string(),
                        };
                    }
                    _ => {} // Ignore other events
                }
            };

            let _ = response_channel.send(response);
        });
    }

    /// Returns true if there's a controller
    pub fn has_io(&self) -> bool {
        match &self.socket.rx_command {
            Some(rx) => !rx.is_closed(),
            None => false,
        }
    }

    /// Main execution loop with single command receiver
    async fn start(&mut self) -> Result<AgentResult, AgentError> {
        self.handle_event(InternalAgentEvent::AgentInitialized)
            .await?;

        loop {
            if matches!(self.state, InternalAgentState::Paused) && !self.has_io() {
                debug!(target: "agent::loop", "state is paused but has no more controller, moving to completion");
                self.set_state(InternalAgentState::Completed { success: true })
                    .await;
            }

            // Handle terminal states - exit immediately
            match &self.state {
                InternalAgentState::Completed { success } => {
                    debug!(target: "agent::terminated", "completed");
                    let trace = self.tool_ctx.trace.clone();
                    let guard = trace.read().await;
                    return Ok(AgentResult {
                        success: *success,
                        message: "Agent completed".to_string(),
                        trace: guard.clone(),
                    });
                }
                InternalAgentState::Failed { error } => {
                    debug!(target: "agent::terminated", "failed");
                    return Err(AgentError::ExecutionError(error.clone()));
                }
                _ => {}
            }

            // Special handling for Running state - check for commands but don't automatically start thinking
            if matches!(self.state, InternalAgentState::Running) {
                // Check for pending commands (non-blocking)
                if let Some(ref mut rx_command) = self.socket.rx_command {
                    if let Ok(command) = rx_command.try_recv() {
                        _ = self.handle_command(command).await;
                        continue;
                    }
                }

                // If no commands and running, start thinking
                if matches!(self.state, InternalAgentState::Running) {
                    _ = self.handle_event(InternalAgentEvent::ThinkingStart).await;
                    continue;
                }
            }

            ///////////// MAIN LOOP SLEEPER - LISTEN FOR COMMAND AND INTERNAL EVENTS
            debug!(target: "agent::loop", status = ?self.state.to_public(), "Entering event loop");
            tokio::select! {
                // only listen to command if there's a controller
                command_result = async {
                    match &mut self.socket.rx_command {
                        Some(ref mut rx) => rx.recv().await,
                        None => {
                            debug!(target: "agent::command", "command channel is closed.");
                            std::future::pending().await // Never resolves
                        }
                    }
                } => {
                    if let Some(command) = command_result {
                        _ = self.handle_command(command).await;
                    }
                    // if channel is closed it means there's no more controller, we ignore silently.
                }

                // always listen to internal events
                internal_event = self.internal_rx.recv() => {
                    if let Ok(event) = internal_event {
                        _ = self.handle_event(event).await;
                    } else {
                        return Err(AgentError::InvalidState("internal event bus should not be closed".to_string()));
                    }
                }
            }
        }
    }

    /// Handle a command
    async fn handle_command(&mut self, command: SentCommand) -> Result<(), AgentError> {
        debug!(target: "agent::command", event = ?command);
        let SentCommand {
            command,
            backchannel,
        } = command;

        let res = match command {
            AgentRequest::Droping => {
                if let Some(ref mut rx_command) = self.socket.rx_command {
                    debug!(target: "agent::command", "droping IO controller");
                    rx_command.close();
                }
                Ok(AgentResponse::Ack)
            }
            AgentRequest::GetState => Ok(AgentResponse::State {
                state: self.state.to_public(),
            }),
            AgentRequest::GetTrace => {
                let trace = self.tool_ctx.trace.read().await.clone();
                Ok(AgentResponse::Trace { trace })
            }
            AgentRequest::Sudo(operation) => {
                let mut guard = self.tool_ctx.claims.write().await;
                match operation {
                    Some(true) => guard.sudo(),
                    Some(false) => guard.no_sudo(),
                    None => {} // Just get status
                }
                let enabled = guard.is_sudo();
                Ok(AgentResponse::SudoStatus { enabled })
            }
            AgentRequest::PlanMode(operation) => {
                let mut guard = self.tool_ctx.claims.write().await;
                match operation {
                    Some(true) => guard.plan_mode(),
                    Some(false) => guard.no_plan_mode(),
                    None => {} // Just get status
                }
                let enabled = guard.is_plan_mode();
                Ok(AgentResponse::PlanModeStatus { enabled })
            }
            AgentRequest::SetActivePrompts(prompts) => {
                let mut guard = self.tool_ctx.claims.write().await;
                guard.set_active_prompts(prompts);
                let prompts = guard.active_prompts().to_vec();
                Ok(AgentResponse::PromptsStatus { prompts })
            }
            AgentRequest::Terminate => {
                self.handle_event(InternalAgentEvent::CancelTask)
                    .await
                    .and({
                        self.set_state(InternalAgentState::Completed { success: false })
                            .await;
                        Ok(AgentResponse::Ack)
                    })
            }
            AgentRequest::StopCurrentTask => self
                .handle_event(InternalAgentEvent::CancelTask)
                .await
                .and({
                    self.set_state(InternalAgentState::Paused).await;
                    Ok(AgentResponse::Ack)
                }),
            AgentRequest::Regenerate => {
                self.handle_event(InternalAgentEvent::CancelTask)
                    .await
                    .and({
                        // Remove trailing assistant messages and tool calls to re-think
                        // from the last user message
                        let rewound_to = {
                            let mut trace = self.tool_ctx.trace.write().await;
                            while let Some(msg) = trace.last() {
                                match msg {
                                    ChatMessage::User { .. } => break,
                                    _ => {
                                        trace.pop();
                                    }
                                }
                            }
                            trace.len()
                        };
                        self.advisor_rewound(rewound_to);
                        self.set_state(InternalAgentState::Running).await;
                        Ok(AgentResponse::Ack)
                    })
            }
            AgentRequest::SwitchToolCallMethod { method } => {
                if let Some(method) = method {
                    self.method = method;
                }
                Ok(AgentResponse::Method {
                    method: self.method,
                })
            }
            AgentRequest::SetTemperature { temperature } => {
                *self.temperature.write().await = temperature;
                Ok(AgentResponse::Temperature { temperature })
            }
            AgentRequest::SendUserInput { input } => {
                self.handle_event(InternalAgentEvent::CancelTask)
                    .await
                    .and({
                        // Emit UserInput event
                        let _ = self
                            .emit_event(AgentEvent::UserInput {
                                input: input.clone(),
                            })
                            .await;

                        self.tool_ctx.trace.write().await.push(ChatMessage::User {
                            content: ChatMessageContent::Text(input),
                            name: None,
                        });

                        // Reset tool call counter for the new turn
                        self.tool_ctx.tool_budget.reset().await;

                        self.set_state(InternalAgentState::Running).await;
                        Ok(AgentResponse::Ack)
                    })
            }
            AgentRequest::SendTrace { messages } => {
                self.handle_event(InternalAgentEvent::CancelTask)
                    .await
                    .and({
                        // Add all messages to trace at once
                        self.tool_ctx.trace.write().await.extend(messages);

                        // Reset tool call counter for the new turn
                        self.tool_ctx.tool_budget.reset().await;

                        self.set_state(InternalAgentState::Running).await;
                        Ok(AgentResponse::Ack)
                    })
            }
            AgentRequest::LoadTrace { messages } => {
                self.handle_event(InternalAgentEvent::CancelTask)
                    .await
                    .and({
                        // Add all messages to trace at once
                        self.tool_ctx.trace.write().await.extend(messages);

                        // Stay paused - don't start thinking
                        Ok(AgentResponse::Ack)
                    })
            }
            AgentRequest::UserQueryResponse {
                request_id: query_id,
                response,
            } => {
                // This event is managed by the spawn thread directly, thus sending to the broadcast internal event channel
                let _ = self
                    .tool_ctx
                    .internal_tx
                    .send(InternalAgentEvent::UserResponseReceived {
                        request_id: query_id,
                        response,
                    })
                    .map_err(|_| AgentError::SessionClosed)?;
                Ok(AgentResponse::Ack)
            }
            AgentRequest::UserPermissionResponse {
                request_id,
                response,
            } => {
                // This event is managed by the spawn thread directly, thus sending to the broadcast internal event channel
                let _ = self
                    .tool_ctx
                    .internal_tx
                    .send(InternalAgentEvent::PermissionResponseReceived {
                        request_id,
                        response,
                    })
                    .map_err(|_| AgentError::SessionClosed)?;
                Ok(AgentResponse::Ack)
            }
            AgentRequest::WaitTurn => {
                self.handle_wait_turn(backchannel).await;
                return Ok(()); // We handle the response in the spawned task
            }
            AgentRequest::GetCurrentModel => Ok(AgentResponse::CurrentModel {
                current: self.session_model().await,
            }),
            AgentRequest::SwitchModel(switch) => Ok(AgentResponse::ModelSwitch(
                self.switch_session_model(switch).await,
            )),
        }
        .unwrap_or_else(|e| AgentResponse::Error {
            error: e.to_string(),
        });

        // ignore if channel is closed
        let _ = backchannel.send(res);
        Ok(())
    }

    /// The provider and model this agent's brain sends its requests with.
    ///
    /// Also keep these configured provider values out of the model this
    /// agent reports.
    pub fn add_display_secrets(&mut self, values: Vec<String>) {
        for value in values {
            if !self.display_secrets.contains(&value) {
                self.display_secrets.push(value);
            }
        }
    }

    /// The configured values known to this agent: those it was built with,
    /// and those learned from `/model` switches.
    fn known_display_secrets(&self) -> Vec<String> {
        let mut known = self.display_secrets.clone();
        for (_, value) in &self.redaction_secrets {
            if !known.contains(value) {
                known.push(value.clone());
            }
        }
        known
    }

    /// `model` on `provider`, as reported to callers: the raw names, with
    /// Debug and Display hiding the configured values known to this agent.
    pub(crate) fn reported_session_model(
        &self,
        provider: impl Into<String>,
        model: impl Into<String>,
    ) -> crate::config::model_switch::SessionModel {
        crate::config::model_switch::SessionModel::new(provider, model)
            .redacted_with(&self.known_display_secrets())
    }

    /// `None` when the brain has no model client. While a step holds the
    /// brain, the last model read while it was free is returned instead.
    pub async fn session_model(&self) -> Option<crate::config::model_switch::SessionModel> {
        // Never wait for a step that holds the brain: answer from the last
        // model seen instead.
        if let Ok(brain) = self.brain.try_read() {
            let current = brain.current_model().map(|(llm, model)| {
                self.reported_session_model(llm.provider_name().to_string(), model)
            });
            *self.last_session_model.lock().unwrap() = current.clone();
            return current;
        }
        self.last_session_model.lock().unwrap().clone()
    }

    /// Apply a `/model` switch, if the agent is idle.
    ///
    /// Only the paused state is idle. While a turn runs (running or
    /// processing), or once the agent has finished, the switch is rejected
    /// and neither the brain's client nor anything else is changed. On
    /// success the conversation trace is kept as it is, a prewalk handoff
    /// still to come is given up so it cannot override the user's choice,
    /// and [`AgentEvent::SessionModelChanged`] is emitted.
    pub(crate) async fn switch_session_model(
        &mut self,
        switch: crate::config::model_switch::ModelSwitch,
    ) -> crate::config::model_switch::ModelSwitchOutcome {
        use crate::config::model_switch::{ModelSwitchOutcome, SessionModel};

        if !matches!(self.state, InternalAgentState::Paused) {
            return ModelSwitchOutcome::Rejected {
                reason: format!(
                    "cannot switch model while the agent is {}; wait for the current turn to finish",
                    self.state.to_public()
                ),
            };
        }
        // A paused agent is not inside a step. If something still holds the
        // brain, do not wait for it and change nothing.
        let Ok(mut brain) = self.brain.try_write() else {
            return ModelSwitchOutcome::Rejected {
                reason: "cannot switch model while the agent is busy; try again in a moment"
                    .to_string(),
            };
        };
        if !brain.can_switch_model() {
            return ModelSwitchOutcome::Rejected {
                reason: "this agent cannot change model".to_string(),
            };
        }
        let previous = brain
            .current_model()
            .map(|(llm, model)| SessionModel::new(llm.provider_name().to_string(), model));
        let switched = brain.switch_model(switch.llm().clone(), switch.model().to_string());
        drop(brain);
        if !switched {
            return ModelSwitchOutcome::Rejected {
                reason: "this agent cannot change model".to_string(),
            };
        }

        // The new provider's credentials must stay out of advisor requests.
        for secret in switch.secrets() {
            if !self
                .redaction_secrets
                .iter()
                .any(|(_, value)| *value == secret.1)
            {
                self.redaction_secrets.push(secret.clone());
            }
        }
        if let Some(session) = self.advisor.as_mut() {
            session.include_secrets(switch.secrets());
        }

        let mut prewalk_cancelled = false;
        if let Some(prewalk) = self.prewalk.take() {
            prewalk_cancelled = prewalk.cancel();
        }

        // Remember the new model, so it is reported even while the next
        // step holds the brain.
        for value in switch.display_secrets() {
            if !self.display_secrets.contains(value) {
                self.display_secrets.push(value.clone());
            }
        }
        let remembered =
            self.reported_session_model(switch.provider().to_string(), switch.model().to_string());
        *self.last_session_model.lock().unwrap() = Some(remembered);

        // What is shown or logged never carries a configured provider
        // value, even one without a known key prefix. The model the brain
        // sends with requests is unchanged.
        // The switch's display secrets were recorded above, so this holds
        // them, the values seeded at startup, and the redaction secrets.
        let known = self.known_display_secrets();
        let shown = |text: &str| crate::config::model_switch::redact_with(text, &known);
        let current = SessionModel::new(shown(switch.provider()), shown(switch.model()));
        let previous = previous
            .map(|previous| SessionModel::new(shown(&previous.provider), shown(&previous.model)));
        let role = switch.role().map(&shown);
        let _ = self
            .emit_event(AgentEvent::SessionModelChanged {
                provider: current.provider.clone(),
                model: current.model.clone(),
                previous,
                role: role.clone(),
                prewalk_cancelled,
            })
            .await;
        ModelSwitchOutcome::Switched {
            current,
            role,
            prewalk_cancelled,
        }
    }

    /// Handle an event
    async fn handle_event(&mut self, event: InternalAgentEvent) -> Result<(), AgentError> {
        debug!(target: "agent::internal_event", event = ?event);
        match self.state {
            InternalAgentState::Starting => self.state_starting_handle_event(event).await,
            InternalAgentState::Running => self.state_running_handle_event(event).await,
            InternalAgentState::Processing { .. } => {
                self.state_processing_handle_event(event).await
            }
            InternalAgentState::Paused => self.state_pause_handle_event(event).await,
            _ => self.state_terminal_handle_event(event).await,
        }
    }

    /// Set agent status and emit event
    pub async fn set_state(&mut self, to_state: InternalAgentState) {
        let old_state = self.state.to_public();
        let new_state = to_state.to_public();

        debug!(
            target: "agent::status",
            "{:?} <<--- {:?}", new_state, old_state
        );

        // Emit event
        let _ = self
            .emit_event(AgentEvent::StatusChanged {
                old_status: old_state,
                new_status: new_state,
            })
            .await;

        self.state = to_state;
    }

    /// Emit an event to the controller
    pub async fn emit_event(&self, event: AgentEvent) -> Result<(), AgentError> {
        // ignore if no receiver or if all receiver are dropped
        if let Some(tx) = &self.tool_ctx.public_event_tx {
            debug!(target: "agent::public_event", event = ?event);
            let _ = tx.send(event).map_err(|_| AgentError::SessionClosed)?;
        }
        Ok(())
    }
}

/// Response from a completed task agent
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskAgentResponse {
    pub success: bool,
    pub message: String,
}

#[cfg(test)]
mod model_switch_tests {
    use crate::agent::brain::{Brain, ThinkerContext, ThinkerDecision, ToolBudgetRef};
    use crate::agent::scripted_llm::{text, Script};
    use crate::agent::{
        Agent, AgentBuilder, AgentController, AgentError, AgentEvent, Prewalk, PublicAgentState,
    };
    use crate::config::model_switch::{ModelSwitch, ModelSwitchOutcome};
    use crate::config::roles::BoundModel;
    use crate::runners::coder::CoderBrain;
    use crate::tools::fs::operation_log::FsOperationLog;
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::time::Duration;

    const START: &str = "start";
    const NEXT: &str = "next";

    fn agent_on(script: &Script) -> crate::agent::AgentCore {
        let (tools, todos) = AgentBuilder::create_default_tools(Arc::new(FsOperationLog::new()));
        let brain = CoderBrain::new(script.client(START), "start-model".to_string());
        AgentBuilder::with_brain(Box::new(brain))
            .tools(tools)
            .set_todo_storage(todos)
            .sudo()
            .build()
    }

    async fn wait_for(
        events: &mut tokio::sync::broadcast::Receiver<AgentEvent>,
        pred: impl Fn(&AgentEvent) -> bool,
    ) -> Vec<AgentEvent> {
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("timed out waiting for event")
                .expect("event channel closed");
            let done = pred(&event);
            seen.push(event);
            if done {
                return seen;
            }
        }
    }

    fn paused(event: &AgentEvent) -> bool {
        matches!(
            event,
            AgentEvent::StatusChanged {
                new_status: PublicAgentState::Paused,
                ..
            }
        )
    }

    async fn start(
        script: &Script,
    ) -> (
        crate::agent::AgentCore,
        AgentController,
        tokio::sync::broadcast::Receiver<AgentEvent>,
    ) {
        let mut agent = agent_on(script);
        let controller = agent.controller();
        let events = agent.watch();
        (agent, controller, events)
    }

    #[tokio::test]
    async fn a_switch_while_paused_changes_the_client_keeps_the_trace_and_emits_the_event() {
        let script = Script::new(vec![text("first answer"), text("second answer")]);
        let (mut agent, controller, mut events) = start(&script).await;
        let handle = tokio::spawn(async move { agent.run().await });
        wait_for(&mut events, paused).await;

        controller
            .send_user_input("hello".to_string())
            .await
            .unwrap();
        wait_for(&mut events, paused).await;
        let before = controller.get_trace().await.unwrap();
        assert_eq!(script.served_by(), vec![START]);

        let outcome = controller
            .switch_model(ModelSwitch::new(script.client(NEXT), "next-model"))
            .await
            .unwrap();
        match outcome {
            ModelSwitchOutcome::Switched {
                current,
                role,
                prewalk_cancelled,
            } => {
                assert_eq!(current.label(), "next/next-model");
                assert_eq!(role, None);
                assert!(!prewalk_cancelled);
            }
            other => panic!("expected switched, got {other:?}"),
        }
        let seen = wait_for(&mut events, |e| {
            matches!(e, AgentEvent::SessionModelChanged { .. })
        })
        .await;
        assert!(seen.iter().any(|e| matches!(
            e,
            AgentEvent::SessionModelChanged { provider, model, previous: Some(prev), .. }
                if provider == NEXT && model == "next-model" && prev.label() == "start/start-model"
        )));

        let current = controller.current_model().await.unwrap().unwrap();
        assert_eq!(current.label(), "next/next-model");
        let crate::agent::protocol::CurrentClientState::Client(snapshot) =
            controller.current_client_state()
        else {
            panic!("client readable")
        };
        assert_eq!(snapshot.1, "next-model");

        // Trace preserved.
        let after = controller.get_trace().await.unwrap();
        assert_eq!(
            serde_json::to_value(&before).unwrap(),
            serde_json::to_value(&after).unwrap()
        );

        // The next turn is served by the new client and model, with the
        // earlier conversation still in the request.
        controller
            .send_user_input("again".to_string())
            .await
            .unwrap();
        wait_for(&mut events, paused).await;
        let served = script.served();
        assert_eq!(script.served_by(), vec![START, NEXT]);
        assert_eq!(served[1].model, "next-model");
        assert!(served[1].messages.len() > served[0].messages.len());

        controller.terminate().await.unwrap();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn a_switch_while_busy_is_rejected_and_changes_nothing() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let script = Script::with_replies(vec![
            crate::agent::scripted_llm::Reply::After(gate.clone(), Box::new(text("late answer"))),
            text("after").into(),
        ]);
        let (mut agent, controller, mut events) = start(&script).await;
        let handle = tokio::spawn(async move { agent.run().await });
        wait_for(&mut events, paused).await;

        controller
            .send_user_input("hello".to_string())
            .await
            .unwrap();
        // Wait until the request is in flight.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while script.served().is_empty() {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let state = controller.get_state().await.unwrap();
        assert!(!matches!(state, PublicAgentState::Paused), "{state:?}");

        let outcome = controller
            .switch_model(ModelSwitch::new(script.client(NEXT), "next-model"))
            .await
            .unwrap();
        match outcome {
            ModelSwitchOutcome::Rejected { reason } => {
                assert!(
                    reason.contains("cannot switch model while the agent is"),
                    "{reason}"
                );
            }
            other => panic!("expected rejection, got {other:?}"),
        }
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().label(),
            "start/start-model"
        );

        gate.notify_one();
        let seen = wait_for(&mut events, paused).await;
        assert!(!seen
            .iter()
            .any(|e| matches!(e, AgentEvent::SessionModelChanged { .. })));
        assert_eq!(script.served_by(), vec![START]);

        // Once paused, the switch works.
        let outcome = controller
            .switch_model(ModelSwitch::new(script.client(NEXT), "next-model"))
            .await
            .unwrap();
        assert!(matches!(outcome, ModelSwitchOutcome::Switched { .. }));

        controller.terminate().await.unwrap();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn a_successful_switch_cancels_a_pending_prewalk_handoff() {
        let script = Script::new(vec![text("answer")]);
        let mut agent = agent_on(&script);
        let prewalk = Prewalk::new(BoundModel::new(script.client("target"), "target-model"));
        agent.arm_prewalk(prewalk.clone()).unwrap();
        let controller = agent.controller();
        let mut events = agent.watch();
        let handle = tokio::spawn(async move { agent.run().await });
        wait_for(&mut events, paused).await;
        assert!(!prewalk.is_spent());

        let outcome = controller
            .switch_model(ModelSwitch::new(script.client(NEXT), "next-model"))
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            ModelSwitchOutcome::Switched {
                prewalk_cancelled: true,
                ..
            }
        ));
        assert!(prewalk.is_spent());
        assert!(!prewalk.has_switched());

        // Even when due, the handoff does not override the user's choice.
        prewalk.record_success("write", None);
        prewalk.record_success("todo_write", Some(1));
        controller.send_user_input("go".to_string()).await.unwrap();
        wait_for(&mut events, paused).await;
        assert_eq!(script.served_by(), vec![NEXT]);
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().label(),
            "next/next-model"
        );

        controller.terminate().await.unwrap();
        let _ = handle.await;
    }

    struct FixedBrain;

    #[async_trait]
    impl Brain for FixedBrain {
        async fn next_step(
            &mut self,
            _context: ThinkerContext,
            _budget: ToolBudgetRef,
        ) -> Result<ThinkerDecision, AgentError> {
            Ok(ThinkerDecision::agent_pause(text("fixed")))
        }
    }

    #[tokio::test]
    async fn a_brain_that_cannot_switch_is_rejected() {
        let script = Script::new(vec![]);
        let mut agent = AgentBuilder::with_brain(Box::new(FixedBrain))
            .sudo()
            .build();
        let controller = agent.controller();
        let mut events = agent.watch();
        let handle = tokio::spawn(async move { agent.run().await });
        wait_for(&mut events, paused).await;
        let outcome = controller
            .switch_model(ModelSwitch::new(script.client(NEXT), "next-model"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            ModelSwitchOutcome::Rejected {
                reason: "this agent cannot change model".to_string()
            }
        );
        assert!(controller.current_model().await.unwrap().is_none());
        controller.terminate().await.unwrap();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn startup_session_model_hides_another_providers_configured_value_before_any_switch() {
        // A configured value of another provider, with no known key prefix,
        // that the startup model happens to equal.
        const UNUSUAL: &str = "unusual-credential-value-98765";
        let cfg: crate::config::config::ShaiConfig = serde_json::from_str(&format!(
            r#"{{"providers":[
                {{"provider":"openai","env_vars":{{"OPENAI_API_KEY":"sk-start-key-11111"}},"model":"{UNUSUAL}","tool_method":"FunctionCall"}},
                {{"provider":"openai","env_vars":{{"OPENAI_API_KEY":"sk-other-key-22222","MY_CREDENTIAL":"{UNUSUAL}"}},"model":"gpt-4.1","tool_method":"FunctionCall"}}
            ],"selected_provider":0}}"#
        ))
        .unwrap();
        let script = Script::new(vec![text("first answer")]);
        let (tools, todos) = AgentBuilder::create_default_tools(Arc::new(FsOperationLog::new()));
        let brain = CoderBrain::new(script.client(START), UNUSUAL.to_string());
        let mut agent = AgentBuilder::with_brain(Box::new(brain))
            .tools(tools)
            .set_todo_storage(todos)
            .sudo()
            .with_config_display_secrets(Some(&cfg))
            .build();
        let controller = agent.controller();
        let mut events = agent.watch();
        let handle = tokio::spawn(async move { agent.run().await });
        wait_for(&mut events, paused).await;

        let current = controller.current_model().await.unwrap().unwrap();
        assert_eq!(current.model, UNUSUAL, "the raw model is kept");
        let debug = format!("{current:?}");
        let display = format!("{current}");
        assert!(!debug.contains(UNUSUAL), "{debug}");
        assert!(!display.contains(UNUSUAL), "{display}");
        assert!(debug.contains("<redacted>"), "{debug}");

        let response = crate::agent::protocol::AgentResponse::CurrentModel {
            current: Some(current),
        };
        let debug = format!("{response:?}");
        assert!(!debug.contains(UNUSUAL), "{debug}");

        controller.terminate().await.unwrap();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn switch_outcome_and_event_hide_a_secret_known_only_from_startup() {
        // A configured value of another provider, with no known key prefix,
        // known to the agent only from its startup registration.
        const UNUSUAL: &str = "unusual-credential-value-98765";
        let script = Script::new(vec![text("first answer")]);
        let (tools, todos) = AgentBuilder::create_default_tools(Arc::new(FsOperationLog::new()));
        let brain = CoderBrain::new(script.client(START), "start-model".to_string());
        let mut agent = AgentBuilder::with_brain(Box::new(brain))
            .tools(tools)
            .set_todo_storage(todos)
            .sudo()
            .build();
        agent.add_display_secrets(vec![UNUSUAL.to_string()]);
        let controller = agent.controller();
        let mut events = agent.watch();
        let handle = tokio::spawn(async move { agent.run().await });
        wait_for(&mut events, paused).await;

        // A bare switch carries no display secrets of its own.
        let outcome = controller
            .switch_model(ModelSwitch::new(script.client(START), UNUSUAL))
            .await
            .unwrap();
        let ModelSwitchOutcome::Switched { current, .. } = &outcome else {
            panic!("not switched: {outcome:?}");
        };
        let debug = format!("{outcome:?}");
        assert!(!debug.contains(UNUSUAL), "{debug}");
        assert!(!format!("{current:?}").contains(UNUSUAL), "{current:?}");
        assert!(!format!("{current}").contains(UNUSUAL), "{current}");

        let seen = wait_for(&mut events, |event| {
            matches!(event, AgentEvent::SessionModelChanged { .. })
        })
        .await;
        let event = seen.last().unwrap();
        let AgentEvent::SessionModelChanged {
            model, previous, ..
        } = event
        else {
            unreachable!()
        };
        let debug = format!("{event:?}");
        assert!(!debug.contains(UNUSUAL), "{debug}");
        assert!(!model.contains(UNUSUAL), "{model}");
        assert!(!format!("{previous:?}").contains(UNUSUAL), "{previous:?}");
        let notice = crate::agent::notice_text(event).unwrap();
        assert!(!notice.contains(UNUSUAL), "{notice}");

        let current = controller.current_model().await.unwrap().unwrap();
        assert_eq!(current.model, UNUSUAL, "the raw model is kept");

        controller.terminate().await.unwrap();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn session_model_debug_and_display_hide_a_configured_value_used_as_a_bare_model() {
        use crate::config::model_switch::SessionModel;

        // A configured value with no known key prefix, used as a bare model.
        const UNUSUAL: &str = "unusual-credential-value-98765";
        let script = Script::new(vec![text("first answer")]);
        let (mut agent, controller, mut events) = start(&script).await;
        let handle = tokio::spawn(async move { agent.run().await });
        wait_for(&mut events, paused).await;

        let outcome = controller
            .switch_model(
                ModelSwitch::new(script.client(START), UNUSUAL)
                    .with_display_secrets(vec![UNUSUAL.to_string()]),
            )
            .await
            .unwrap();
        assert!(
            matches!(outcome, ModelSwitchOutcome::Switched { .. }),
            "not switched: {outcome:?}"
        );
        assert!(!format!("{outcome:?}").contains(UNUSUAL), "{outcome:?}");

        let current = controller.current_model().await.unwrap().unwrap();
        assert_eq!(current.model, UNUSUAL, "the raw model is kept");
        let debug = format!("{current:?}");
        let display = format!("{current}");
        assert!(!debug.contains(UNUSUAL), "{debug}");
        assert!(!display.contains(UNUSUAL), "{display}");

        let response = crate::agent::protocol::AgentResponse::CurrentModel {
            current: Some(current),
        };
        let debug = format!("{response:?}");
        assert!(!debug.contains(UNUSUAL), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");

        // Without the configured values, pattern-shaped keys are still hidden.
        const KEY: &str = "sk-pasted-key-0123456789abcdef";
        let plain = SessionModel::new("openai", KEY);
        assert_eq!(plain.model, KEY);
        assert!(!format!("{plain:?}").contains(KEY));
        assert!(!format!("{plain}").contains(KEY));
        let other = SessionModel::new("openai", KEY).redacted_with(&[]);
        assert_eq!(plain, other, "equality ignores how a model is shown");
        assert_ne!(plain, SessionModel::new("openai", "gpt-4o".to_string()));

        controller.terminate().await.unwrap();
        let _ = handle.await;
    }

    #[test]
    fn session_model_changed_notice_debug_and_log_redact_a_key_shaped_model() {
        use crate::agent::AgentEventHandler;

        const KEY: &str = "sk-pasted-key-0123456789abcdef";
        let event = AgentEvent::SessionModelChanged {
            provider: "openai".to_string(),
            model: KEY.to_string(),
            previous: Some(crate::config::model_switch::SessionModel::new(
                "openai".to_string(),
                KEY.to_string(),
            )),
            role: None,
            prewalk_cancelled: false,
        };
        let notice = crate::agent::notice_text(&event).unwrap();
        assert!(!notice.contains("pasted-key"), "{notice}");
        assert!(notice.contains("<redacted>"), "{notice}");
        let debug = format!("{event:?}");
        assert!(!debug.contains("pasted-key"), "{debug}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.log");
        let logger =
            crate::agent::output::FileEventLogger::new(path.to_string_lossy().into_owned());
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(logger.handle_event(event));
        let logged = std::fs::read_to_string(&path).unwrap();
        assert!(logged.contains("SessionModelChanged"), "{logged}");
        assert!(!logged.contains("pasted-key"), "{logged}");
    }

    #[tokio::test]
    async fn an_attached_advisor_hides_the_switched_provider_secrets() {
        use crate::advisor::{Advisor, AdvisorLimits};
        use crate::config::config::ShaiConfig;

        const UNUSUAL: &str = "unusual-credential-value-98765";
        const USUAL: &str = "sk-switched-provider-key-24680";
        let config: ShaiConfig = serde_json::from_str(&format!(
            r#"{{"providers":[
                {{"provider":"openai","env_vars":{{"OPENAI_API_KEY":"sk-start-key-11111"}},"model":"gpt-4o","tool_method":"FunctionCall"}},
                {{"provider":"openai","env_vars":{{"OPENAI_API_KEY":"{USUAL}","MY_CREDENTIAL":"{UNUSUAL}"}},"model":"gpt-4.1","tool_method":"FunctionCall"}}
            ],"selected_provider":0}}"#
        ))
        .unwrap();
        let switch = crate::config::model_switch::resolve_model_switch(
            Some(&config),
            "openai/gpt-4.1",
            None,
        )
        .unwrap();
        assert!(
            switch.secrets().iter().any(|(_, v)| v == UNUSUAL),
            "an unusual variable name is kept, as at startup"
        );

        let start_config: ShaiConfig = serde_json::from_str(
            r#"{"providers":[{"provider":"openai","env_vars":{"OPENAI_API_KEY":"sk-start-key-11111"},"model":"gpt-4o","tool_method":"FunctionCall"}],"selected_provider":0}"#,
        )
        .unwrap();
        let script = Script::new(vec![]);
        let mut agent = agent_on(&script);
        let dir = tempfile::tempdir().unwrap();
        let advisor = Advisor::new(
            BoundModel::new(script.client("advisor"), "advisor-model"),
            dir.path(),
            AdvisorLimits {
                max_calls: 5,
                cooldown_turns: 0,
            },
            &start_config,
        )
        .unwrap();
        agent.set_advisor(advisor).unwrap();
        let session = agent.advisor.as_ref().unwrap();
        assert!(!session.hides_for_test(UNUSUAL));

        // Drive the switch on the agent itself, so it can be inspected after.
        agent.state = crate::agent::InternalAgentState::Paused;
        let outcome = agent.switch_session_model(switch).await;
        assert!(
            matches!(outcome, ModelSwitchOutcome::Switched { .. }),
            "{outcome:?}"
        );
        let session = agent.advisor.as_ref().expect("advisor stays attached");
        assert!(session.hides_for_test(UNUSUAL), "unusual variable value");
        assert!(session.hides_for_test(USUAL), "provider key");
    }

    #[test]
    fn request_and_event_debug_show_only_provider_and_model() {
        let client = Arc::new(shai_llm::LlmClient::openai(
            "sk-debug-secret-0123456789".to_string(),
        ));
        let request = crate::agent::AgentRequest::SwitchModel(ModelSwitch::new(client, "gpt-4o"));
        let debug = format!("{request:?}");
        assert!(!debug.contains("sk-debug-secret"), "{debug}");
        assert!(debug.contains("gpt-4o"), "{debug}");

        let event = AgentEvent::SessionModelChanged {
            provider: "openai".to_string(),
            model: "gpt-4o".to_string(),
            previous: None,
            role: Some("fast".to_string()),
            prewalk_cancelled: false,
        };
        let debug = format!("{event:?}");
        assert!(debug.contains("SessionModelChanged"), "{debug}");
        let notice = crate::agent::notice_text(&event).unwrap();
        assert_eq!(
            notice,
            "model: switched to openai/gpt-4o (role fast), the conversation continues there"
        );
    }

    #[tokio::test]
    async fn a_configured_key_without_a_known_prefix_is_redacted_everywhere_shown() {
        use crate::agent::AgentEventHandler;
        use crate::config::config::ShaiConfig;
        use crate::config::model_switch::resolve_model_switch;

        const KEY: &str = "my-unprefixed-secret-value-999";
        let config: ShaiConfig = serde_json::from_str(&format!(
            r#"{{"providers":[
                {{"provider":"openai","env_vars":{{"OPENAI_API_KEY":"sk-start-key-11111"}},"model":"gpt-4o","tool_method":"FunctionCall"}},
                {{"provider":"openai_compatible","env_vars":{{"OPENAI_COMPATIBLE_API_KEY":"{KEY}","OPENAI_COMPATIBLE_BASE_URL":"http://127.0.0.1:9/v1"}},"model":"custom","tool_method":"FunctionCall"}}
            ],"selected_provider":0}}"#
        ))
        .unwrap();
        let script = Script::new(vec![text("answer")]);
        let cur = (script.client(START), "start-model".to_string());
        let switch = resolve_model_switch(Some(&config), KEY, Some(&cur)).unwrap();
        // The model sent with requests is the one the user named.
        assert_eq!(switch.model(), KEY);
        assert!(!switch.label().contains(KEY), "{}", switch.label());
        assert!(switch.label().contains("<redacted>"), "{}", switch.label());
        let debug = format!("{switch:?}");
        assert!(!debug.contains(KEY), "{debug}");

        let mut agent = agent_on(&script);
        let controller = agent.controller();
        let mut events = agent.watch();
        let handle = tokio::spawn(async move { agent.run().await });
        wait_for(&mut events, paused).await;
        let outcome = controller.switch_model(switch).await.unwrap();
        let debug = format!("{outcome:?}");
        assert!(!debug.contains(KEY), "{debug}");
        match &outcome {
            ModelSwitchOutcome::Switched { current, .. } => {
                assert!(!current.model.contains(KEY), "{}", current.model);
            }
            other => panic!("expected switched, got {other:?}"),
        }
        // The brain still sends the model the user named.
        let sent = controller.current_model().await.unwrap().unwrap();
        assert_eq!(sent.model, KEY);

        let seen = wait_for(&mut events, |e| {
            matches!(e, AgentEvent::SessionModelChanged { .. })
        })
        .await;
        let event = seen
            .into_iter()
            .find(|e| matches!(e, AgentEvent::SessionModelChanged { .. }))
            .unwrap();
        let notice = crate::agent::notice_text(&event).unwrap();
        assert!(!notice.contains(KEY), "{notice}");
        assert!(notice.contains("<redacted>"), "{notice}");
        let debug = format!("{event:?}");
        assert!(!debug.contains(KEY), "{debug}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.log");
        let logger =
            crate::agent::output::FileEventLogger::new(path.to_string_lossy().into_owned());
        logger.handle_event(event).await;
        let logged = std::fs::read_to_string(&path).unwrap();
        assert!(logged.contains("SessionModelChanged"), "{logged}");
        assert!(!logged.contains(KEY), "{logged}");

        controller.terminate().await.unwrap();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn session_model_reports_the_new_model_while_the_next_turn_holds_the_brain() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let script = Script::with_replies(vec![crate::agent::scripted_llm::Reply::After(
            gate.clone(),
            Box::new(text("late answer")),
        )]);
        let (mut agent, controller, mut events) = start(&script).await;
        let handle = tokio::spawn(async move { agent.run().await });
        wait_for(&mut events, paused).await;
        // Cache the model before the switch.
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().label(),
            "start/start-model"
        );

        let outcome = controller
            .switch_model(ModelSwitch::new(script.client(NEXT), "next-model"))
            .await
            .unwrap();
        assert!(matches!(outcome, ModelSwitchOutcome::Switched { .. }));

        // The first request after the switch, with no model query in between.
        controller
            .send_user_input("hello".to_string())
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while script.served().is_empty() {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(
            controller.current_client_state(),
            crate::agent::protocol::CurrentClientState::Busy
        ));
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().label(),
            "next/next-model"
        );

        gate.notify_one();
        wait_for(&mut events, paused).await;
        controller.terminate().await.unwrap();
        let _ = handle.await;
    }
}
