#![allow(clippy::collapsible_if)]
#![allow(clippy::large_enum_variant)]
#![allow(clippy::collapsible_match)]
use std::io::{self, Write};

use crossterm::execute;
use crossterm::terminal::{self, disable_raw_mode};
use futures::StreamExt;
use ratatui::prelude::CrosstermBackend;
use ratatui::Terminal;
use ratatui::{TerminalOptions, Viewport};
use shai_core::agent::{AgentController, AgentEvent, PublicAgentState};
use shai_core::runners::coder::coder::coder;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::{interval, Duration};
use tracing::{debug, warn};

use super::agent_meta::AgentMeta;
use super::agent_state::AgentState;
use crate::session_options::SessionOptions;

use super::handler::AgentHandler;
use super::input::InputArea;
use super::renderer::RenderManager;
use super::session_picker::SessionPicker;
use super::shortcuts::Shortcuts;
use super::statusbar::StatusBar;
use super::theme::Theme;
use super::ui_state::UiState;

pub struct AppRunningAgent {
    pub(crate) handle: JoinHandle<()>,
    pub(crate) events: broadcast::Receiver<AgentEvent>,
    pub(crate) controller: AgentController,
    pub(crate) tools: Vec<(String, String)>,
}

pub enum InitialModal {
    None,
    AgentPicker,
    SessionPicker,
}

pub struct App<'a> {
    pub(crate) terminal: Option<Terminal<CrosstermBackend<io::Stdout>>>,
    pub(crate) agent: Option<AppRunningAgent>,
    pub(crate) agent_state: AgentState,
    pub(crate) agent_meta: AgentMeta,
    pub(crate) ui_state: UiState<'a>,
    pub(crate) renderer: RenderManager,
    pub(crate) input: InputArea<'a>,
    pub(crate) shortcuts: Shortcuts,
    pub(crate) status_bar: StatusBar,
    pub(crate) initial_modal: InitialModal,
    pub(crate) initial_prompt: Option<String>,
    pub(crate) session_options: SessionOptions,
    /// Lines about the session's options that are waiting to be shown.
    pub(crate) session_notices: Vec<String>,
    /// Agents this session has started so far.
    pub(crate) agents_started: u32,
    pub(crate) event_reader: Option<crossterm::event::EventStream>,
}

impl App<'_> {
    pub async fn start_agent(
        &mut self,
        agent_name: Option<&str>,
    ) -> Result<String, Box<dyn std::error::Error>> {
        use shai_core::agent::builder::AgentBuilder;
        use shai_core::agent::Agent;
        use shai_core::config::agent::AgentConfig;

        // The agent this one replaces may have handed off without its
        // announcement having been read. Say so before moving on.
        self.show_unseen_switch();
        // What the session was asked for follows the config, which is read
        // again for every agent: a handoff still to come is aimed at what its
        // target resolves to now, or given up if it no longer resolves.
        if self.agents_started > 0 {
            let notices = self.session_options.refresh();
            self.session_notices.extend(notices);
        }

        let mut agent = if let Some(name) = agent_name {
            let config = AgentConfig::load(name)?;
            self.agent_meta.set_model(config.llm_provider.model.clone());
            self.agent_meta
                .set_provider(config.llm_provider.provider.clone());
            self.agent_meta.set_name(Some(name.to_string()));
            let agent_builder = AgentBuilder::from_config(config).await?;
            self.agent_state
                .mcp_manager_mut()
                .set_servers(agent_builder.mcp_status.clone());
            agent_builder.build()
        } else {
            // As at start-up: a config file that is there and cannot be read
            // is not replaced by the built-in default, which would send the
            // conversation to a provider the user did not choose.
            // The file is loaded once, and the primary model built from that
            // load, so it cannot break between a check and the read.
            let config = SessionOptions::primary_config()?;
            let (llm, model) = config.get_llm_from_config().await?;
            self.agent_meta.set_model(model.clone());
            self.agent_meta
                .set_provider(llm.provider().name().to_string());
            self.agent_meta.set_name(None);
            let mut agent = coder(Arc::new(llm), model);
            agent.add_display_secrets(shai_core::config::model_switch::provider_secret_values(
                Some(&config),
            ));
            agent
        };

        // A handoff that has not happened yet stays armed on an agent that
        // replaces the previous one, if that agent can hand off at all. Once
        // it has happened, no agent is armed again. The advisor follows the
        // session from one agent to the next, and so does its review counter.
        let notices = self.session_options.arm(&mut agent);
        self.session_notices.extend(notices);

        let banner = if let Some(name) = agent_name {
            format!(
                "\x1b[2m░ agent {} - {} on {}\x1b[0m",
                name,
                self.agent_meta.model(),
                self.agent_meta.provider()
            )
        } else {
            format!(
                "\x1b[2m░ {} on {}\x1b[0m",
                self.agent_meta.model(),
                self.agent_meta.provider()
            )
        };

        let controller = agent.controller();
        let events = agent.watch();
        let handle = tokio::spawn(async move {
            match agent.run().await {
                Ok(result) => debug!(target: "agent::loop", "Agent completed: {:?}", result),
                Err(error) => warn!(target: "agent::loop", "Agent failed: {}", error),
            }
        });

        self.agent = Some(AppRunningAgent {
            handle,
            controller: controller.clone(),
            events,
            tools: Vec::new(),
        });

        let saved_prompts = shai_core::tools::prompts::load_active_prompts_from_disk();
        if !saved_prompts.is_empty() {
            let _ = controller.set_active_prompts(saved_prompts).await;
        }

        self.status_bar.set_model(self.agent_meta.model());
        self.status_bar.set_provider(self.agent_meta.provider());
        self.refresh_status_bar();
        self.agents_started += 1;

        Ok(banner)
    }

    /// Show the lines about the session's options that are waiting.
    pub(crate) fn show_session_notices(&mut self) {
        if self.session_notices.is_empty() {
            return;
        }
        let stick = self.renderer.history().at_bottom();
        for notice in std::mem::take(&mut self.session_notices) {
            self.renderer.history_mut().add_system_text(&notice);
        }
        if stick {
            self.renderer.history_mut().scroll_to_bottom();
        }
    }

    /// Show a notice event, and follow a model switch in the display.
    fn show_notice(&mut self, event: &AgentEvent) {
        if let AgentEvent::SessionModelChanged {
            provider, model, ..
        } = event
        {
            // Show the model the user picked with /model. A key pasted as a
            // model name must not show up in the header or status bar.
            use shai_core::config::model_switch as ms;
            // Pattern redaction plus the configured provider values, so a
            // configured key without a known prefix is not shown either.
            let secrets = ms::provider_secret_values(self.model_switch_config().as_ref());
            let model = ms::redact_with(model, &secrets);
            let provider = ms::redact_with(provider, &secrets);
            self.agent_meta.set_model(model.clone());
            self.agent_meta.set_provider(provider.clone());
            self.status_bar.set_model(&model);
            self.status_bar.set_provider(&provider);
        }
        if let AgentEvent::ModelSwitched { provider, model } = event {
            // Show where the conversation goes from now on.
            self.agent_meta.set_model(model.clone());
            self.agent_meta.set_provider(provider.clone());
            self.status_bar.set_model(model);
            self.status_bar.set_provider(provider);
        }
        if let Some(notice) = shai_core::agent::notice_text(event) {
            let stick = self.renderer.history().at_bottom();
            self.renderer.history_mut().add_system_text(&notice);
            if stick {
                self.renderer.history_mut().scroll_to_bottom();
            }
            self.notify(&notice, Duration::from_secs(8));
        }
    }

    /// Announce a handoff that happened without its event reaching this
    /// loop: events are dropped when the loop falls far behind, and with an
    /// agent that is replaced before they are read.
    pub(crate) fn show_unseen_switch(&mut self) {
        if let Some(event) = self.session_options.take_unseen_switch() {
            self.show_notice(&event);
        }
    }

    async fn receive_agent_event(&mut self) -> Option<AgentEvent> {
        if let Some(ref mut agent) = self.agent {
            agent.events.recv().await.ok()
        } else {
            None
        }
    }

    pub(crate) fn render_restored_trace(
        &mut self,
        trace: &[openai_dive::v1::resources::chat::ChatMessage],
    ) {
        use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent};

        for message in trace {
            let formatted = match message {
                ChatMessage::User { content, .. } => match content {
                    ChatMessageContent::Text(text) => {
                        self.renderer
                            .formatter()
                            .format_event(&AgentEvent::UserInput {
                                input: text.clone(),
                            })
                    }
                    _ => None,
                },
                ChatMessage::Assistant { content, .. } => {
                    if let Some(ChatMessageContent::Text(text)) = content {
                        if text.trim().is_empty() {
                            None
                        } else {
                            Some(format!("\n\u{25cf} {}", text))
                        }
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(text) = formatted {
                self.renderer.history_mut().add_text(&text);
            }
        }
    }

    pub(crate) async fn restore_session(&mut self, session_id: &str) -> io::Result<()> {
        use openai_dive::v1::resources::chat::{ChatMessage, ChatMessageContent};

        let session =
            shai_core::session::SessionPersist::load_session(session_id).map_err(|e| {
                io::Error::other(format!("Failed to load session {}: {}", session_id, e))
            })?;

        self.agent_state
            .session_manager_mut()
            .set_session_id(&session.session_id);

        // Signals were reset in `try_run` before this agent was started.
        if let Some(ref agent) = self.agent {
            let _ = agent.controller.load_trace(session.trace.clone()).await;
        }

        let user_inputs: Vec<String> = session
            .trace
            .iter()
            .filter_map(|msg| match msg {
                ChatMessage::User {
                    content: ChatMessageContent::Text(text),
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .collect();
        self.input.set_history(user_inputs);

        self.render_restored_trace(&session.trace);
        self.renderer.history_mut().scroll_to_bottom();
        self.refresh_status_bar();
        Ok(())
    }

    /// Whether the running agent may be replaced by one on the agent
    /// `agent_name` (`None`: the primary model of the auth config). Not when
    /// that would start from an auth config that is there and cannot be
    /// read: the new agent would not start, and the session would be left
    /// without one. The user is told why.
    pub(crate) fn may_replace_agent(&mut self, agent_name: Option<&str>) -> bool {
        if agent_name.is_some() {
            return true;
        }
        self.may_replace_agent_given(SessionOptions::config_problem())
    }

    /// [`App::may_replace_agent`] for an agent on the auth config, given what
    /// is wrong with that config file, if anything.
    fn may_replace_agent_given(&mut self, config_problem: Option<String>) -> bool {
        match config_problem {
            Some(problem) => {
                self.session_notices
                    .push(format!("the agent was not replaced: {problem}"));
                false
            }
            None => true,
        }
    }

    pub async fn swap_agent(
        &mut self,
        agent_name: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.may_replace_agent(agent_name) {
            return Ok(());
        }
        let trace = if let Some(ref agent) = self.agent {
            agent.controller.get_trace().await.ok()
        } else {
            None
        };

        if let Some(agent) = self.agent.take() {
            let _ = agent.controller.terminate().await;
            let _ = agent.handle.await;
        }

        self.start_agent(agent_name).await?;

        if let Some(trace) = trace {
            if let Some(ref agent) = self.agent {
                let _ = agent.controller.load_trace(trace).await;
            }
        }

        Ok(())
    }

    async fn handle_agent_event(&mut self, event: AgentEvent) -> io::Result<()> {
        self.agent_state.handle_event(&event).await;
        self.renderer.handle_event(&event).await;

        if let AgentEvent::StatusChanged { new_status, .. } = &event {
            self.input
                .set_agent_running(!matches!(new_status, PublicAgentState::Paused));
            self.status_bar
                .set_agent_mode(&self.input.agent_mode().status_bar_str());
            if matches!(new_status, PublicAgentState::Paused) {
                if let Some(ref agent_ref) = self.agent {
                    if let Ok(trace) = agent_ref.controller.get_trace().await {
                        let sid = self.agent_state.session_manager().session_id().to_string();
                        tokio::spawn(async move {
                            if let Err(e) =
                                shai_core::session::SessionPersist::save_session(&sid, trace)
                            {
                                tracing::warn!("Failed to save session {}: {}", sid, e);
                            }
                        });
                    }
                }
            }
        }

        // One-shot: the handoff is over for this session. If it has been
        // announced already (see `show_unseen_switch`), this is a repeat.
        let repeat = match &event {
            AgentEvent::ModelSwitched { provider, model } => {
                !self.session_options.on_model_switched(provider, model)
            }
            _ => false,
        };
        if !repeat {
            self.show_notice(&event);
        }

        if let AgentEvent::TokenUsage { .. } = &event {
            self.status_bar.set_tokens(
                self.agent_state.token_counter().input_tokens(),
                self.agent_state.token_counter().output_tokens(),
            );
        }

        self.refresh_status_bar();
        Ok(())
    }

    fn refresh_status_bar(&mut self) {
        if let Ok(cwd) = std::env::current_dir() {
            self.status_bar.set_location(cwd.to_string_lossy().as_ref());
        }
        if self.status_bar.git_needs_refresh() {
            if let Ok(output) = std::process::Command::new("git")
                .args(["rev-parse", "--abbrev-ref", "HEAD"])
                .output()
            {
                if output.status.success() {
                    let branch = String::from_utf8_lossy(&output.stdout);
                    self.status_bar.set_git_branch(branch.trim());
                }
            }
        }
        self.status_bar
            .set_tool_call_method(self.input.tool_call_method_str());
    }
}

// UI-related Internals
impl App<'_> {
    pub fn new() -> Self {
        let theme = Theme::from_config();
        let palette = theme.palette();
        let shortcuts = Shortcuts::load();
        let mut input = InputArea::new(palette);
        input.set_shortcuts(
            shortcuts.cancel_task().clone(),
            shortcuts.clear_input().clone(),
            shortcuts.paste().clone(),
        );

        Self {
            terminal: None,
            agent: None,
            agent_state: AgentState::new(),
            agent_meta: AgentMeta::new(),
            ui_state: UiState::new(),
            renderer: RenderManager::new(),
            input,
            shortcuts,
            status_bar: StatusBar::new(theme),
            initial_modal: InitialModal::None,
            initial_prompt: None,
            session_options: SessionOptions::default(),
            session_notices: Vec::new(),
            agents_started: 0,
            event_reader: None,
        }
    }

    /// Drop the main event reader so a nested full-screen view (auth,
    /// permission modal, viewer, ...) can create its own.
    ///
    /// Crossterm has a single global event reader behind a mutex, and an idle
    /// [`crossterm::event::EventStream`] keeps that mutex held in its waker
    /// thread while blocked on input. A nested view constructing a second
    /// stream would then deadlock until the next key press, leaving a black
    /// screen. Dropping the stream shuts its waker thread down and releases
    /// the lock; the global reader itself (and any queued events) survives.
    pub(crate) fn suspend_event_reader(&mut self) {
        self.event_reader = None;
    }

    /// Re-create the main event reader after a nested view exited.
    pub(crate) fn resume_event_reader(&mut self) {
        self.event_reader = Some(crossterm::event::EventStream::new());
    }

    pub fn notify(&mut self, msg: &str, duration: std::time::Duration) {
        self.status_bar.set_notification(msg, duration);
    }

    pub async fn run(
        &mut self,
        agent_name: Option<String>,
        restore_session_id: Option<String>,
    ) -> io::Result<()> {
        let x = self.try_run(agent_name, restore_session_id).await;

        let _ = execute!(
            std::io::stdout(),
            crossterm::event::DisableMouseCapture,
            crossterm::event::PopKeyboardEnhancementFlags,
        );
        std::io::stdout().flush().ok();
        let _ = disable_raw_mode();

        if let Err(e) = x {
            println!();
            eprintln!("{}\r\n", e);
        }

        println!();
        println!();
        Ok(())
    }

    async fn try_run(
        &mut self,
        agent_name: Option<String>,
        restore_session_id: Option<String>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let agent_name_ref = agent_name.as_deref();
        // A restored conversation starts the trigger over. Reset before the
        // agent is armed, so it holds the new empty signals; after start the
        // agent runs in another task and cannot be given a new Arc.
        if restore_session_id.is_some() {
            self.session_options.reset_prewalk_signals();
        }
        let banner =
            self.start_agent(agent_name_ref)
                .await
                .map_err(|e| -> Box<dyn std::error::Error> {
                    if let Some(name) = agent_name_ref {
                        format!("could not start custom agent '{}': {}", name, e).into()
                    } else {
                        "could not start shai agent, run shai auth first"
                            .to_string()
                            .into()
                    }
                })?;

        self.terminal = Some(ratatui::init_with_options(TerminalOptions {
            viewport: Viewport::Fullscreen,
        }));

        execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)?;

        if let Some(ref mut terminal) = self.terminal {
            terminal.clear()?;
        }

        self.renderer
            .history_mut()
            .add_text(&super::theme::welcome_text());
        if !banner.is_empty() {
            self.renderer.history_mut().add_text(&banner);
        }
        // Lines about the session's options are shown by the loop below,
        // under a restored conversation rather than above it.

        std::io::stdout().flush().ok();

        if let Some(session_id) = restore_session_id {
            self.restore_session(&session_id).await?;
        }

        // Show initial modal if requested
        match self.initial_modal {
            InitialModal::AgentPicker => {
                self.ui_state.agent_picker = Some(super::agent_picker::AgentPicker::new(
                    self.status_bar.palette(),
                ));
            }
            InitialModal::SessionPicker => {
                let sessions =
                    shai_core::session::SessionPersist::list_sessions().unwrap_or_default();
                self.ui_state.session_picker =
                    Some(SessionPicker::new(sessions, self.status_bar.palette()));
            }
            InitialModal::None => {}
        }

        // Send initial prompt if provided (interactive mode)
        if let Some(prompt) = self.initial_prompt.take() {
            if let Some(ref agent) = self.agent {
                let _ = agent.controller.send_user_input(prompt).await;
            }
        }

        let mut animation_timer = interval(Duration::from_millis(100));
        self.resume_event_reader();

        while !self.ui_state.exit {
            self.show_session_notices();
            self.draw_ui()
                .map_err(|_| -> Box<dyn std::error::Error> { "oops... (x_x)'".into() })?;

            let mut reader = self.event_reader.take().unwrap_or_default();

            tokio::select! {
                agent_event = self.receive_agent_event(), if self.agent.is_some() => {
                    self.event_reader = Some(reader);
                    match agent_event {
                        Some(event) => self.handle_agent_event(event).await?,
                        // Events were missed. A handoff may be among them.
                        None => self.show_unseen_switch(),
                    }
                    reader = self.event_reader.take().unwrap_or_default();
                }

                crossterm_event = reader.next() => {
                    self.event_reader = Some(reader);
                    if let Some(Ok(event)) = crossterm_event {
                        self.handle_crossterm_event(event).await?;
                    }
                    reader = self.event_reader.take().unwrap_or_default();
                }

                _ = animation_timer.tick() => {
                    self.event_reader = Some(reader);
                    if let Some(action) = self.input.check_pending_enter() {
                        self.handle_user_action(action).await?;
                    }
                    reader = self.event_reader.take().unwrap_or_default();
                }
            }

            self.event_reader = Some(reader);
            self.check_permission_queue().await?;
        }
        Ok(())
    }
}

impl App<'_> {
    /// Config that `/model` resolves roles and `<provider>/<model>` against:
    /// the session's startup primary snapshot, which `/auth` refreshes.
    fn model_switch_config(&self) -> Option<shai_core::config::config::ShaiConfig> {
        shai_core::config::model_switch::load_switch_config().ok()
    }

    fn show_model_text(&mut self, text: &str) {
        let stick = self.renderer.history().at_bottom();
        self.renderer.history_mut().add_system_text(text);
        if stick {
            self.renderer.history_mut().scroll_to_bottom();
        }
    }

    /// Handle `/model` and `/model <spec>`.
    pub(crate) async fn handle_model_command(&mut self, args: &[&str]) {
        use shai_core::config::model_switch as ms;

        if self.agent.is_none() {
            self.notify("No active agent", Duration::from_secs(2));
            return;
        }
        let command = match args {
            [] => Ok(ms::ModelCommand::Show),
            [spec] => Ok(ms::ModelCommand::Switch((*spec).to_string())),
            _ => Err(ms::ModelSwitchError::TooManyArguments),
        };
        match command {
            Err(error) => {
                let text = format!("/model: {error}");
                self.show_model_text(&text);
                self.notify(&text, Duration::from_secs(4));
            }
            Ok(ms::ModelCommand::Show) => self.show_model_picker().await,
            Ok(ms::ModelCommand::Switch(spec)) => self.switch_session_model(&spec).await,
        }
    }

    async fn current_session_model(&self) -> Option<shai_core::config::model_switch::SessionModel> {
        let agent = self.agent.as_ref()?;
        agent.controller.current_model().await.ok().flatten()
    }

    /// `/model` without an argument: list the choices in the history and
    /// open the picker over them.
    async fn show_model_picker(&mut self) {
        use shai_core::config::model_switch as ms;

        let current = self.current_session_model().await;
        let config = self.model_switch_config();
        let choices = ms::model_choices(config.as_ref(), current.as_ref());
        let secrets = ms::provider_secret_values(config.as_ref());
        let listing = ms::format_model_listing(current.as_ref(), &choices, &secrets);
        self.show_model_text(&listing);
        if choices.is_empty() {
            self.notify(
                "No configured roles or provider models; use /model <provider>/<model>",
                Duration::from_secs(4),
            );
            return;
        }
        let title = match &current {
            Some(current) => format!(
                "Select Model (current: {})",
                ms::redact_with(&current.label(), &secrets)
            ),
            None => "Select Model".to_string(),
        };
        self.ui_state.model_picker = Some(super::model_picker::ModelPicker::new(
            title,
            choices,
            self.status_bar.palette(),
        ));
    }

    /// Resolve `spec` and ask the agent to switch to it.
    pub(crate) async fn switch_session_model(&mut self, spec: &str) {
        use shai_core::config::model_switch as ms;

        let Some(agent) = self.agent.as_ref() else {
            self.notify("No active agent", Duration::from_secs(2));
            return;
        };
        let controller = agent.controller.clone();
        let config = self.model_switch_config();
        let secrets = ms::provider_secret_values(config.as_ref());
        let resolved = match resolve_with_current(&controller, config.as_ref(), spec).await {
            Ok(switch) => switch,
            Err(error) => {
                let text = ms::redact_with(
                    &format!("/model: {error}; the model is unchanged"),
                    &secrets,
                );
                self.show_model_text(&text);
                self.notify(&text, Duration::from_secs(6));
                return;
            }
        };
        match controller.switch_model(resolved).await {
            Ok(ms::ModelSwitchOutcome::Switched {
                current,
                prewalk_cancelled,
                ..
            }) => {
                // The agent's SessionModelChanged event updates the status
                // bar and is the one confirmation in the scrollback; only
                // update the display here, so it is not announced twice.
                let model = ms::redact_with(&current.model, &secrets);
                let provider = ms::redact_with(&current.provider, &secrets);
                self.status_bar.set_model(&model);
                self.status_bar.set_provider(&provider);
                self.agent_meta.set_model(model);
                self.agent_meta.set_provider(provider);
                // A handoff the session still holds, but this agent could
                // not be armed with, must not run on a later agent either.
                let session_cancelled = self.session_options.cancel_pending_prewalk();
                if prewalk_cancelled {
                    self.session_options.forget_cancelled_prewalk();
                } else if session_cancelled {
                    self.show_model_text("/model: the pending prewalk handoff was cancelled");
                }
            }
            Ok(ms::ModelSwitchOutcome::Rejected { reason }) => {
                let text = ms::redact_with(
                    &format!("/model: {reason}; the model is unchanged"),
                    &secrets,
                );
                self.show_model_text(&text);
                self.notify(&text, Duration::from_secs(6));
            }
            Err(error) => {
                let text = ms::redact_with(
                    &format!("/model: could not switch model ({error}); the model is unchanged"),
                    &secrets,
                );
                self.show_model_text(&text);
                self.notify(&text, Duration::from_secs(6));
            }
        }
    }
}

/// Resolve `spec`, giving a bare model name the client the session uses.
async fn resolve_with_current(
    controller: &shai_core::agent::AgentController,
    config: Option<&shai_core::config::config::ShaiConfig>,
    spec: &str,
) -> Result<
    shai_core::config::model_switch::ModelSwitch,
    shai_core::config::model_switch::ModelSwitchError,
> {
    use shai_core::config::model_switch as ms;

    // First resolve as if the session had no current client. A role or a
    // configured provider reference resolves without one; only a bare model
    // name needs the current client.
    match ms::resolve_model_switch(config, spec, None) {
        Err(ms::ModelSwitchError::NoCurrentProvider { spec: shown }) => {
            // The current client can only be read while no step holds the
            // brain. While it is held, say the agent is busy rather than
            // that the session has no model.
            use shai_core::agent::protocol::CurrentClientState;
            match controller.current_client_state() {
                CurrentClientState::Client(current) => {
                    ms::resolve_model_switch(config, spec, Some(&current))
                }
                CurrentClientState::Busy => Err(ms::ModelSwitchError::Busy),
                CurrentClientState::None => {
                    Err(ms::ModelSwitchError::NoCurrentProvider { spec: shown })
                }
            }
        }
        other => other,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) static CONFIG_HOME_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    pub(crate) struct ConfigHomeGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl ConfigHomeGuard {
        pub(crate) fn set(home: &std::path::Path) -> Self {
            let previous = std::env::var_os("XDG_CONFIG_HOME");
            std::env::set_var("XDG_CONFIG_HOME", home);
            Self { previous }
        }
    }

    impl Drop for ConfigHomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
        }
    }

    fn auth_home(auth_json: &str) -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let shai = dir.path().join("shai");
        std::fs::create_dir_all(&shai).unwrap();
        std::fs::write(shai.join("auth.config.json"), auth_json).unwrap();
        dir
    }

    use super::*;
    use crate::session_options::test_support::hand_off;
    use shai_core::agent::Prewalk;
    use shai_core::config::roles::BoundModel;
    use shai_llm::LlmClient;

    /// A handoff to a target that is never contacted: building a client
    /// opens no socket.
    fn prewalk() -> Prewalk {
        Prewalk::new(BoundModel::new(
            Arc::new(LlmClient::ollama("http://127.0.0.1:9/v1".to_string())),
            "qwen3:8b",
        ))
    }

    fn switched() -> AgentEvent {
        AgentEvent::ModelSwitched {
            provider: "ollama".to_string(),
            model: "qwen3:8b".to_string(),
        }
    }

    fn app_with(prewalk: Prewalk) -> App<'static> {
        let mut app = App::new();
        app.agent_meta.set_model("big-model".to_string());
        app.agent_meta.set_provider("openai".to_string());
        app.session_options = SessionOptions::with_prewalk(prewalk);
        app
    }

    fn switch_lines(app: &App<'_>) -> usize {
        app.renderer
            .history()
            .raw_text()
            .matches("prewalk: switched to ollama/qwen3:8b")
            .count()
    }

    #[tokio::test]
    async fn a_model_switch_is_shown_and_ends_the_handoff() {
        let mut app = app_with(prewalk());
        assert!(app.session_options.prewalk_pending());

        app.handle_agent_event(switched()).await.unwrap();

        // The display follows the conversation to its new destination...
        assert_eq!(app.agent_meta.model(), "qwen3:8b");
        assert_eq!(app.agent_meta.provider(), "ollama");
        // ...the scrollback says so, once...
        assert_eq!(switch_lines(&app), 1);
        // ...and an agent started later in this session is not armed again.
        assert!(!app.session_options.prewalk_pending());

        // The same announcement arriving again is not shown twice.
        app.handle_agent_event(switched()).await.unwrap();
        assert_eq!(switch_lines(&app), 1);
    }

    #[tokio::test]
    async fn advisor_notes_and_failures_are_shown_in_the_conversation() {
        let mut app = App::new();
        app.handle_agent_event(AgentEvent::AdvisorNote {
            severity: shai_core::advisor::Severity::Concern,
            note: "the tests were not run".to_string(),
        })
        .await
        .unwrap();
        app.handle_agent_event(AgentEvent::AdvisorFailed {
            error: "model not found".to_string(),
            disabled: true,
        })
        .await
        .unwrap();

        let scrollback = app.renderer.history().raw_text();
        assert!(
            scrollback.contains("advisor (concern): the tests were not run"),
            "{scrollback}"
        );
        assert!(
            scrollback.contains("advisor: review failed (model not found)"),
            "{scrollback}"
        );
        assert!(scrollback.contains("off for the rest of this session"));
        // Each is shown once.
        assert_eq!(scrollback.matches("the tests were not run").count(), 1);
    }

    #[tokio::test]
    async fn other_events_leave_the_handoff_armed() {
        let mut app = app_with(prewalk());

        app.handle_agent_event(AgentEvent::TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            cached_tokens: 0,
        })
        .await
        .unwrap();
        app.show_unseen_switch();

        assert_eq!(app.agent_meta.model(), "big-model");
        assert!(app.session_options.prewalk_pending());
        assert!(!app.renderer.history().raw_text().contains("prewalk"));
    }

    #[tokio::test]
    async fn a_switch_whose_event_was_lost_is_still_shown_once() {
        // An agent hands off, and its announcement never reaches the loop:
        // the loop fell behind, or the agent was replaced first.
        let handoff = prewalk();
        let mut app = app_with(handoff.clone());
        app.show_unseen_switch();
        assert_eq!(switch_lines(&app), 0);
        hand_off(&handoff, true).await;
        assert!(handoff.has_switched());

        app.show_unseen_switch();
        assert_eq!(switch_lines(&app), 1);
        assert_eq!(app.agent_meta.model(), "qwen3:8b");
        assert_eq!(app.agent_meta.provider(), "ollama");
        assert!(!app.session_options.prewalk_pending());

        // Asked again, or told by the event after all: nothing more to show.
        app.show_unseen_switch();
        app.handle_agent_event(switched()).await.unwrap();
        assert_eq!(switch_lines(&app), 1);
    }

    #[test]
    fn an_agent_is_not_replaced_by_one_that_could_not_start() {
        let mut app = App::new();
        assert!(app.may_replace_agent_given(None));
        assert!(app.session_notices.is_empty());
        assert!(!app.may_replace_agent_given(Some(
            "the config file /x/auth.config.json could not be loaded (line 3)".to_string()
        )));
        assert_eq!(
            app.session_notices,
            ["the agent was not replaced: the config file /x/auth.config.json could not be loaded (line 3)"]
        );
        // An agent of its own config does not depend on that file.
        assert!(app.may_replace_agent(Some("reviewer")));
    }

    #[test]
    fn waiting_session_notices_are_shown_and_cleared() {
        let mut app = App::new();
        app.show_session_notices();
        assert!(app.renderer.history().raw_text().is_empty());

        app.session_notices
            .push("prewalk not armed: this agent cannot change model".to_string());
        app.show_session_notices();
        app.show_session_notices();
        let scrollback = app.renderer.history().raw_text();
        assert_eq!(scrollback.matches("prewalk not armed").count(), 1);
        assert!(app.session_notices.is_empty());
    }

    /// An agent on a coder brain, so `/model` can read and switch its client.
    fn attach_coder_agent(app: &mut App<'_>) {
        use shai_core::agent::{Agent, AgentBuilder};
        use shai_core::runners::coder::CoderBrain;

        let llm = std::sync::Arc::new(shai_llm::LlmClient::openai(
            "sk-tui-test-key-000".to_string(),
        ));
        let brain = CoderBrain::new(llm, "gpt-4o".to_string());
        let mut agent = AgentBuilder::with_brain(Box::new(brain)).sudo().build();
        let controller = agent.controller();
        let events = agent.watch();
        let handle = tokio::spawn(async move {
            let _ = agent.run().await;
        });
        app.agent = Some(AppRunningAgent {
            handle,
            controller,
            events,
            tools: Vec::new(),
        });
    }

    fn model_test_home() -> tempfile::TempDir {
        auth_home(
            r#"{
                "providers": [{
                    "provider": "openai",
                    "env_vars": {"OPENAI_API_KEY": "sk-tui-test-key-000"},
                    "model": "gpt-4o",
                    "tool_method": "FunctionCall"
                }, {
                    "provider": "openai",
                    "env_vars": {"OPENAI_API_KEY": "sk-tui-test-key-000"},
                    "model": "gpt-4.1",
                    "tool_method": "FunctionCall"
                }],
                "selected_provider": 0
            }"#,
        )
    }

    async fn wait_paused(app: &App<'_>) {
        let controller = app.agent.as_ref().unwrap().controller.clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if matches!(
                controller.get_state().await,
                Ok(shai_core::agent::PublicAgentState::Paused)
            ) {
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "agent never paused");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn stop_agent(app: &mut App<'_>) {
        if let Some(agent) = app.agent.take() {
            let _ = agent.controller.terminate().await;
            let _ = agent.handle.await;
        }
    }

    fn key(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    #[tokio::test]
    async fn model_command_switches_a_bare_model_with_one_confirmation() {
        use crate::tui::command::CommandRegistry;

        let _guard = CONFIG_HOME_LOCK.lock().await;
        let home = model_test_home();
        let _home = ConfigHomeGuard::set(home.path());
        let mut app = App::new();
        attach_coder_agent(&mut app);
        wait_paused(&app).await;

        CommandRegistry::dispatch("/model gpt-4.1", &mut app)
            .await
            .unwrap();
        let controller = app.agent.as_ref().unwrap().controller.clone();
        let current = controller.current_model().await.unwrap().unwrap();
        assert_eq!(current.model, "gpt-4.1");

        // The agent's event is the one confirmation in the scrollback.
        let event = AgentEvent::SessionModelChanged {
            provider: current.provider.clone(),
            model: current.model.clone(),
            previous: None,
            role: None,
            prewalk_cancelled: false,
        };
        app.show_notice(&event);
        let scrollback = app.renderer.history().raw_text();
        assert!(!scrollback.contains("Model switched to"), "{scrollback}");
        assert_eq!(
            scrollback.matches("model: switched to").count(),
            1,
            "{scrollback}"
        );
        assert_eq!(app.status_bar.model_for_test(), "gpt-4.1");
        stop_agent(&mut app).await;
    }

    #[tokio::test]
    async fn model_picker_selection_switches_and_esc_cancels() {
        use crossterm::event::KeyCode;

        let _guard = CONFIG_HOME_LOCK.lock().await;
        let home = model_test_home();
        let _home = ConfigHomeGuard::set(home.path());
        let mut app = App::new();
        attach_coder_agent(&mut app);
        wait_paused(&app).await;

        // Esc closes the picker and changes nothing.
        app.handle_model_command(&[]).await;
        assert!(
            app.ui_state.model_picker.is_some(),
            "/model opens the picker"
        );
        app.handle_key_event(key(KeyCode::Esc)).await.unwrap();
        assert!(app.ui_state.model_picker.is_none(), "Esc closes the picker");
        let controller = app.agent.as_ref().unwrap().controller.clone();
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().model,
            "gpt-4o"
        );

        // Enter picks the highlighted entry.
        app.handle_model_command(&[]).await;
        assert!(app.ui_state.model_picker.is_some());
        app.handle_key_event(key(KeyCode::Down)).await.unwrap();
        app.handle_key_event(key(KeyCode::Enter)).await.unwrap();
        assert!(
            app.ui_state.model_picker.is_none(),
            "Enter closes the picker"
        );
        // The current entry is highlighted first; Down moves to the next one.
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().model,
            "gpt-4.1"
        );
        stop_agent(&mut app).await;
    }

    #[tokio::test]
    async fn bare_model_while_busy_reports_the_busy_error() {
        let _guard = CONFIG_HOME_LOCK.lock().await;
        let home = model_test_home();
        let _home = ConfigHomeGuard::set(home.path());
        let mut app = App::new();
        attach_coder_agent(&mut app);
        wait_paused(&app).await;

        let controller = app.agent.as_ref().unwrap().controller.clone();
        let brain = controller.brain.clone().unwrap();
        {
            let _held = brain.write().await;
            assert!(matches!(
                controller.current_client_state(),
                shai_core::agent::protocol::CurrentClientState::Busy
            ));
            app.handle_model_command(&["gpt-4.1"]).await;
        }
        let scrollback = app.renderer.history().raw_text();
        assert!(scrollback.contains("busy"), "{scrollback}");
        assert!(
            !scrollback.contains("no model to switch from"),
            "{scrollback}"
        );
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().model,
            "gpt-4o"
        );
        stop_agent(&mut app).await;
    }

    #[tokio::test]
    async fn session_model_changed_updates_the_status_bar_redacted() {
        let mut app = App::new();
        let event = AgentEvent::SessionModelChanged {
            provider: "openai".to_string(),
            model: "sk-pasted-key-0123456789abcdef".to_string(),
            previous: None,
            role: None,
            prewalk_cancelled: false,
        };
        app.show_notice(&event);
        assert!(!app.status_bar.model_for_test().contains("pasted-key"));
        assert!(!app.agent_meta.model().contains("pasted-key"));
        let scrollback = app.renderer.history().raw_text();
        assert!(!scrollback.contains("pasted-key"), "{scrollback}");
    }

    fn auth_home_with_unprefixed_key() -> tempfile::TempDir {
        auth_home(
            r#"{
                "providers": [{
                    "provider": "openai",
                    "env_vars": {"OPENAI_API_KEY": "sk-tui-test-key-000"},
                    "model": "gpt-4o",
                    "tool_method": "FunctionCall"
                }, {
                    "provider": "openai_compatible",
                    "env_vars": {
                        "OPENAI_COMPATIBLE_API_KEY": "my-unprefixed-secret-value-999",
                        "OPENAI_COMPATIBLE_BASE_URL": "http://127.0.0.1:9/v1"
                    },
                    "model": "custom",
                    "tool_method": "FunctionCall"
                }],
                "selected_provider": 0,
                "roles": {"sk-prod": "openai/gpt-4.1"}
            }"#,
        )
    }

    #[tokio::test]
    async fn a_configured_unprefixed_key_pasted_as_a_model_is_not_shown() {
        const KEY: &str = "my-unprefixed-secret-value-999";
        let _guard = CONFIG_HOME_LOCK.lock().await;
        let home = auth_home_with_unprefixed_key();
        let _home = ConfigHomeGuard::set(home.path());
        let mut app = App::new();
        attach_coder_agent(&mut app);
        wait_paused(&app).await;

        app.handle_model_command(&[KEY]).await;
        let controller = app.agent.as_ref().unwrap().controller.clone();
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().model,
            KEY
        );

        // Deliver the agent's own event, as the event loop would.
        let events = &mut app.agent.as_mut().unwrap().events;
        let mut changed = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while changed.is_none() {
            assert!(tokio::time::Instant::now() < deadline, "no switch event");
            if let Ok(event) = events.try_recv() {
                if matches!(event, AgentEvent::SessionModelChanged { .. }) {
                    changed = Some(event);
                }
            } else {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        app.show_notice(&changed.unwrap());
        assert!(!app.status_bar.model_for_test().contains(KEY));
        assert!(!app.agent_meta.model().contains(KEY));
        let scrollback = app.renderer.history().raw_text();
        assert!(scrollback.contains("model: switched to"), "{scrollback}");
        assert!(!scrollback.contains(KEY), "{scrollback}");
        stop_agent(&mut app).await;
    }

    #[tokio::test]
    async fn picker_enter_switches_to_a_role_that_looks_like_a_key() {
        use crossterm::event::KeyCode;

        let _guard = CONFIG_HOME_LOCK.lock().await;
        let home = auth_home_with_unprefixed_key();
        let _home = ConfigHomeGuard::set(home.path());
        let mut app = App::new();
        attach_coder_agent(&mut app);
        wait_paused(&app).await;

        app.handle_model_command(&[]).await;
        assert!(app.ui_state.model_picker.is_some());
        // The role is listed first; it is not the current model.
        app.handle_key_event(key(KeyCode::Home)).await.unwrap();
        app.handle_key_event(key(KeyCode::Enter)).await.unwrap();
        let scrollback = app.renderer.history().raw_text();
        assert!(
            !scrollback.contains("<redacted>; the model is unchanged"),
            "{scrollback}"
        );
        let controller = app.agent.as_ref().unwrap().controller.clone();
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().model,
            "gpt-4.1"
        );
        stop_agent(&mut app).await;
    }

    #[tokio::test]
    async fn page_keys_move_the_open_model_picker_instead_of_scrolling() {
        use crossterm::event::{Event, KeyCode};

        let _guard = CONFIG_HOME_LOCK.lock().await;
        let home = model_test_home();
        let _home = ConfigHomeGuard::set(home.path());
        let mut app = App::new();
        attach_coder_agent(&mut app);
        wait_paused(&app).await;
        let controller = app.agent.as_ref().unwrap().controller.clone();

        app.handle_model_command(&[]).await;
        assert!(app.ui_state.model_picker.is_some());
        // The current entry (openai/gpt-4o) is highlighted; PageDown moves on.
        app.handle_crossterm_event(Event::Key(key(KeyCode::PageDown)))
            .await
            .unwrap();
        app.handle_key_event(key(KeyCode::Enter)).await.unwrap();
        assert!(app.ui_state.model_picker.is_none());
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().model,
            "gpt-4.1"
        );

        app.handle_model_command(&[]).await;
        app.handle_crossterm_event(Event::Key(key(KeyCode::PageUp)))
            .await
            .unwrap();
        app.handle_key_event(key(KeyCode::Enter)).await.unwrap();
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().model,
            "gpt-4o"
        );
        stop_agent(&mut app).await;
    }

    #[tokio::test]
    async fn a_permission_prompt_gets_keys_before_the_open_model_picker() {
        use crossterm::event::KeyCode;

        let _guard = CONFIG_HOME_LOCK.lock().await;
        let home = model_test_home();
        let _home = ConfigHomeGuard::set(home.path());
        let mut app = App::new();
        attach_coder_agent(&mut app);
        wait_paused(&app).await;

        app.handle_model_command(&[]).await;
        assert!(app.ui_state.model_picker.is_some());
        let request = shai_core::agent::events::PermissionRequest {
            tool_name: "bash".to_string(),
            operation: "run command".to_string(),
            call: shai_core::tools::ToolCall {
                tool_call_id: "test-id".to_string(),
                tool_name: "bash".to_string(),
                parameters: serde_json::json!({"command": "echo"}),
            },
            preview: None,
        };
        app.ui_state.modal_state = crate::tui::ui_state::AppModalState::PermissionModal {
            widget: Box::new(crate::tui::perm::PermissionWidget::new(
                "req-1".to_string(),
                request,
                1,
                app.status_bar.palette(),
            )),
        };

        // Esc answers the prompt and leaves the picker open.
        app.handle_key_event(key(KeyCode::Esc)).await.unwrap();
        assert!(matches!(
            app.ui_state.modal_state,
            crate::tui::ui_state::AppModalState::InputShown
        ));
        assert!(
            app.ui_state.model_picker.is_some(),
            "the picker did not take the key meant for the prompt"
        );

        // Once the prompt is answered, Esc closes the picker again.
        app.handle_key_event(key(KeyCode::Esc)).await.unwrap();
        assert!(app.ui_state.model_picker.is_none());
        stop_agent(&mut app).await;
    }

    #[tokio::test]
    async fn a_switch_cancels_a_prewalk_handoff_the_session_holds() {
        let _guard = CONFIG_HOME_LOCK.lock().await;
        let home = model_test_home();
        let _home = ConfigHomeGuard::set(home.path());
        let mut app = App::new();
        attach_coder_agent(&mut app);
        wait_paused(&app).await;

        // The session holds a handoff that the current agent does not hold.
        let held = prewalk();
        app.session_options = SessionOptions::with_prewalk(held.clone());
        assert!(!held.is_spent());

        app.handle_model_command(&["gpt-4.1"]).await;
        let controller = app.agent.as_ref().unwrap().controller.clone();
        assert_eq!(
            controller.current_model().await.unwrap().unwrap().model,
            "gpt-4.1"
        );
        assert!(held.is_spent(), "the session-held handoff is given up");
        assert!(!held.has_switched());
        assert!(!app.session_options.prewalk_pending());
        let scrollback = app.renderer.history().raw_text();
        assert!(
            scrollback.contains("pending prewalk handoff was cancelled"),
            "{scrollback}"
        );
        stop_agent(&mut app).await;
    }
}
