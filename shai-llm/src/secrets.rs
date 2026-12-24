// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Secrets kept out of what is sent to a model provider.
//!
//! Ported from oh-my-pi's secret obfuscation (`packages/coding-agent/src/secrets`).
//! Before a chat request leaves the process, every message in it (system,
//! user, assistant text and tool-call arguments, tool results) goes through a
//! [`SecretScrubber`], which replaces each secret with a placeholder such as
//! `__SHAI_SECRET_1__`. When the answer comes back, placeholders the model
//! repeats in the arguments of a tool call are put back to the real value, so
//! a tool the model asks to run still gets the value it needs. That is done
//! for answers of `LlmClient::chat`; the tool calls of a streamed answer
//! (`chat_stream`) are passed on as they come, with no value put back. The text of an
//! answer is left as it is: a placeholder in it is never expanded. The
//! conversation kept in memory therefore holds the real values in what was
//! sent and the tool calls, and only the copy that is sent is scrubbed.
//!
//! What counts as a secret:
//!
//! * **Known values.** The value of every environment variable whose name
//!   says it holds a credential (see [`is_secret_env_name`]; for a name that
//!   only suggests one, such as `SERVICE_KEY`, a value that is a plain word, a
//!   boolean, a number or a URL without credentials is left alone), the password of
//!   a `scheme://user:password@host` value in any variable, and the values
//!   handed to [`SecretScrubber::remember`] (provider API keys from the
//!   config, for example). A value shorter than [`MIN_SECRET_LEN`] is not
//!   treated as known: it cannot be told apart from ordinary text. A known
//!   value that is a plain word is replaced only where it stands alone, not
//!   inside a longer word.
//! * **Shapes.** Text that is a credential by its form: vendor-prefixed API
//!   keys and tokens (OpenAI, Anthropic, GitHub, GitLab, AWS, Google, Slack,
//!   npm, Stripe, Hugging Face, SendGrid), JSON Web Tokens, `Bearer` values
//!   and PEM private key blocks. There is no generic entropy rule, so that
//!   ordinary identifiers stay readable.
//!
//! Placeholders belong to one scrubber, and every [`crate::LlmClient`] has its
//! own (so, in a server, every session has its own): a placeholder stands for
//! the same secret for the life of that scrubber, so the model sees a stable
//! name across turns, and one that a scrubber never handed out is never
//! expanded. A placeholder carries no information about the secret: it is a
//! counter, not a hash. What the scrubbers share process-wide is only the list
//! of values to treat as secrets and the on/off setting (see [`remember`] and
//! [`set_enabled`]), never a placeholder.
//! In a server that holds several sessions, one session's configuration
//! therefore applies to all of them. Remembered values are only ever added.
//! The on/off setting is whatever the configuration applied last says, so a
//! session whose configuration turns scrubbing off turns it off for every
//! session, until another configuration is applied.
//!
//! What is put back is limited to the arguments of the tool calls in the
//! answer to a request, and to the placeholders that went into that request.
//!
//! Scrubbing is on by default. It is turned off with
//! [`SecretScrubber::set_enabled`], or by setting `SHAI_SECRET_SCRUB` to `0`,
//! `false`, `off` or `no`. The variable is read when a scrubber is created
//! (with its client), not again afterwards.
//!
//! The log (at debug level) says how many values were replaced in a request
//! and which variables or kinds of value they came from, never the values.

use openai_dive::v1::resources::chat::{
    ChatCompletionParameters, ChatCompletionResponse, ChatMessage, ChatMessageContent,
    ChatMessageContentPart,
};
use regex::{Regex, RegexBuilder};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

/// What the scrubbers of a process have in common: values the configuration
/// says are secrets, and whether scrubbing is on. It holds no placeholder.
struct Shared {
    enabled: AtomicBool,
    remembered: Mutex<Vec<String>>,
}

static SHARED: Shared = Shared {
    enabled: AtomicBool::new(true),
    remembered: Mutex::new(Vec::new()),
};

/// Treat `value` as a secret from now on in every scrubber of the process
/// that reads the process environment (the ones of [`crate::LlmClient`]s).
pub fn remember(value: &str) {
    let value = value.trim();
    if !can_be_remembered(value) {
        return;
    }
    let mut remembered = SHARED
        .remembered
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !remembered.iter().any(|known| known == value) {
        remembered.push(value.to_string());
    }
}

/// Turn scrubbing on or off in every scrubber of the process that reads the
/// process environment. [`DISABLE_ENV`] still turns it off.
pub fn set_enabled(enabled: bool) {
    SHARED.enabled.store(enabled, Ordering::Relaxed);
}

/// Whether the process-wide setting has scrubbing on (what [`set_enabled`]
/// last stored). [`DISABLE_ENV`] is not taken into account here.
pub fn enabled() -> bool {
    SHARED.enabled.load(Ordering::Relaxed)
}

/// Environment variable that turns scrubbing off for the whole process.
pub const DISABLE_ENV: &str = "SHAI_SECRET_SCRUB";

/// Shortest value treated as a known secret.
pub const MIN_SECRET_LEN: usize = 8;

/// Start of every placeholder.
const PLACEHOLDER_PREFIX: &str = "__SHAI_SECRET_";

static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"__SHAI_SECRET_[0-9]+__").expect("valid placeholder regex"));

/// Words that, at the end of a part of a variable name, say the value is a
/// credential: `GITHUB_TOKEN`, `DB_PASSWORD`, `APP_SECRET`, `OPENAIAPIKEY`.
const STRONG_NAME_WORDS: &[&str] = &[
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "OAUTH",
    "APIKEY",
    "ACCESSKEY",
    "SECRETKEY",
    "PRIVATEKEY",
    "SIGNINGKEY",
    "MASTERKEY",
    "ENCRYPTIONKEY",
];

/// Words that say so only when they are a whole part of the name:
/// `SERVICE_KEY`, `NPM_AUTH`, `GITHUB_PAT`. Their value has to look like a
/// credential too (see [`is_plain_value`]). `HOTKEY`, `COMPAT` and `BYPASS`
/// are not among the names.
const WEAK_NAME_WORDS: &[&str] = &[
    "KEY",
    "PASS",
    "PAT",
    "AUTH",
    "PRIVATE",
    "CREDENTIAL",
    "CREDENTIALS",
];

/// Words that make `KEY`, after them, a credential: `API_KEY`.
const KEY_QUALIFIERS: &[&str] = &[
    "API",
    "ACCESS",
    "SECRET",
    "PRIVATE",
    "SIGNING",
    "MASTER",
    "ENCRYPTION",
    "AUTH",
    "SSH",
    "GPG",
];

/// Names that match the words above but hold no secret.
const PLAIN_NAMES: &[&str] = &["SSH_AUTH_SOCK", "GPG_AGENT_INFO", "PWD", "OLDPWD"];

/// How surely a variable name says it holds a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameKind {
    Strong,
    Weak,
}

fn secret_name_kind(name: &str) -> Option<NameKind> {
    let upper = name.to_ascii_uppercase();
    if PLAIN_NAMES.contains(&upper.as_str()) {
        return None;
    }
    let parts: Vec<&str> = upper
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    let mut kind = None;
    for (at, part) in parts.iter().enumerate() {
        if STRONG_NAME_WORDS.iter().any(|word| part.ends_with(word)) {
            return Some(NameKind::Strong);
        }
        if *part == "KEY" && at > 0 && KEY_QUALIFIERS.contains(&parts[at - 1]) {
            return Some(NameKind::Strong);
        }
        if WEAK_NAME_WORDS.contains(part) {
            kind = Some(NameKind::Weak);
        }
    }
    kind
}

/// True if a variable with this name is taken to hold a credential.
pub fn is_secret_env_name(name: &str) -> bool {
    secret_name_kind(name).is_some()
}

/// True if `value`, held by the variable `name`, is a secret by the rule
/// used for the environment: the name says it holds a credential and the
/// value can stand as one, unless the name only suggests it and the value
/// is a plain word. The password of a URL value is not covered here: see
/// [`url_password_forms`].
pub fn env_value_is_secret(name: &str, value: &str) -> bool {
    let value = value.trim();
    match secret_name_kind(name) {
        Some(kind) => can_be_known(value) && !(kind == NameKind::Weak && is_plain_value(value)),
        None => false,
    }
}

/// The password of a `scheme://user:password@host` value, if it has one.
fn url_password(value: &str) -> Option<&str> {
    static URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[A-Za-z][A-Za-z0-9+.\-]*://[^/:@?#\s]*:([^/?#\s]+)@")
            .expect("valid url password regex")
    });
    URL.captures(value)
        .and_then(|found| found.get(1))
        .map(|m| m.as_str())
}

/// The password of a `scheme://user:password@host` value, as written and,
/// when that differs, percent-decoded: the forms a known value takes. Empty
/// when `value` holds no such password, or when a form is too short or
/// otherwise cannot stand as a known secret.
pub fn url_password_forms(value: &str) -> Vec<String> {
    let Some(password) = url_password(value.trim()) else {
        return Vec::new();
    };
    let mut forms = vec![password.to_string()];
    let decoded = percent_decoded(password);
    if decoded != password {
        forms.push(decoded);
    }
    forms.retain(|form| can_be_remembered(form));
    forms
}

/// True if an address has to be hidden whole and not only by its password:
/// it has any userinfo (`user:password@host` or `https://TOKEN@host`), a
/// query (`?api_key=...`), a fragment, or a path segment that looks like a
/// token (`/v1/Zk3.../chat`). A plain `scheme://host[:port]/path` carries none
/// of these and stays readable.
pub fn address_is_hidden_whole(value: &str) -> bool {
    let value = value.trim();
    if value.contains('?') || value.contains('#') {
        return true;
    }
    let rest = value.split_once("://").map_or(value, |(_, rest)| rest);
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    authority.contains('@') || path.split('/').any(is_token_like_segment)
}

/// Have every scrubber of the process know `address`: the address whole
/// when it has to be hidden whole, and, in that case, the parts of it that
/// are secrets on their own as well, so that they are found where they are
/// written apart from the address. The password of its userinfo is not
/// covered here: see [`url_password_forms`].
pub fn remember_address(address: &str) {
    for part in address_secret_forms(address) {
        remember(&part);
    }
}

/// The same, for one scrubber.
pub fn remember_address_in(scrubber: &SecretScrubber, address: &str) {
    for part in address_secret_forms(address) {
        scrubber.remember(&part);
    }
}

/// The address whole, when it has to be hidden whole, and then the user
/// name of its userinfo and each value of its query that looks like a
/// secret, each as written and, when that differs, percent-decoded. Empty
/// when the address need not be hidden whole. A form shorter than
/// [`MIN_SECRET_LEN`] is left out, so that a short query value such as
/// `v=1` or a short user name is not replaced wherever it appears.
pub fn address_secret_forms(address: &str) -> Vec<String> {
    let address = address.trim();
    if !address_is_hidden_whole(address) {
        return Vec::new();
    }
    let mut forms = vec![address.to_string()];
    let before_fragment = address.split('#').next().unwrap_or(address);
    let (before_query, query) = before_fragment
        .split_once('?')
        .map_or((before_fragment, None), |(a, q)| (a, Some(q)));
    let rest = before_query
        .split_once("://")
        .map_or(before_query, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    if let Some((userinfo, _)) = authority.rsplit_once('@') {
        let user = userinfo.split_once(':').map_or(userinfo, |(user, _)| user);
        forms.push(user.to_string());
        forms.push(percent_decoded(user));
    }
    for pair in query.into_iter().flat_map(|query| query.split('&')) {
        let (name, written) = pair.split_once('=').unwrap_or(("", pair));
        let decoded = percent_decoded(&written.replace('+', " "));
        // The name is read as the server reads it: a name written with
        // percent escapes is the name it decodes to.
        if query_name_is_secret(&percent_decoded(name)) || !is_plain_query_value(&decoded) {
            forms.push(written.to_string());
            forms.push(decoded);
        }
    }
    forms.retain(|form| can_be_remembered(form));
    forms.dedup();
    forms
}

/// True if the name of a query parameter says its value is a credential.
fn query_name_is_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase().replace('-', "_");
    [
        "key",
        "token",
        "secret",
        "password",
        "passwd",
        "pass",
        "auth",
        "sig",
        "signature",
        "credential",
    ]
    .iter()
    .any(|word| name.split('_').any(|part| part == *word) || name.ends_with(word))
}

/// True if a query value is an option of the endpoint and not a credential:
/// a lower-case word of up to 24 characters (letters, `-` or `_`), a run of
/// digits with `.`, `-`, `:` or `_` (a number, a date such as `2024-02-15`, a
/// version such as `1.2.3`), or `true` or `false`. A value such as
/// `2024-02-15-preview` or `gpt-4o-mini` is not plain.
fn is_plain_query_value(value: &str) -> bool {
    let word = value.len() <= 24
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == '-' || c == '_');
    let number = value
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | ':' | '_'));
    word || number || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false")
}

/// True if a path segment looks like a token and not a word: at least
/// [`TOKEN_SEGMENT_LEN`] characters, all of a kind a token is written with,
/// that mix at least two of lower case, upper case and digits.
fn is_token_like_segment(segment: &str) -> bool {
    segment.len() >= TOKEN_SEGMENT_LEN
        && segment.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '~' | '%' | '+' | '=')
        })
        && [
            segment.chars().any(|c| c.is_ascii_lowercase()),
            segment.chars().any(|c| c.is_ascii_uppercase()),
            segment.chars().any(|c| c.is_ascii_digit()),
        ]
        .iter()
        .filter(|kind| **kind)
        .count()
            >= 2
}

/// Shortest path segment taken for a token.
const TOKEN_SEGMENT_LEN: usize = 16;

/// `%XX` sequences decoded; the text as it is when that does not make UTF-8.
fn percent_decoded(text: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        (byte as char).to_digit(16).map(|digit| digit as u8)
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// True if a variable's `value` can stand as a known secret: one that can
/// be remembered, and not a path (a variable such as
/// `GOOGLE_APPLICATION_CREDENTIALS` names a file, and hiding the path would
/// only hide where the file is).
fn can_be_known(value: &str) -> bool {
    can_be_remembered(value) && !value.starts_with('/') && !value.starts_with("~/")
}

/// True if `value`, given as a secret, can be remembered: long enough, and
/// not a placeholder or a part of one. A value given as a secret (a key, a
/// password, a query credential) is one whatever it starts with.
fn can_be_remembered(value: &str) -> bool {
    value.len() >= MIN_SECRET_LEN
        && !value.contains(PLACEHOLDER_PREFIX)
        && !PLACEHOLDER_PREFIX.contains(value)
}

/// A credential recognized by its form.
struct Shape {
    /// What it is, for the log.
    name: &'static str,
    regex: Regex,
    /// Capture group holding the secret (0 for the whole match).
    group: usize,
    /// The secret has to mix kinds of characters, so that a run of one
    /// letter after a prefix (`sk-aaaa...`) is not taken for a key.
    mixed: bool,
    /// Letters, digits, `_` or `-` may not stand right before or after it.
    bounded: bool,
}

static SHAPES: LazyLock<Vec<Shape>> = LazyLock::new(|| {
    let shape =
        |name: &'static str, pattern: &str, group: usize, mixed: bool, bounded: bool| Shape {
            name,
            regex: Regex::new(pattern).expect("valid secret shape"),
            group,
            mixed,
            bounded,
        };
    vec![
        // GitHub, GitLab, OpenAI and Anthropic keys.
        // Case is folded for ASCII only.
        shape(
            "GitHub, GitLab, OpenAI or Anthropic key",
            r"(?i-u:gh[opusr]_[a-z0-9_]{36,}|github_pat_[a-z0-9_]{36,}|glpat-[a-z0-9_-]{20,}|sk-proj-[a-z0-9_-]{36,}|sk-ant-[a-z0-9_-]{36,}|sk-[a-z0-9_-]{48,})",
            0,
            true,
            true,
        ),
        // AWS access key ids.
        shape(
            "AWS access key id",
            r"(?:AKIA|ASIA)[A-Z0-9]{16}",
            0,
            false,
            true,
        ),
        // Google API keys.
        shape("Google API key", r"AIza[A-Za-z0-9_-]{30,}", 0, false, true),
        // Slack tokens.
        shape(
            "Slack token",
            r"xox[abprs]-[A-Za-z0-9-]{10,}",
            0,
            false,
            true,
        ),
        // npm tokens.
        shape("npm token", r"npm_[A-Za-z0-9]{30,}", 0, false, true),
        // Stripe keys and webhook secrets.
        shape(
            "Stripe key",
            r"(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{20,}",
            0,
            false,
            true,
        ),
        shape(
            "Stripe webhook secret",
            r"whsec_[A-Za-z0-9]{20,}",
            0,
            false,
            true,
        ),
        // Hugging Face tokens.
        shape("Hugging Face token", r"hf_[A-Za-z0-9]{30,}", 0, false, true),
        // SendGrid keys.
        shape(
            "SendGrid key",
            r"SG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}",
            0,
            false,
            true,
        ),
        // JSON Web Tokens.
        shape(
            "JSON Web Token",
            r"eyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
            0,
            false,
            true,
        ),
        // The value of a bearer authorization.
        shape(
            "Bearer value",
            r"\b(?i-u:Bearer) ([A-Za-z0-9._~+/=-]{20,})",
            1,
            false,
            true,
        ),
        // PEM private key blocks.
        shape(
            "PEM private key",
            r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
            0,
            false,
            false,
        ),
    ]
});

static PEM_BEGIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----").expect("valid PEM begin regex")
});

static PEM_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z][A-Za-z0-9-]*:[^\r\n\\]*").expect("valid PEM header regex")
});

/// True if `line` starts with base64 and, if anything follows it on the
/// line, that is the end of a JSON string or of the text around it, not
/// more words.
fn is_base64_line(line: &str) -> bool {
    let line = line.trim_matches([' ', '\t']);
    let run = line.chars().take_while(|c| is_base64(*c)).count();
    if run == 0 {
        return false;
    }
    line[run..]
        .chars()
        .next()
        .is_none_or(|c| matches!(c, '"' | '\\' | ',' | '}' | ']'))
}

fn is_base64(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')
}

/// The length of the line break at `at`, if there is one: a real line break,
/// or the two characters `\` and `n` (or `\` and `r`) that stand for one
/// inside a JSON string, as in tool-call arguments.
fn line_break_len(text: &str, at: usize) -> Option<usize> {
    let rest = text.get(at..)?;
    if rest.starts_with("\r\n") {
        Some(2)
    } else if rest.starts_with('\n') || rest.starts_with('\r') {
        Some(1)
    } else if rest.starts_with("\\r\\n") {
        Some(4)
    } else if rest.starts_with("\\n") || rest.starts_with("\\r") {
        Some(2)
    } else {
        None
    }
}

/// How far ahead a private key's opening marker is looked at. What decides
/// whether a key follows it is at its start, so a fixed window keeps the
/// work the same for every marker, however long the line is.
const PEM_LOOKAHEAD: usize = 1024;

/// The start of the text from `at`, at most [`PEM_LOOKAHEAD`] bytes, cut at
/// a character boundary.
fn window(text: &str, at: usize) -> &str {
    let rest = &text[at..];
    let mut end = rest.len().min(PEM_LOOKAHEAD);
    while !rest.is_char_boundary(end) {
        end -= 1;
    }
    &rest[..end]
}

/// The text of the line that starts at `at`, up to the next line break, and
/// no further than [`PEM_LOOKAHEAD`] bytes.
fn line_at(text: &str, at: usize) -> &str {
    let rest = window(text, at);
    let mut end = rest.len();
    for (i, _) in rest.char_indices() {
        if rest[i..].starts_with('\n')
            || rest[i..].starts_with('\r')
            || rest[i..].starts_with("\\n")
            || rest[i..].starts_with("\\r")
        {
            end = i;
            break;
        }
    }
    &rest[..end]
}

/// True if the line of `text` that starts at `start` and whose break (if any)
/// is at `end` can be the first line of a key body. A base64 line of 16 or
/// more characters, or one that ends in `=`, is. A shorter one is a word
/// unless what comes next says otherwise: another base64 line or the closing
/// marker; or, at the end of the text (where a key may be cut short), 8 or
/// more characters, a digit, `+` or `/` in it, or the start of an encoded
/// key (`MII`, `b3Bl`).
fn is_key_line(text: &str, start: usize, end: usize) -> bool {
    let line = text[start..end].trim_matches([' ', '\t']);
    if !is_base64_line(line) {
        return false;
    }
    let run = &line[..line.chars().take_while(|c| is_base64(*c)).count()];
    if run.len() >= 16 || run.ends_with('=') {
        return true;
    }
    match line_break_len(text, end) {
        Some(len) => {
            let next = line_at(text, end + len).trim_matches([' ', '\t']);
            is_base64_line(next) || next.starts_with("-----END")
        }
        None => {
            run.len() >= 8
                || run
                    .chars()
                    .any(|c| c.is_ascii_digit() || c == '+' || c == '/')
                || run.starts_with("MII")
                || run.starts_with("b3Bl")
        }
    }
}

/// True if what follows a private key's opening marker, from `at`, looks
/// like the start of a key and not like code or prose that quotes the
/// marker: base64 on the same line, or a line break followed (after blank
/// lines and PEM header lines such as `Proc-Type:` and `DEK-Info:`) by a
/// line that is base64.
fn starts_key_body(text: &str, at: usize) -> bool {
    let rest = window(text, at);
    let same_line = rest.trim_start_matches([' ', '\t']);
    let first_start = at + (rest.len() - same_line.len());
    let first_end = first_start + line_at(same_line, 0).len();
    if first_end > first_start {
        // Text on the marker's own line: a key, or words that quote it.
        return is_key_line(text, first_start, first_end);
    }
    let mut at = first_start;
    let Some(first) = line_break_len(text, at) else {
        return false;
    };
    at += first;
    // A limit on blank lines and headers, so that the scan stays short.
    let limit = at.saturating_add(PEM_LOOKAHEAD);
    for _ in 0..16 {
        if at > limit {
            return false;
        }
        let ahead = window(text, at);
        let skipped = ahead.len() - ahead.trim_start_matches([' ', '\t']).len();
        if skipped == ahead.len() && ahead.len() == PEM_LOOKAHEAD {
            // Nothing but spaces in the window: not the start of a key.
            return false;
        }
        at += skipped;
        if let Some(len) = line_break_len(text, at) {
            at += len;
            continue;
        }
        let line = line_at(text, at);
        if PEM_HEADER.is_match(line) {
            at += line.len();
            match line_break_len(text, at) {
                Some(len) => {
                    at += len;
                    continue;
                }
                None => return false,
            }
        }
        return is_key_line(text, at, at + line.len());
    }
    false
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// True if what follows the prefix of a key mixes at least two kinds of
/// characters (lower case, upper case, digits, `_` or `-`).
fn has_mixed_characters(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    let prefix = ["github_pat_", "glpat-", "sk-proj-", "sk-ant-"]
        .iter()
        .find(|p| lower.starts_with(*p))
        .map(|p| p.len())
        .unwrap_or(if lower.starts_with("gh") { 4 } else { 3 });
    // `get` and not a slice, so that no text can make this fail. A token
    // that cannot be cut there is judged whole.
    let rest = token.get(prefix..).unwrap_or(token);
    [
        rest.chars().any(|c| c.is_ascii_lowercase()),
        rest.chars().any(|c| c.is_ascii_uppercase()),
        rest.chars().any(|c| c.is_ascii_digit()),
        rest.chars().any(|c| c == '_' || c == '-'),
    ]
    .iter()
    .filter(|kind| **kind)
    .count()
        >= 2
}

/// A value known to be a secret, and where it came from (a variable name or
/// a kind of value, for the log: never the value itself).
#[derive(Clone, PartialEq, Eq)]
struct Known {
    value: String,
    label: String,
}

/// Biggest compiled pattern for the known values.
const REGEX_SIZE_LIMIT: usize = 64 * 1024 * 1024;

/// Characters that make a word, in any script: a known value that is itself
/// a plain word is not replaced inside a longer one.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || COMBINING.is_match(c.encode_utf8(&mut [0; 4]))
}

/// Combining marks, which belong to the letter before them.
static COMBINING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\p{M}$").expect("valid combining mark regex"));

/// How many kinds of characters `value` has: lower case, upper case, digits,
/// anything else.
fn character_kinds(value: &str) -> usize {
    [
        value.chars().any(|c| c.is_ascii_lowercase()),
        value.chars().any(|c| c.is_ascii_uppercase()),
        value.chars().any(|c| c.is_ascii_digit()),
        value.chars().any(|c| !c.is_ascii_alphanumeric()),
    ]
    .iter()
    .filter(|kind| **kind)
    .count()
}

/// True if `value` looks like ordinary text rather than a credential: a
/// boolean, a number, a URL without credentials, or a few lowercase words.
fn is_plain_value(value: &str) -> bool {
    static BARE_URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[A-Za-z][A-Za-z0-9+.\-]*://[^/?#@\s]*(?:[/?#]|$)")
            .expect("valid bare url regex")
    });
    let lower = value.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "none" | "enabled" | "disabled"
    ) {
        return true;
    }
    if !value.is_empty() && value.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return true;
    }
    if BARE_URL.is_match(value) {
        return true;
    }
    value.len() <= 24
        && value.chars().any(|c| c.is_ascii_lowercase())
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || matches!(c, '-' | '_' | '.' | '/' | ' ' | ':'))
}

/// True if `value` is replaced only where it stands alone, not inside a
/// longer word: a plain value, or one made of a single kind of character.
fn needs_boundaries(value: &str) -> bool {
    character_kinds(value) <= 1 || is_plain_value(value)
}

/// The known values, ready to be looked for in a text.
struct Matcher {
    known: Vec<Known>,
    /// Text to look for, and the secret it stands for: each secret as it is
    /// and, when that differs, as it is written inside a JSON string.
    needles: HashMap<String, usize>,
    /// Whether the secret at the same index is left alone inside a word.
    boundaries: Vec<bool>,
    /// The needles by their first byte, the longest first: what else can
    /// start where a longer one was turned down.
    by_first_byte: HashMap<u8, Vec<(String, usize)>>,
    regex: Option<Regex>,
}

impl Matcher {
    fn new(known: Vec<Known>, one_by_one: bool) -> Self {
        let mut needles: HashMap<String, usize> = HashMap::new();
        for (index, secret) in known.iter().enumerate() {
            needles.entry(secret.value.clone()).or_insert(index);
            let escaped = json_escaped(&secret.value);
            if escaped != secret.value {
                needles.entry(escaped).or_insert(index);
            }
        }
        let mut ordered: Vec<&String> = needles.keys().collect();
        // Longest first, so that a secret that holds another is replaced
        // whole.
        ordered.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
        let regex = (!ordered.is_empty() && !one_by_one)
            .then(|| {
                let pattern = ordered
                    .iter()
                    .map(|needle| regex::escape(needle))
                    .collect::<Vec<_>>()
                    .join("|");
                RegexBuilder::new(&pattern)
                    .size_limit(REGEX_SIZE_LIMIT)
                    .build()
                    .ok()
            })
            .flatten();
        let mut by_first_byte: HashMap<u8, Vec<(String, usize)>> = HashMap::new();
        for needle in &ordered {
            if let Some(first) = needle.bytes().next() {
                by_first_byte
                    .entry(first)
                    .or_default()
                    .push(((*needle).clone(), needles[*needle]));
            }
        }
        let boundaries = known
            .iter()
            .map(|secret| needs_boundaries(&secret.value))
            .collect();
        Self {
            known,
            needles,
            boundaries,
            by_first_byte,
            regex,
        }
    }

    /// The longest needle shorter than `longer` bytes that starts at `start`
    /// and may be replaced there: when a secret is turned down because it
    /// runs into a word, a shorter one it begins with can still stand alone.
    fn shorter_at(&self, text: &str, start: usize, longer: usize) -> Option<(usize, usize, usize)> {
        let rest = &text[start..];
        let candidates = self.by_first_byte.get(rest.as_bytes().first()?)?;
        candidates
            .iter()
            .filter(|(needle, _)| needle.len() < longer && rest.starts_with(needle.as_str()))
            .map(|(needle, index)| (start, start + needle.len(), *index))
            .find(|(start, end, index)| self.accepts(text, *start, *end, *index))
    }

    /// True if the match `start..end` of the secret at `index` may be
    /// replaced.
    fn accepts(&self, text: &str, start: usize, end: usize, index: usize) -> bool {
        if !self.boundaries[index] {
            return true;
        }
        let before = text.get(..start).and_then(|s| s.chars().next_back());
        let after = text.get(end..).and_then(|s| s.chars().next());
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    }

    /// Where the known values are in `text`: `(start, end, index)`, in
    /// order, not overlapping.
    fn find(&self, text: &str) -> Vec<(usize, usize, usize)> {
        let mut found = Vec::new();
        match &self.regex {
            Some(regex) => {
                let mut at = 0;
                while at <= text.len() {
                    let Some(hit) = regex.find_at(text, at) else {
                        break;
                    };
                    let index = self.needles[hit.as_str()];
                    let accepted = if self.accepts(text, hit.start(), hit.end(), index) {
                        Some((hit.start(), hit.end(), index))
                    } else {
                        self.shorter_at(text, hit.start(), hit.len())
                    };
                    if let Some(accepted) = accepted {
                        found.push(accepted);
                        at = accepted.1;
                    } else {
                        // Look again from the next character.
                        let width = text[hit.start()..]
                            .chars()
                            .next()
                            .map_or(1, |c| c.len_utf8());
                        at = hit.start() + width;
                    }
                }
            }
            // Too many or too large values for one pattern: look for every
            // place each one is, also where they overlap, then keep the
            // first of those that overlap, the longest first. The text is
            // read once, so that nothing that is put in is looked at again.
            None => {
                let mut candidates = Vec::new();
                for (needle, index) in &self.needles {
                    let mut from = 0;
                    while let Some(found) =
                        text.get(from..).and_then(|rest| rest.find(needle.as_str()))
                    {
                        let start = from + found;
                        let end = start + needle.len();
                        if self.accepts(text, start, end, *index) {
                            candidates.push((start, end, *index));
                        }
                        // On from the next character, so that a place
                        // where it overlaps itself is not missed.
                        from = start + text[start..].chars().next().map_or(1, |c| c.len_utf8());
                    }
                }
                candidates.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
                let mut last = 0;
                for candidate in candidates {
                    if candidate.0 >= last {
                        last = candidate.1;
                        found.push(candidate);
                    }
                }
            }
        }
        found
    }
}

/// What `text`, written between the quotes of a JSON string, stands for;
/// `text` as it is when it is not valid there.
fn json_unescaped(text: &str) -> String {
    serde_json::from_str::<String>(&format!("\"{text}\"")).unwrap_or_else(|_| text.to_string())
}

/// `text` as it is written between the quotes of a JSON string.
fn json_escaped(text: &str) -> String {
    let quoted = serde_json::to_string(text).unwrap_or_default();
    quoted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(text)
        .to_string()
}

/// The placeholders that were put into one request, and so the only ones
/// that may be put back into the answer to it, by the scrubber that handed
/// them out (whose number the second field is; 0 for none).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placeholders(HashSet<String>, u64);

impl Placeholders {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn contains(&self, placeholder: &str) -> bool {
        self.0.contains(placeholder)
    }
}

#[derive(Default)]
struct State {
    remembered: Vec<String>,
    by_secret: HashMap<String, String>,
    by_placeholder: HashMap<String, String>,
    /// What each placeholder put into the request being scrubbed stands for,
    /// by kind: for the log.
    emitted: BTreeMap<String, String>,
    /// How many times each of them was written into the text that goes out
    /// and is still there: a placeholder that a later replacement swallowed
    /// is not.
    written: HashMap<String, usize>,
    /// Where the placeholders this request wrote are in the text being
    /// scrubbed, so that a later replacement knows which of them it takes
    /// out. A placeholder-looking string that was already in the text is not
    /// among them.
    spots: Vec<(usize, String)>,
    matcher: Option<Matcher>,
    /// Look for the known values one by one, as when they do not fit in one
    /// pattern: for tests of that case.
    one_by_one: bool,
    /// The text being scrubbed is the JSON of tool-call arguments, where a
    /// secret is written with JSON escapes: what is kept for a secret found
    /// by its shape is its value with them undone, so that putting it back
    /// (which escapes it) gives the text as it was.
    in_json: bool,
    /// The text being scrubbed is a string, key or number of tool-call
    /// arguments, as it is decoded, after the arguments were scrubbed as
    /// text: a placeholder in it can be one that an earlier pass wrote.
    decoded_arguments: bool,
}

impl State {
    /// The placeholder of `secret`, a value from `label` (a variable name
    /// or a kind of value). It is about to be written into the text that
    /// goes out, so the answer to this request may have it put back.
    fn placeholder(&mut self, secret: &str, label: &str) -> String {
        let placeholder = match self.by_secret.get(secret) {
            Some(existing) => existing.clone(),
            None => {
                let placeholder = format!("{PLACEHOLDER_PREFIX}{}__", self.by_secret.len() + 1);
                self.by_secret
                    .insert(secret.to_string(), placeholder.clone());
                self.by_placeholder
                    .insert(placeholder.clone(), secret.to_string());
                placeholder
            }
        };
        self.emitted
            .entry(placeholder.clone())
            .or_insert_with(|| label.to_string());
        *self.written.entry(placeholder.clone()).or_insert(0) += 1;
        placeholder
    }

    /// Bring the matcher up to date with `known`.
    fn prepare(&mut self, known: Vec<Known>) {
        if self.matcher.as_ref().map(|m| &m.known) != Some(&known) {
            self.matcher = Some(Matcher::new(known, self.one_by_one));
        }
    }

    /// `gone` was written into the text that goes out and is not in it any
    /// more: the placeholders in it are written that many times less. Text
    /// that only quotes a placeholder is taken for one the request wrote, so
    /// this can allow less back, never more.
    fn take_back(&mut self, gone: &str) {
        for (placeholder, count) in &mut self.written {
            let gone = gone.matches(placeholder.as_str()).count();
            *count = count.saturating_sub(gone);
        }
    }

    /// True if scrubbing the strings, keys and numbers of `value`, as they
    /// are decoded, would change any of them. Nothing is written down:
    /// `value` is not sent.
    fn holds_secret(&mut self, value: &serde_json::Value) -> bool {
        if value.as_array().is_some_and(|items| items.is_empty()) {
            return false;
        }
        let saved = (
            self.by_secret.clone(),
            self.by_placeholder.clone(),
            self.emitted.clone(),
            self.written.clone(),
            std::mem::take(&mut self.spots),
            self.in_json,
        );
        self.in_json = false;
        let found = self.scrub_value(&mut value.clone());
        (
            self.by_secret,
            self.by_placeholder,
            self.emitted,
            self.written,
            self.spots,
            self.in_json,
        ) = saved;
        found
    }

    /// Start a request: nothing has been put into it yet.
    fn begin_request(&mut self) {
        self.emitted.clear();
        self.written.clear();
        self.spots.clear();
    }

    /// End a request: the placeholders that went out with it. The log gets
    /// how many, and which variables or kinds of value they stand for.
    fn finish_request(&mut self, owner: u64) -> Placeholders {
        let written = std::mem::take(&mut self.written);
        let visible: HashSet<String> = written
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(placeholder, _)| placeholder)
            .collect();
        let emitted = std::mem::take(&mut self.emitted);
        if !visible.is_empty() {
            let mut sources: Vec<&str> = emitted
                .iter()
                .filter(|(placeholder, _)| visible.contains(*placeholder))
                .map(|(_, label)| label.as_str())
                .collect();
            sources.sort_unstable();
            sources.dedup();
            tracing::debug!(
                count = visible.len(),
                sources = %sources.join(", "),
                "secrets replaced by placeholders in a request"
            );
        }
        Placeholders(visible, owner)
    }

    fn scrub(&mut self, text: &str) -> String {
        self.spots.clear();
        let known = self.scrub_known(text);
        // A placeholder an earlier pass of this request wrote (in the text
        // of arguments, before their strings were read decoded) stands for
        // its value here too, so that a token in a well-known shape that
        // holds it is still found whole, and kept with the value in it.
        if self.decoded_arguments {
            self.note_earlier_placeholders(&known);
        }
        self.scrub_shapes(known)
    }

    /// Note, among `spots`, each placeholder in `text` that this request
    /// wrote and that is still in the text that goes out, and that is not
    /// already noted. Text that only looks like a placeholder, or a
    /// placeholder this request no longer has in what it sends, is not.
    fn note_earlier_placeholders(&mut self, text: &str) {
        if !text.contains(PLACEHOLDER_PREFIX) {
            return;
        }
        for found in PLACEHOLDER.find_iter(text) {
            let placeholder = found.as_str();
            if self
                .written
                .get(placeholder)
                .is_some_and(|count| *count > 0)
                && self.by_placeholder.contains_key(placeholder)
                && !self.spots.iter().any(|(at, _)| *at == found.start())
            {
                self.spots.push((found.start(), placeholder.to_string()));
            }
        }
        // In the order they are in the text, as the ones this pass wrote
        // are, so that putting them back reads them from left to right.
        self.spots.sort_by_key(|(at, _)| *at);
    }

    fn scrub_known(&mut self, text: &str) -> String {
        let Some(matcher) = self.matcher.take() else {
            return text.to_string();
        };
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for (start, end, index) in matcher.find(text) {
            let known = &matcher.known[index];
            out.push_str(&text[last..start]);
            let placeholder = self.placeholder(&known.value, &known.label);
            self.spots.push((out.len(), placeholder.clone()));
            out.push_str(&placeholder);
            last = end;
        }
        out.push_str(&text[last..]);
        self.matcher = Some(matcher);
        out
    }

    /// A replacement is about to take out `start..end` of the text being
    /// scrubbed and put `inserted` (of `inserted_len` bytes) in its place:
    /// the placeholders this request wrote there are no longer in the text
    /// that goes out, unless they are written somewhere else as well, and
    /// the ones after it move.
    /// One pass over the text being scrubbed replaced each span
    /// `start..end` by a placeholder. The placeholders this request wrote
    /// inside a replaced span are no longer in the text that goes out,
    /// unless they are written somewhere else as well, and the ones after a
    /// span move. The spans are in the coordinates of the text before the
    /// pass, in order and not overlapping. The placeholders written by the
    /// pass are then where they are in the text after it.
    fn replaced(&mut self, spans: &[(usize, usize, String)]) {
        // Position in the text after the pass of a position before it that
        // is not inside a span, and the places of the new placeholders.
        let mut shift: isize = 0;
        let mut new_spots = Vec::new();
        let mut kept = Vec::new();
        let mut spots = std::mem::take(&mut self.spots);
        spots.sort_by_key(|(at, _)| *at);
        let mut spot_index = 0;
        // Walk spans; for each, place its new placeholder after handling the
        // spots before and inside it.
        let mut boundaries: Vec<(usize, usize, &String)> =
            spans.iter().map(|(s, e, p)| (*s, *e, p)).collect();
        boundaries.sort_by_key(|(s, _, _)| *s);
        for (start, end, placeholder) in boundaries {
            while spot_index < spots.len() && spots[spot_index].0 < start {
                let (at, p) = &spots[spot_index];
                kept.push(((at.wrapping_add_signed(shift)), p.clone()));
                spot_index += 1;
            }
            while spot_index < spots.len() && spots[spot_index].0 < end {
                let (_, p) = &spots[spot_index];
                if let Some(count) = self.written.get_mut(p) {
                    *count = count.saturating_sub(1);
                }
                spot_index += 1;
            }
            let at = start.wrapping_add_signed(shift);
            new_spots.push((at, placeholder.clone()));
            shift += placeholder.len() as isize - (end - start) as isize;
        }
        while spot_index < spots.len() {
            let (at, p) = &spots[spot_index];
            kept.push((at.wrapping_add_signed(shift), p.clone()));
            spot_index += 1;
        }
        kept.extend(new_spots);
        kept.sort_by_key(|(at, _)| *at);
        self.spots = kept;
    }

    fn scrub_shapes(&mut self, mut text: String) -> String {
        for shape in SHAPES.iter() {
            // Shapes are looked for in the text as it was written, with the
            // values this pass already replaced put back, so that a token
            // that holds a known value is still found whole.
            let view = self.written_view(&text);
            let seen = view
                .as_ref()
                .map_or(text.as_str(), |(seen, _)| seen.as_str());
            if !shape.regex.is_match(seen) {
                continue;
            }
            let mut out = String::with_capacity(text.len());
            let mut spans: Vec<(usize, usize, String)> = Vec::new();
            let mut last = 0;
            for found in shape.regex.captures_iter(seen) {
                let Some(secret) = found.get(shape.group) else {
                    continue;
                };
                if shape.bounded {
                    let before = seen[..secret.start()].chars().next_back();
                    let after = seen[secret.end()..].chars().next();
                    if before.is_some_and(is_token_char) || after.is_some_and(is_token_char) {
                        continue;
                    }
                }
                if shape.mixed && !has_mixed_characters(secret.as_str()) {
                    continue;
                }
                let (start, end) = match &view {
                    None => (secret.start(), secret.end()),
                    Some((_, pieces)) => {
                        match spot_range(pieces, secret.start(), secret.end()) {
                            Some(range) => range,
                            // Wholly inside one value already replaced.
                            None => continue,
                        }
                    }
                };
                // A match that starts inside what an earlier match of this
                // shape replaced, and goes on past it, is replaced from
                // there on.
                let start = if start < last {
                    if end <= last {
                        continue;
                    }
                    last
                } else {
                    start
                };
                out.push_str(&text[last..start]);
                // A secret found by its shape can hold a known one that was
                // already replaced: it stands for the whole, with the real
                // values in it, so that it is put back as it was.
                let whole = self.expanded_at(&text, start, end);
                let placeholder = self.placeholder(&whole, shape.name);
                spans.push((start, end, placeholder.clone()));
                out.push_str(&placeholder);
                last = end;
            }
            out.push_str(&text[last..]);
            self.replaced(&spans);
            text = out;
        }
        // Private key blocks whose end is missing, from their start to the
        // end of the text.
        if let Some(start) = self.cut_short_pem_start(&text) {
            let whole = self.expanded_at(&text, start, text.len());
            let placeholder = self.placeholder(&whole, "PEM private key (cut short)");
            self.replaced(&[(start, text.len(), placeholder.clone())]);
            text = format!("{}{placeholder}", &text[..start]);
        }
        text
    }

    /// Where the first private key block of `text` whose end is missing
    /// starts. What follows a marker is judged as it was written: a value
    /// this pass already replaced there is read as the value, so that a key
    /// body that starts with a known value is still taken for one.
    fn cut_short_pem_start(&self, text: &str) -> Option<usize> {
        PEM_BEGIN
            .find_iter(text)
            .find(|found| {
                let from = found.end();
                let mut end = text.len().min(from.saturating_add(8 * PEM_LOOKAHEAD));
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                if !self.spots.iter().any(|(at, _)| *at >= from && *at < end) {
                    return starts_key_body(text, from);
                }
                starts_key_body(&self.as_written(text, from, end), 0)
            })
            .map(|found| found.start())
    }

    /// `text` with the placeholders this pass wrote put back to the values
    /// they stand for, and where each of them is in both texts, in order:
    /// `(at in text, end in text, at in the view, end in the view)`. None
    /// if this pass wrote none.
    #[allow(clippy::type_complexity)]
    fn written_view(&self, text: &str) -> Option<(String, Vec<(usize, usize, usize, usize)>)> {
        if self.spots.is_empty() {
            return None;
        }
        let mut spots: Vec<&(usize, String)> = self.spots.iter().collect();
        spots.sort_by_key(|(at, _)| *at);
        let mut seen = String::with_capacity(text.len());
        let mut pieces = Vec::new();
        let mut last = 0;
        for (at, placeholder) in spots {
            let stop = at + placeholder.len();
            if *at < last || text.get(*at..stop) != Some(placeholder.as_str()) {
                continue;
            }
            let Some(value) = self.by_placeholder.get(placeholder) else {
                continue;
            };
            seen.push_str(&text[last..*at]);
            let from = seen.len();
            seen.push_str(value);
            pieces.push((*at, stop, from, seen.len()));
            last = stop;
        }
        if pieces.is_empty() {
            return None;
        }
        seen.push_str(&text[last..]);
        Some((seen, pieces))
    }

    /// `text[start..end]` with the placeholders this pass wrote wholly
    /// inside it put back to the values they stand for. For plain text;
    /// see [`Self::expanded_at`] for the same in JSON text.
    fn as_written(&self, text: &str, start: usize, end: usize) -> String {
        let mut spots: Vec<&(usize, String)> = self
            .spots
            .iter()
            .filter(|(at, placeholder)| *at >= start && at + placeholder.len() <= end)
            .collect();
        spots.sort_by_key(|(at, _)| *at);
        let mut out = String::with_capacity(end - start);
        let mut last = start;
        for (at, placeholder) in spots {
            let stop = at + placeholder.len();
            if *at < last || text.get(*at..stop) != Some(placeholder.as_str()) {
                continue;
            }
            let Some(value) = self.by_placeholder.get(placeholder) else {
                continue;
            };
            out.push_str(&text[last..*at]);
            out.push_str(value);
            last = stop;
        }
        out.push_str(&text[last..end]);
        out
    }

    /// A secret found in the text being scrubbed, as the value it stands
    /// for: with JSON escapes undone when the text is JSON.
    fn unescaped(&self, found: String) -> String {
        if self.in_json {
            json_unescaped(&found)
        } else {
            found
        }
    }

    /// `text[start..end]` with the placeholders this pass wrote there (the
    /// ones in `spots`) replaced by their secrets as they are. Only for the
    /// secrets themselves, never for text that came from a model. Text that
    /// only looks like a placeholder, because it was in the message already
    /// (an example, or one handed out for an earlier request), stays as it
    /// is, even when this request wrote the same placeholder elsewhere: the
    /// text is not given the value of a secret it did not hold.
    ///
    /// In JSON text the pieces between the placeholders are decoded (their
    /// escapes undone, so that putting the value back, which escapes it,
    /// gives the text as it was), and the secrets are put in as they are: a
    /// secret holding a backslash and an `n` must not become a line break.
    fn expanded_at(&self, text: &str, start: usize, end: usize) -> String {
        let mut out = String::with_capacity(end - start);
        let mut last = start;
        for (at, placeholder) in &self.spots {
            let stop = at + placeholder.len();
            if *at < last || stop > end || text.get(*at..stop) != Some(placeholder.as_str()) {
                continue;
            }
            let Some(secret) = self.by_placeholder.get(placeholder) else {
                continue;
            };
            out.push_str(&self.unescaped(text[last..*at].to_string()));
            out.push_str(secret);
            last = stop;
        }
        out.push_str(&self.unescaped(text[last..end].to_string()));
        out
    }

    /// `arguments`, the JSON of a tool call, with the placeholders of
    /// `allowed` (those of the request it answers) replaced by their secret,
    /// written as it is inside a JSON string so that the arguments stay valid
    /// JSON. Any other placeholder is left as it is.
    fn restore_arguments(&self, arguments: &str, allowed: &Placeholders) -> String {
        if allowed.is_empty() {
            return arguments.to_string();
        }
        // A placeholder can be written with JSON escapes (`\u005f`), which
        // only a parse reads as one. When the parsed arguments hold more of
        // them than the text shows, they are put back in the parsed value.
        if arguments.contains("\\u") {
            if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(arguments) {
                let in_text = PLACEHOLDER
                    .find_iter(arguments)
                    .filter(|found| self.restorable(found.as_str(), allowed))
                    .count();
                // If putting a value back would make two keys the same, one
                // field would be lost: the text is then handled as written.
                if self.count_in_value(&value, allowed) > in_text
                    && self.restore_value(&mut value, allowed)
                {
                    if let Ok(restored) = serde_json::to_string(&value) {
                        return restored;
                    }
                }
            }
        }
        if !arguments.contains(PLACEHOLDER_PREFIX) {
            return arguments.to_string();
        }
        PLACEHOLDER
            .replace_all(arguments, |found: &regex::Captures<'_>| {
                match self
                    .by_placeholder
                    .get(&found[0])
                    .filter(|_| allowed.contains(&found[0]))
                {
                    Some(secret) => json_escaped(secret),
                    None => found[0].to_string(),
                }
            })
            .into_owned()
    }

    /// True if `placeholder` is one of `allowed` and stands for a secret.
    fn restorable(&self, placeholder: &str, allowed: &Placeholders) -> bool {
        allowed.contains(placeholder) && self.by_placeholder.contains_key(placeholder)
    }

    /// How many placeholders of `allowed` the strings and keys of `value`
    /// hold.
    fn count_in_value(&self, value: &serde_json::Value, allowed: &Placeholders) -> usize {
        let in_text = |text: &str| {
            PLACEHOLDER
                .find_iter(text)
                .filter(|found| self.restorable(found.as_str(), allowed))
                .count()
        };
        match value {
            serde_json::Value::String(text) => in_text(text),
            serde_json::Value::Array(items) => items
                .iter()
                .map(|item| self.count_in_value(item, allowed))
                .sum(),
            serde_json::Value::Object(map) => map
                .iter()
                .map(|(key, item)| in_text(key) + self.count_in_value(item, allowed))
                .sum(),
            _ => 0,
        }
    }

    /// `text`, a decoded JSON string, with the placeholders of `allowed`
    /// replaced by their secrets as they are.
    fn restored_text(&self, text: &str, allowed: &Placeholders) -> String {
        PLACEHOLDER
            .replace_all(text, |found: &regex::Captures<'_>| {
                match self
                    .by_placeholder
                    .get(&found[0])
                    .filter(|_| allowed.contains(&found[0]))
                {
                    Some(secret) => secret.clone(),
                    None => found[0].to_string(),
                }
            })
            .into_owned()
    }

    /// Put the secrets of `allowed` back into the strings and keys of
    /// `value`. False if two keys of an object came out the same, so that
    /// one field was lost: `value` is then not to be used.
    fn restore_value(&self, value: &mut serde_json::Value, allowed: &Placeholders) -> bool {
        match value {
            serde_json::Value::String(text) => {
                *text = self.restored_text(text, allowed);
                true
            }
            serde_json::Value::Array(items) => {
                let mut kept = true;
                for item in items {
                    kept &= self.restore_value(item, allowed);
                }
                kept
            }
            serde_json::Value::Object(map) => {
                let mut kept = true;
                for (key, mut item) in std::mem::take(map) {
                    kept &= self.restore_value(&mut item, allowed);
                    kept &= map
                        .insert(self.restored_text(&key, allowed), item)
                        .is_none();
                }
                kept
            }
            _ => true,
        }
    }

    /// Scrub `arguments`, the JSON of a tool call. The text is scrubbed as
    /// it is, then, when it parses, each decoded string, key and number as
    /// well, so that a secret written with JSON escapes (`\u0044`) is found
    /// too. A secret that is a JSON number becomes a string placeholder, so
    /// that the arguments stay valid JSON. Arguments that do not parse get
    /// the first pass, then each of their strings is scrubbed decoded.
    fn scrub_arguments(&mut self, arguments: &str) -> String {
        // How often each placeholder had been written down before these
        // arguments, so that one that is not in the text that is sent can be
        // put back to that: a later replacement can take a placeholder out
        // of the text and still leave it written down, with a count of 0.
        let before = self.written.clone();
        let sent = self.scrub_arguments_text(arguments);
        self.written.retain(|placeholder, count| {
            if sent.contains(placeholder.as_str()) {
                return true;
            }
            match before.get(placeholder) {
                Some(earlier) => {
                    *count = *earlier;
                    true
                }
                None => false,
            }
        });
        sent
    }

    fn scrub_arguments_text(&mut self, arguments: &str) -> String {
        // What the first pass wrote down about its placeholders, so that it
        // can be taken back if the text it made is not the one that is sent.
        let before = (self.written.clone(), self.emitted.clone());
        if serde_json::from_str::<serde_json::Value>(arguments).is_err() {
            // A number written with leading zeros does not parse as JSON,
            // but it is still a number: one that is a secret is written as
            // a string, as in arguments that parse.
            let arguments = self.quote_secret_numbers(arguments);
            let arguments = arguments.as_str();
            self.in_json = true;
            let raw = self.scrub(arguments);
            self.in_json = false;
            return self.scrub_string_literals(&raw);
        }
        // A number written as a bare value that is a secret is written as a
        // string first, so that its digits are never read as a number.
        let arguments = &self.quote_secret_numbers(arguments);
        self.in_json = true;
        let raw = self.scrub(arguments);
        self.in_json = false;
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&raw) {
            // Parsing keeps the last of two entries with the same key. When
            // the arguments are sent as the parsed value, the other entry is
            // not in them, and the placeholders the first pass wrote for it
            // are gone: a quote of one of them, however it is written, does
            // not bring it back. When the text is sent as it is, both
            // entries are in it and nothing is taken back. The left-out
            // entries are scrubbed too, and the parsed value is sent when
            // that changes them.
            let dropped = dropped_entries(&raw);
            let changed = self.scrub_value(&mut value);
            return if changed || self.holds_secret(&dropped) {
                self.take_back(&dropped.to_string());
                serde_json::to_string(&value).unwrap_or(raw)
            } else {
                raw
            };
        }
        // The first pass broke the JSON (a secret was a bare number, say):
        // scrub the decoded values of the original instead, then the text.
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(arguments) else {
            return raw;
        };
        // From here on the first pass's text is not sent: a placeholder it
        // wrote is not one the provider is given, and is not allowed back.
        (self.written, self.emitted) = before;
        self.scrub_value(&mut value);
        let Ok(decoded) = serde_json::to_string(&value) else {
            return raw;
        };
        self.in_json = true;
        let scrubbed = self.scrub(&decoded);
        self.in_json = false;
        scrubbed
    }

    /// The number `token` as it is to be written when it holds a secret:
    /// as written, or with its trailing exponent, its decimal point and
    /// its leading zeros (after a leading `-`) removed, and then with its
    /// trailing zeros removed one at a time. `None` if none of these holds
    /// a secret.
    fn secret_number_text(&mut self, token: &str) -> Option<String> {
        let holds = |this: &mut Self, text: &str| {
            this.holds_secret(&serde_json::Value::String(text.to_string()))
        };
        if holds(self, token) {
            return Some(token.to_string());
        }
        let bytes = token.as_bytes();
        let mantissa_end = bytes
            .iter()
            .position(|b| matches!(b, b'e' | b'E'))
            .unwrap_or(bytes.len());
        let mantissa = &token[..mantissa_end];
        let (sign, digits) = match mantissa.strip_prefix('-') {
            Some(digits) => ("-", digits),
            None => ("", mantissa),
        };
        let digits = digits.trim_start_matches('0');
        let core = format!("{sign}{digits}");
        if core != token && holds(self, &core) {
            return Some(core);
        }
        let mut joined = format!("{sign}{}", digits.replace('.', ""));
        loop {
            if joined != core && joined != token && holds(self, &joined) {
                return Some(joined);
            }
            if !(joined.ends_with('0') && joined.len() > sign.len() + 1) {
                return None;
            }
            joined.pop();
        }
    }

    /// `arguments`, valid JSON, with each number written as a bare value
    /// that is a secret written as a string instead (the same digits, in
    /// quotes). Reading such a number as a number can change it, so it is
    /// never read as one. Numbers shorter than [`MIN_SECRET_LEN`] are left
    /// as they are: nothing that short is remembered.
    fn quote_secret_numbers(&mut self, arguments: &str) -> String {
        let bytes = arguments.as_bytes();
        let mut out = String::new();
        let mut copied = 0;
        let mut at = 0;
        let mut in_string = false;
        while at < bytes.len() {
            let byte = bytes[at];
            if in_string {
                match byte {
                    b'\\' => at += 1,
                    b'"' => in_string = false,
                    _ => {}
                }
                at += 1;
            } else if byte == b'"' {
                in_string = true;
                at += 1;
            } else if byte == b'-' || byte.is_ascii_digit() {
                let end = at
                    + bytes[at..]
                        .iter()
                        .take_while(|b| matches!(b, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'))
                        .count();
                let token = &arguments[at..end];
                let written = if token.len() >= MIN_SECRET_LEN {
                    self.secret_number_text(token)
                } else {
                    None
                };
                if let Some(written) = written {
                    out.push_str(&arguments[copied..at]);
                    out.push('"');
                    out.push_str(&written);
                    out.push('"');
                    copied = end;
                }
                at = end;
            } else {
                at += 1;
            }
        }
        if copied == 0 {
            return arguments.to_string();
        }
        out.push_str(&arguments[copied..]);
        out
    }

    /// `text`, arguments that are not read as JSON, with each string in
    /// them that holds a secret once its escapes are undone written again,
    /// scrubbed; a string the text ends in counts as one. Strings that hold
    /// none, or that cannot be read, are left as they are.
    fn scrub_string_literals(&mut self, text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::new();
        let mut copied = 0;
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at] != b'"' {
                at += 1;
                continue;
            }
            let start = at;
            let mut escaped = false;
            at += 1;
            while at < bytes.len() && bytes[at] != b'"' {
                if bytes[at] == b'\\' {
                    escaped = true;
                    at += 1;
                }
                at += 1;
            }
            // A string the text ends in before it is closed is read as if
            // it were closed, and written back open.
            let closed = at < bytes.len();
            let end = (at + 1).min(bytes.len());
            at = end;
            if !escaped {
                continue;
            }
            let Some(literal) = text.get(start..end) else {
                continue;
            };
            let literal = if closed {
                literal.to_string()
            } else {
                format!("{literal}\"")
            };
            let Ok(decoded) = serde_json::from_str::<String>(&literal) else {
                continue;
            };
            self.decoded_arguments = true;
            let scrubbed = self.scrub(&decoded);
            self.decoded_arguments = false;
            if scrubbed == decoded {
                continue;
            }
            let Ok(mut written) = serde_json::to_string(&scrubbed) else {
                continue;
            };
            if !closed {
                written.pop();
            }
            out.push_str(&text[copied..start]);
            out.push_str(&written);
            copied = end;
        }
        if copied == 0 {
            return text.to_string();
        }
        out.push_str(&text[copied..]);
        out
    }

    /// Scrub the strings, keys and numbers of `value`; true if any changed.
    fn scrub_value(&mut self, value: &mut serde_json::Value) -> bool {
        let was = std::mem::replace(&mut self.decoded_arguments, true);
        let changed = self.scrub_value_decoded(value);
        self.decoded_arguments = was;
        changed
    }

    fn scrub_value_decoded(&mut self, value: &mut serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(text) => {
                let scrubbed = self.scrub(text);
                let changed = scrubbed != *text;
                *text = scrubbed;
                changed
            }
            serde_json::Value::Number(number) => {
                let text = number.to_string();
                let scrubbed = self.scrub(&text);
                if scrubbed == text {
                    return false;
                }
                *value = serde_json::Value::String(scrubbed);
                true
            }
            serde_json::Value::Array(items) => {
                let mut changed = false;
                for item in items {
                    changed |= self.scrub_value(item);
                }
                changed
            }
            serde_json::Value::Object(map) => {
                let mut changed = false;
                for (key, mut item) in std::mem::take(map) {
                    changed |= self.scrub_value(&mut item);
                    let scrubbed = self.scrub(&key);
                    changed |= scrubbed != key;
                    if let Some(replaced) = map.insert(scrubbed.clone(), item) {
                        // Two keys scrubbed to the same text: the entry that
                        // was in the map is gone, with what was written for
                        // it. The key is kept, by the new entry.
                        let gone = format!(
                            "{scrubbed}{}",
                            serde_json::to_string(&replaced).unwrap_or_default()
                        );
                        self.take_back(&gone);
                    }
                }
                changed
            }
            _ => false,
        }
    }
}

/// Where `start..end` of a [`State::written_view`] is in the text it was
/// made from, widened to take in whole any replaced value it touches. None
/// if it lies wholly inside one replaced value.
fn spot_range(
    pieces: &[(usize, usize, usize, usize)],
    start: usize,
    end: usize,
) -> Option<(usize, usize)> {
    // The text before a piece is the same in both, shifted.
    let to_text = |at: usize, is_end: bool| {
        let mut shift: isize = 0;
        for &(text_at, text_end, seen_at, seen_end) in pieces {
            if at < seen_at || (is_end && at == seen_at) {
                break;
            }
            if at < seen_end || (!is_end && at == seen_at) {
                return if is_end { text_end } else { text_at };
            }
            shift = text_end as isize - seen_end as isize;
        }
        (at as isize + shift) as usize
    };
    if pieces
        .iter()
        .any(|&(_, _, seen_at, seen_end)| seen_at <= start && end <= seen_end)
    {
        return None;
    }
    Some((to_text(start, false), to_text(end, true)))
}

/// The entries that parsing the JSON `text` leaves out: when two entries of
/// an object have the same key, once its escapes are decoded, the last one
/// is kept. Each left-out entry is a pair of its key and its value, decoded,
/// including the ones inside values that are kept. An empty array if there
/// are none.
fn dropped_entries(text: &str) -> serde_json::Value {
    use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
    use serde_json::Value;
    use std::cell::RefCell;

    struct Walk<'a>(&'a RefCell<Vec<Value>>);

    impl<'de> DeserializeSeed<'de> for Walk<'_> {
        type Value = Value;
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Value, D::Error> {
            deserializer.deserialize_any(self)
        }
    }

    impl<'de> Visitor<'de> for Walk<'_> {
        type Value = Value;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON value")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
            let mut map = serde_json::Map::new();
            while let Some(key) = access.next_key::<String>()? {
                let value = access.next_value_seed(Walk(self.0))?;
                if let Some(old) = map.insert(key.clone(), value) {
                    self.0
                        .borrow_mut()
                        .push(Value::Array(vec![Value::String(key), old]));
                }
            }
            Ok(Value::Object(map))
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
            let mut items = Vec::new();
            while let Some(item) = access.next_element_seed(Walk(self.0))? {
                items.push(item);
            }
            Ok(Value::Array(items))
        }
        fn visit_str<E>(self, text: &str) -> Result<Value, E> {
            Ok(Value::String(text.to_string()))
        }
        fn visit_bool<E>(self, flag: bool) -> Result<Value, E> {
            Ok(Value::Bool(flag))
        }
        fn visit_i64<E>(self, number: i64) -> Result<Value, E> {
            Ok(number.into())
        }
        fn visit_u64<E>(self, number: u64) -> Result<Value, E> {
            Ok(number.into())
        }
        fn visit_f64<E>(self, number: f64) -> Result<Value, E> {
            Ok(number.into())
        }
        fn visit_unit<E>(self) -> Result<Value, E> {
            Ok(Value::Null)
        }
    }

    let dropped = RefCell::new(Vec::new());
    let mut parser = serde_json::Deserializer::from_str(text);
    if Walk(&dropped).deserialize(&mut parser).is_err() {
        return Value::Array(Vec::new());
    }
    Value::Array(dropped.into_inner())
}

/// Replaces secrets with placeholders on the way to a provider, and the
/// placeholders in tool calls with the secrets on the way back.
///
/// The placeholders it hands out are its own: see the module documentation.
pub struct SecretScrubber {
    /// Its own number, which the placeholders it hands out carry: another
    /// scrubber's are never put back, even where the names are the same.
    id: u64,
    enabled: AtomicBool,
    /// Turned off by [`DISABLE_ENV`], whatever [`Self::set_enabled`] says.
    disabled_by_env: bool,
    /// The environment the known values are read from; `None` for the
    /// process environment, read again for every request. Only a scrubber
    /// that reads the process environment follows the process-wide
    /// [`remember`] and [`set_enabled`].
    environment: Option<Vec<(String, String)>>,
    state: Mutex<State>,
}

impl std::fmt::Debug for SecretScrubber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretScrubber")
            .field("enabled", &self.is_enabled())
            .finish_non_exhaustive()
    }
}

impl Default for SecretScrubber {
    fn default() -> Self {
        Self::new()
    }
}

fn disabled_by(value: Option<String>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}

/// The number of the next scrubber made. 0 is not one.
static NEXT_SCRUBBER_ID: AtomicU64 = AtomicU64::new(1);

fn next_scrubber_id() -> u64 {
    NEXT_SCRUBBER_ID.fetch_add(1, Ordering::Relaxed)
}

impl SecretScrubber {
    /// A scrubber that knows the secrets of the process environment.
    pub fn new() -> Self {
        Self {
            id: next_scrubber_id(),
            enabled: AtomicBool::new(true),
            disabled_by_env: disabled_by(std::env::var(DISABLE_ENV).ok()),
            environment: None,
            state: Mutex::new(State::default()),
        }
    }

    /// A scrubber that reads known values from `environment` instead of the
    /// process environment, and ignores [`DISABLE_ENV`].
    pub fn with_environment(environment: Vec<(String, String)>) -> Self {
        Self {
            id: next_scrubber_id(),
            enabled: AtomicBool::new(true),
            disabled_by_env: false,
            environment: Some(environment),
            state: Mutex::new(State::default()),
        }
    }

    /// Turn scrubbing on or off. [`DISABLE_ENV`] still turns it off.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        !self.disabled_by_env
            && self.enabled.load(Ordering::Relaxed)
            && (self.environment.is_some() || SHARED.enabled.load(Ordering::Relaxed))
    }

    /// Treat `value` as a secret from now on, wherever it is found, in what
    /// this scrubber sends.
    pub fn remember(&self, value: &str) {
        let value = value.trim();
        if !can_be_remembered(value) {
            return;
        }
        let mut state = self.lock();
        if !state.remembered.iter().any(|known| known == value) {
            state.remembered.push(value.to_string());
        }
    }

    /// Have `other` remember every value this scrubber was told to
    /// remember, so that replacing a client's scrubber keeps them secret.
    pub(crate) fn copy_remembered_into(&self, other: &SecretScrubber) {
        if std::ptr::eq(self, other) {
            return;
        }
        let remembered = self.lock().remembered.clone();
        for value in remembered {
            other.remember(&value);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Every known secret, longest first.
    fn known(&self, remembered: &[String]) -> Vec<Known> {
        let environment: Vec<(String, String)> = match &self.environment {
            Some(environment) => environment.clone(),
            None => std::env::vars_os()
                .map(|(name, value)| {
                    (
                        name.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
        };
        let mut known: Vec<Known> = Vec::new();
        let mut add = |value: &str, label: &str| {
            known.push(Known {
                value: value.to_string(),
                label: label.to_string(),
            });
        };
        for (name, value) in &environment {
            let trimmed = value.trim();
            // A name that is only suggestive of a credential does not make a
            // plain word one.
            if env_value_is_secret(name, trimmed) {
                add(trimmed, name);
            }
            for form in url_password_forms(trimmed) {
                add(&form, &format!("{name} (password of a URL)"));
            }
            // A base URL the user exported is an address like any other:
            // hidden whole when it has to be, with its user name and secret
            // query values on their own.
            if name.to_ascii_uppercase().ends_with("_BASE_URL") {
                for form in address_secret_forms(trimmed) {
                    add(&form, &format!("{name} (address)"));
                }
            }
        }
        for value in remembered {
            add(value, "configured value");
        }
        if self.environment.is_none() {
            for value in SHARED
                .remembered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
            {
                add(value, "configured value");
            }
        }
        known.sort_by(|a, b| {
            b.value
                .len()
                .cmp(&a.value.len())
                .then(a.value.cmp(&b.value))
        });
        known.dedup_by(|a, b| a.value == b.value);
        known
    }

    fn prepared(&self) -> std::sync::MutexGuard<'_, State> {
        let mut state = self.lock();
        let known = self.known(&state.remembered);
        state.prepare(known);
        state
    }

    /// `text` with every secret replaced by its placeholder.
    pub fn scrub_text(&self, text: &str) -> String {
        if !self.is_enabled() {
            return text.to_string();
        }
        let mut state = self.prepared();
        state.begin_request();
        let scrubbed = state.scrub(text);
        state.finish_request(self.id);
        scrubbed
    }

    /// `arguments`, the JSON of a tool call, with the placeholders of
    /// `allowed` (those of the request it answers) replaced by their secret,
    /// JSON-escaped. There is no counterpart for plain text: a placeholder in
    /// the text of an answer is never expanded, and neither is one that this
    /// scrubber handed out for another request.
    pub fn restore_arguments(&self, arguments: &str, allowed: &Placeholders) -> String {
        if !self.handed_out(allowed) {
            return arguments.to_string();
        }
        self.lock().restore_arguments(arguments, allowed)
    }

    /// True if `given` came from this scrubber: placeholders handed out by
    /// another one name other secrets, or none.
    fn handed_out(&self, given: &Placeholders) -> bool {
        given.1 == self.id
    }

    /// Scrub every message of `request` before it is sent. The placeholders
    /// that went into it are returned: they are the only ones that
    /// [`Self::restore_response`] puts back into the answer to it.
    pub fn scrub_request(&self, request: &mut ChatCompletionParameters) -> Placeholders {
        if !self.is_enabled() {
            return Placeholders::default();
        }
        let mut state = self.prepared();
        state.begin_request();
        for message in &mut request.messages {
            scrub_message(&mut state, message);
        }
        state.finish_request(self.id)
    }

    /// Put the secrets back into the arguments of the tool calls the model
    /// answered with, for the placeholders `given` for the request it
    /// answers. Nothing else is touched: a placeholder in the text, the
    /// reasoning or the refusal stays a placeholder.
    pub fn restore_response(&self, response: &mut ChatCompletionResponse, given: &Placeholders) {
        if given.is_empty() || !self.handed_out(given) {
            return;
        }
        let state = self.lock();
        for choice in &mut response.choices {
            if let ChatMessage::Assistant { tool_calls, .. } = &mut choice.message {
                for call in tool_calls.iter_mut().flatten() {
                    // The arguments are JSON: a secret goes back in the form
                    // it takes inside a JSON string.
                    call.function.arguments =
                        state.restore_arguments(&call.function.arguments, given);
                }
            }
        }
    }

    /// Look for the known values one by one, for tests of what is done when
    /// one pattern cannot hold them.
    #[cfg(test)]
    fn look_for_values_one_by_one(&self) {
        let mut state = self.lock();
        state.one_by_one = true;
        state.matcher = None;
    }
}

fn map_content(content: &mut ChatMessageContent, map: &mut dyn FnMut(&str) -> String) {
    match content {
        ChatMessageContent::Text(text) => *text = map(text),
        ChatMessageContent::ContentPart(parts) => {
            for part in parts {
                match part {
                    ChatMessageContentPart::Text(part) => part.text = map(&part.text),
                    // The address of a remote image is text like any other.
                    // Inline image data (`data:image/`) is left as it is,
                    // unless it is SVG, which is text.
                    ChatMessageContentPart::Image(part)
                        if !part
                            .image_url
                            .url
                            .trim_start()
                            .to_ascii_lowercase()
                            .starts_with("data:image/")
                            || part
                                .image_url
                                .url
                                .trim_start()
                                .to_ascii_lowercase()
                                .starts_with("data:image/svg") =>
                    {
                        part.image_url.url = map(&part.image_url.url);
                    }
                    _ => {}
                }
            }
        }
        ChatMessageContent::None => {}
    }
}

fn scrub_message(state: &mut State, message: &mut ChatMessage) {
    let mut scrub = |text: &str| state.scrub(text);
    match message {
        ChatMessage::Developer { content, .. }
        | ChatMessage::System { content, .. }
        | ChatMessage::User { content, .. }
        | ChatMessage::Tool { content, .. } => map_content(content, &mut scrub),
        ChatMessage::Assistant {
            content,
            reasoning,
            reasoning_content,
            refusal,
            tool_calls,
            ..
        } => {
            if let Some(content) = content {
                map_content(content, &mut scrub);
            }
            // The reasoning and the refusal are scrubbed, but a placeholder
            // written only there is not one a tool call of the answer may
            // have put back: they are not sent back as arguments.
            let written = state.written.clone();
            for text in [reasoning, reasoning_content, refusal]
                .into_iter()
                .flatten()
            {
                *text = state.scrub(text);
            }
            state.written = written;
            for call in tool_calls.iter_mut().flatten() {
                call.function.arguments = state.scrub_arguments(&call.function.arguments);
            }
        }
    }
}

#[cfg(test)]
#[path = "secrets_tests.rs"]
mod tests;
