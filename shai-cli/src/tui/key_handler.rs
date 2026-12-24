use std::io;
use std::time::Duration;

use ansi_to_tui::IntoText;
use arboard::Clipboard;
use crossterm::event::{Event, KeyCode, KeyEventKind, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::Clear;

use super::input::{AgentMode, UserAction};
use super::session_picker::SessionPicker;
use super::ui_state::AppModalState;
use super::viewer::AlternateScreenViewer;
use super::App;

impl App<'_> {
    pub(crate) async fn handle_crossterm_event(&mut self, event: Event) -> io::Result<()> {
        match event {
            Event::Resize(..) => {
                if let Some(ref mut terminal) = self.terminal {
                    terminal.clear()?;
                }
            }
            Event::Mouse(mouse_event) => match mouse_event.kind {
                MouseEventKind::ScrollUp => {
                    self.renderer.history_mut().scroll_up(3);
                }
                MouseEventKind::ScrollDown => {
                    self.renderer.history_mut().scroll_down(3);
                }
                _ => {}
            },
            Event::Key(key_event) if key_event.kind == KeyEventKind::Press => {
                let ctrl = key_event
                    .modifiers
                    .contains(crossterm::event::KeyModifiers::CONTROL);
                match key_event.code {
                    // While the model picker is open and no permission
                    // prompt is waiting, PageUp/PageDown move its selection.
                    KeyCode::PageUp
                        if self.ui_state.model_picker.is_none()
                            || self.permission_prompt_open() =>
                    {
                        self.renderer.history_mut().scroll_up(3);
                        return Ok(());
                    }
                    KeyCode::PageDown
                        if self.ui_state.model_picker.is_none()
                            || self.permission_prompt_open() =>
                    {
                        self.renderer.history_mut().scroll_down(3);
                        return Ok(());
                    }
                    KeyCode::Up if ctrl => {
                        self.renderer.history_mut().scroll_up(3);
                        return Ok(());
                    }
                    KeyCode::Down if ctrl => {
                        self.renderer.history_mut().scroll_down(3);
                        return Ok(());
                    }
                    _ => {}
                }
                self.handle_key_event(key_event).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn handle_session_picker_key(
        &mut self,
        key_event: crossterm::event::KeyEvent,
    ) -> io::Result<()> {
        use super::session_picker::SessionPickerAction;

        let picker = self.ui_state.session_picker.as_mut().unwrap();
        match picker.handle_key_event(key_event) {
            Some(SessionPickerAction::Selected(idx)) => {
                let sessions = shai_core::session::SessionPersist::list_sessions();
                self.ui_state.session_picker = None;
                match sessions {
                    Ok(sessions) if idx < sessions.len() => {
                        let session = &sessions[idx];
                        let session_id = session.session_id.clone();
                        let trace = session.trace.clone();

                        let agent_name = self.agent_meta.name().map(|s| s.to_string());
                        if !self.may_replace_agent(agent_name.as_deref()) {
                            return Ok(());
                        }
                        self.input.alert_msg(
                            &format!("Restoring session {}...", &session_id[..8]),
                            Duration::from_secs(2),
                        );

                        if let Some(agent) = self.agent.take() {
                            let _ = agent.controller.terminate().await;
                        }

                        self.session_options.reset_prewalk_signals();
                        self.start_agent(agent_name.as_deref()).await.map_err(|e| {
                            io::Error::other(format!("Failed to start agent: {}", e))
                        })?;

                        if let Some(ref agent) = self.agent {
                            let _ = agent.controller.load_trace(trace.clone()).await;
                        }

                        self.agent_state
                            .session_manager_mut()
                            .set_session_id(&session_id);
                        self.render_restored_trace(&trace);

                        self.input.alert_msg(
                            &format!("Session {} restored", &session_id[..8]),
                            Duration::from_secs(2),
                        );
                    }
                    _ => {
                        self.input
                            .alert_msg("Failed to restore session", Duration::from_secs(2));
                    }
                }
            }
            Some(SessionPickerAction::Cancelled) => {
                self.ui_state.session_picker = None;
            }
            None => {}
        }
        Ok(())
    }

    async fn handle_agent_picker_key(
        &mut self,
        key_event: crossterm::event::KeyEvent,
    ) -> io::Result<()> {
        use super::agent_picker::AgentPickerAction;

        let picker = self.ui_state.agent_picker.as_mut().unwrap();
        match picker.handle_key_event(key_event) {
            Some(AgentPickerAction::Selected(name)) => {
                self.ui_state.agent_picker = None;
                self.input.alert_msg(
                    &format!("Switching to agent '{}'...", name),
                    Duration::from_secs(2),
                );
                self.swap_agent(Some(&name))
                    .await
                    .map_err(|e| io::Error::other(format!("Failed to switch agent: {}", e)))?;
                self.input.alert_msg(
                    &format!("Switched to agent '{}'", name),
                    Duration::from_secs(2),
                );
            }
            Some(AgentPickerAction::Cancelled) => {
                self.ui_state.agent_picker = None;
            }
            None => {}
        }
        Ok(())
    }

    /// True while a permission prompt is waiting for an answer.
    fn permission_prompt_open(&self) -> bool {
        matches!(
            self.ui_state.modal_state,
            AppModalState::PermissionModal { .. }
        )
    }

    async fn handle_model_picker_key(
        &mut self,
        key_event: crossterm::event::KeyEvent,
    ) -> io::Result<()> {
        use super::model_picker::ModelPickerAction;

        let picker = self.ui_state.model_picker.as_mut().unwrap();
        match picker.handle_key_event(key_event) {
            Some(ModelPickerAction::Selected(spec)) => {
                self.ui_state.model_picker = None;
                self.switch_session_model(&spec).await;
            }
            Some(ModelPickerAction::Cancelled) => {
                self.ui_state.model_picker = None;
            }
            None => {}
        }
        Ok(())
    }

    pub(crate) async fn handle_key_event(
        &mut self,
        key_event: crossterm::event::KeyEvent,
    ) -> io::Result<()> {
        if self.shortcuts.matches(&key_event, self.shortcuts.exit()) {
            self.ui_state.exit = true;
            return Ok(());
        }

        if self.ui_state.session_picker.is_some() {
            return self.handle_session_picker_key(key_event).await;
        }

        if self.ui_state.agent_picker.is_some() {
            return self.handle_agent_picker_key(key_event).await;
        }

        // A permission prompt is answered before the model picker sees keys.
        if self.ui_state.model_picker.is_some() && !self.permission_prompt_open() {
            return self.handle_model_picker_key(key_event).await;
        }

        if self
            .shortcuts
            .matches(&key_event, self.shortcuts.toggle_theme())
        {
            self.status_bar.theme_mut().toggle();
            let new_palette = self.status_bar.palette();
            self.input.set_palette(new_palette);
            // Keep the markdown formatter in sync with the toggled theme unless
            // the user pinned an explicit markdown_skin override in the config.
            let config = shai_core::config::tui::TuiConfig::load();
            if config.markdown_skin.is_none() {
                let pref = match *self.status_bar.theme() {
                    super::theme::Theme::Dark => shai_core::config::tui::ThemePreference::Dark,
                    super::theme::Theme::Light => shai_core::config::tui::ThemePreference::Light,
                };
                self.renderer.set_markdown_theme(pref);
            }
            return Ok(());
        }

        if self
            .shortcuts
            .matches(&key_event, self.shortcuts.clear_screen())
        {
            if let Some(ref mut terminal) = self.terminal {
                terminal.clear()?;
            }
            self.renderer.history_mut().clear();
            return Ok(());
        }

        if self
            .shortcuts
            .matches(&key_event, self.shortcuts.regenerate())
        {
            if let Some(ref agent) = self.agent {
                let _ = agent.controller.regenerate().await;
                self.notify("Regenerating last response...", Duration::from_secs(2));
            }
            return Ok(());
        }

        if self
            .shortcuts
            .matches(&key_event, self.shortcuts.copy_response())
        {
            let last_response = self.agent_state.session_manager().last_assistant_response();
            if !last_response.is_empty() {
                if let Ok(mut ctx) = Clipboard::new() {
                    let _ = ctx.set_text(last_response.to_string());
                    self.notify("Copied last response to clipboard", Duration::from_secs(2));
                }
            } else {
                self.notify("No assistant response to copy", Duration::from_secs(2));
            }
            return Ok(());
        }

        if self
            .shortcuts
            .matches(&key_event, self.shortcuts.cycle_agent_mode())
        {
            let mode = self.input.cycle_agent_mode();
            self.status_bar.set_agent_mode(&mode.status_bar_str());
            if let Some(ref agent) = self.agent {
                match mode {
                    AgentMode::Plan => {
                        let _ = agent.controller.plan_mode().await;
                        let _ = agent.controller.no_sudo().await;
                    }
                    AgentMode::Manual => {
                        let _ = agent.controller.no_plan_mode().await;
                        let _ = agent.controller.no_sudo().await;
                    }
                    AgentMode::Auto => {
                        let _ = agent.controller.no_plan_mode().await;
                        let _ = agent.controller.sudo().await;
                    }
                }
            }
            return Ok(());
        }

        if self
            .shortcuts
            .matches(&key_event, self.shortcuts.expand_tool())
        {
            if let Some(output) = self
                .agent_state
                .tool_tracker()
                .last_output()
                .map(|s| s.to_string())
            {
                let file_path = self
                    .agent_state
                    .tool_tracker()
                    .last_file_path()
                    .map(|s| s.to_string());
                self.suspend_event_reader();
                let mut viewer = AlternateScreenViewer::new(output, file_path);
                let _ = viewer.run().await;
                self.resume_event_reader();
            }
            return Ok(());
        }

        if key_event.code == KeyCode::Char('r')
            && key_event
                .modifiers
                .contains(crossterm::event::KeyModifiers::ALT)
        {
            let raw_text = self.renderer.history_mut().raw_text();
            if raw_text.trim().is_empty() {
                self.notify("No history to display", Duration::from_secs(2));
                return Ok(());
            }
            let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
            self.suspend_event_reader();
            let mut viewer = AlternateScreenViewer::new(raw_text, None);
            let _ = viewer.run().await;
            self.resume_event_reader();
            let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture);
            return Ok(());
        }

        if self
            .shortcuts
            .matches(&key_event, self.shortcuts.session_picker())
        {
            let sessions = shai_core::session::SessionPersist::list_sessions().unwrap_or_default();
            self.ui_state.session_picker =
                Some(SessionPicker::new(sessions, self.status_bar.palette()));
            return Ok(());
        }

        if self
            .shortcuts
            .matches(&key_event, self.shortcuts.prompt_picker())
        {
            let prompts = shai_core::tools::prompts::discover_prompts();
            let active = shai_core::tools::prompts::load_active_prompts_from_disk();
            let mut picker = crate::tui::prompt_picker::PromptPicker::new(
                prompts,
                &active,
                self.status_bar.palette(),
            );
            self.suspend_event_reader();
            let picker_result = picker.run().await;
            self.resume_event_reader();
            if let Ok(crate::tui::prompt_picker::PromptPickerAction::Selected(selected)) =
                picker_result
            {
                if let Some(ref agent) = self.agent {
                    let _ = agent.controller.set_active_prompts(selected.clone()).await;
                    let _ = shai_core::tools::prompts::save_active_prompts(&selected);
                    self.notify("System prompts updated", std::time::Duration::from_secs(2));
                }
            }
            return Ok(());
        }

        match &mut self.ui_state.modal_state {
            AppModalState::InputShown => {
                let action = self.input.handle_event(key_event).await;
                self.handle_user_action(action).await?;
            }
            AppModalState::PermissionModal { widget } => {
                let action = widget.handle_key_event(key_event);
                self.handle_permission_action(action).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn handle_permission_action(
        &mut self,
        action: super::perm::PermissionModalAction,
    ) -> io::Result<()> {
        match action {
            super::perm::PermissionModalAction::Response { request_id, choice } => {
                if let Some(ref agent) = self.agent {
                    if matches!(
                        choice,
                        shai_core::agent::events::PermissionResponse::AllowAlways
                    ) {
                        let _ = agent.controller.sudo().await;
                        self.input.set_agent_mode(AgentMode::Auto);
                        self.status_bar
                            .set_agent_mode(&AgentMode::Auto.status_bar_str());
                    }
                    if agent
                        .controller
                        .response_permission_request(request_id, choice)
                        .await
                        .is_err()
                    {
                        self.notify(
                            "channel with agent closed. Please restart the app",
                            Duration::from_secs(3),
                        );
                    }
                }

                self.agent_state.permission_manager_mut().pop();
                self.ui_state.modal_state = AppModalState::InputShown;
            }
            super::perm::PermissionModalAction::Nope => {}
        }
        Ok(())
    }

    pub(crate) async fn check_permission_queue(&mut self) -> io::Result<()> {
        use super::perm::PermissionWidget;

        match &self.ui_state.modal_state {
            AppModalState::InputShown if !self.agent_state.permission_manager().is_empty() => {
                let (request_id, request) = self.agent_state.permission_manager().front().unwrap();
                let palette = self.status_bar.palette();
                let widget = PermissionWidget::new(
                    request_id.clone(),
                    request.clone(),
                    self.agent_state.permission_manager().len(),
                    palette,
                );

                let terminal_height = self
                    .terminal
                    .as_ref()
                    .and_then(|t| t.size().ok())
                    .map(|s| s.height)
                    .unwrap_or(24);

                if widget.height() > terminal_height.saturating_sub(5) {
                    // Owned copy so the borrow of `self.agent_state` ends
                    // before the mutable borrow below.
                    let request_id = request_id.clone();
                    self.suspend_event_reader();
                    let action = match super::perm_alt_screen::AlternateScreenPermissionModal::new(
                        &widget, palette,
                    ) {
                        Ok(mut modal) => modal.run().await.unwrap_or_else(|_| {
                            super::perm::PermissionModalAction::Response {
                                request_id: request_id.clone(),
                                choice: shai_core::agent::PermissionResponse::Deny,
                            }
                        }),
                        Err(_) => super::perm::PermissionModalAction::Response {
                            request_id: request_id.clone(),
                            choice: shai_core::agent::PermissionResponse::Deny,
                        },
                    };
                    self.resume_event_reader();
                    self.handle_permission_action(action).await?;
                } else {
                    self.ui_state.modal_state = AppModalState::PermissionModal {
                        widget: Box::new(widget),
                    };
                }
            }
            AppModalState::PermissionModal { .. }
                if self.agent_state.permission_manager().is_empty() =>
            {
                self.ui_state.modal_state = AppModalState::InputShown;
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) async fn handle_user_action(&mut self, action: UserAction) -> io::Result<()> {
        match action {
            UserAction::Nope => {}
            UserAction::CancelTask => {
                if let Some(ref agent) = self.agent {
                    let _ = agent.controller.stop_current_task().await;
                    self.notify("Task cancelled", Duration::from_secs(1));
                }
            }
            UserAction::UserInput { input } => {
                // Submitting a message implies the user wants to follow the conversation
                self.renderer.history_mut().scroll_to_bottom();
                if let Some(ref agent) = self.agent {
                    if agent
                        .controller
                        .send_user_input(input.clone())
                        .await
                        .is_err()
                    {
                        self.notify(
                            "channel with agent closed. Please restart the app",
                            Duration::from_secs(3),
                        );
                    }
                }
            }
            UserAction::UserAppCommand { command } => {
                let _ = super::command::CommandRegistry::dispatch(&command, self).await;
            }
        }
        Ok(())
    }

    pub(crate) fn draw_ui(&mut self) -> io::Result<()> {
        let modal_height = match &self.ui_state.modal_state {
            AppModalState::InputShown => self.input.height(),
            AppModalState::PermissionModal { widget } => widget.height(),
        }
        .max(5);

        let running_tools_height = self.agent_state.tool_tracker().len() as u16;

        // Capture state before the draw closure to avoid conflicting borrows
        let at_bottom = self.renderer.history().at_bottom();
        let scroll_offset = self.renderer.history().scroll_offset();
        let todos: Vec<String> = self
            .agent_state
            .todos()
            .iter()
            .map(|t| t.format_for_display())
            .collect();
        let todos_height = todos.len() as u16;
        let palette = self.status_bar.palette();
        let indicator_color = palette.status;

        if let Some(ref mut terminal) = self.terminal {
            terminal.draw(|frame| {
                // Paint the app background so light theme works on dark terminals
                let bg = Style::default().bg(palette.background);
                let full_area = frame.area();
                frame.buffer_mut().set_style(full_area, bg);

                let [top_area, history_area, _, todos_area, tools_area, modal_area, statusbar_area] =
                    Layout::vertical([
                        Constraint::Length(1),
                        Constraint::Fill(1),
                        Constraint::Length(2),
                        Constraint::Length(todos_height),
                        Constraint::Length(running_tools_height),
                        Constraint::Length(modal_height),
                        Constraint::Length(1),
                    ])
                    .areas(frame.area());

                if !at_bottom {
                    let hint = format!(
                        "\u{25B2} {} rows up \u{2014} PgDn to return",
                        scroll_offset
                    );
                    let pad = top_area
                        .width
                        .saturating_sub(hint.chars().count() as u16 + 1);
                    let line = ratatui::text::Line::from(vec![
                        Span::raw(" ".repeat(pad as usize)),
                        Span::styled(hint, Style::default().fg(indicator_color)),
                    ]);
                    frame.render_widget(line, top_area);
                }

                self.renderer.history_mut().draw(
                    frame,
                    history_area,
                    palette.input_text,
                    palette.background,
                );

                if !todos.is_empty() {
                    let layout: std::rc::Rc<[Rect]> =
                        Layout::vertical(vec![Constraint::Length(1); todos.len()])
                            .split(todos_area);
                    for (todo, &area) in todos.iter().zip(&*layout) {
                        if let Ok(mut text) = todo.into_text() {
                            super::history::patch_default_style(
                                &mut text,
                                palette.input_text,
                                palette.background,
                            );
                            frame.render_widget(text, area);
                        }
                    }
                }

                if !self.agent_state.tool_tracker().is_empty() {
                    let layout: std::rc::Rc<[Rect]> =
                        Layout::vertical(vec![
                            Constraint::Length(1);
                            self.agent_state.tool_tracker().len()
                        ])
                        .split(tools_area);
                    for ((tool_id, tc), &area) in
                        self.agent_state.tool_tracker().iter().zip(&*layout)
                    {
                        let elapsed = self
                            .agent_state
                            .tool_tracker()
                            .elapsed(tool_id)
                            .unwrap_or_default();
                        let secs = elapsed.as_secs();
                        let millis = elapsed.subsec_millis() / 10;
                        let tool_str = self.renderer.formatter().format_tool_running(tc);
                        let tool_with_time =
                            format!("{} ({:.1}s)", tool_str, secs as f64 + millis as f64 / 100.0);
                        if let Ok(mut text) = tool_with_time.into_text() {
                            super::history::patch_default_style(
                                &mut text,
                                palette.input_text,
                                palette.background,
                            );
                            frame.render_widget(text, area);
                        }
                    }
                }

                match &self.ui_state.modal_state {
                    AppModalState::InputShown => self.input.draw(frame, modal_area),
                    AppModalState::PermissionModal { widget } => widget.draw(frame, modal_area),
                }

                self.status_bar.draw(frame, statusbar_area);

                if let Some(ref mut picker) = self.ui_state.session_picker {
                    let picker_area = Rect {
                        x: 2,
                        y: 1,
                        width: frame.area().width.saturating_sub(4),
                        height: frame.area().height.saturating_sub(2),
                    };
                    frame.render_widget(Clear, picker_area);
                    frame.buffer_mut().set_style(picker_area, bg);
                    picker.draw(frame, picker_area);
                }

                if let Some(ref mut picker) = self.ui_state.agent_picker {
                    let picker_area = Rect {
                        x: 2,
                        y: 1,
                        width: frame.area().width.saturating_sub(4),
                        height: frame.area().height.saturating_sub(2),
                    };
                    frame.render_widget(Clear, picker_area);
                    frame.buffer_mut().set_style(picker_area, bg);
                    picker.draw(frame, picker_area);
                }

                // A waiting permission prompt is drawn instead of the picker.
                let permission_open = matches!(
                    self.ui_state.modal_state,
                    AppModalState::PermissionModal { .. }
                );
                if let Some(picker) = self
                    .ui_state
                    .model_picker
                    .as_mut()
                    .filter(|_| !permission_open)
                {
                    let picker_area = Rect {
                        x: 2,
                        y: 1,
                        width: frame.area().width.saturating_sub(4),
                        height: frame.area().height.saturating_sub(2),
                    };
                    frame.render_widget(Clear, picker_area);
                    frame.buffer_mut().set_style(picker_area, bg);
                    picker.draw(frame, picker_area);
                }
            })?;
        }

        Ok(())
    }
}
