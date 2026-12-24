use super::shell::{missing_shell_error, resolve_shell};
use super::structs::{resolve_timeout_secs, BashToolConfig, BashToolParams};
use crate::tools::env_scrub::secret_env_names;
use crate::tools::{tool, ToolResult};
use serde_json::json;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// How much of the captured stdout/stderr to include in a timeout error.
const PARTIAL_OUTPUT_TAIL_CHARS: usize = 8_000;
/// Hard cap on captured stdout/stderr bytes in drain_pipe (keep a tail).
pub(crate) const DRAIN_BUFFER_MAX_BYTES: usize = 64 * 1024;
/// Prefixed onto decoded output when the drain buffer dropped earlier bytes.
pub(crate) fn drain_truncation_marker() -> String {
    format!(
        "…[truncated: earlier output omitted, keeping last {} bytes]…\n",
        DRAIN_BUFFER_MAX_BYTES
    )
}

/// Grace period between SIGTERM and SIGKILL when a [`ProcessGroupGuard`] fires.
#[cfg(unix)]
const DROP_KILL_GRACE: Duration = Duration::from_millis(100);

/// Kills the command's whole process group if it is dropped while armed.
///
/// `execute_command` can be abandoned at any `.await` (the caller's `select!`
/// on a cancel token, an aborted task, a dropped session). Without a guard the
/// future is dropped before `kill_process_group` runs, and because the command
/// runs in its own group, killing bash alone would not reach its children.
/// The guard therefore signals the whole group, bash included, so bash gets
/// the same grace period as its descendants and can run its TERM and EXIT
/// traps. `kill_on_drop` is deliberately not set on unix: it would SIGKILL
/// bash as soon as `child` drops, right after this guard fires, and skip that
/// grace period. Windows uses [`super::job::WindowsJobGuard`] and also keeps
/// `kill_on_drop` so a dropped future still kills the direct child if job
/// attach fails.
/// Drop is synchronous, so SIGTERM is sent immediately and
/// the SIGKILL follows from a short-lived thread, which works even if the
/// runtime is already shutting down.
///
/// Limits of the delayed SIGKILL:
/// - It is lost if the shai process itself exits within the
///   [`DROP_KILL_GRACE`] window, because the thread dies with the process.
///   Bash and its descendants then receive only SIGTERM, so any of them that
///   trap or ignore SIGTERM would survive.
/// - If the group has fully exited and its ID is reused by an unrelated
///   process group within that window, the SIGKILL could hit the new group.
///   This is a theoretical risk: reuse within 100 ms is extremely unlikely.
#[cfg(unix)]
struct ProcessGroupGuard {
    pgid: Option<i32>,
}

#[cfg(unix)]
impl ProcessGroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self {
            pgid: pid.and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 0),
        }
    }

    /// The command finished (or was already killed explicitly): do nothing on drop.
    fn disarm(&mut self) {
        self.pgid = None;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        let Some(pgid) = self.pgid.take() else {
            return;
        };
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
        let escalated = std::thread::Builder::new()
            .name("bash-pgroup-kill".into())
            .spawn(move || {
                // Tests may hold the escalation back until they release it.
                #[cfg(test)]
                if !test_hooks::wait_if_escalation_held(pgid) {
                    std::thread::sleep(DROP_KILL_GRACE);
                }
                #[cfg(not(test))]
                std::thread::sleep(DROP_KILL_GRACE);
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            });
        if escalated.is_err() {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

struct DrainBuf {
    bytes: Vec<u8>,
    truncated: bool,
}

impl DrainBuf {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            truncated: false,
        }
    }
}

pub struct BashTool {
    config: BashToolConfig,
}

impl Default for BashTool {
    fn default() -> Self {
        Self::new()
    }
}

impl BashTool {
    pub fn new() -> Self {
        Self {
            config: BashToolConfig::default(),
        }
    }

    pub fn with_config(config: BashToolConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &BashToolConfig {
        &self.config
    }

    async fn kill_process_group(
        child: &mut tokio::process::Child,
        #[cfg(windows)] job: &super::job::WindowsJobGuard,
    ) {
        #[cfg(unix)]
        {
            if let Some(pid) = child.id() {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGTERM);
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
        }

        #[cfg(windows)]
        {
            // Terminate the whole Job Object tree so descendants holding pipes
            // die immediately; then reap the direct child.
            job.terminate();
        }

        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// Read stdout/stderr into a shared byte buffer so a timeout/cancel can
    /// still report what was emitted before the process was killed.
    /// Bytes are decoded once at snapshot time so multibyte UTF-8 characters
    /// split across read chunks are not corrupted.
    async fn drain_pipe<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
        reader: R,
        buf: Arc<Mutex<DrainBuf>>,
    ) {
        let mut reader = BufReader::new(reader);
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    if let Ok(mut guard) = buf.lock() {
                        guard.bytes.extend_from_slice(&chunk[..n]);
                        // Bound growth: keep only the trailing DRAIN_BUFFER_MAX_BYTES
                        // so a flood cannot exhaust memory.
                        if guard.bytes.len() > DRAIN_BUFFER_MAX_BYTES {
                            let excess = guard.bytes.len() - DRAIN_BUFFER_MAX_BYTES;
                            // Never start the kept tail mid-character: also drop any
                            // UTF-8 continuation bytes (0b10xxxxxx) at the new head.
                            let skip = guard.bytes[excess..]
                                .iter()
                                .take(3)
                                .take_while(|b| (**b & 0xC0) == 0x80)
                                .count();
                            guard.bytes.drain(..excess + skip);
                            guard.truncated = true;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    }

    fn snapshot(buf: &Arc<Mutex<DrainBuf>>) -> String {
        let guard = match buf.lock() {
            Ok(g) => g,
            Err(_) => return String::new(),
        };
        let body = String::from_utf8_lossy(&guard.bytes);
        if guard.truncated {
            format!("{}{}", drain_truncation_marker(), body)
        } else {
            body.into_owned()
        }
    }

    /// Wait briefly for readers after kill; abort any that are still running so
    /// we do not leak JoinHandles/pipe tasks when a descendant holds the fd.
    async fn finish_readers(
        stdout_task: &mut tokio::task::JoinHandle<()>,
        stderr_task: &mut tokio::task::JoinHandle<()>,
        wait: Duration,
    ) {
        let drain = async {
            let _ = (&mut *stdout_task).await;
            let _ = (&mut *stderr_task).await;
        };
        if tokio::time::timeout(wait, drain).await.is_err() {
            stdout_task.abort();
            stderr_task.abort();
            let _ = stdout_task.await;
            let _ = stderr_task.await;
        }
    }

    /// Tail for timeout errors, but keep the drain truncation marker visible
    /// so the agent knows the head was dropped.
    fn tail_keep_marker(s: &str) -> String {
        let marker = drain_truncation_marker();
        match s.strip_prefix(marker.as_str()) {
            Some(rest) => format!(
                "{}{}",
                marker,
                Self::tail_chars(rest, PARTIAL_OUTPUT_TAIL_CHARS)
            ),
            None => Self::tail_chars(s, PARTIAL_OUTPUT_TAIL_CHARS),
        }
    }

    fn tail_chars(s: &str, max: usize) -> String {
        if s.chars().count() <= max {
            return s.to_string();
        }
        let skip = s.chars().count().saturating_sub(max);
        let tailed: String = s.chars().skip(skip).collect();
        format!("…[truncated]…{}", tailed)
    }

    fn format_timeout_error(timeout_secs: u32, stdout: &str, stderr: &str) -> String {
        let mut parts = vec![format!(
            "Command killed after {} seconds. If it legitimately needs longer, re-run with a larger `timeout` (capped by tools.bash.max_timeout_secs).",
            timeout_secs
        )];
        let out = Self::tail_keep_marker(stdout);
        let err = Self::tail_keep_marker(stderr);
        if !out.is_empty() {
            parts.push(format!("--- partial stdout ---\n{}", out));
        }
        if !err.is_empty() {
            parts.push(format!("--- partial stderr ---\n{}", err));
        }
        if out.is_empty() && err.is_empty() {
            parts.push("(no output captured before kill)".to_string());
        }
        parts.join("\n")
    }

    async fn execute_command(
        &self,
        params: &BashToolParams,
        cancel_token: Option<CancellationToken>,
    ) -> Result<(String, String, i32), Box<dyn std::error::Error + Send + Sync>> {
        if params.command.trim().is_empty() {
            return Err("Command cannot be empty".into());
        }

        let effective_timeout = resolve_timeout_secs(params.timeout, &self.config);

        let shell = resolve_shell()
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
        let mut cmd = Command::new(shell.program());
        shell.apply_args(&mut cmd, &params.command);

        if let Some(working_dir) = &params.working_dir {
            // Check before spawn. On Windows a missing cwd makes CreateProcess
            // fail with ERROR_DIRECTORY (os error 267, ErrorKind::NotADirectory),
            // which must not be reported as a missing shell.
            if !Path::new(working_dir).is_dir() {
                return Err(format!("working directory does not exist: {working_dir}").into());
            }
            cmd.current_dir(working_dir);
        }

        // Provider keys are exported into our env; don't hand them to the model.
        for name in secret_env_names() {
            cmd.env_remove(name);
        }

        for (key, value) in &params.env {
            cmd.env(key, value);
        }

        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());

        // Unix: `ProcessGroupGuard` (no `kill_on_drop`, so bash can run its
        // TERM trap). Windows keeps `kill_on_drop` so a dropped future still
        // kills the direct child. Attach failure kills the suspended child
        // immediately rather than resuming it. Other targets
        // use kill_on_drop as the only abandoned-future cleanup.
        #[cfg(not(unix))]
        cmd.kill_on_drop(true);

        #[cfg(unix)]
        cmd.process_group(0);

        // Start suspended so the shell cannot spawn descendants before it is
        // assigned to the Job Object.
        #[cfg(windows)]
        cmd.creation_flags(super::job::CREATE_SUSPENDED);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                // A missing cwd can surface as NotFound on Unix or
                // NotADirectory (ERROR_DIRECTORY) on Windows. Only a missing
                // shell executable should become missing_shell_error().
                if let Some(dir) = params.working_dir.as_deref() {
                    if !Path::new(dir).is_dir() {
                        return Err(format!("working directory does not exist: {dir}").into());
                    }
                }
                if err.kind() == ErrorKind::NotFound {
                    return Err(missing_shell_error().into());
                }
                return Err(err.into());
            }
        };
        // Declared after `child` so the guard drops first and tears down the
        // whole process group / job before `child` is dropped.
        #[cfg(unix)]
        let mut group_guard = ProcessGroupGuard::new(child.id());
        #[cfg(unix)]
        if group_guard.pgid.is_none() {
            // Backstop, unreachable in practice (`child.id()` is only None once
            // the child is reaped): without a group ID the guard cannot signal
            // anything on drop, so make sure bash itself is killed.
            let _ = child.start_kill();
        }
        // Declared after `child` so it drops first and closes the job (killing
        // the tree while still armed). The child is still suspended here: if
        // attach fails, kill it instead of resuming an untracked process.
        // `kill_on_drop` remains a backstop if this future is dropped.
        #[cfg(windows)]
        let mut job_guard = match super::job::WindowsJobGuard::attach(&child) {
            Ok(guard) => guard,
            Err(err) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err(err.into());
            }
        };
        #[cfg(windows)]
        {
            let resumed = child.id().is_some_and(super::job::resume_suspended_threads);
            if !resumed {
                job_guard.terminate();
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err("failed to resume suspended Windows shell".into());
            }
        }

        // Test hook: simulate an error on one of the `?` paths after spawn.
        #[cfg(all(test, unix))]
        test_hooks::fail_after_spawn_if_requested(params.working_dir.as_deref()).await?;

        let stdout_buf = Arc::new(Mutex::new(DrainBuf::new()));
        let stderr_buf = Arc::new(Mutex::new(DrainBuf::new()));

        let stdout = child.stdout.take().ok_or("Failed to capture stdout")?;
        let stderr = child.stderr.take().ok_or("Failed to capture stderr")?;
        let mut stdout_task = {
            let buf = stdout_buf.clone();
            tokio::spawn(async move {
                Self::drain_pipe(stdout, buf).await;
            })
        };
        let mut stderr_task = {
            let buf = stderr_buf.clone();
            tokio::spawn(async move {
                Self::drain_pipe(stderr, buf).await;
            })
        };

        let cancel_future = async {
            if let Some(token) = cancel_token {
                token.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let timeout_future = async {
            if let Some(timeout_secs) = effective_timeout {
                tokio::time::sleep(Duration::from_secs(timeout_secs as u64)).await;
                Some(timeout_secs)
            } else {
                std::future::pending::<Option<u32>>().await
            }
        };

        tokio::select! {
            wait_result = child.wait() => {
                let exit_status = wait_result?;
                // Normal exit: leave any intentionally backgrounded children alone.
                #[cfg(unix)]
                group_guard.disarm();
                #[cfg(windows)]
                job_guard.disarm();
                // Process exited: wait for readers to finish draining the pipes.
                // Still bound the wait so a leaked descendant cannot hang us forever.
                Self::finish_readers(&mut stdout_task, &mut stderr_task, Duration::from_millis(200)).await;
                let exit_code = exit_status.code().unwrap_or(-1);
                Ok((Self::snapshot(&stdout_buf), Self::snapshot(&stderr_buf), exit_code))
            }
            _ = cancel_future => {
                Self::kill_process_group(
                    &mut child,
                    #[cfg(windows)]
                    &job_guard,
                )
                .await;
                #[cfg(unix)]
                group_guard.disarm();
                #[cfg(windows)]
                job_guard.disarm();
                Self::finish_readers(&mut stdout_task, &mut stderr_task, Duration::from_millis(200)).await;
                Err("Command was cancelled by user".into())
            }
            timed_out = timeout_future => {
                let timeout_secs = timed_out.expect("timeout_future only completes with Some");
                Self::kill_process_group(
                    &mut child,
                    #[cfg(windows)]
                    &job_guard,
                )
                .await;
                #[cfg(unix)]
                group_guard.disarm();
                #[cfg(windows)]
                job_guard.disarm();
                Self::finish_readers(&mut stdout_task, &mut stderr_task, Duration::from_millis(200)).await;
                let stdout_output = Self::snapshot(&stdout_buf);
                let stderr_output = Self::snapshot(&stderr_buf);
                Err(Self::format_timeout_error(timeout_secs, &stdout_output, &stderr_output).into())
            }
        }
    }
}

#[tool(name = "bash", description = r#"
Executes shell commands within the user's environment. This tool is powerful and requires careful handling to ensure safety and predictability. It is your primary tool for compiling code, running tests, and managing version control with git.

SECURITY WARNING:
 - You are operating in a live user environment without a sandbox.
 - NEVER execute commands that could have unintended consequences, such as deleting files (rm), modifying system-wide configurations, or installing software without explicit, step-by-step user consent.
- When in doubt, ask the user for confirmation before proceeding with any command that modifies the file system.

Timeouts:
- Default timeout is 300 seconds when `timeout` is omitted (configurable via agent `tools.bash.default_timeout_secs`).
- Pass `timeout` (seconds) to override; values above `tools.bash.max_timeout_secs` (default 1800) are capped.
- `timeout: 0` is ignored (uses the agent default). Unlimited runs are operator-config only (`tools.bash.default_timeout_secs = 0`).
- On timeout the process is killed and any partial stdout/stderr captured so far is returned.

Development Workflow:
- Compiling and Building: Frequently use this tool to run build commands (e.g., make, npm run build, cargo build) to validate your changes and ensure the code compiles successfully.
- Running Tests: After making changes, always run the project's test suite (e.g., npm test, pytest, cargo test) to verify that your changes haven't introduced any regressions.

Usage Guidelines:
- this tool always runs from the same path. If you need to execute command in another directory, chain the commands with && for instance "cd subcrate && cargo test"
- Do NOT use bash for file operations that have dedicated tools:
  - Use `read` instead of `cat`, `less`, `head`, `tail`, or `bat`
  - Use `find` instead of `grep` or `find` commands
  - Use `ls` instead of `ls` or `dir` commands
  - Use `edit` instead of `sed`, `awk`, or `perl` for file modifications
  - Use `write` instead of redirect operators (`>`, `>>`)
- Use bash only for compiling, testing, running scripts, git operations, and other commands without a dedicated tool.
- Always provide a clear, concise description of the command's purpose for the user.
- Chain commands using && to ensure that subsequent commands only run if the previous ones succeed.
- Enclose file paths and arguments in double quotes (") to handle spaces and special characters correctly.

Examples:
- Good: cargo build (Compiles the project)
- Good: npm test (Runs the test suite)
- Good: git status (Checks the repository status)
- Good: git add . && git commit -m "feat: Implement the new feature" (Stages and commits changes)
- DANGEROUS: rm -rf / (Deletes the root directory)
- DANGEROUS: curl http://example.com/install.sh | sh (Executes a script from the internet without inspection)
"#, capabilities = [ToolCapability::Read, ToolCapability::Write, ToolCapability::Network])]
impl BashTool {
    async fn execute(
        &self,
        params: BashToolParams,
        cancel_token: Option<CancellationToken>,
    ) -> ToolResult {
        let start_time = Instant::now();
        let effective_timeout = resolve_timeout_secs(params.timeout, &self.config);

        match self.execute_command(&params, cancel_token).await {
            Ok((stdout, stderr, exit_code)) => {
                let execution_time = start_time.elapsed();
                let mut metadata = HashMap::new();

                metadata.insert("command".to_string(), json!(params.command));
                metadata.insert("exit_code".to_string(), json!(exit_code));
                metadata.insert(
                    "execution_time_ms".to_string(),
                    json!(execution_time.as_millis()),
                );
                match effective_timeout {
                    Some(t) => metadata.insert("timeout".to_string(), json!(t)),
                    None => metadata.insert("timeout".to_string(), json!("none")),
                };
                metadata.insert("success".to_string(), json!(exit_code == 0));

                if let Some(working_dir) = &params.working_dir {
                    metadata.insert("working_dir".to_string(), json!(working_dir));
                }

                if !params.env.is_empty() {
                    metadata.insert("env_vars".to_string(), json!(params.env));
                }

                let has_stderr = !stderr.is_empty();
                if has_stderr {
                    metadata.insert("has_stderr".to_string(), json!(true));
                    metadata.insert("stderr_length".to_string(), json!(stderr.len()));
                }

                let error_message = if exit_code != 0 && has_stderr {
                    Some(format!(
                        "Command failed with exit code {}: {}",
                        exit_code, stderr
                    ))
                } else if exit_code != 0 {
                    Some(format!("Command failed with exit code {}", exit_code))
                } else {
                    None
                };

                let output = if stderr.is_empty() {
                    stdout
                } else if stdout.is_empty() {
                    stderr
                } else {
                    format!("{}\n--- STDERR ---\n{}", stdout, stderr)
                };

                if exit_code == 0 {
                    ToolResult::Success {
                        output,
                        metadata: Some(metadata),
                    }
                } else {
                    ToolResult::Error {
                        error: error_message.unwrap_or_else(|| {
                            format!("Command failed with exit code {}", exit_code)
                        }),
                        metadata: Some(metadata),
                    }
                }
            }
            Err(e) => {
                let execution_time = start_time.elapsed();
                let mut metadata = HashMap::new();

                metadata.insert("command".to_string(), json!(params.command));
                metadata.insert(
                    "execution_time_ms".to_string(),
                    json!(execution_time.as_millis()),
                );
                match effective_timeout {
                    Some(t) => metadata.insert("timeout".to_string(), json!(t)),
                    None => metadata.insert("timeout".to_string(), json!("none")),
                };
                metadata.insert("success".to_string(), json!(false));
                metadata.insert(
                    "timed_out".to_string(),
                    json!(e.to_string().contains("killed after")),
                );

                ToolResult::Error {
                    error: e.to_string(),
                    metadata: Some(metadata),
                }
            }
        }
    }
}

/// Test-only hooks, keyed by the command's process-group ID or working
/// directory so tests running in parallel do not affect each other.
#[cfg(all(test, unix))]
pub(super) mod test_hooks {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::{Duration, Instant};

    type Gate = Arc<(Mutex<bool>, Condvar)>;

    fn gates() -> &'static Mutex<HashMap<i32, Gate>> {
        static GATES: OnceLock<Mutex<HashMap<i32, Gate>>> = OnceLock::new();
        GATES.get_or_init(Default::default)
    }

    /// Longest a held escalation waits for its release before escalating anyway.
    const HELD_ESCALATION_LIMIT: Duration = Duration::from_secs(10);

    /// Holds back the guard's SIGKILL escalation for `pgid` until the returned
    /// guard is released or dropped (or [`HELD_ESCALATION_LIMIT`] passes).
    pub(crate) fn hold_escalation(pgid: i32) -> EscalationHold {
        let gate: Gate = Arc::new((Mutex::new(false), Condvar::new()));
        gates().lock().unwrap().insert(pgid, gate);
        EscalationHold { pgid }
    }

    pub(crate) struct EscalationHold {
        pgid: i32,
    }

    impl EscalationHold {
        pub(crate) fn release(self) {}
    }

    impl Drop for EscalationHold {
        fn drop(&mut self) {
            if let Some(gate) = gates().lock().unwrap().remove(&self.pgid) {
                *gate.0.lock().unwrap() = true;
                gate.1.notify_all();
            }
        }
    }

    /// Called on the escalation thread. Returns true if an escalation hold for
    /// `pgid` was waited on (released or timed out), so the caller skips the
    /// normal grace sleep.
    pub(super) fn wait_if_escalation_held(pgid: i32) -> bool {
        let Some(gate) = gates().lock().unwrap().get(&pgid).cloned() else {
            return false;
        };
        let deadline = Instant::now() + HELD_ESCALATION_LIMIT;
        let mut released = gate.0.lock().unwrap();
        while !*released {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            released = gate.1.wait_timeout(released, deadline - now).unwrap().0;
        }
        true
    }

    fn fail_dirs() -> &'static Mutex<Vec<PathBuf>> {
        static DIRS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
        DIRS.get_or_init(Default::default)
    }

    const FAIL_AFTER_SPAWN_MARKER: &str = ".shai-test-fail-after-spawn";

    /// Makes `execute_command` return an error right after spawning, once the
    /// test creates the "go" file in `dir` (so the test can first record PIDs).
    pub(crate) fn fail_after_spawn_when_released(dir: &Path) {
        fail_dirs().lock().unwrap().push(dir.to_path_buf());
    }

    pub(super) async fn fail_after_spawn_if_requested(
        dir: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let Some(dir) = dir.map(Path::new) else {
            return Ok(());
        };
        if !fail_dirs().lock().unwrap().iter().any(|d| d == dir) {
            return Ok(());
        }
        let go = dir.join(FAIL_AFTER_SPAWN_MARKER);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !go.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Err("test hook: forced error after spawn".into())
    }
}
