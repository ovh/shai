use std::fs;

use jwalk::WalkDir;
use ratatui::{
    layout::Rect,
    style::{Style, Stylize},
    symbols::border,
    widgets::{Block, Borders, List, ListItem},
    Frame,
};
use ratatui_textarea::TextArea;

use super::theme::ThemePalette;

pub struct FileSuggestion {
    suggestions: Vec<String>,
    selected_index: Option<usize>,
    search: Option<String>,
    gitignore_patterns: Vec<String>,
}

impl FileSuggestion {
    pub fn new() -> Self {
        Self {
            suggestions: Vec::new(),
            selected_index: None,
            search: None,
            gitignore_patterns: Self::load_gitignore_patterns(),
        }
    }

    pub fn is_active(&self) -> bool {
        !self.suggestions.is_empty()
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected_index
            .and_then(|idx| self.suggestions.get(idx).map(|s| s.as_str()))
    }

    pub fn clear(&mut self) {
        self.suggestions.clear();
        self.selected_index = None;
        self.search = None;
    }

    pub fn next(&mut self) {
        if let Some(idx) = self.selected_index {
            self.selected_index = Some((idx + 1) % self.suggestions.len());
        }
    }

    pub fn prev(&mut self) {
        if let Some(idx) = self.selected_index {
            self.selected_index = Some(if idx > 0 {
                idx - 1
            } else {
                self.suggestions.len() - 1
            });
        }
    }

    pub fn height(&self) -> u16 {
        if self.suggestions.is_empty() {
            0
        } else {
            self.suggestions.len().min(5) as u16 + 2
        }
    }

    pub fn update(&mut self, input: &TextArea<'_>) {
        if let Some((_at_pos, search)) = Self::detect_file_search(input) {
            if self.search.as_deref() != Some(&search) {
                self.search = Some(search.clone());
                self.suggestions = self.search_files(&search);
                self.selected_index = if self.suggestions.is_empty() {
                    None
                } else {
                    Some(0)
                };
            }
        } else {
            self.clear();
        }
    }

    fn load_gitignore_patterns() -> Vec<String> {
        if let Ok(content) = fs::read_to_string(".gitignore") {
            content
                .lines()
                .filter_map(|line| {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    fn should_ignore(path: &str, patterns: &[String]) -> bool {
        let path_clean = path.trim_start_matches("./");
        for pattern in patterns {
            let pattern_clean = pattern.trim_start_matches("./").trim_end_matches('/');

            if path_clean == pattern_clean || path_clean.starts_with(&format!("{}/", pattern_clean))
            {
                return true;
            }

            if pattern.contains('*') {
                let parts: Vec<&str> = pattern.split('*').collect();
                if parts.len() == 2
                    && path_clean.starts_with(parts[0])
                    && path_clean.ends_with(parts[1])
                {
                    return true;
                }
            }
        }
        false
    }

    fn search_files(&self, pattern: &str) -> Vec<String> {
        let pattern_lower = pattern.to_lowercase();
        let include_hidden = pattern.starts_with('.');

        WalkDir::new(".")
            .max_depth(5)
            .skip_hidden(!include_hidden)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let path = e.path();
                let path_str = path.to_string_lossy().to_string();

                if Self::should_ignore(&path_str, &self.gitignore_patterns) {
                    return None;
                }

                if pattern.is_empty() || path_str.to_lowercase().contains(&pattern_lower) {
                    Some(path_str)
                } else {
                    None
                }
            })
            .take(20)
            .collect()
    }

    pub fn detect_file_search(input: &TextArea<'_>) -> Option<(usize, String)> {
        let cursor = input.cursor();
        let (row, col) = (cursor.0, cursor.1);
        let line = input.lines().get(row)?;

        let chars: Vec<char> = line.chars().collect();
        let col_safe = col.min(chars.len());

        let before_cursor: String = chars.iter().take(col_safe).collect();
        if let Some(at_pos) = before_cursor.rfind('@') {
            let after_at: String = before_cursor.chars().skip(at_pos + 1).collect();
            if !after_at.contains(' ') {
                let at_char_pos = before_cursor.chars().take(at_pos).count();
                return Some((at_char_pos, after_at));
            }
        }
        None
    }

    pub fn draw(&self, f: &mut Frame, area: Rect, palette: &ThemePalette) {
        if self.suggestions.is_empty() {
            return;
        }

        let max_visible = 5;
        let total = self.suggestions.len();
        let selected = self.selected_index.unwrap_or(0);

        let start = if total <= max_visible {
            0
        } else {
            let ideal_start = selected.saturating_sub(max_visible / 2);
            ideal_start.min(total.saturating_sub(max_visible))
        };

        let end = (start + max_visible).min(total);

        let items: Vec<ListItem> = self.suggestions[start..end]
            .iter()
            .enumerate()
            .map(|(window_idx, path)| {
                let actual_idx = start + window_idx;
                let style = if Some(actual_idx) == self.selected_index {
                    Style::default()
                        .fg(palette.suggestion_selected_fg)
                        .bg(palette.suggestion_selected_bg)
                } else {
                    Style::default()
                        .fg(palette.suggestion_normal)
                        .bg(palette.background)
                };
                ListItem::new(path.as_str()).style(style)
            })
            .collect();

        let title = if total > max_visible {
            format!("Files ({}/{})", selected + 1, total)
        } else {
            "Files".to_string()
        };

        let suggestions_list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_set(border::ROUNDED)
                .border_style(Style::default().fg(palette.border))
                .bg(palette.background)
                .title(title),
        );

        f.render_widget(suggestions_list, area);
    }
}

use super::command::CommandRegistry;

pub struct CommandSuggestion {
    suggestions: Vec<String>,
    display_labels: Vec<String>,
    selected_index: Option<usize>,
    /// Custom commands discovered when the input entered slash mode. Reused on
    /// later keystrokes until the input no longer starts a slash command.
    cached_custom_commands: Option<shai_core::tools::prompts::commands::SlashCommandCatalog>,
    /// Number of times custom commands were discovered for this suggestion
    /// state (tests).
    #[cfg(test)]
    discovery_count: usize,
}

impl CommandSuggestion {
    fn all_commands(
        catalog: &shai_core::tools::prompts::commands::SlashCommandCatalog,
    ) -> Vec<(String, String)> {
        let mut entries: Vec<(String, String)> = CommandRegistry::commands()
            .iter()
            .map(|c| (c.name.to_string(), c.name.to_string()))
            .collect();
        for cmd in catalog.commands() {
            let insert = format!("/{}", cmd.name);
            let label = format!("/{} ({})", cmd.name, cmd.source.label());
            entries.push((insert, label));
        }
        entries
    }

    pub fn new() -> Self {
        Self {
            suggestions: Vec::new(),
            display_labels: Vec::new(),
            selected_index: None,
            cached_custom_commands: None,
            #[cfg(test)]
            discovery_count: 0,
        }
    }

    pub fn is_active(&self) -> bool {
        !self.suggestions.is_empty()
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected_index
            .and_then(|idx| self.suggestions.get(idx).map(|s| s.as_str()))
    }

    pub fn clear(&mut self) {
        self.suggestions.clear();
        self.display_labels.clear();
        self.selected_index = None;
    }

    /// Drop the cached custom commands after the input is reset without a
    /// keystroke (submit, double Escape), so the next slash input rescans
    /// the prompts folders.
    pub fn invalidate_custom_commands(&mut self) {
        self.leave_slash_mode();
    }

    fn leave_slash_mode(&mut self) {
        self.clear();
        self.cached_custom_commands = None;
    }

    pub fn next(&mut self) {
        if let Some(idx) = self.selected_index {
            self.selected_index = Some((idx + 1) % self.suggestions.len());
        }
    }

    pub fn prev(&mut self) {
        if let Some(idx) = self.selected_index {
            self.selected_index = Some(if idx > 0 {
                idx - 1
            } else {
                self.suggestions.len() - 1
            });
        }
    }

    pub fn height(&self) -> u16 {
        if self.suggestions.is_empty() {
            0
        } else {
            self.suggestions.len().min(5) as u16 + 2
        }
    }

    pub fn update(&mut self, input: &str) {
        if !input.starts_with('/') {
            self.leave_slash_mode();
            return;
        }
        if self.cached_custom_commands.is_none() {
            self.cached_custom_commands = Some(CommandRegistry::discover_custom_commands());
            #[cfg(test)]
            {
                self.discovery_count += 1;
            }
        }
        let catalog = self
            .cached_custom_commands
            .clone()
            .expect("custom command cache is filled on entering slash mode");
        self.update_with_catalog(input, &catalog);
    }

    pub(crate) fn update_with_catalog(
        &mut self,
        input: &str,
        catalog: &shai_core::tools::prompts::commands::SlashCommandCatalog,
    ) {
        if input.starts_with('/') && !input.chars().any(char::is_whitespace) {
            let prefix_lower = input.trim().to_ascii_lowercase();
            let all = Self::all_commands(catalog);
            let filtered: Vec<(String, String)> = all
                .iter()
                .filter(|(cmd, _)| cmd.to_ascii_lowercase().starts_with(&prefix_lower))
                .cloned()
                .collect();
            let chosen =
                if filtered.is_empty() || (filtered.len() == all.len() && prefix_lower == "/") {
                    all
                } else {
                    filtered
                };
            self.suggestions = chosen.iter().map(|(cmd, _)| cmd.clone()).collect();
            self.display_labels = chosen.iter().map(|(_, label)| label.clone()).collect();
            self.selected_index = if self.suggestions.is_empty() {
                None
            } else {
                Some(0)
            };
        } else {
            self.clear();
        }
    }

    pub fn draw(&self, f: &mut Frame, area: Rect, palette: &ThemePalette) {
        if self.suggestions.is_empty() {
            return;
        }

        let max_visible = 5;
        let total = self.suggestions.len();
        let selected = self.selected_index.unwrap_or(0);

        let start = if total <= max_visible {
            0
        } else {
            let ideal_start = selected.saturating_sub(max_visible / 2);
            ideal_start.min(total.saturating_sub(max_visible))
        };

        let end = (start + max_visible).min(total);

        let items: Vec<ListItem> = self.suggestions[start..end]
            .iter()
            .enumerate()
            .map(|(window_idx, cmd)| {
                let actual_idx = start + window_idx;
                let style = if Some(actual_idx) == self.selected_index {
                    Style::default()
                        .fg(palette.suggestion_selected_fg)
                        .bg(palette.suggestion_selected_bg)
                } else {
                    Style::default()
                        .fg(palette.suggestion_normal)
                        .bg(palette.background)
                };
                let label = self
                    .display_labels
                    .get(actual_idx)
                    .map(|s| s.as_str())
                    .unwrap_or(cmd.as_str());
                ListItem::new(label).style(style)
            })
            .collect();

        let suggestions_list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_set(border::ROUNDED)
                .border_style(Style::default().fg(palette.border))
                .title("Commands"),
        );

        f.render_widget(suggestions_list, area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_suggestion_new() {
        let fs = FileSuggestion::new();
        assert!(!fs.is_active());
        assert_eq!(fs.height(), 0);
    }

    #[test]
    fn test_command_suggestion_new() {
        let cs = CommandSuggestion::new();
        assert!(!cs.is_active());
        assert_eq!(cs.height(), 0);
    }

    #[test]
    fn test_command_suggestion_update_matching_prefix() {
        let mut cs = CommandSuggestion::new();
        cs.update("/exi");
        assert!(cs.is_active());
        assert_eq!(cs.suggestions, vec!["/exit"]);
    }

    #[test]
    fn test_command_suggestion_update_no_match() {
        let mut cs = CommandSuggestion::new();
        // When no commands match, all commands are shown (matches original behavior)
        cs.update("/xyz");
        assert!(cs.is_active());
    }

    #[test]
    fn test_command_suggestion_update_clears_on_space() {
        let mut cs = CommandSuggestion::new();
        cs.update("/exit");
        assert!(cs.is_active());
        cs.update("/exit hello");
        assert!(!cs.is_active());
    }

    #[test]
    fn test_command_suggestion_next_prev() {
        let mut cs = CommandSuggestion::new();
        cs.update("/");
        assert!(cs.is_active());
        let len = cs.suggestions.len();
        assert_eq!(cs.selected_index, Some(0));

        cs.next();
        assert_eq!(cs.selected_index, Some(1));

        cs.prev();
        assert_eq!(cs.selected_index, Some(0));

        cs.prev();
        assert_eq!(cs.selected_index, Some(len - 1));

        cs.next();
        assert_eq!(cs.selected_index, Some(0));
    }

    #[test]
    fn test_command_suggestion_merges_builtins_before_custom_and_inserts_clean_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(user.join("review.md"), "Review body").unwrap();
        std::fs::write(project.join("deploy.md"), "Deploy body").unwrap();

        let builtins: Vec<&str> = CommandRegistry::commands().iter().map(|c| c.name).collect();
        let catalog = shai_core::tools::prompts::commands::SlashCommandCatalog::discover_in(
            Some(&user),
            Some(&project),
            &builtins,
        );

        let mut cs = CommandSuggestion::new();
        cs.update_with_catalog("/", &catalog);
        let builtin_count = CommandRegistry::commands().len();
        assert_eq!(cs.suggestions.len(), builtin_count + 2);
        // Built-ins come first
        for (i, builtin) in CommandRegistry::commands().iter().enumerate() {
            assert_eq!(cs.suggestions[i], builtin.name);
            assert_eq!(cs.display_labels[i], builtin.name);
        }
        // Custom commands follow, sorted alphabetically, with source labels in display_labels
        assert_eq!(cs.suggestions[builtin_count], "/deploy");
        assert_eq!(cs.display_labels[builtin_count], "/deploy (project)");
        assert_eq!(cs.suggestions[builtin_count + 1], "/review");
        assert_eq!(cs.display_labels[builtin_count + 1], "/review (user)");

        // Prefix match selects clean "/review" for insertion (not "/review (user)")
        cs.update_with_catalog("/rev", &catalog);
        assert_eq!(cs.suggestions, vec!["/review"]);
        assert_eq!(cs.display_labels, vec!["/review (user)"]);
        assert_eq!(cs.selected(), Some("/review"));
    }

    #[test]
    fn non_slash_input_skips_custom_command_discovery() {
        let mut cs = CommandSuggestion::new();
        cs.update("hello");
        assert!(!cs.is_active());
        assert!(cs.cached_custom_commands.is_none());
        assert_eq!(cs.discovery_count, 0);
    }

    #[test]
    fn slash_mode_caches_discovery_until_leaving_slash_input() {
        let mut cs = CommandSuggestion::new();
        cs.update("/");
        assert_eq!(cs.discovery_count, 1);
        assert!(cs.cached_custom_commands.is_some());

        cs.update("/e");
        cs.update("/ex");
        cs.update("/exit ");
        assert_eq!(cs.discovery_count, 1);
        assert!(cs.cached_custom_commands.is_some());

        cs.update("plain text");
        assert_eq!(cs.discovery_count, 1);
        assert!(cs.cached_custom_commands.is_none());

        cs.update("/");
        assert_eq!(cs.discovery_count, 2);
        assert!(cs.cached_custom_commands.is_some());
    }

    #[test]
    fn resetting_input_invalidates_cached_custom_commands() {
        let mut cs = CommandSuggestion::new();
        cs.update("/");
        cs.update("/rev");
        assert_eq!(cs.discovery_count, 1);

        // Submitting or clearing the input resets the cache explicitly.
        cs.invalidate_custom_commands();
        assert!(cs.cached_custom_commands.is_none());
        assert!(!cs.is_active());

        cs.update("/");
        assert_eq!(cs.discovery_count, 2);
        assert!(cs.cached_custom_commands.is_some());
    }
}
