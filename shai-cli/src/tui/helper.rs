use ansi_to_tui::IntoText;
use ratatui::{
    layout::Rect,
    style::{Color, Style, Stylize},
    symbols::border,
    text::{Line, Span},
    widgets::{Block, Borders, Padding, Widget},
    Frame,
};

use super::command::CommandRegistry;
use super::theme::ThemePalette;
use shai_core::config::tui::{KeyBinding, TuiConfig};

pub struct HelpArea {
    config: TuiConfig,
    /// Help text rendered once when the panel opens, so layout and draw do
    /// not rescan the prompts folders on every redraw.
    message: String,
}

impl HelpArea {
    /// Load the active configuration once so the help panel shows the
    /// bindings actually in use (config file / legacy env vars), not defaults.
    pub fn new() -> Self {
        let mut help = Self {
            config: TuiConfig::load(),
            message: String::new(),
        };
        let catalog = CommandRegistry::discover_custom_commands();
        help.message = help.helper_msg_with_catalog(&catalog);
        help
    }
}

fn format_binding(binding: &KeyBinding) -> String {
    binding.to_string()
}

impl HelpArea {
    fn helper_msg(&self) -> &str {
        &self.message
    }

    fn helper_msg_with_catalog(
        &self,
        catalog: &shai_core::tools::prompts::commands::SlashCommandCatalog,
    ) -> String {
        let mut lines: Vec<String> = vec![
            "  ? to print help      tap esc twice to clear input".to_string(),
            "  / for commands       tap esc while agent is running to cancel".to_string(),
            "                       ctrl^c to exit".to_string(),
            String::new(),
            "  Available Commands:".to_string(),
        ];

        for cmd in CommandRegistry::commands().iter() {
            let args_suffix = if cmd.args.is_empty() {
                String::new()
            } else {
                format!(" <{}>", cmd.args.join("> <"))
            };
            lines.push(format!(
                "  {:<14} {}",
                format!("{}{}", cmd.name, args_suffix),
                cmd.description
            ));
        }

        if !catalog.commands().is_empty() {
            lines.push(String::new());
            lines.push("  Custom commands:".to_string());
            for cmd in catalog.commands() {
                let hint_suffix = match &cmd.argument_hint {
                    Some(hint) if !hint.is_empty() => format!(" {hint}"),
                    _ => String::new(),
                };
                let left = format!("/{}{} ({})", cmd.name, hint_suffix, cmd.source.label());
                if cmd.description.is_empty() {
                    lines.push(format!("  {left}"));
                } else {
                    lines.push(format!("  {:<24} {}", left, cmd.description));
                }
            }
        }

        lines.push(String::new());
        lines.push("  Shortcuts:".to_string());

        let s = &self.config.shortcuts;
        let bindings: [(&str, &str); 10] = [
            ("toggle_theme", "toggle dark/light theme"),
            ("clear_screen", "clear screen / reset viewport"),
            ("regenerate", "retry/regenerate last response"),
            ("copy_response", "copy last assistant response to clipboard"),
            ("paste", "paste from clipboard"),
            ("expand_tool", "expand tool output in full screen"),
            ("session_picker", "open session picker"),
            ("prompt_picker", "open system prompt picker"),
            ("cycle_agent_mode", "cycle agent mode (Plan/Manual/Auto)"),
            ("alt_r", "raw output for terminal selection"),
        ];

        let get_binding = |field: &str| -> Option<&KeyBinding> {
            match field {
                "toggle_theme" => Some(&s.toggle_theme),
                "clear_screen" => Some(&s.clear_screen),
                "regenerate" => Some(&s.regenerate),
                "copy_response" => Some(&s.copy_response),
                "paste" => Some(&s.paste),
                "expand_tool" => Some(&s.expand_tool),
                "session_picker" => Some(&s.session_picker),
                "prompt_picker" => Some(&s.prompt_picker),
                "cycle_agent_mode" => Some(&s.cycle_agent_mode),
                _ => None,
            }
        };

        for (field, desc) in bindings.iter() {
            let binding_str = match get_binding(field) {
                Some(b) => format_binding(b),
                None => "Alt+r".to_string(),
            };
            lines.push(format!("  {:<20} {}", binding_str, desc));
        }

        lines.join("\n")
    }
}

impl HelpArea {
    pub fn height(&self) -> u16 {
        self.helper_msg().lines().count() as u16
    }

    pub fn draw(&self, f: &mut Frame, area: Rect, palette: &ThemePalette) {
        let helper_text = self.helper_msg().to_string();
        let x = helper_text.into_text().unwrap();
        let x = x.style(Style::default().fg(palette.input_text));
        f.render_widget(x, area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_renders_custom_commands_section() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            user.join("review.md"),
            "---\ndescription: Review code changes\nargument-hint: <file>\n---\nReview $1\n",
        )
        .unwrap();
        std::fs::write(project.join("deploy.md"), "Deploy checklist").unwrap();

        let builtins: Vec<&str> = CommandRegistry::commands().iter().map(|c| c.name).collect();
        let catalog = shai_core::tools::prompts::commands::SlashCommandCatalog::discover_in(
            Some(&user),
            Some(&project),
            &builtins,
        );

        let help = HelpArea::new();
        let msg = help.helper_msg_with_catalog(&catalog);
        assert!(msg.contains("Available Commands:"));
        assert!(msg.contains("Custom commands:"));
        assert!(msg.contains("/review <file> (user)"));
        assert!(msg.contains("Review code changes"));
        assert!(msg.contains("/deploy (project)"));
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    static CONFIG_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn help_panel_renders_one_snapshot_per_open() {
        // Other tests in this binary point XDG_CONFIG_HOME elsewhere; hold the
        // same lock they use and point it at a private fixture tree.
        let _lock = CONFIG_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::TempDir::new().unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", tmp.path());
        let prompts = tmp.path().join("shai").join("prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(
            prompts.join("snapone.md"),
            "---\ndescription: first snapshot command\n---\nBody one\n",
        )
        .unwrap();

        let help = HelpArea::new();
        let first = help.helper_msg().to_string();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert!(first.contains("/snapone (user)"), "{first}");
            assert_eq!(help.height() as usize, first.lines().count());

            // Change the prompt files while the panel is open.
            std::fs::write(
                prompts.join("snaptwo.md"),
                "---\ndescription: added later\n---\nBody two\n",
            )
            .unwrap();
            std::fs::remove_file(prompts.join("snapone.md")).unwrap();

            // The open panel keeps its snapshot.
            assert_eq!(help.helper_msg(), first);
            assert!(!help.helper_msg().contains("/snaptwo"));

            // A newly opened panel reflects the change.
            let reopened = HelpArea::new();
            assert!(reopened.helper_msg().contains("/snaptwo (user)"));
            assert!(!reopened.helper_msg().contains("/snapone"));
        }));

        match previous {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    }
}
