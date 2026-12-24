// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Discovery, validation, and expansion of user-defined slash commands.
//!
//! Custom slash commands are Markdown files (`*.md`) stored in:
//! - User directory: `$XDG_CONFIG_HOME/shai/prompts/` (fallback `~/.config/shai/prompts/`)
//! - Project directory: `<git-root>/.shai/prompts/`
//!
//! Precedence is strictly **Built-ins > User > Project** (case-insensitive on
//! command name) so a cloned repository can never shadow built-in commands or
//! the user's own commands.

use crate::tools::task::catalog::{is_spoofing_char, MAX_DESCRIPTION_CHARS};
use std::collections::{BinaryHeap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Maximum command file size read from disk, in bytes (64 KiB).
pub const MAX_COMMAND_FILE_BYTES: u64 = 64 * 1024;

/// Maximum number of directory entries collected from one prompts folder.
/// Extra entries are ignored and reported with a truncation notice.
pub const MAX_DIR_ENTRIES: usize = 256;

/// Maximum number of directory entries scanned in one prompts folder.
/// Scanning stops after this many entries, with a truncation notice.
pub const MAX_SCANNED_DIR_ENTRIES: usize = 4096;

/// Maximum number of per-entry directory read error notices emitted for one
/// prompts folder. Further errors are counted in one summary notice.
pub const MAX_DIR_ERROR_NOTICES: usize = 16;

/// A directory entry ordered by file name, for the bounded max-heap that
/// retains the `MAX_DIR_ENTRIES` lexicographically smallest names.
#[derive(Debug, Eq, PartialEq)]
struct NamedPath {
    name: std::ffi::OsString,
    path: PathBuf,
}

impl Ord for NamedPath {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.name
            .cmp(&other.name)
            .then_with(|| self.path.cmp(&other.path))
    }
}

impl PartialOrd for NamedPath {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Maximum command name length, in ASCII bytes.
pub const MAX_COMMAND_NAME_LEN: usize = 64;

/// Maximum length of a sanitized `argument-hint` string, in characters.
const MAX_HINT_CHARS: usize = 80;

/// Maximum length of a sanitized notice line, in characters.
const MAX_NOTICE_CHARS: usize = 240;

/// Built-in names reserved so custom prompt files cannot shadow `/effort` or
/// `/model`.
pub const RESERVED_BUILTIN_NAMES: &[&str] = &["effort", "model"];

/// Frontmatter keys that must never be honoured from prompt/command files.
const PRIVILEGED_FRONTMATTER_KEYS: &[&str] = &[
    "model",
    "provider",
    "tools",
    "allowed-tools",
    "allowed_tools",
    "permissions",
    "permission",
    "permission-mode",
    "permission_mode",
    "agent",
    "shell",
    "command",
    "exec",
    "sandbox",
];

/// Where a custom slash command was loaded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandSource {
    User,
    Project,
}

impl CommandSource {
    /// Human-readable source label shown in completion and help output.
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// A validated user-defined slash command loaded from a Markdown prompt file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    /// Command name without leading `/` (matches the `.md` file stem).
    pub name: String,
    /// Sanitized single-line description from frontmatter (may be empty).
    pub description: String,
    /// Optional sanitized argument hint from frontmatter `argument-hint`.
    pub argument_hint: Option<String>,
    /// Prompt template body (after optional frontmatter).
    pub body: String,
    /// Whether the command came from user or project prompts.
    pub source: CommandSource,
    /// Full path to the backing `.md` file.
    pub path: PathBuf,
}

/// Discovered custom slash commands and any sanitized discovery notices.
#[derive(Debug, Clone, Default)]
pub struct SlashCommandCatalog {
    commands: Vec<SlashCommand>,
    notices: Vec<Notice>,
}

/// A sanitized discovery notice, with the command it is about, if any.
#[derive(Debug, Clone)]
struct Notice {
    text: String,
    /// Lowercase command name for command-specific notices (shadowing,
    /// duplicates, skipped or partly ignored command files). None for
    /// directory-level notices, whose paths can contain "/<word>" segments.
    command_name: Option<String>,
}

impl SlashCommandCatalog {
    /// Discover custom slash commands from the user and project `prompts/`
    /// directories, respecting `builtin_names` and [`RESERVED_BUILTIN_NAMES`].
    pub fn discover(builtin_names: &[&str]) -> Self {
        let user_dir = user_prompts_dir();
        let project_dir = crate::runners::coder::env::find_git_root()
            .map(|root| root.join(".shai").join("prompts"));
        Self::discover_in(user_dir.as_deref(), project_dir.as_deref(), builtin_names)
    }

    /// Discover custom slash commands from explicit user and project folders.
    ///
    /// Precedence: **Built-ins > User > Project** (case-insensitive).
    pub fn discover_in(
        user_dir: Option<&Path>,
        project_dir: Option<&Path>,
        builtin_names: &[&str],
    ) -> Self {
        let mut reserved: HashSet<String> = builtin_names
            .iter()
            .map(|name| name.trim().trim_start_matches('/').to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect();
        for name in RESERVED_BUILTIN_NAMES {
            reserved.insert(name.to_ascii_lowercase());
        }

        let mut catalog = Self::default();
        let mut seen: HashSet<String> = HashSet::new();

        if let Some(dir) = user_dir {
            catalog.load_dir(dir, CommandSource::User, &reserved, &mut seen);
        }
        if let Some(dir) = project_dir {
            catalog.load_dir(dir, CommandSource::Project, &reserved, &mut seen);
        }

        catalog.commands.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });

        catalog
    }

    /// All discovered custom slash commands, sorted deterministically by name.
    pub fn commands(&self) -> &[SlashCommand] {
        &self.commands
    }

    /// Sanitized notices emitted while scanning prompt directories.
    pub fn notices(&self) -> Vec<&str> {
        self.notices.iter().map(|n| n.text.as_str()).collect()
    }

    /// Look up a custom command by name (with or without leading `/`),
    /// case-insensitively.
    pub fn get(&self, name: &str) -> Option<&SlashCommand> {
        let needle = name.trim().trim_start_matches('/');
        if needle.is_empty() {
            return None;
        }
        self.commands
            .iter()
            .find(|cmd| cmd.name.eq_ignore_ascii_case(needle))
    }

    /// Return notices about a specific command name (with or without
    /// leading '/'), case-insensitively. Directory-level notices are never
    /// returned, even if their paths contain the name.
    pub fn notices_for(&self, name: &str) -> Vec<&str> {
        let needle = name.trim().trim_start_matches('/').to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.notices
            .iter()
            .filter(|notice| notice.command_name.as_deref() == Some(needle.as_str()))
            .map(|notice| notice.text.as_str())
            .collect()
    }

    /// Record a directory-level notice, not tied to any command.
    fn push_notice(&mut self, msg: &str) {
        self.notices.push(Notice {
            text: sanitize_notice(msg),
            command_name: None,
        });
    }

    /// Record a notice about the command file named 'name'.
    fn push_command_notice(&mut self, name: &str, msg: &str) {
        self.notices.push(Notice {
            text: sanitize_notice(msg),
            command_name: Some(name.to_ascii_lowercase()),
        });
    }

    fn load_dir(
        &mut self,
        dir: &Path,
        source: CommandSource,
        reserved: &HashSet<String>,
        seen_global: &mut HashSet<String>,
    ) {
        let is_project = source == CommandSource::Project;
        if is_project && std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
            self.push_notice(&format!(
                "commands: {} is a symbolic link; project commands are not loaded from it",
                dir.display()
            ));
            return;
        }
        if is_project {
            if let Some(resolved) = linked_elsewhere(dir) {
                self.push_notice(&format!(
                    "commands: {} resolves to {} through a symbolic link; project commands are not loaded from it",
                    dir.display(),
                    resolved.display()
                ));
                return;
            }
        }

        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                self.push_notice(&format!(
                    "commands: cannot read {} prompts folder {}: {e}",
                    source.label(),
                    dir.display()
                ));
                return;
            }
        };

        let root = std::fs::canonicalize(dir).ok();
        // Keep the MAX_DIR_ENTRIES lexicographically smallest names, so the
        // loaded set does not depend on the order read_dir returns entries.
        // A max-heap of at most MAX_DIR_ENTRIES names makes each entry
        // O(log MAX_DIR_ENTRIES), and scanning stops after
        // MAX_SCANNED_DIR_ENTRIES entries. Only names are held while
        // scanning; file contents are read later.
        let mut kept: BinaryHeap<NamedPath> = BinaryHeap::new();
        let mut scan_capped = false;
        let mut entry_errors = 0usize;
        // At most MAX_SCANNED_DIR_ENTRIES + 1 entries are pulled, so a folder
        // with more entries is detected without scanning it in full.
        let scanned: Vec<_> = entries.take(MAX_SCANNED_DIR_ENTRIES + 1).collect();
        let seen_entries = scanned.len().min(MAX_SCANNED_DIR_ENTRIES);
        if scanned.len() > MAX_SCANNED_DIR_ENTRIES {
            scan_capped = true;
        }
        for entry in scanned.into_iter().take(MAX_SCANNED_DIR_ENTRIES) {
            match entry {
                Ok(e) => {
                    let named = NamedPath {
                        name: e.file_name(),
                        path: e.path(),
                    };
                    if kept.len() < MAX_DIR_ENTRIES {
                        kept.push(named);
                    } else if kept.peek().is_some_and(|largest| named < *largest) {
                        kept.pop();
                        kept.push(named);
                    }
                }
                Err(e) => {
                    entry_errors += 1;
                    if entry_errors <= MAX_DIR_ERROR_NOTICES {
                        self.push_notice(&format!(
                            "commands: error reading entry in {}: {e}",
                            dir.display()
                        ));
                    }
                }
            }
        }
        if entry_errors > MAX_DIR_ERROR_NOTICES {
            self.push_notice(&format!(
                "commands: {} more entries in {} could not be read",
                entry_errors - MAX_DIR_ERROR_NOTICES,
                dir.display()
            ));
        }
        if scan_capped {
            self.push_notice(&format!(
                "commands: {} prompts folder {} has more than {MAX_SCANNED_DIR_ENTRIES} entries; only the first {MAX_SCANNED_DIR_ENTRIES} entries scanned are considered",
                source.label(),
                dir.display()
            ));
        }
        if seen_entries > MAX_DIR_ENTRIES {
            self.push_notice(&format!(
                "commands: {} prompts folder {} has more than {MAX_DIR_ENTRIES} entries; only the first {MAX_DIR_ENTRIES} names in filename order are considered",
                source.label(),
                dir.display()
            ));
        }
        let mut paths: Vec<PathBuf> = kept.into_iter().map(|n| n.path).collect();
        paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

        let mut seen_in_dir: HashSet<String> = HashSet::new();

        for path in paths {
            if !path.extension().is_some_and(|ext| ext == "md") {
                continue;
            }

            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                self.push_notice(&format!(
                    "commands: skipped {} file with non-UTF-8 name '{}'",
                    source.label(),
                    path.to_string_lossy()
                ));
                continue;
            };

            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                self.push_notice(&format!(
                    "commands: skipped {} file '{}' (missing stem)",
                    source.label(),
                    file_name
                ));
                continue;
            };

            if let Err(reason) = validate_command_name(stem) {
                self.push_command_notice(
                    stem,
                    &format!(
                        "commands: {} '{}' skipped ({reason})",
                        source.label(),
                        file_name
                    ),
                );
                continue;
            }

            let key = stem.to_ascii_lowercase();

            if reserved.contains(&key) {
                self.push_command_notice(
                    stem,
                    &format!(
                        "commands: {} /{} skipped (cannot shadow built-in /{})",
                        source.label(),
                        stem,
                        key
                    ),
                );
                continue;
            }

            if seen_in_dir.contains(&key) {
                self.push_command_notice(
                    stem,
                    &format!(
                        "commands: {} '{}' skipped (duplicate command name /{})",
                        source.label(),
                        file_name,
                        stem
                    ),
                );
                continue;
            }

            if seen_global.contains(&key) {
                self.push_command_notice(
                    stem,
                    &format!(
                        "commands: project /{} skipped (user command /{} takes precedence)",
                        stem, stem
                    ),
                );
                continue;
            }

            let content = match read_command_file(&path, root.as_deref()) {
                Ok(content) => content,
                Err(reason) => {
                    self.push_command_notice(
                        stem,
                        &format!("commands: {} /{} skipped ({reason})", source.label(), stem),
                    );
                    continue;
                }
            };

            let parsed = match parse_command_file(&content, stem) {
                Ok(parsed) => parsed,
                Err(reason) => {
                    self.push_command_notice(
                        stem,
                        &format!("commands: {} /{} skipped ({reason})", source.label(), stem),
                    );
                    continue;
                }
            };

            for priv_key in parsed.ignored_privileged_keys {
                self.push_command_notice(
                    stem,
                    &format!(
                        "commands: {} /{} ignored privileged frontmatter key '{}'",
                        source.label(),
                        stem,
                        priv_key
                    ),
                );
            }

            seen_in_dir.insert(key.clone());
            seen_global.insert(key);

            self.commands.push(SlashCommand {
                name: stem.to_string(),
                description: parsed.description,
                argument_hint: parsed.argument_hint,
                body: parsed.body,
                source,
                path,
            });
        }
    }
}

/// `$XDG_CONFIG_HOME/shai/prompts` when `XDG_CONFIG_HOME` is an absolute path,
/// otherwise `~/.config/shai/prompts`. Not created.
pub fn user_prompts_dir() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .or_else(|| dirs::home_dir().map(|home| home.join(".config")))?;
    Some(config.join("shai").join("prompts"))
}

/// Validate a custom slash command name: 1..=64 ASCII letters, digits, `-`, `_`.
pub fn validate_command_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("command name is empty".to_string());
    }
    if name.len() > MAX_COMMAND_NAME_LEN {
        return Err(format!(
            "command name is longer than {MAX_COMMAND_NAME_LEN} characters"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "command name '{}' may only use ASCII letters, digits, '-' and '_'",
            sanitize_text(name, MAX_COMMAND_NAME_LEN)
        ));
    }
    Ok(())
}

/// Where `dir` really is when its parent folder resolves through a symbolic
/// link so that `dir` is not inside its grandparent (catches symlinked `.shai`).
fn linked_elsewhere(dir: &Path) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(dir).ok()?;
    let name = dir.file_name()?;
    let parent = dir.parent()?;
    let parent_name = parent.file_name()?;
    let grandparent = match parent.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let expected = std::fs::canonicalize(grandparent)
        .ok()?
        .join(parent_name)
        .join(name);
    (resolved != expected).then_some(resolved)
}

/// Read a command file, enforcing regular-file-only, in-directory symlink
/// confinement, and the 64 KiB file size cap.
fn read_command_file(path: &Path, root: Option<&Path>) -> Result<String, String> {
    let link = std::fs::symlink_metadata(path).map_err(|e| format!("cannot be read: {e}"))?;
    let mut open_path = path.to_path_buf();
    if link.file_type().is_symlink() {
        let target =
            std::fs::canonicalize(path).map_err(|e| format!("symlink cannot be resolved: {e}"))?;
        match root {
            Some(root) if target.starts_with(root) => {}
            _ => {
                return Err(format!(
                    "symlink to {}, outside the prompts folder; not read",
                    target.display()
                ));
            }
        }
        if !std::fs::metadata(&target).is_ok_and(|m| m.is_file()) {
            return Err("symlink to something that is not a regular file; not read".to_string());
        }
        // Open the resolved target, not the link, so a link swapped after the
        // confinement check cannot redirect the read. O_NOFOLLOW then rejects
        // a target path that has itself become a symlink.
        open_path = target;
    } else if !link.is_file() {
        return Err("not a regular file".to_string());
    }

    let file = open_command_file(&open_path).map_err(|e| format!("cannot be read: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot be read: {e}"))?;
    if !meta.file_type().is_file() {
        return Err("not a regular file".to_string());
    }
    if meta.len() > MAX_COMMAND_FILE_BYTES {
        return Err(format!(
            "larger than {} KiB ({} bytes); not read",
            MAX_COMMAND_FILE_BYTES / 1024,
            meta.len()
        ));
    }

    let mut content = String::new();
    file.take(MAX_COMMAND_FILE_BYTES + 1)
        .read_to_string(&mut content)
        .map_err(|e| format!("cannot be read: {e}"))?;
    if content.len() as u64 > MAX_COMMAND_FILE_BYTES {
        return Err(format!(
            "larger than {} KiB; not read",
            MAX_COMMAND_FILE_BYTES / 1024
        ));
    }
    Ok(content)
}

/// Open a command file for reading without blocking on a FIFO or other
/// special file, and without following a symlink at the opened path.
/// Callers pass either a non-symlink entry or the resolved target of a
/// verified symlink.
fn open_command_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::File::open(path)
    }
}

/// Drop leading and trailing blank lines from a command body while keeping
/// the leading indentation of the first content line.
fn trim_blank_lines(body: &str) -> String {
    let lines: Vec<&str> = body.split('\n').collect();
    let Some(start) = lines.iter().position(|l| !l.trim().is_empty()) else {
        return String::new();
    };
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(start, |i| i + 1);
    let mut out = lines[start..end].join("\n");
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    out
}

struct ParsedCommandFile {
    description: String,
    argument_hint: Option<String>,
    body: String,
    ignored_privileged_keys: Vec<String>,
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

fn parse_command_file(content: &str, stem: &str) -> Result<ParsedCommandFile, String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = content.lines();
    let has_frontmatter = lines
        .next()
        .is_some_and(|first| first.trim_end_matches('\r') == "---");

    let mut declared_name: Option<String> = None;
    let mut description = String::new();
    let mut argument_hint: Option<String> = None;
    let mut ignored_privileged_keys: Vec<String> = Vec::new();

    let body = if has_frontmatter {
        let mut raw_fm: Vec<&str> = Vec::new();
        let mut closed = false;
        for line in lines.by_ref() {
            if line.trim_end_matches('\r') == "---" {
                closed = true;
                break;
            }
            raw_fm.push(line);
        }
        if !closed {
            return Err("frontmatter block is not closed with '---'".to_string());
        }

        for line in raw_fm {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            // Skip indented continuation / list lines belonging to a prior key.
            if line.starts_with(' ') || line.starts_with('\t') {
                continue;
            }
            let Some((raw_key, raw_val)) = trimmed.split_once(':') else {
                continue;
            };
            let key = raw_key.trim().to_ascii_lowercase();
            let val = unquote(raw_val.trim());

            match key.as_str() {
                "name" => {
                    if !val.is_empty() {
                        declared_name = Some(val.to_string());
                    }
                }
                "description" => {
                    description = sanitize_text(val, MAX_DESCRIPTION_CHARS);
                }
                "argument-hint" | "argument_hint" => {
                    let clean = sanitize_text(val, MAX_HINT_CHARS);
                    if !clean.is_empty() {
                        argument_hint = Some(clean);
                    }
                }
                k if PRIVILEGED_FRONTMATTER_KEYS.contains(&k)
                    && !ignored_privileged_keys.iter().any(|existing| existing == k) =>
                {
                    ignored_privileged_keys.push(k.to_string());
                }
                _ => {}
            }
        }

        trim_blank_lines(&lines.collect::<Vec<_>>().join("\n"))
    } else {
        trim_blank_lines(content)
    };

    if let Some(declared) = declared_name {
        if !declared.eq_ignore_ascii_case(stem) {
            return Err(format!(
                "frontmatter name '{}' does not match file stem '{}'",
                sanitize_text(&declared, MAX_COMMAND_NAME_LEN),
                stem
            ));
        }
    }

    if body.trim().is_empty() {
        return Err("empty command body".to_string());
    }

    Ok(ParsedCommandFile {
        description,
        argument_hint,
        body,
        ignored_privileged_keys,
    })
}

/// Strip ANSI escape sequences (CSI, OSC, and 2-byte ESC sequences) so
/// terminal control codes from untrusted files cannot reach the UI.
pub(crate) fn strip_ansi_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    // CSI: ESC [ params intermediates final
                    chars.next();
                    while let Some(&next) = chars.peek() {
                        chars.next();
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC: ESC ] ... (BEL | ST)
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(next) if ('@'..='_').contains(&next) => {
                    // 2-byte ESC sequence
                    chars.next();
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }

    out
}

/// Sanitize a file-supplied display string: strip ANSI escapes, replace line
/// breaks/tabs with spaces, drop control and bidi/spoofing characters, fold
/// whitespace, and bound length.
pub(crate) fn sanitize_text(text: &str, max_chars: usize) -> String {
    let no_ansi = strip_ansi_sequences(text);
    let spaced: String = no_ansi
        .chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .filter(|c| !c.is_control() && !is_spoofing_char(*c))
        .collect();
    let folded = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = folded.chars().count();
    if count <= max_chars {
        return folded;
    }
    let keep = max_chars.saturating_sub(3);
    let mut cut: String = folded.chars().take(keep).collect();
    cut.push_str("...");
    cut
}

/// Sanitize a notice line for safe display to the user.
pub(crate) fn sanitize_notice(text: &str) -> String {
    sanitize_text(text, MAX_NOTICE_CHARS)
}

/// Parse raw command arguments into positional arguments (`$1`..`$9`) using
/// whitespace splitting and simple double-quote grouping.
///
/// Inside double quotes, `\"` produces `"` and `\\` produces `\`.
/// Unclosed quotes are terminated gracefully at end-of-input.
pub fn parse_command_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut in_arg = false;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            match c {
                '"' => {
                    in_quotes = false;
                }
                '\\' => match chars.peek().copied() {
                    Some('"') => {
                        chars.next();
                        current.push('"');
                    }
                    Some('\\') => {
                        chars.next();
                        current.push('\\');
                    }
                    _ => current.push('\\'),
                },
                other => current.push(other),
            }
        } else {
            match c {
                '"' => {
                    in_quotes = true;
                    in_arg = true;
                }
                ch if ch.is_whitespace() => {
                    if in_arg {
                        args.push(std::mem::take(&mut current));
                        in_arg = false;
                    }
                }
                other => {
                    in_arg = true;
                    current.push(other);
                }
            }
        }
    }

    if in_arg {
        args.push(current);
    }

    args
}

/// Expand a custom command body in a single pass with no re-expansion of
/// substituted values and no shell execution.
///
/// Supported placeholders:
/// - `$$` -> literal `$`
/// - `$ARGUMENTS` (when not followed by ASCII alphanumeric or `_`) -> trimmed raw args
/// - `$1`..`$9` (when not followed by an ASCII digit) -> 1-indexed positional arg or `""`
///
/// If `raw_args` is non-empty (after trimming) and no `$ARGUMENTS` or `$1`..`$9`
/// placeholder occurred in `body`, appends `\n\nARGUMENTS: <trimmed_raw_args>`.
pub fn expand_command_body(body: &str, raw_args: &str) -> String {
    let trimmed_args = raw_args.trim();
    let positional = parse_command_args(trimmed_args);

    let mut out = String::with_capacity(body.len() + trimmed_args.len());
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut had_placeholder = false;

    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &body[i + 1..];
            if rest.starts_with('$') {
                out.push('$');
                i += 2;
                continue;
            }
            if let Some(after_kw) = rest.strip_prefix("ARGUMENTS") {
                let boundary_ok = after_kw
                    .bytes()
                    .next()
                    .is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_'));
                if boundary_ok {
                    out.push_str(trimmed_args);
                    had_placeholder = true;
                    i += 1 + "ARGUMENTS".len();
                    continue;
                }
            }
            if let Some(&digit) = rest.as_bytes().first() {
                if (b'1'..=b'9').contains(&digit) {
                    let after_digit = rest.as_bytes().get(1).copied();
                    if after_digit.is_none_or(|b| !b.is_ascii_digit()) {
                        let idx = (digit - b'1') as usize;
                        if let Some(val) = positional.get(idx) {
                            out.push_str(val);
                        }
                        had_placeholder = true;
                        i += 2;
                        continue;
                    }
                }
            }
            out.push('$');
            i += 1;
        } else {
            let ch = body[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    if !trimmed_args.is_empty() && !had_placeholder {
        out.push_str("\n\nARGUMENTS: ");
        out.push_str(trimmed_args);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn write_file(dir: &Path, name: &str, content: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), content).unwrap();
    }

    #[test]
    fn precedence_builtins_user_project() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");
        let project = tmp.path().join("project");

        write_file(&user, "review.md", "User review body");
        write_file(&project, "review.md", "Project review body");
        write_file(&project, "deploy.md", "Project deploy body");
        write_file(&user, "exit.md", "Shadow builtin exit");
        write_file(&project, "effort.md", "Shadow reserved effort");
        write_file(&user, "model.md", "Shadow reserved model");

        let catalog = SlashCommandCatalog::discover_in(
            Some(&user),
            Some(&project),
            &["/exit", "/theme", "/agent"],
        );

        let names: Vec<&str> = catalog.commands().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["deploy", "review"]);

        let review = catalog.get("review").unwrap();
        assert_eq!(review.source, CommandSource::User);
        assert_eq!(review.body, "User review body");

        let deploy = catalog.get("/DEPLOY").unwrap();
        assert_eq!(deploy.source, CommandSource::Project);
        assert_eq!(deploy.body, "Project deploy body");

        assert!(catalog.get("exit").is_none());
        assert!(catalog.get("effort").is_none());
        assert!(catalog.get("model").is_none());

        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("/exit") && n.contains("built-in")));
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("/effort") && n.contains("built-in")));
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("/model") && n.contains("built-in")));
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("project /review skipped")));
    }

    #[test]
    fn file_size_cap_enforced() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");

        let exact = "a".repeat(MAX_COMMAND_FILE_BYTES as usize);
        let too_big = "a".repeat(MAX_COMMAND_FILE_BYTES as usize + 1);
        write_file(&user, "ok.md", &exact);
        write_file(&user, "huge.md", &too_big);

        let catalog = SlashCommandCatalog::discover_in(Some(&user), None, &[]);
        assert!(catalog.get("ok").is_some());
        assert!(catalog.get("huge").is_none());
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("/huge") && n.contains("64 KiB")));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_escaping_symlink_and_symlinked_project_dirs() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let outside = tmp.path().join("outside.md");
        std::fs::write(&outside, "secret body").unwrap();

        // 1. Escaping symlink inside user prompts dir is rejected, while
        //    an in-directory symlink to a regular file is allowed.
        let user = tmp.path().join("user");
        write_file(&user, "real.md", "real body");
        symlink(&outside, user.join("escape.md")).unwrap();
        symlink(user.join("real.md"), user.join("alias.md")).unwrap();

        let catalog = SlashCommandCatalog::discover_in(Some(&user), None, &[]);
        assert!(catalog.get("real").is_some());
        assert!(catalog.get("alias").is_some());
        assert!(catalog.get("escape").is_none());
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("/escape") && n.contains("outside")));

        // 2. Project prompts dir that is itself a symlink is rejected.
        let evil_target = tmp.path().join("evil_prompts");
        write_file(&evil_target, "pwn.md", "evil body");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".shai")).unwrap();
        let linked_prompts = repo.join(".shai").join("prompts");
        symlink(&evil_target, &linked_prompts).unwrap();

        let catalog = SlashCommandCatalog::discover_in(None, Some(&linked_prompts), &[]);
        assert!(catalog.commands().is_empty());
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("symbolic link")));

        // 3. Project .shai ancestor that is a symlink is rejected.
        let evil_shai = tmp.path().join("evil_shai");
        write_file(&evil_shai.join("prompts"), "pwn2.md", "evil body 2");
        let repo2 = tmp.path().join("repo2");
        std::fs::create_dir_all(&repo2).unwrap();
        symlink(&evil_shai, repo2.join(".shai")).unwrap();
        let via_linked_shai = repo2.join(".shai").join("prompts");

        let catalog = SlashCommandCatalog::discover_in(None, Some(&via_linked_shai), &[]);
        assert!(catalog.commands().is_empty());
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("symbolic link")));
    }

    #[test]
    fn frontmatter_validation_and_privileged_keys() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path().join("project");

        // Mismatched name -> skipped
        write_file(
            &project,
            "check.md",
            "---\nname: other\ndescription: bad\n---\nBody text\n",
        );

        // Matching name (case-insensitive) + privileged keys -> loaded, keys ignored with notice
        write_file(
            &project,
            "review.md",
            "---\nname: REVIEW\ndescription: Review changes\nargument-hint: <file>\nmodel: gpt-5\nprovider: openai\ntools:\n  - bash\npermissions: allow\n---\nReview $1\n",
        );

        // Invalid filename stem -> skipped
        write_file(&project, "bad name!.md", "Body");

        // Empty body -> skipped
        write_file(
            &project,
            "empty.md",
            "---\ndescription: nothing\n---\n   \n",
        );

        // Unclosed frontmatter -> skipped
        write_file(&project, "broken.md", "---\ndescription: unclosed\nBody");

        let catalog = SlashCommandCatalog::discover_in(None, Some(&project), &[]);
        assert_eq!(catalog.commands().len(), 1);
        let cmd = catalog.get("review").unwrap();
        assert_eq!(cmd.name, "review");
        assert_eq!(cmd.description, "Review changes");
        assert_eq!(cmd.argument_hint.as_deref(), Some("<file>"));
        assert_eq!(cmd.body, "Review $1");

        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("does not match file stem")));
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("privileged frontmatter key 'model'")));
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("privileged frontmatter key 'provider'")));
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("privileged frontmatter key 'tools'")));
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("privileged frontmatter key 'permissions'")));
        assert!(catalog.notices().iter().any(|n| n.contains("bad name!")));
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("/empty") && n.contains("empty command body")));
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("/broken") && n.contains("not closed")));
    }

    #[test]
    fn sanitizes_ansi_control_and_bidi_chars() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path().join("project");

        write_file(
            &project,
            "clean.md",
            "---\ndescription: \"\x1b[31mRed\x1b[0m \u{202E}spoof\x07 text\"\nargument-hint: \"\x1b]0;title\x07<arg>\u{200B}\"\n---\nHello\n",
        );

        let catalog = SlashCommandCatalog::discover_in(None, Some(&project), &[]);
        let cmd = catalog.get("clean").unwrap();
        assert_eq!(cmd.description, "Red spoof text");
        assert_eq!(cmd.argument_hint.as_deref(), Some("<arg>"));
        assert!(!cmd.description.contains('\x1b'));
        assert!(!cmd.description.contains('\u{202E}'));
    }

    #[test]
    fn duplicate_stems_in_one_dir_first_sorted_wins() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");

        // On case-sensitive filesystems (Linux), both files coexist.
        // 'Review.md' sorts before 'review.md' in ASCII byte order.
        write_file(&user, "Review.md", "Upper body");
        write_file(&user, "review.md", "Lower body");

        let entries: Vec<_> = std::fs::read_dir(&user).unwrap().collect();
        if entries.len() == 2 {
            let catalog = SlashCommandCatalog::discover_in(Some(&user), None, &[]);
            assert_eq!(catalog.commands().len(), 1);
            assert_eq!(catalog.commands()[0].name, "Review");
            assert_eq!(catalog.commands()[0].body, "Upper body");
            assert!(catalog
                .notices()
                .iter()
                .any(|n| n.contains("duplicate command name")));
        }
    }

    #[test]
    fn xdg_config_home_honoured() {
        let _guard = crate::config::test_env::XDG_CONFIG_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", "/var/tmp/shai-xdg-test-127");
        let dir = user_prompts_dir().unwrap();
        match &prev {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        assert_eq!(
            dir,
            PathBuf::from("/var/tmp/shai-xdg-test-127/shai/prompts")
        );
    }

    #[test]
    fn relative_xdg_config_home_is_ignored() {
        // Lock order: XDG_CONFIG_HOME_LOCK before HOME_LOCK.
        let _xdg = crate::config::test_env::XDG_CONFIG_HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _home = crate::config::test_env::HOME_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("XDG_CONFIG_HOME", "relative-config");
        std::env::set_var("HOME", "/var/tmp/shai-home-test-127");
        let dir = user_prompts_dir().unwrap();
        match prev_xdg {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert_eq!(
            dir,
            PathBuf::from("/var/tmp/shai-home-test-127/.config/shai/prompts")
        );
    }

    #[test]
    fn directory_entry_cap_truncates_with_notice() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");
        std::fs::create_dir_all(&user).unwrap();
        for i in 0..(MAX_DIR_ENTRIES + 8) {
            std::fs::write(user.join(format!("cmd{i:04}.md")), format!("Body {i}")).unwrap();
        }
        let catalog = SlashCommandCatalog::discover_in(Some(&user), None, &[]);
        assert_eq!(catalog.commands().len(), MAX_DIR_ENTRIES);
        assert!(
            catalog
                .notices()
                .iter()
                .any(|n| n.contains("more than 256 entries")),
            "{:?}",
            catalog.notices()
        );
    }

    #[test]
    fn body_keeps_leading_indentation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");
        write_file(
            &user,
            "code.md",
            "---\ndescription: code\n---\n\n    fn main() {}\n  - item\n\n",
        );
        write_file(&user, "plain.md", "\n    indented first line\n");
        write_file(&user, "blank.md", "---\ndescription: blank\n---\n  \n\t\n");
        let catalog = SlashCommandCatalog::discover_in(Some(&user), None, &[]);
        assert_eq!(
            catalog.get("code").unwrap().body,
            "    fn main() {}\n  - item"
        );
        assert_eq!(
            catalog.get("plain").unwrap().body,
            "    indented first line"
        );
        assert!(catalog.get("blank").is_none());
    }

    #[test]
    fn directory_scan_stops_at_scan_ceiling() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");
        std::fs::create_dir_all(&user).unwrap();
        for i in 0..(MAX_SCANNED_DIR_ENTRIES + 8) {
            std::fs::write(user.join(format!("c{i:05}.md")), "Body").unwrap();
        }
        let catalog = SlashCommandCatalog::discover_in(Some(&user), None, &[]);
        assert_eq!(catalog.commands().len(), MAX_DIR_ENTRIES);
        assert!(
            catalog
                .notices()
                .iter()
                .any(|n| n.contains("more than 4096 entries")),
            "{:?}",
            catalog.notices()
        );
    }

    #[test]
    fn trim_blank_lines_is_linear_and_keeps_indentation() {
        assert_eq!(
            trim_blank_lines("\n\n    code\n  - x\n\n"),
            "    code\n  - x"
        );
        assert_eq!(trim_blank_lines(" \n\t\n"), "");
        assert_eq!(trim_blank_lines(""), "");
        let many = "\n".repeat(MAX_COMMAND_FILE_BYTES as usize);
        assert_eq!(trim_blank_lines(&many), "");
    }

    #[test]
    fn directory_entry_cap_keeps_smallest_names() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");
        std::fs::create_dir_all(&user).unwrap();
        // Create in reverse name order so creation order differs from name order.
        for i in (0..(MAX_DIR_ENTRIES + 8)).rev() {
            std::fs::write(user.join(format!("cmd{i:04}.md")), format!("Body {i}")).unwrap();
        }
        let catalog = SlashCommandCatalog::discover_in(Some(&user), None, &[]);
        assert_eq!(catalog.commands().len(), MAX_DIR_ENTRIES);
        let mut expected: Vec<String> = std::fs::read_dir(&user)
            .unwrap()
            .map(|e| {
                e.unwrap()
                    .path()
                    .file_stem()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        expected.sort_by(|a, b| std::ffi::OsStr::new(a).cmp(std::ffi::OsStr::new(b)));
        expected.truncate(MAX_DIR_ENTRIES);
        let mut got: Vec<String> = catalog.commands().iter().map(|c| c.name.clone()).collect();
        got.sort_by(|a, b| std::ffi::OsStr::new(a).cmp(std::ffi::OsStr::new(b)));
        assert_eq!(got, expected);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_command_file_is_rejected_without_blocking() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");
        std::fs::create_dir_all(&user).unwrap();
        let fifo = user.join("pipe.md");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let catalog = SlashCommandCatalog::discover_in(Some(&user), None, &[]);
        assert!(catalog.get("pipe").is_none());
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("not a regular file")));
    }

    #[test]
    fn parse_args_whitespace_and_quotes() {
        assert_eq!(parse_command_args(""), Vec::<String>::new());
        assert_eq!(parse_command_args("  a   b  "), vec!["a", "b"]);
        assert_eq!(
            parse_command_args(r#"one "two words" "escaped \"quote\"" four"#),
            vec!["one", "two words", "escaped \"quote\"", "four"]
        );
        assert_eq!(parse_command_args(r#""" second"#), vec!["", "second"]);
        // Unclosed quote handled gracefully without panic
        assert_eq!(
            parse_command_args(r#"a "unclosed rest"#),
            vec!["a", "unclosed rest"]
        );
    }

    #[test]
    fn expand_body_placeholders_and_boundaries() {
        // $ARGUMENTS
        assert_eq!(
            expand_command_body("Review: $ARGUMENTS", "  src/main.rs --strict  "),
            "Review: src/main.rs --strict"
        );

        // Positional $1..$9 + missing positional -> empty string
        assert_eq!(
            expand_command_body(
                "File=$1 Focus=$2 Extra=$3",
                r#"src/lib.rs "error handling""#
            ),
            "File=src/lib.rs Focus=error handling Extra="
        );

        // $$ literal dollar; does not suppress fallback
        assert_eq!(
            expand_command_body("Cost is $$5", "item"),
            "Cost is $5\n\nARGUMENTS: item"
        );

        // No re-expansion of substituted values
        assert_eq!(
            expand_command_body("A=$1 B=$2 C=$ARGUMENTS", "$2 $$ $1"),
            "A=$2 B=$$ C=$2 $$ $1"
        );

        // Fallback when no placeholder present and args non-empty
        assert_eq!(
            expand_command_body("Summarize this", "line 1\nline 2"),
            "Summarize this\n\nARGUMENTS: line 1\nline 2"
        );

        // Empty args -> no fallback appended
        assert_eq!(
            expand_command_body("Summarize this", "   "),
            "Summarize this"
        );

        // Boundary safety: $10 and $ARGUMENTS_EXTRA stay literal
        assert_eq!(
            expand_command_body("Keep $10 and $ARGUMENTS_EXTRA", "foo bar"),
            "Keep $10 and $ARGUMENTS_EXTRA\n\nARGUMENTS: foo bar"
        );

        // Shell-like ! prefix is never executed, stays literal text
        assert_eq!(expand_command_body("!rm -rf / $1", "arg"), "!rm -rf / arg");
    }

    #[cfg(unix)]
    #[test]
    fn directory_notices_do_not_match_path_segments() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::TempDir::new().unwrap();
        // Build .../home/u/.config/shai/prompts as a symlinked project folder so
        // the directory-level notice text contains /home, /shai and /prompts.
        let target = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&target).unwrap();
        let prompts = tmp
            .path()
            .join("home")
            .join("u")
            .join(".config")
            .join("shai")
            .join("prompts");
        std::fs::create_dir_all(prompts.parent().unwrap()).unwrap();
        symlink(&target, &prompts).unwrap();

        let catalog = SlashCommandCatalog::discover_in(None, Some(&prompts), &[]);
        assert!(!catalog.notices().is_empty());
        assert!(catalog
            .notices()
            .iter()
            .any(|n| n.contains("/shai/prompts")));
        for name in ["prompts", "shai", "home", "/prompts"] {
            assert!(
                catalog.notices_for(name).is_empty(),
                "{name}: {:?}",
                catalog.notices_for(name)
            );
        }
    }

    #[test]
    fn command_notices_match_only_their_command() {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("user");
        let project = tmp.path().join("project");
        write_file(&user, "review.md", "User review");
        write_file(&project, "review.md", "Project review");
        write_file(&user, "exit.md", "Shadow exit");
        write_file(&project, "lint.md", "---\nmodel: gpt-5\n---\nLint $1\n");

        let catalog = SlashCommandCatalog::discover_in(Some(&user), Some(&project), &["/exit"]);
        let review = catalog.notices_for("review");
        assert_eq!(review.len(), 1, "{review:?}");
        assert!(review[0].contains("project /review skipped"));
        assert!(catalog.notices_for("/REVIEW").len() == 1);
        let exit = catalog.notices_for("exit");
        assert_eq!(exit.len(), 1, "{exit:?}");
        assert!(exit[0].contains("cannot shadow built-in"));
        let lint = catalog.notices_for("lint");
        assert_eq!(lint.len(), 1, "{lint:?}");
        assert!(lint[0].contains("privileged frontmatter key 'model'"));
        for name in ["deploy", "revie", "reviewx", "commands"] {
            assert!(catalog.notices_for(name).is_empty(), "{name}");
        }
    }
}
