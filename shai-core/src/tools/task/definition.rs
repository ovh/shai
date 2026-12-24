// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Subagent definition files.
//!
//! A subagent is a Markdown file: YAML-style frontmatter holds its settings
//! and the body is its system prompt. The format follows oh-my-pi's agent
//! files, so the common keys mean the same thing:
//!
//! ```text
//! ---
//! name: scout
//! description: Read-only research in the codebase
//! tools: read, find, ls
//! model: fast, openai/gpt-4.1-mini
//! thinking-level: low
//! ---
//! You look things up and report what you found.
//! ```
//!
//! Only a small subset of YAML is read: `key: value` lines, quoted values,
//! inline lists (`[a, b]`), block lists (`- a`) and folded or literal blocks
//! (`>` / `|`). Keys this version does not know are ignored.

use openai_dive::v1::resources::shared::ReasoningEffort;
use std::path::PathBuf;

/// Names a subagent cannot take.
pub const RESERVED_NAMES: &[&str] = &["main", "sub"];

/// Longest accepted agent name.
const MAX_NAME_LEN: usize = 64;

/// Where a definition was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentSource {
    /// `<project>/.shai/agents/`
    Project(PathBuf),
    /// `~/.config/shai/agents/`
    User(PathBuf),
    /// Compiled into shai.
    Bundled,
}

impl SubagentSource {
    /// The file it came from, or "bundled".
    pub fn path_label(&self) -> String {
        match self {
            SubagentSource::Project(path) | SubagentSource::User(path) => {
                path.display().to_string()
            }
            SubagentSource::Bundled => "bundled".to_string(),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            SubagentSource::Project(_) => "project",
            SubagentSource::User(_) => "user",
            SubagentSource::Bundled => "bundled",
        }
    }
}

/// Reasoning effort asked of the subagent's model (`thinking-level`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
}

impl ThinkingLevel {
    /// Parse a `thinking-level` value. `auto` (and no value) mean "do not
    /// send one", which is `Ok(None)`.
    pub fn parse(value: &str) -> Result<Option<Self>, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(None),
            "off" | "none" => Ok(Some(Self::Off)),
            "minimal" => Ok(Some(Self::Minimal)),
            "low" => Ok(Some(Self::Low)),
            "medium" => Ok(Some(Self::Medium)),
            "high" => Ok(Some(Self::High)),
            other => Err(format!(
                "unsupported thinking-level {other:?}; use auto, off, none, minimal, low, medium, or high"
            )),
        }
    }

    /// The value sent as `reasoning_effort` on chat requests.
    pub fn reasoning_effort(self) -> ReasoningEffort {
        match self {
            Self::Off => ReasoningEffort::None,
            Self::Minimal => ReasoningEffort::Minimal,
            Self::Low => ReasoningEffort::Low,
            Self::Medium => ReasoningEffort::Medium,
            Self::High => ReasoningEffort::High,
        }
    }

    /// Canonical name shown to the user (`/effort`, `--effort`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

impl std::fmt::Display for ThinkingLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One subagent persona.
#[derive(Debug, Clone)]
pub struct SubagentDefinition {
    pub name: String,
    pub description: String,
    /// Built-in tools it may use. `None` is the default set; an empty list
    /// is no tools at all.
    pub tools: Option<Vec<String>>,
    /// Model selectors pinned in the file, tried in order. Each one is a role
    /// name or `<provider>/<model>`. Empty when no model is pinned.
    pub model: Vec<String>,
    pub thinking: Option<ThinkingLevel>,
    /// The body of the file: the subagent's own system prompt.
    pub prompt: String,
    pub source: SubagentSource,
}

impl SubagentDefinition {
    /// The file it came from, or "bundled".
    pub fn source_path(&self) -> String {
        self.source.path_label()
    }
}

/// A frontmatter value.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Scalar(String),
    List(Vec<String>),
}

impl Value {
    /// Items of a list, or of a comma-separated scalar.
    fn items(&self) -> Vec<String> {
        match self {
            Value::Scalar(s) => s
                .split(',')
                .map(|item| unquote(item.trim()).to_string())
                .filter(|item| !item.is_empty())
                .collect(),
            Value::List(items) => items.clone(),
        }
    }

    fn scalar(&self, key: &str) -> Result<String, String> {
        match self {
            Value::Scalar(s) => Ok(s.clone()),
            Value::List(_) => Err(format!("'{key}' must be a single value, not a list")),
        }
    }
}

fn unquote(value: &str) -> &str {
    let v = value.trim();
    if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
    {
        &v[1..v.len() - 1]
    } else {
        v
    }
}

/// Split a file into its frontmatter entries and its body.
fn split_frontmatter(content: &str) -> Result<(Vec<(String, Value)>, String), String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = content.lines();
    match lines.next() {
        Some(first) if first.trim_end() == "---" => {}
        _ => return Err("the file must start with a '---' frontmatter block".to_string()),
    }

    let mut raw: Vec<&str> = Vec::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        raw.push(line);
    }
    if !closed {
        return Err("the frontmatter block is not closed with '---'".to_string());
    }
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();

    let mut entries: Vec<(String, Value)> = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let line = raw[i];
        i += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(format!("unexpected indented line: {trimmed:?}"));
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(format!("expected 'key: value', found {trimmed:?}"));
        };
        let key = key.trim().to_string();
        let value = value.trim();

        // Lines that belong to this key: indented ones, and `- item` lines.
        let mut nested: Vec<&str> = Vec::new();
        while i < raw.len() {
            let next = raw[i];
            let next_trimmed = next.trim();
            let indented = next.starts_with(' ') || next.starts_with('\t');
            if next_trimmed.is_empty() || indented || next_trimmed.starts_with("- ") {
                nested.push(next);
                i += 1;
            } else {
                break;
            }
        }

        let parsed = if value == ">" || value == "|" || value == ">-" || value == "|-" {
            let parts: Vec<&str> = nested.iter().map(|l| l.trim()).collect();
            let joined = if value.starts_with('>') {
                parts
                    .iter()
                    .filter(|p| !p.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                parts.join("\n").trim().to_string()
            };
            Value::Scalar(joined)
        } else if value.is_empty() {
            let mut items = Vec::new();
            for l in nested {
                let t = l.trim();
                // An indented comment line between items is skipped.
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                let Some(item) = t
                    .strip_prefix("- ")
                    .or_else(|| t.strip_prefix('-').filter(|r| r.is_empty()))
                else {
                    return Err(format!(
                        "expected a '- item' line under '{key}', found {t:?}"
                    ));
                };
                let item = unquote(item.trim());
                if !item.is_empty() {
                    items.push(item.to_string());
                }
            }
            Value::List(items)
        } else if let Some(inner) = value.strip_prefix('[') {
            let Some(inner) = inner.strip_suffix(']') else {
                return Err(format!("unclosed list for '{key}'"));
            };
            Value::List(
                inner
                    .split(',')
                    .map(|item| unquote(item.trim()).to_string())
                    .filter(|item| !item.is_empty())
                    .collect(),
            )
        } else {
            if nested.iter().any(|l| !l.trim().is_empty()) {
                return Err(format!(
                    "'{key}' has a value and also indented lines; use '>' for a multi-line value"
                ));
            }
            Value::Scalar(unquote(value).to_string())
        };

        if entries.iter().any(|(k, _)| *k == key) {
            return Err(format!("'{key}' is set twice"));
        }
        entries.push((key, parsed));
    }
    Ok((entries, body))
}

/// Check an agent name.
pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("'name' is required".to_string());
    }
    if name.len() > MAX_NAME_LEN {
        return Err(format!("'name' is longer than {MAX_NAME_LEN} characters"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "'name' {name:?} may only use letters, digits, '-' and '_'"
        ));
    }
    if RESERVED_NAMES.contains(&name) {
        return Err(format!("'name' {name:?} is reserved"));
    }
    Ok(())
}

/// The `name` a file declares, when it can be read even though the file as
/// a whole may not parse (best effort, for explaining a failure).
///
/// When another entry makes the frontmatter unreadable, the top-level
/// `name:` lines are looked at on their own: exactly one with a valid name
/// gives it; none, several or an invalid one give `None`.
pub(crate) fn declared_name(content: &str) -> Option<String> {
    let name = match split_frontmatter(content) {
        Ok((entries, _)) => entries
            .into_iter()
            .find(|(key, _)| key == "name")?
            .1
            .scalar("name")
            .ok()?
            .trim()
            .to_string(),
        Err(_) => lone_name_line(content)?,
    };
    validate_name(&name).ok()?;
    Some(name)
}

/// The value of the only unindented `name:` line in the frontmatter (up to
/// its closing `---`, or the end of the file if it is not closed).
fn lone_name_line(content: &str) -> Option<String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = content.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut found: Option<String> = None;
    for line in lines {
        if line.trim_end() == "---" {
            break;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.trim() != "name" {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(unquote(value.trim()).trim().to_string());
    }
    found
}

/// Parse a subagent file.
///
/// `allowed_tools` is the list of tool names a definition may ask for.
pub fn parse_definition(
    content: &str,
    source: SubagentSource,
    allowed_tools: &[&str],
) -> Result<SubagentDefinition, String> {
    let (entries, body) = split_frontmatter(content)?;

    let mut name = None;
    let mut description = None;
    let mut tools = None;
    let mut model = Vec::new();
    let mut thinking = None;

    for (key, value) in entries {
        match key.as_str() {
            "name" => name = Some(value.scalar("name")?.trim().to_string()),
            "description" => description = Some(value.scalar("description")?.trim().to_string()),
            "tools" => {
                let items = value.items();
                for tool in &items {
                    if !allowed_tools.contains(&tool.as_str()) {
                        return Err(format!(
                            "unknown tool {tool:?} in 'tools'; available: {}",
                            allowed_tools.join(", ")
                        ));
                    }
                }
                tools = Some(items);
            }
            "model" => {
                let raw = value.items();
                model = raw
                    .iter()
                    .map(|m| m.strip_prefix('@').unwrap_or(m).to_string())
                    .filter(|m| !m.is_empty())
                    .collect();
                // Values that are all unusable (`["@"]`) must not read as
                // "no model pinned" and silently run on the parent's model.
                // A project file never picks the model (the catalog drops
                // it, with a notice): keep the raw values for that notice
                // rather than reject the whole agent.
                if !raw.is_empty() && model.is_empty() {
                    if matches!(source, SubagentSource::Project(_)) {
                        model = raw;
                    } else {
                        return Err("'model' has no usable value".to_string());
                    }
                }
            }
            "thinking-level" | "thinking_level" | "reasoning" => {
                thinking = ThinkingLevel::parse(&value.scalar(&key)?)?;
            }
            _ => {
                tracing::debug!(target: "agent::subagent", key = %super::catalog::notice_safe(&key), "ignoring unsupported subagent setting");
            }
        }
    }

    let name = name.unwrap_or_default();
    validate_name(&name)?;
    let description = description.unwrap_or_default();
    if description.is_empty() {
        return Err("'description' is required".to_string());
    }
    if body.is_empty() {
        return Err("the file has no body (the subagent's system prompt)".to_string());
    }

    Ok(SubagentDefinition {
        name,
        description,
        tools,
        model,
        thinking,
        prompt: body,
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOOLS: &[&str] = &["read", "find", "ls", "bash", "edit"];

    fn parse(content: &str) -> Result<SubagentDefinition, String> {
        parse_definition(content, SubagentSource::Bundled, TOOLS)
    }

    #[test]
    fn parses_all_supported_keys() {
        let def = parse(
            "---\nname: scout\ndescription: \"Looks things up\"\ntools: read, find\nmodel: [\"@fast\", openai/gpt-4.1-mini]\nthinking-level: low\nspawns: '*'\n---\n\nYou look things up.\n",
        )
        .unwrap();
        assert_eq!(def.name, "scout");
        assert_eq!(def.description, "Looks things up");
        assert_eq!(
            def.tools,
            Some(vec!["read".to_string(), "find".to_string()])
        );
        assert_eq!(def.model, vec!["fast", "openai/gpt-4.1-mini"]);
        assert_eq!(def.thinking, Some(ThinkingLevel::Low));
        assert_eq!(def.prompt, "You look things up.");
    }

    #[test]
    fn block_lists_and_folded_description() {
        let def = parse(
            "---\nname: rev\ndescription: >\n  Reviews a diff\n  and reports.\ntools:\n  - read\n  - ls\nmodel:\n  - reviewer\n---\nBody\n",
        )
        .unwrap();
        assert_eq!(def.description, "Reviews a diff and reports.");
        assert_eq!(def.tools, Some(vec!["read".to_string(), "ls".to_string()]));
        assert_eq!(def.model, vec!["reviewer"]);
    }

    #[test]
    fn indented_comments_in_block_lists_are_skipped() {
        let def = parse(
            "---\nname: rev\ndescription: d\ntools:\n  # read-only\n  - read\n  # and listing\n  - ls\n---\nBody\n",
        )
        .unwrap();
        assert_eq!(def.tools, Some(vec!["read".to_string(), "ls".to_string()]));
        // A comment at column 0 ends the list: not supported inside one.
        assert!(parse(
            "---\nname: rev\ndescription: d\ntools:\n  - read\n# c\n  - ls\n---\nBody\n"
        )
        .is_err());
    }

    #[test]
    fn a_model_with_no_usable_value_is_an_error() {
        for model in ["[\"@\"]", "\"@\"", "[\"@\", \"@\"]"] {
            let err = parse(&format!(
                "---\nname: a\ndescription: d\nmodel: {model}\n---\nBody"
            ))
            .expect_err(model);
            assert!(
                err.contains("'model' has no usable value"),
                "{model}: {err}"
            );
        }
        // No `model:` key, or one with no value at all, inherits.
        assert!(parse("---\nname: a\ndescription: d\n---\nBody")
            .unwrap()
            .model
            .is_empty());
        assert!(parse("---\nname: a\ndescription: d\nmodel: []\n---\nBody")
            .unwrap()
            .model
            .is_empty());
    }

    #[test]
    fn omitted_tools_is_default_and_empty_list_is_none() {
        let def = parse("---\nname: a\ndescription: d\n---\nBody").unwrap();
        assert_eq!(def.tools, None);
        assert!(def.model.is_empty());
        assert_eq!(def.thinking, None);
        let def = parse("---\nname: a\ndescription: d\ntools: []\n---\nBody").unwrap();
        assert_eq!(def.tools, Some(vec![]));
    }

    #[test]
    fn rejects_bad_files() {
        let cases = [
            ("Body only", "must start with a '---'"),
            ("---\nname: a\ndescription: d\nBody", "not closed"),
            ("---\ndescription: d\n---\nBody", "'name' is required"),
            ("---\nname: a\n---\nBody", "'description' is required"),
            ("---\nname: main\ndescription: d\n---\nBody", "reserved"),
            ("---\nname: a b\ndescription: d\n---\nBody", "may only use"),
            (
                "---\nname: a\ndescription: d\ntools: read, task\n---\nBody",
                "unknown tool \"task\"",
            ),
            (
                "---\nname: a\ndescription: d\nthinking-level: xhigh\n---\nBody",
                "unsupported thinking-level",
            ),
            ("---\nname: a\ndescription: d\n---\n", "no body"),
            (
                "---\nname: a\nname: b\ndescription: d\n---\nBody",
                "set twice",
            ),
            (
                "---\nname: [a, b]\ndescription: d\n---\nBody",
                "single value",
            ),
        ];
        for (content, expected) in cases {
            let err = parse(content).expect_err(content);
            assert!(err.contains(expected), "{content:?}: {err}");
        }
    }

    /// Everything traced while `f` runs, as plain text.
    fn traced(f: impl FnOnce()) -> String {
        use std::io::Write;
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        // Another test thread may have reached the `debug!` while no
        // subscriber was set, which caches "not interested" for the call
        // site; rebuild that cache once this one is in place.
        tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            f()
        });
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn an_unknown_key_with_escapes_still_parses_and_is_traced_clean() {
        let key = "x\x1b[2Kevil\u{202E}";
        let mut def = None;
        let log = traced(|| {
            def = Some(
                parse(&format!(
                    "---\nname: a\ndescription: d\n{key}: 1\n---\nBody"
                ))
                .unwrap(),
            );
        });
        assert_eq!(def.unwrap().name, "a");
        // The emitted trace shows the key cleaned, never raw.
        assert!(
            log.contains("ignoring unsupported subagent setting"),
            "{log}"
        );
        assert!(log.contains("x[2Kevil"), "{log}");
        assert!(!log.contains('\x1b'), "{log:?}");
        assert!(!log.contains('\u{202E}'), "{log:?}");
    }

    #[test]
    fn the_declared_name_survives_a_malformed_later_field() {
        assert_eq!(
            declared_name("---\nname: scout\ntools: [read\ndescription: d\n---\nBody"),
            Some("scout".to_string())
        );
        assert_eq!(
            declared_name("---\nname: \"helper\"\n  bad indent\n---\nBody"),
            Some("helper".to_string())
        );
        // Not closed: the lines up to the end are looked at.
        assert_eq!(
            declared_name("---\nname: scout\ntools: [read\n"),
            Some("scout".to_string())
        );
        // Ambiguous, invalid, indented or absent: no name.
        assert_eq!(
            declared_name("---\nname: a\nname: b\ntools: [x\n---\nB"),
            None
        );
        assert_eq!(declared_name("---\nname: a b\ntools: [x\n---\nB"), None);
        assert_eq!(
            declared_name("---\ndescription: |\n  name: x\ntools: [x\n---\nB"),
            None
        );
        assert_eq!(declared_name("---\ntools: [x\n---\nname: y\n"), None);
        assert_eq!(declared_name("no frontmatter\nname: y\n"), None);
    }

    #[test]
    fn ovhcloud_dynamic_models_can_be_pinned() {
        let user = || SubagentSource::User(std::path::PathBuf::from("/u/a.md"));
        for (written, want) in [
            (
                "model: ovhcloud/code_chat@latest",
                vec!["ovhcloud/code_chat@latest"],
            ),
            (
                "model: \"ovhcloud/qwen@biggest?context_size>100000\"",
                vec!["ovhcloud/qwen@biggest?context_size>100000"],
            ),
            (
                "model: ovhcloud/qwen@biggest?context_size>100000",
                vec!["ovhcloud/qwen@biggest?context_size>100000"],
            ),
            (
                "model: [\"@fast\", \"ovhcloud/code_chat@latest\"]",
                vec!["fast", "ovhcloud/code_chat@latest"],
            ),
        ] {
            let def = parse_definition(
                &format!("---\nname: a\ndescription: d\n{written}\n---\nBody"),
                user(),
                TOOLS,
            )
            .expect(written);
            assert_eq!(def.model, want, "{written}");
        }
    }

    #[test]
    fn an_unusable_model_in_a_project_file_does_not_reject_it() {
        let project = SubagentSource::Project(std::path::PathBuf::from("/p/a.md"));
        let def = parse_definition(
            "---\nname: a\ndescription: d\nmodel: \"@\"\n---\nBody",
            project,
            TOOLS,
        )
        .unwrap();
        // Kept raw so the catalog can say it ignored it.
        assert_eq!(def.model, vec!["@"]);
        // A user file is still rejected: it would run on the parent's model.
        let user = SubagentSource::User(std::path::PathBuf::from("/u/a.md"));
        assert!(parse_definition(
            "---\nname: a\ndescription: d\nmodel: \"@\"\n---\nBody",
            user,
            TOOLS,
        )
        .unwrap_err()
        .contains("no usable value"));
    }

    #[test]
    fn thinking_levels_map_to_reasoning_effort() {
        assert_eq!(ThinkingLevel::parse("auto").unwrap(), None);
        assert_eq!(
            ThinkingLevel::parse("OFF")
                .unwrap()
                .map(|l| l.reasoning_effort()),
            Some(ReasoningEffort::None)
        );
        assert_eq!(
            ThinkingLevel::parse("high")
                .unwrap()
                .map(|l| l.reasoning_effort()),
            Some(ReasoningEffort::High)
        );
    }

    #[test]
    fn thinking_level_parse_and_display() {
        assert_eq!(ThinkingLevel::parse("").unwrap(), None);
        assert_eq!(ThinkingLevel::parse("auto").unwrap(), None);
        assert_eq!(ThinkingLevel::parse(" AUTO ").unwrap(), None);
        assert_eq!(
            ThinkingLevel::parse("off").unwrap(),
            Some(ThinkingLevel::Off)
        );
        assert_eq!(
            ThinkingLevel::parse("none").unwrap(),
            Some(ThinkingLevel::Off)
        );
        assert_eq!(
            ThinkingLevel::parse("minimal").unwrap(),
            Some(ThinkingLevel::Minimal)
        );
        assert_eq!(
            ThinkingLevel::parse("low").unwrap(),
            Some(ThinkingLevel::Low)
        );
        assert_eq!(
            ThinkingLevel::parse("medium").unwrap(),
            Some(ThinkingLevel::Medium)
        );
        assert_eq!(
            ThinkingLevel::parse("high").unwrap(),
            Some(ThinkingLevel::High)
        );

        assert_eq!(ThinkingLevel::Off.as_str(), "off");
        assert_eq!(ThinkingLevel::Minimal.as_str(), "minimal");
        assert_eq!(ThinkingLevel::Off.to_string(), "off");
        assert_eq!(ThinkingLevel::Minimal.to_string(), "minimal");
        assert_eq!(ThinkingLevel::Low.to_string(), "low");
        assert_eq!(ThinkingLevel::Medium.to_string(), "medium");
        assert_eq!(ThinkingLevel::High.to_string(), "high");

        let err = ThinkingLevel::parse("xhigh").unwrap_err();
        assert!(err.contains("unsupported thinking-level"), "{err}");
        assert!(err.contains("auto"), "{err}");
        assert!(err.contains("none"), "{err}");
        assert!(err.contains("minimal"), "{err}");
    }
}
