// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Keyboard picker opened by `/model` without an argument.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Padding},
    Frame,
};
use shai_core::config::model_switch::ModelChoice;

use super::theme::ThemePalette;

pub enum ModelPickerAction {
    Selected(String),
    Cancelled,
}

pub struct ModelPicker {
    title: String,
    choices: Vec<ModelChoice>,
    selected: usize,
    scroll_offset: usize,
    palette: ThemePalette,
}

impl ModelPicker {
    pub fn new(title: String, choices: Vec<ModelChoice>, palette: ThemePalette) -> Self {
        let selected = choices
            .iter()
            .position(|choice| choice.current)
            .unwrap_or(0);
        Self {
            title,
            choices,
            selected,
            scroll_offset: 0,
            palette,
        }
    }

    pub fn handle_key_event(&mut self, key: KeyEvent) -> Option<ModelPickerAction> {
        if key.kind != KeyEventKind::Press {
            return None;
        }

        match key.code {
            KeyCode::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                }
            }
            KeyCode::Down => {
                if self.selected + 1 < self.choices.len() {
                    self.selected += 1;
                }
            }
            KeyCode::PageUp => {
                self.selected = self.selected.saturating_sub(10);
            }
            KeyCode::PageDown => {
                self.selected = (self.selected + 10).min(self.choices.len().saturating_sub(1));
            }
            KeyCode::Home => {
                self.selected = 0;
            }
            KeyCode::End => {
                self.selected = self.choices.len().saturating_sub(1);
            }
            KeyCode::Enter => {
                if let Some(choice) = self.choices.get(self.selected) {
                    return Some(ModelPickerAction::Selected(choice.spec.clone()));
                }
            }
            KeyCode::Esc => {
                return Some(ModelPickerAction::Cancelled);
            }
            _ => {}
        }

        None
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let chunks = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(area);

        let title = Line::from(vec![Span::styled(
            format!(" {} ", self.title),
            Style::default()
                .fg(self.palette.suggestion_selected_fg)
                .bold(),
        )]);
        frame.render_widget(title, chunks[0]);

        if self.choices.is_empty() {
            let empty = Line::from(Span::styled(
                " No configured roles or provider models. Type /model <provider>/<model> or /model <model>.",
                Style::default().fg(self.palette.placeholder),
            ));
            frame.render_widget(empty, chunks[1]);
            return;
        }

        let max_visible = area.height.saturating_sub(3) as usize;
        let max_visible = max_visible.max(1);

        if self.choices.len() <= max_visible {
            self.scroll_offset = 0;
        } else if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + max_visible {
            self.scroll_offset = self.selected - max_visible + 1;
        }

        let visible_count = self.choices.len().min(max_visible);
        let items: Vec<ListItem> = self
            .choices
            .iter()
            .skip(self.scroll_offset)
            .take(visible_count)
            .enumerate()
            .map(|(i, choice)| {
                let idx = self.scroll_offset + i;
                let marker = if choice.current { "*" } else { " " };
                let line = Line::from(vec![
                    Span::styled(
                        format!("{:>2}.{} ", idx + 1, marker),
                        Style::default().fg(self.palette.placeholder),
                    ),
                    Span::styled(
                        format!("{:<40} ", choice.display),
                        Style::default().fg(self.palette.input_text),
                    ),
                    Span::styled(
                        choice.detail.clone(),
                        Style::default().fg(self.palette.placeholder),
                    ),
                ]);

                if idx == self.selected {
                    ListItem::new(line)
                        .style(Style::default().bg(self.palette.suggestion_selected_bg))
                } else {
                    ListItem::new(line)
                }
            })
            .collect();

        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_set(ratatui::symbols::border::ROUNDED)
                .border_style(Style::default().fg(self.palette.border))
                .bg(self.palette.background)
                .padding(Padding::new(1, 1, 0, 0)),
        );

        frame.render_widget(list, chunks[1]);
    }
}
