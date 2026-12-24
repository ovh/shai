// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: OVH SAS

//! Resolve which shell runs `bash` tool commands.
//!
//! On Unix the tool always uses `bash -c`. On Windows it prefers a real
//! `bash` (PATH, skipping the WSL launcher under `SystemRoot`, then common
//! Git for Windows locations). When bash is unavailable it falls back to
//! `pwsh` (PowerShell 7+, which supports `&&`), then `cmd.exe` (which also
//! supports `&&` and native exit codes), then Windows PowerShell 5.1
//! `powershell.exe` as a last resort. All fallbacks use absolute paths so
//! CWD hijacking via a relative PATH entry cannot substitute a fake shell.
//!
//! The Windows resolver is also compiled under `cfg(test)` so its precedence
//! and PATH-safety rules can be unit-tested on Linux.

use std::path::{Path, PathBuf};

/// Clear, actionable message when no supported shell can be resolved or spawned.
pub(crate) fn missing_shell_error() -> String {
    "No supported shell (bash, PowerShell, or cmd.exe) was found. \
     Install Git for Windows and ensure its bash is on PATH \
     (e.g. `%ProgramFiles%\\Git\\bin`), or ensure PowerShell / cmd.exe is available."
        .to_string()
}

/// A concrete shell binary and the argv shape used to run a command string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolvedShell {
    Bash(PathBuf),
    #[cfg(any(windows, test))]
    PowerShell(PathBuf),
    #[cfg(any(windows, test))]
    Cmd(PathBuf),
}

impl ResolvedShell {
    pub(crate) fn program(&self) -> &Path {
        match self {
            Self::Bash(p) => p,
            #[cfg(any(windows, test))]
            Self::PowerShell(p) | Self::Cmd(p) => p,
        }
    }

    /// Append the shell-specific arguments that execute `command`.
    pub(crate) fn apply_args(&self, cmd: &mut tokio::process::Command, command: &str) {
        match self {
            Self::Bash(_) => {
                cmd.args(["-c", command]);
            }
            #[cfg(any(windows, test))]
            Self::PowerShell(_) => {
                cmd.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &powershell_command(command),
                ]);
            }
            #[cfg(any(windows, test))]
            Self::Cmd(_) => {
                apply_cmd_args(cmd, command);
            }
        }
    }
}

/// Wrap a command so PowerShell reports native and cmdlet failures as its
/// process exit code. PowerShell otherwise exits 0 after a failed native
/// program unless the script calls `exit`.
///
/// The command is placed on its own line so a trailing `#` comment cannot
/// comment out the exit-code tail. `$LASTEXITCODE` is cleared first, and a
/// later successful command is not failed just because an earlier native
/// command left a nonzero code: only `$?` of the last statement decides
/// whether to exit. The command stays at top level rather than inside
/// `& { ... }`, because on pwsh a failing native command inside a script
/// block leaves `$?` true after the block returns.
#[cfg(any(windows, test))]
fn powershell_command(command: &str) -> String {
    format!(
        "$global:LASTEXITCODE = 0\n{command}\nif (-not $?) {{ if ($LASTEXITCODE) {{ exit $LASTEXITCODE }} else {{ exit 1 }} }}"
    )
}

/// `/D` disables AutoRun. `/S` plus a quoted `raw_arg` keeps `cmd.exe /C`
/// from applying `CommandLineToArgvW` escaping to embedded double quotes.
#[cfg(any(windows, test))]
fn apply_cmd_args(cmd: &mut tokio::process::Command, command: &str) {
    // `/D` disables registry AutoRun (like PowerShell `-NoProfile`).
    #[cfg(windows)]
    {
        cmd.args(["/D", "/S", "/C"]);
        cmd.raw_arg(format!("\"{command}\""));
    }
    #[cfg(not(windows))]
    {
        // Unit tests also compile this module on Unix, where `raw_arg` does
        // not exist. The Windows build is the one that must preserve quotes.
        cmd.args(["/D", "/S", "/C", command]);
    }
}

/// Resolve the shell used to run a bash-tool command on this platform.
pub(crate) fn resolve_shell() -> Result<ResolvedShell, String> {
    #[cfg(unix)]
    {
        Ok(ResolvedShell::Bash(PathBuf::from("bash")))
    }
    #[cfg(windows)]
    {
        resolve_windows_shell(&WindowsShellEnv::from_process_env(), |p| p.is_file())
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(ResolvedShell::Bash(PathBuf::from("bash")))
    }
}

// --- Windows resolver (also built for unit tests on any host) ----------------

#[cfg(any(windows, test))]
mod windows_resolve {
    use super::ResolvedShell;
    use std::path::{Path, PathBuf};

    /// Environment inputs for Windows shell lookup. Kept as data so unit tests
    /// can inject PATH / well-known directories without touching process env.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct WindowsShellEnv {
        pub path_var: String,
        pub path_sep: char,
        pub program_files: Option<PathBuf>,
        pub program_files_x86: Option<PathBuf>,
        pub local_app_data: Option<PathBuf>,
        pub system_root: Option<PathBuf>,
        pub comspec: Option<PathBuf>,
    }

    impl WindowsShellEnv {
        #[cfg(windows)]
        pub(crate) fn from_process_env() -> Self {
            Self {
                path_var: std::env::var_os("PATH")
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                path_sep: ';',
                program_files: std::env::var_os("ProgramFiles").map(PathBuf::from),
                program_files_x86: std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
                local_app_data: std::env::var_os("LocalAppData").map(PathBuf::from),
                system_root: std::env::var_os("SystemRoot").map(PathBuf::from),
                comspec: std::env::var_os("ComSpec").map(PathBuf::from),
            }
        }
    }

    /// True when the first two bytes are each `\` or `/` in any combination
    /// (`\\`, `//`, `/\`, `\/`). Those prefixes are UNC / SMB-shaped and must
    /// never be treated as a safe local absolute path.
    fn has_unc_or_smb_prefix(entry: &str) -> bool {
        let bytes = entry.as_bytes();
        bytes.len() >= 2
            && (bytes[0] == b'\\' || bytes[0] == b'/')
            && (bytes[1] == b'\\' || bytes[1] == b'/')
    }

    /// Whether a PATH / env base entry is safe to search: local absolute only.
    ///
    /// Rejects empty, `.`, relative paths, and UNC / SMB-shaped prefixes
    /// (`\\`, `//`, `/\`, `\/`) so a poisoned PATH or env var cannot trigger
    /// outbound SMB / NTLMv2 auth or execute a remote shell. UNC-shaped
    /// prefixes are rejected *before* `Path::is_absolute()`.
    pub(crate) fn is_safe_path_entry(entry: &str) -> bool {
        let entry = entry.trim();
        if entry.is_empty() || entry == "." {
            return false;
        }
        // Fail closed on UNC / SMB (any slash mix) before absolute-path checks.
        if has_unc_or_smb_prefix(entry) {
            return false;
        }
        is_absolute_path_str(entry)
    }

    fn is_absolute_path_str(entry: &str) -> bool {
        // UNC-shaped prefixes must never count as absolute here either.
        if has_unc_or_smb_prefix(entry) {
            return false;
        }
        if Path::new(entry).is_absolute() {
            return true;
        }
        let bytes = entry.as_bytes();
        // Drive-letter absolute: `C:\...` or `C:/...`
        bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/')
    }

    /// Strip one balanced surrounding `"` pair; `None` on unbalanced quotes.
    fn strip_balanced_quotes(entry: &str) -> Option<&str> {
        let entry = entry.trim();
        let starts = entry.starts_with('"');
        let ends = entry.ends_with('"');
        match (starts, ends) {
            (false, false) => Some(entry),
            (true, true) if entry.len() >= 2 => Some(&entry[1..entry.len() - 1]),
            // Unbalanced: fail closed.
            _ => None,
        }
    }

    /// Split `PATH` and keep only safe absolute entries (skipping empty / `.` /
    /// relative / UNC, after stripping one balanced quote pair).
    pub(crate) fn absolute_path_entries(path_var: &str, sep: char) -> Vec<PathBuf> {
        path_var
            .split(sep)
            .filter_map(|raw| {
                let unquoted = strip_balanced_quotes(raw)?;
                if is_safe_path_entry(unquoted) {
                    Some(PathBuf::from(unquoted))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Return `dir` only when its string form passes [`is_safe_path_entry`].
    fn safe_base_dir(dir: Option<&PathBuf>) -> Option<&Path> {
        dir.filter(|d| is_safe_path_entry(&d.to_string_lossy()))
            .map(|d| d.as_path())
    }

    fn find_on_path<F>(dirs: &[PathBuf], names: &[&str], exists: &F) -> Option<PathBuf>
    where
        F: Fn(&Path) -> bool,
    {
        find_on_path_where(dirs, names, exists, |_| true)
    }

    fn find_on_path_where<F, S>(
        dirs: &[PathBuf],
        names: &[&str],
        exists: &F,
        accept: S,
    ) -> Option<PathBuf>
    where
        F: Fn(&Path) -> bool,
        S: Fn(&Path) -> bool,
    {
        for dir in dirs {
            for name in names {
                let candidate = dir.join(name);
                if exists(&candidate) && accept(&candidate) {
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn normalize_win_path(path: &str) -> String {
        path.replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }

    /// `System32\bash.exe` (also Sysnative / SysWOW64) is the WSL launcher when
    /// WSL is enabled. It is not Git Bash and must not win a PATH scan.
    fn is_wsl_bash_launcher(candidate: &Path, system_root: Option<&Path>) -> bool {
        let Some(root) = system_root else {
            return false;
        };
        if !is_safe_path_entry(&root.to_string_lossy()) {
            return false;
        }
        let cand = normalize_win_path(&candidate.to_string_lossy());
        let root = normalize_win_path(&root.to_string_lossy());
        ["system32", "sysnative", "syswow64"].iter().any(|dir| {
            cand == format!("{root}\\{dir}\\bash.exe") || cand == format!("{root}\\{dir}\\bash")
        })
    }

    /// Resolve a Windows shell using injectable existence checks.
    pub(crate) fn resolve_windows_shell<F>(
        env: &WindowsShellEnv,
        exists: F,
    ) -> Result<ResolvedShell, String>
    where
        F: Fn(&Path) -> bool,
    {
        let path_dirs = absolute_path_entries(&env.path_var, env.path_sep);

        // 1) bash on PATH (absolute, non-UNC entries only). Skip the WSL
        // launcher so a default PATH cannot hide Git Bash.
        let system_root = safe_base_dir(env.system_root.as_ref());
        if let Some(bash) = find_on_path_where(&path_dirs, &["bash.exe", "bash"], &exists, |p| {
            !is_wsl_bash_launcher(p, system_root)
        }) {
            return Ok(ResolvedShell::Bash(bash));
        }

        // 2) Standard Git for Windows install locations (validated bases only)
        let mut git_bash = Vec::new();
        if let Some(pf) = safe_base_dir(env.program_files.as_ref()) {
            git_bash.push(pf.join("Git").join("bin").join("bash.exe"));
            git_bash.push(pf.join("Git").join("usr").join("bin").join("bash.exe"));
        }
        if let Some(pf86) = safe_base_dir(env.program_files_x86.as_ref()) {
            git_bash.push(pf86.join("Git").join("bin").join("bash.exe"));
        }
        if let Some(local) = safe_base_dir(env.local_app_data.as_ref()) {
            git_bash.push(
                local
                    .join("Programs")
                    .join("Git")
                    .join("bin")
                    .join("bash.exe"),
            );
        }
        for candidate in git_bash {
            if exists(&candidate) {
                return Ok(ResolvedShell::Bash(candidate));
            }
        }

        // 3) pwsh.exe on PATH (PowerShell 7+ supports `&&`)
        if let Some(pwsh) = find_on_path(&path_dirs, &["pwsh.exe"], &exists) {
            return Ok(ResolvedShell::PowerShell(pwsh));
        }

        // 4) ComSpec, then SystemRoot\System32\cmd.exe (`&&` and native exit codes)
        if let Some(comspec) = &env.comspec {
            let as_str = comspec.to_string_lossy();
            if is_safe_path_entry(&as_str) && exists(comspec) {
                return Ok(ResolvedShell::Cmd(comspec.clone()));
            }
        }
        if let Some(root) = system_root {
            let candidate = root.join("System32").join("cmd.exe");
            if exists(&candidate) {
                return Ok(ResolvedShell::Cmd(candidate));
            }
        }

        // 5) Windows PowerShell 5.1 last: it rejects `&&`.
        if let Some(ps) = find_on_path(&path_dirs, &["powershell.exe"], &exists) {
            return Ok(ResolvedShell::PowerShell(ps));
        }
        if let Some(root) = system_root {
            let candidate = root
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe");
            if exists(&candidate) {
                return Ok(ResolvedShell::PowerShell(candidate));
            }
        }

        Err(super::missing_shell_error())
    }
}

#[cfg(any(windows, test))]
pub(crate) use windows_resolve::{
    absolute_path_entries, is_safe_path_entry, resolve_windows_shell, WindowsShellEnv,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::OsStr;

    /// POSIX-absolute fixture path. On Windows, `/abs/bin` is not a local
    /// absolute path, so the same tests use a drive-letter form there.
    fn fake_abs(path: &str) -> String {
        #[cfg(windows)]
        {
            let bytes = path.as_bytes();
            let posix_abs =
                bytes.first() == Some(&b'/') && !matches!(bytes.get(1), Some(b'/') | Some(b'\\'));
            if posix_abs {
                return format!("C:{}", path.replace('/', "\\"));
            }
            path.to_string()
        }
        #[cfg(not(windows))]
        {
            path.to_string()
        }
    }

    fn fake_path(path: &str) -> PathBuf {
        PathBuf::from(fake_abs(path))
    }

    /// Rewrite POSIX-absolute PATH entries for the host running the test.
    /// Quoted entries, relative entries, and UNC-shaped entries are preserved.
    fn fake_path_var(path_var: &str) -> String {
        path_var
            .split(';')
            .map(|raw| {
                let trimmed = raw.trim();
                if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
                    format!("\"{}\"", fake_abs(&trimmed[1..trimmed.len() - 1]))
                } else if raw.is_empty() {
                    String::new()
                } else {
                    fake_abs(trimmed)
                }
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    fn exists_set(paths: &[&str]) -> impl Fn(&Path) -> bool {
        let set: HashSet<PathBuf> = paths.iter().map(|p| fake_path(p)).collect();
        move |p: &Path| set.contains(p)
    }

    fn env_with_path(path_var: &str) -> WindowsShellEnv {
        WindowsShellEnv {
            path_var: fake_path_var(path_var),
            path_sep: ';',
            ..WindowsShellEnv::default()
        }
    }

    #[test]
    fn path_skips_empty_dot_and_relative_entries() {
        // The absolute fixture is host-absolute; `rel/bin` and `rel2` are relative.
        let abs = fake_abs("/abs/bin");
        let entries = absolute_path_entries(&format!(";rel/bin;.;{abs};;rel2;"), ';');
        assert_eq!(entries, vec![PathBuf::from(abs)]);
    }

    #[test]
    fn strips_balanced_quotes_on_path_entries() {
        // Balanced quotes around a path with spaces are stripped.
        let git = fake_abs("/Program Files/Git/bin");
        let abs = fake_abs("/abs/bin");
        let entries = absolute_path_entries(&format!(r#""{git}";{abs}"#), ';');
        assert_eq!(entries, vec![PathBuf::from(&git), PathBuf::from(&abs)]);
        // Opening quote without a closing quote: fail closed (drop the entry).
        let ok = fake_abs("/ok");
        let entries = absolute_path_entries(&format!(r#"{ok};"no-close"#), ';');
        assert_eq!(entries, vec![PathBuf::from(&ok)]);
        // Closing quote without an opening quote: fail closed.
        let entries = absolute_path_entries(&format!(r#"{ok};rel""#), ';');
        assert_eq!(entries, vec![PathBuf::from(ok)]);
    }

    #[test]
    fn drive_letter_absolute_is_safe_unc_is_rejected() {
        assert!(is_safe_path_entry(r"C:\Git\bin"));
        assert!(is_safe_path_entry(r"D:/tools"));
        assert!(!is_safe_path_entry(r"\\server\share\bin"));
        assert!(!is_safe_path_entry("//server/share/bin"));
        // Mixed-separator UNC prefixes (any combo of \ and /).
        assert!(!is_safe_path_entry(r"/\evil\share\bin"));
        assert!(!is_safe_path_entry(r"\/evil/share/bin"));
        assert!(!is_safe_path_entry(r"Git\bin"));
        assert!(!is_safe_path_entry("."));
        assert!(!is_safe_path_entry(""));
    }

    #[test]
    fn mixed_separator_unc_and_quoted_forms_are_rejected() {
        // After quote stripping, mixed UNC prefixes must still fail closed.
        assert!(!is_safe_path_entry(r#"/\evil\share\bin"#));
        assert!(!is_safe_path_entry(r#"\/evil/share/bin"#));
        let abs_bin = fake_abs("/abs/bin");
        let entries = absolute_path_entries(
            &format!(r#""/\evil\share\bin";"\/evil/share/bin";{abs_bin}"#),
            ';',
        );
        assert_eq!(entries, vec![PathBuf::from(&abs_bin)]);

        let env = WindowsShellEnv {
            path_var: fake_path_var(
                r#""/\evil\share\bin";"\/evil/share/bin";/\evil\share\bin;\/evil/share/bin;/abs/bin"#,
            ),
            path_sep: ';',
            comspec: Some(PathBuf::from(r"/\evil\share\cmd.exe")),
            system_root: Some(fake_path("/win")),
            ..WindowsShellEnv::default()
        };
        let exists = exists_set(&[
            r"/\evil\share\bin\bash.exe",
            r"\/evil/share/bin/bash.exe",
            r"/\evil\share\cmd.exe",
            "/abs/bin/pwsh.exe",
            "/win/System32/cmd.exe",
        ]);
        assert_eq!(
            resolve_windows_shell(&env, exists).unwrap(),
            ResolvedShell::PowerShell(fake_path("/abs/bin/pwsh.exe"))
        );

        // Mixed-separator ComSpec must not win over SystemRoot cmd.
        let env = WindowsShellEnv {
            path_var: String::new(),
            path_sep: ';',
            comspec: Some(PathBuf::from(r"\/evil/share/cmd.exe")),
            system_root: Some(fake_path("/win")),
            ..WindowsShellEnv::default()
        };
        let exists = exists_set(&[r"\/evil/share/cmd.exe", "/win/System32/cmd.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, exists).unwrap(),
            ResolvedShell::Cmd(fake_path("/win/System32/cmd.exe"))
        );
    }

    #[test]
    fn unc_path_and_comspec_are_rejected() {
        let env = WindowsShellEnv {
            path_var: fake_path_var(r"\\evil\share\bin;//evil/share/bin;/abs/bin"),
            path_sep: ';',
            comspec: Some(PathBuf::from(r"\\evil\share\cmd.exe")),
            system_root: Some(fake_path("/win")),
            ..WindowsShellEnv::default()
        };
        let exists = exists_set(&[
            r"\\evil\share\bin\bash.exe",
            "//evil/share/bin/bash.exe",
            r"\\evil\share\cmd.exe",
            "/abs/bin/pwsh.exe",
            "/win/System32/cmd.exe",
        ]);
        // UNC PATH entries skipped; falls through to absolute pwsh on PATH.
        assert_eq!(
            resolve_windows_shell(&env, exists).unwrap(),
            ResolvedShell::PowerShell(fake_path("/abs/bin/pwsh.exe"))
        );

        // UNC ComSpec alone must not win; SystemRoot cmd is used instead.
        let env = WindowsShellEnv {
            path_var: String::new(),
            path_sep: ';',
            comspec: Some(PathBuf::from(r"\\evil\share\cmd.exe")),
            system_root: Some(fake_path("/win")),
            ..WindowsShellEnv::default()
        };
        let exists = exists_set(&[r"\\evil\share\cmd.exe", "/win/System32/cmd.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, exists).unwrap(),
            ResolvedShell::Cmd(fake_path("/win/System32/cmd.exe"))
        );
    }

    #[test]
    fn relative_and_unc_env_bases_are_ignored() {
        let env = WindowsShellEnv {
            path_var: String::new(),
            path_sep: ';',
            program_files: Some(PathBuf::from(r"\\evil\pf")),
            program_files_x86: Some(PathBuf::from("relative-pf86")),
            local_app_data: Some(PathBuf::from("//evil/local")),
            system_root: Some(PathBuf::from("relative-root")),
            comspec: None,
        };
        let exists = exists_set(&[
            r"\\evil\pf\Git\bin\bash.exe",
            "relative-pf86/Git/bin/bash.exe",
            "//evil/local/Programs/Git/bin/bash.exe",
            "relative-root/System32/cmd.exe",
            "relative-root/System32/WindowsPowerShell/v1.0/powershell.exe",
        ]);
        let err = resolve_windows_shell(&env, exists).unwrap_err();
        assert!(err.contains("No supported shell"), "{err}");

        // A safe SystemRoot still works when others are poisoned.
        let env = WindowsShellEnv {
            system_root: Some(fake_path("/win")),
            program_files: Some(PathBuf::from(r"\\evil\pf")),
            local_app_data: Some(PathBuf::from("rel")),
            ..env
        };
        let exists = exists_set(&[r"\\evil\pf\Git\bin\bash.exe", "/win/System32/cmd.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, exists).unwrap(),
            ResolvedShell::Cmd(fake_path("/win/System32/cmd.exe"))
        );
    }

    #[test]
    fn prefers_bash_on_path_over_git_and_powershell() {
        let env = WindowsShellEnv {
            path_var: fake_path_var("/abs/bin;/other"),
            path_sep: ';',
            program_files: Some(fake_path("/pf")),
            system_root: Some(fake_path("/win")),
            ..WindowsShellEnv::default()
        };
        let exists = exists_set(&[
            "/abs/bin/bash.exe",
            "/pf/Git/bin/bash.exe",
            "/abs/bin/pwsh.exe",
            "/win/System32/cmd.exe",
        ]);
        assert_eq!(
            resolve_windows_shell(&env, exists).unwrap(),
            ResolvedShell::Bash(fake_path("/abs/bin/bash.exe"))
        );
    }

    #[test]
    fn ignores_bash_in_relative_path_entry() {
        // A CWD-relative PATH entry must not win even if "bash.exe" exists there
        // in the fake filesystem set -- we never look at relative entries.
        let env = env_with_path("rel/bin;/abs/bin");
        let exists = exists_set(&["rel/bin/bash.exe", "/abs/bin/pwsh.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, exists).unwrap(),
            ResolvedShell::PowerShell(fake_path("/abs/bin/pwsh.exe"))
        );
    }

    #[test]
    fn git_bash_fallback_order() {
        let env = WindowsShellEnv {
            path_var: String::new(),
            path_sep: ';',
            program_files: Some(fake_path("/pf")),
            program_files_x86: Some(fake_path("/pf86")),
            local_app_data: Some(fake_path("/local")),
            ..WindowsShellEnv::default()
        };
        // Prefer ProgramFiles\Git\bin over usr\bin / x86 / LocalAppData.
        let exists = exists_set(&[
            "/pf/Git/usr/bin/bash.exe",
            "/pf86/Git/bin/bash.exe",
            "/local/Programs/Git/bin/bash.exe",
            "/pf/Git/bin/bash.exe",
        ]);
        assert_eq!(
            resolve_windows_shell(&env, exists).unwrap(),
            ResolvedShell::Bash(fake_path("/pf/Git/bin/bash.exe"))
        );

        let exists_usr = exists_set(&["/pf/Git/usr/bin/bash.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, exists_usr).unwrap(),
            ResolvedShell::Bash(fake_path("/pf/Git/usr/bin/bash.exe"))
        );

        let exists_x86 = exists_set(&["/pf86/Git/bin/bash.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, exists_x86).unwrap(),
            ResolvedShell::Bash(fake_path("/pf86/Git/bin/bash.exe"))
        );

        let exists_local = exists_set(&["/local/Programs/Git/bin/bash.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, exists_local).unwrap(),
            ResolvedShell::Bash(fake_path("/local/Programs/Git/bin/bash.exe"))
        );
    }

    #[test]
    fn fallback_prefers_pwsh_then_cmd_then_powershell() {
        let env = WindowsShellEnv {
            path_var: fake_path_var("/abs/bin"),
            path_sep: ';',
            system_root: Some(fake_path("/win")),
            ..WindowsShellEnv::default()
        };
        let exists_pwsh = exists_set(&[
            "/abs/bin/pwsh.exe",
            "/abs/bin/powershell.exe",
            "/win/System32/cmd.exe",
            "/win/System32/WindowsPowerShell/v1.0/powershell.exe",
        ]);
        assert_eq!(
            resolve_windows_shell(&env, exists_pwsh).unwrap(),
            ResolvedShell::PowerShell(fake_path("/abs/bin/pwsh.exe"))
        );

        // cmd.exe supports `&&`; Windows PowerShell 5.1 does not.
        let exists_cmd = exists_set(&[
            "/abs/bin/powershell.exe",
            "/win/System32/cmd.exe",
            "/win/System32/WindowsPowerShell/v1.0/powershell.exe",
        ]);
        assert_eq!(
            resolve_windows_shell(&env, exists_cmd).unwrap(),
            ResolvedShell::Cmd(fake_path("/win/System32/cmd.exe"))
        );

        let exists_ps = exists_set(&[
            "/abs/bin/powershell.exe",
            "/win/System32/WindowsPowerShell/v1.0/powershell.exe",
        ]);
        assert_eq!(
            resolve_windows_shell(&env, exists_ps).unwrap(),
            ResolvedShell::PowerShell(fake_path("/abs/bin/powershell.exe"))
        );

        let exists_sys = exists_set(&["/win/System32/WindowsPowerShell/v1.0/powershell.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, exists_sys).unwrap(),
            ResolvedShell::PowerShell(fake_path(
                "/win/System32/WindowsPowerShell/v1.0/powershell.exe"
            ))
        );
    }

    #[test]
    fn path_skips_wsl_bash_launcher_and_uses_git_bash() {
        let env = WindowsShellEnv {
            path_var: fake_path_var("/win/System32"),
            path_sep: ';',
            program_files: Some(fake_path("/pf")),
            system_root: Some(fake_path("/win")),
            ..WindowsShellEnv::default()
        };
        let exists = exists_set(&[
            "/win/System32/bash.exe",
            "/win/Sysnative/bash.exe",
            "/win/SysWOW64/bash.exe",
            "/pf/Git/bin/bash.exe",
        ]);
        assert_eq!(
            resolve_windows_shell(&env, &exists).unwrap(),
            ResolvedShell::Bash(fake_path("/pf/Git/bin/bash.exe"))
        );

        // Case-insensitive SystemRoot match, including SysWOW64.
        let env_wow = WindowsShellEnv {
            path_var: fake_path_var("/WIN/SysWOW64"),
            path_sep: ';',
            program_files: Some(fake_path("/pf")),
            system_root: Some(fake_path("/win")),
            ..WindowsShellEnv::default()
        };
        assert_eq!(
            resolve_windows_shell(&env_wow, &exists).unwrap(),
            ResolvedShell::Bash(fake_path("/pf/Git/bin/bash.exe"))
        );
    }

    #[test]
    fn cmd_fallback_uses_comspec_then_systemroot() {
        let env = WindowsShellEnv {
            path_var: String::new(),
            path_sep: ';',
            system_root: Some(fake_path("/win")),
            comspec: Some(fake_path("/win/System32/cmd.exe")),
            ..WindowsShellEnv::default()
        };
        let exists = exists_set(&["/win/System32/cmd.exe"]);
        assert_eq!(
            resolve_windows_shell(&env, exists).unwrap(),
            ResolvedShell::Cmd(fake_path("/win/System32/cmd.exe"))
        );

        let env_no_comspec = WindowsShellEnv {
            comspec: Some(PathBuf::from("cmd.exe")), // relative -- rejected
            ..env
        };
        let exists = exists_set(&["cmd.exe", "/win/System32/cmd.exe"]);
        assert_eq!(
            resolve_windows_shell(&env_no_comspec, exists).unwrap(),
            ResolvedShell::Cmd(fake_path("/win/System32/cmd.exe"))
        );
    }

    #[test]
    fn cmd_apply_args_includes_d_flag() {
        let shell = ResolvedShell::Cmd(fake_path("/win/System32/cmd.exe"));
        let mut cmd = tokio::process::Command::new(shell.program());
        shell.apply_args(&mut cmd, "echo hi");
        let args: Vec<&OsStr> = cmd.as_std().get_args().collect();
        #[cfg(windows)]
        assert_eq!(
            args,
            [
                OsStr::new("/D"),
                OsStr::new("/S"),
                OsStr::new("/C"),
                OsStr::new("\"echo hi\""),
            ]
        );
        #[cfg(not(windows))]
        assert_eq!(
            args,
            [
                OsStr::new("/D"),
                OsStr::new("/S"),
                OsStr::new("/C"),
                OsStr::new("echo hi"),
            ]
        );
    }

    #[test]
    fn powershell_apply_args_propagates_exit_codes() {
        let shell = ResolvedShell::PowerShell(fake_path("/abs/bin/pwsh.exe"));
        let mut cmd = tokio::process::Command::new(shell.program());
        shell.apply_args(&mut cmd, "cargo test");
        let args: Vec<&OsStr> = cmd.as_std().get_args().collect();
        assert_eq!(args[0], OsStr::new("-NoProfile"));
        assert_eq!(args[1], OsStr::new("-NonInteractive"));
        assert_eq!(args[2], OsStr::new("-Command"));
        let script = args[3].to_string_lossy();
        assert!(script.starts_with("$global:LASTEXITCODE = 0\n"), "{script}");
        assert!(script.contains("\ncargo test\n"), "{script}");
        assert!(script.contains("if (-not $?)"), "{script}");
        assert!(!script.contains("elseif ($LASTEXITCODE)"), "{script}");
        assert!(!script.contains("& {"), "{script}");
        assert!(script.contains("exit 1"), "{script}");

        // A trailing comment must stay on the command line, not swallow the
        // exit-code tail.
        let mut commented = tokio::process::Command::new(shell.program());
        shell.apply_args(&mut commented, "Write-Output ok # comment");
        let commented_args: Vec<&OsStr> = commented.as_std().get_args().collect();
        let commented_script = commented_args[3].to_string_lossy();
        assert!(
            commented_script.contains("\nWrite-Output ok # comment\nif (-not $?)"),
            "{commented_script}"
        );
    }

    #[test]
    fn missing_shell_returns_actionable_error() {
        let env = env_with_path("/empty");
        let err = resolve_windows_shell(&env, |_| false).unwrap_err();
        assert!(err.contains("No supported shell"), "{err}");
        assert!(err.contains("Git for Windows"), "{err}");
    }

    #[test]
    fn unix_resolve_shell_is_bash() {
        #[cfg(unix)]
        {
            assert_eq!(
                resolve_shell().unwrap(),
                ResolvedShell::Bash(PathBuf::from("bash"))
            );
        }
    }
}
