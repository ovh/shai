use super::bash::BashTool;
use super::structs::{resolve_timeout_secs, BashToolConfig, BashToolParams};
use crate::tools::{Tool, ToolCapability};
use serde_json::json;
use shai_llm::ToolDescription;
use std::collections::HashMap;
use std::time::Instant;

fn error_text(result: &crate::tools::types::ToolResult) -> String {
    match result {
        crate::tools::types::ToolResult::Error { error, .. } => error.clone(),
        other => format!("{:?}", other),
    }
}

/// Own working directory for bash tests so children never inherit a deleted
/// process cwd. Runner tests `set_current_dir` into a `TempDir` that is later
/// dropped; a child with `working_dir: None` then prints
/// `shell-init: error retrieving current directory` on stderr, which the tool
/// appends after stdout (breaking exact-output assertions in the full lib suite).
/// Keep the returned `TempDir` alive for the whole test.
fn isolated_dir() -> (tempfile::TempDir, Option<String>) {
    let dir = tempfile::TempDir::new().expect("temp working dir");
    let path = dir.path().to_string_lossy().into_owned();
    (dir, Some(path))
}

/// Char-boundary-safe excerpt around stderr pollution (usually appended at the end).
#[cfg(unix)]
fn deleted_cwd_pollution_snippet(output: &str) -> String {
    const RADIUS: usize = 120;
    const NEEDLES: [&str; 2] = [
        "shell-init: error retrieving current directory",
        "\n--- STDERR ---\n",
    ];
    let at = NEEDLES
        .iter()
        .find_map(|needle| output.find(needle))
        .unwrap_or_else(|| output.len().saturating_sub(RADIUS));
    let lo_target = at.saturating_sub(RADIUS);
    let hi_target = (at + RADIUS).min(output.len());
    let lo = (0..=lo_target)
        .rev()
        .find(|&i| output.is_char_boundary(i))
        .unwrap_or(0);
    let hi = (hi_target..=output.len())
        .find(|&i| output.is_char_boundary(i))
        .unwrap_or(output.len());
    let mut snippet = String::new();
    if lo > 0 {
        snippet.push_str("...");
    }
    snippet.push_str(&output[lo..hi]);
    if hi < output.len() {
        snippet.push_str("...");
    }
    snippet
}

/// These commands are stdout-only; stderr appended by the tool means the child
/// inherited a bad cwd (see `isolated_dir`).
#[cfg(unix)]
fn assert_no_deleted_cwd_pollution(output: &str) {
    assert!(
        !output.contains("shell-init: error retrieving current directory"),
        "bash child inherited a deleted process cwd: {}",
        deleted_cwd_pollution_snippet(output)
    );
    assert!(
        !output.contains("\n--- STDERR ---\n"),
        "unexpected stderr on a stdout-only command: {}",
        deleted_cwd_pollution_snippet(output)
    );
}

#[test]
fn test_bash_tool_permissions() {
    let tool = BashTool::new();
    let perms = tool.capabilities();
    assert!(perms.contains(&ToolCapability::Read));
    assert!(perms.contains(&ToolCapability::Write));
    assert!(perms.contains(&ToolCapability::Network));
    assert_eq!(perms.len(), 3);
}

#[tokio::test]
async fn test_bash_tool_creation() {
    let tool = BashTool::new();
    assert_eq!(&tool.name(), "bash");
    assert!(!tool.description().is_empty());
}

#[tokio::test]
async fn missing_working_dir_is_not_reported_as_missing_shell() {
    let tool = BashTool::new();
    let missing = std::env::temp_dir().join("shai-bash-missing-working-dir-9f3c2a");
    let _ = std::fs::remove_dir_all(&missing);
    assert!(!missing.exists());
    let params = BashToolParams {
        command: "echo hello".to_string(),
        timeout: Some(10),
        working_dir: Some(missing.to_string_lossy().into_owned()),
        env: HashMap::new(),
    };
    let result = Tool::execute(&tool, params, None).await;
    let err = error_text(&result);
    assert!(
        !err.contains("No supported shell"),
        "missing working_dir was reported as a missing shell: {err}"
    );
    assert!(
        err.contains("working directory does not exist"),
        "expected a working-directory error, got: {err}"
    );
}

#[tokio::test]
async fn test_bash_tool_execution() {
    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::new();
    let params = BashToolParams {
        command: "echo hello".to_string(),
        timeout: Some(30),
        working_dir: wd,
        env: HashMap::new(),
    };

    let result = Tool::execute(&tool, params, None).await;
    assert!(result.is_success());
    if let crate::tools::types::ToolResult::Success { output, metadata } = result {
        assert!(output.contains("hello"));
        let metadata = metadata.unwrap();
        assert_eq!(metadata["exit_code"], json!(0));
        assert_eq!(metadata["success"], json!(true));
        assert_eq!(metadata["timeout"], json!(30));
    } else {
        panic!("Expected success result");
    }
}

#[tokio::test]
async fn test_timeout_keeps_partial_stdout() {
    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::new();
    let params = BashToolParams {
        command: "echo PARTIAL_MARKER; sleep 5".to_string(),
        timeout: Some(1),
        working_dir: wd,
        env: HashMap::new(),
    };

    let started = Instant::now();
    let result = Tool::execute(&tool, params, None).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed.as_secs() < 4,
        "should have timed out well before sleep 5 finished, took {:?}",
        elapsed
    );
    assert!(
        result.is_error(),
        "expected timeout error, got {:?}",
        result
    );
    let err = error_text(&result);
    assert!(
        err.contains("killed after 1 seconds") || err.contains("killed after 1 second"),
        "missing kill message: {}",
        err
    );
    assert!(
        err.contains("PARTIAL_MARKER"),
        "partial stdout was lost: {}",
        err
    );
    assert!(
        err.contains("re-run with a larger `timeout`"),
        "missing hint: {}",
        err
    );
    assert!(
        !err.to_lowercase().contains("nohup"),
        "must not suggest nohup: {}",
        err
    );
    assert!(
        !err.contains("timeout: 0"),
        "must not tell the model to pass timeout:0: {}",
        err
    );
}

#[tokio::test]
async fn test_omitted_timeout_uses_default_from_config() {
    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::with_config(BashToolConfig {
        default_timeout_secs: 1,
        max_timeout_secs: 1800,
    });
    let params = BashToolParams {
        command: "echo BEFORE; sleep 5".to_string(),
        timeout: None,
        working_dir: wd,
        env: HashMap::new(),
    };
    let result = Tool::execute(&tool, params, None).await;
    assert!(result.is_error());
    let err = error_text(&result);
    assert!(err.contains("killed after 1"), "{}", err);
    assert!(err.contains("BEFORE"), "partial output lost: {}", err);
}

#[tokio::test]
async fn test_model_timeout_zero_uses_default_not_unlimited() {
    // A model passing timeout:0 must not disable the hang fix.
    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::with_config(BashToolConfig {
        default_timeout_secs: 1,
        max_timeout_secs: 1800,
    });
    let params = BashToolParams {
        command: "echo ZERO_IGNORED; sleep 5".to_string(),
        timeout: Some(0),
        working_dir: wd,
        env: HashMap::new(),
    };
    let started = Instant::now();
    let result = Tool::execute(&tool, params, None).await;
    assert!(
        started.elapsed().as_secs() < 4,
        "timeout:0 from model must not run unlimited"
    );
    assert!(result.is_error(), "{:?}", result);
    let err = error_text(&result);
    assert!(err.contains("killed after 1"), "{}", err);
    assert!(err.contains("ZERO_IGNORED"), "{}", err);
}

#[tokio::test]
async fn test_max_timeout_caps_huge_value() {
    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::with_config(BashToolConfig {
        default_timeout_secs: 300,
        max_timeout_secs: 1,
    });
    let params = BashToolParams {
        command: "echo CAPPED; sleep 5".to_string(),
        timeout: Some(99999),
        working_dir: wd,
        env: HashMap::new(),
    };
    let started = Instant::now();
    let result = Tool::execute(&tool, params, None).await;
    assert!(started.elapsed().as_secs() < 4);
    assert!(result.is_error());
    let err = error_text(&result);
    assert!(err.contains("killed after 1"), "{}", err);
    assert!(err.contains("CAPPED"), "{}", err);
    if let crate::tools::types::ToolResult::Error { metadata, .. } = result {
        assert_eq!(metadata.unwrap()["timeout"], json!(1));
    }
}

// python3 flood helpers: keep on unix (Windows runners may lack `python3` on PATH).
#[cfg(unix)]
#[tokio::test]
async fn test_drain_buffer_bounded_under_flood() {
    // Flooding stdout must not grow the drain buffer without bound.
    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::with_config(BashToolConfig {
        default_timeout_secs: 5,
        max_timeout_secs: 5,
    });
    let params = BashToolParams {
        command: r#"python3 -c "import sys; sys.stdout.buffer.write(b'x'*200000); sys.stdout.buffer.flush(); import time; time.sleep(5)""#.to_string(),
        timeout: Some(1),
        working_dir: wd,
        env: HashMap::new(),
    };
    let started = Instant::now();
    let result = Tool::execute(&tool, params, None).await;
    assert!(
        started.elapsed().as_secs() < 4,
        "flood+timeout should still finish quickly"
    );
    assert!(result.is_error(), "{:?}", result);
    let err = error_text(&result);
    assert!(err.contains("killed after"), "{}", err);
    // Assert truncation actually happened on the flood.
    assert!(
        err.contains("truncated: earlier output omitted"),
        "flood >64KiB must report truncation: {}",
        &err[..err.len().min(300)]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_drain_truncation_keeps_utf8_char_boundary() {
    // 30000 x 3-byte '€' = 90000 bytes; excess (24464) is not a
    // multiple of 3, so a naive cut would start mid-character.
    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::new();
    let params = BashToolParams {
        command: r#"python3 -c "import sys; sys.stdout.buffer.write('\u20ac'.encode()*30000); sys.stdout.buffer.flush()""#.to_string(),
        timeout: Some(30),
        working_dir: wd,
        env: HashMap::new(),
    };
    let result = Tool::execute(&tool, params, None).await;
    assert!(result.is_success(), "{:?}", result);
    if let crate::tools::types::ToolResult::Success { output, .. } = result {
        assert_no_deleted_cwd_pollution(&output);
        // Expected marker written out independently of drain_truncation_marker(),
        // so a regression in the production formatter cannot pass this test.
        assert_eq!(super::bash::DRAIN_BUFFER_MAX_BYTES, 65536);
        const EXPECTED_MARKER: &str =
            "\u{2026}[truncated: earlier output omitted, keeping last 65536 bytes]\u{2026}\n";
        let body = output
            .strip_prefix(EXPECTED_MARKER)
            .expect("successful output over cap must carry the truncation marker");
        assert!(!body.contains('\u{FFFD}'), "tail started mid-character");
        assert!(body.chars().all(|c| c == '€'));
        assert!(body.len() <= 64 * 1024);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn test_drain_truncation_marker_on_success_over_cap() {
    // A successful command >64KiB must keep the tail, drop the head,
    // and surface a clear truncation marker (not silent).
    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::new();
    let params = BashToolParams {
        command: r#"python3 -c "
import sys
head = b'HEAD_UNIQUE_MARKER'
tail = b'TAIL_UNIQUE_MARKER'
# 80 KiB of filler between head and tail so the 64 KiB cap must drop the head.
sys.stdout.buffer.write(head + b'x'*(80*1024) + tail)
sys.stdout.buffer.flush()
""#
        .to_string(),
        timeout: Some(30),
        working_dir: wd,
        env: HashMap::new(),
    };
    let result = Tool::execute(&tool, params, None).await;
    assert!(result.is_success(), "{:?}", result);
    if let crate::tools::types::ToolResult::Success { output, .. } = result {
        assert_no_deleted_cwd_pollution(&output);
        assert!(
            output.contains("truncated: earlier output omitted"),
            "missing truncation marker: {}",
            &output[..output.len().min(200)]
        );
        assert!(
            output.contains("TAIL_UNIQUE_MARKER"),
            "tail of flood must be kept"
        );
        assert!(
            !output.contains("HEAD_UNIQUE_MARKER"),
            "head must have been dropped by the 64 KiB cap"
        );
        // Marker + at most 64KiB body (UTF-8 ASCII here) -- allow small slack for marker.
        assert!(
            output.len() <= 64 * 1024 + 200,
            "output should stay near the cap, got {}",
            output.len()
        );
    }
}

#[test]
fn test_resolve_timeout_helpers_exported() {
    let cfg = BashToolConfig::default();
    assert_eq!(resolve_timeout_secs(None, &cfg), Some(300));
    assert_eq!(resolve_timeout_secs(Some(0), &cfg), Some(300));
}

#[cfg(unix)]
#[tokio::test]
async fn test_utf8_multibyte_split_across_8kb_boundary() {
    // Force a 3-byte UTF-8 codepoint (€ = e2 82 ac) to straddle the
    // 8192-byte read boundary so per-chunk decoding would corrupt it.
    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::new();
    let params = BashToolParams {
        command: r#"python3 -c "
import sys
# 8191 ASCII bytes fill the first read leaving 1 byte free; then a 3-byte euro
# starts in that last byte and finishes in the next read.
sys.stdout.buffer.write(b'a'*8191 + '\u20ac'.encode('utf-8')*2000)
sys.stdout.buffer.flush()
""#
        .to_string(),
        timeout: Some(15),
        working_dir: wd,
        env: HashMap::new(),
    };
    let result = Tool::execute(&tool, params, None).await;
    assert!(result.is_success(), "{:?}", result);
    if let crate::tools::types::ToolResult::Success { output, .. } = result {
        assert_no_deleted_cwd_pollution(&output);
        assert!(
            !output.contains('\u{FFFD}'),
            "replacement char present: corrupted UTF-8 across chunk boundary"
        );
        assert!(output.starts_with(&"a".repeat(8191)));
        let euros: String = output.chars().skip(8191).collect();
        assert_eq!(euros.chars().count(), 2000);
        assert!(euros.chars().all(|c| c == '€'), "unexpected char after pad");
    }
}

#[tokio::test]
async fn test_secret_env_vars_not_inherited() {
    // Unique names: the process env is shared with tests running in parallel.
    const SECRET: &str = "SHAI_TEST_SCRUB_FOO_API_KEY";
    const PLAIN: &str = "SHAI_TEST_SCRUB_PLAIN";
    const DB_URL: &str = "SHAI_TEST_SCRUB_DB_URL";
    const PLAIN_URL: &str = "SHAI_TEST_SCRUB_PLAIN_URL";
    std::env::set_var(SECRET, "sk-should-not-leak");
    std::env::set_var(PLAIN, "kept");
    std::env::set_var(DB_URL, "postgres://app:pw-should-not-leak@db/app");
    std::env::set_var(PLAIN_URL, "https://example.com/v1");

    let (_wd_guard, wd) = isolated_dir();
    let tool = BashTool::new();
    let params = BashToolParams {
        command: "env".to_string(),
        timeout: Some(15),
        working_dir: wd,
        env: HashMap::new(),
    };
    let result = Tool::execute(&tool, params, None).await;
    // env_remove applies to the child only; the shai process keeps its env.
    let parent_still_has_it = std::env::var(SECRET).is_ok();
    for name in [SECRET, PLAIN, DB_URL, PLAIN_URL] {
        std::env::remove_var(name);
    }
    assert!(parent_still_has_it);

    assert!(result.is_success(), "{:?}", result);
    if let crate::tools::types::ToolResult::Success { output, .. } = result {
        assert!(!output.contains(SECRET), "secret var leaked: {output}");
        assert!(!output.contains("sk-should-not-leak"));
        assert!(output.lines().any(|l| l.starts_with("PATH=")), "{output}");
        assert!(output.contains("SHAI_TEST_SCRUB_PLAIN=kept"), "{output}");
        assert!(!output.contains("pw-should-not-leak"), "url creds leaked");
        assert!(
            output.contains("SHAI_TEST_SCRUB_PLAIN_URL=https://example.com/v1"),
            "{output}"
        );
    }
}

// --- cancellation must take the whole process group down (unix) -------------

#[cfg(unix)]
mod cancel_kills_group {
    use super::*;
    use crate::tools::test_proc::{process_is_alive as is_alive, KillRecorded};
    use crate::tools::types::ToolResult;
    use std::path::Path;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    /// bash (leader) -> sh (child) -> sleep (grandchild), plus a direct sleep.
    /// Each PID is written to its own file in `dir`.
    const GROUP_CMD: &str = "echo $$ > leader.pid; \
         sh -c 'echo $$ > child.pid; sleep 60 & echo $! > grandchild.pid; wait' & \
         sleep 60 & echo $! > sibling.pid; \
         wait";
    /// Same tree, but every process ignores SIGTERM, so only SIGKILL ends it.
    const GROUP_CMD_IGNORE_TERM: &str = "trap '' TERM; echo $$ > leader.pid; \
         sh -c 'trap \"\" TERM; echo $$ > child.pid; sleep 60 & echo $! > grandchild.pid; wait' & \
         sleep 60 & echo $! > sibling.pid; \
         wait";
    const PID_FILES: [&str; 4] = ["leader.pid", "child.pid", "grandchild.pid", "sibling.pid"];

    fn params(dir: &Path, command: &str) -> BashToolParams {
        BashToolParams {
            command: command.to_string(),
            timeout: Some(90),
            working_dir: Some(dir.to_string_lossy().into_owned()),
            env: HashMap::new(),
        }
    }

    async fn read_pids(dir: &Path) -> Vec<i32> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pids: Vec<i32> = PID_FILES
                .iter()
                .filter_map(|f| std::fs::read_to_string(dir.join(f)).ok())
                .filter_map(|s| s.trim().parse().ok())
                .collect();
            if pids.len() == PID_FILES.len() {
                return pids;
            }
            assert!(Instant::now() < deadline, "children never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn read_pids_named(dir: &Path, files: &[&str]) -> Vec<i32> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pids: Vec<i32> = files
                .iter()
                .filter_map(|f| std::fs::read_to_string(dir.join(f)).ok())
                .filter_map(|s| s.trim().parse().ok())
                .collect();
            if pids.len() == files.len() {
                return pids;
            }
            assert!(Instant::now() < deadline, "children never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn assert_all_dead(pids: &[i32]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let alive: Vec<i32> = pids.iter().copied().filter(|p| is_alive(*p)).collect();
            if alive.is_empty() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "processes survived cancellation: {alive:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn cancel_token_kills_group_including_grandchildren() {
        let dir = tempfile::TempDir::new().unwrap();
        let token = CancellationToken::new();
        let tool = BashTool::new();
        let p = params(dir.path(), GROUP_CMD);
        let run = tokio::spawn({
            let token = token.clone();
            async move { Tool::execute(&tool, p, Some(token)).await }
        });
        let pids = read_pids(dir.path()).await;
        let _cleanup = KillRecorded(pids.clone());
        token.cancel();
        let result = run.await.unwrap();
        assert!(matches!(result, ToolResult::Error { .. }), "{result:?}");
        assert_all_dead(&pids).await;
    }

    #[tokio::test]
    async fn dropping_the_future_kills_group_including_grandchildren() {
        let dir = tempfile::TempDir::new().unwrap();
        let tool = BashTool::new();
        let p = params(dir.path(), GROUP_CMD);
        let mut fut = Box::pin(Tool::execute(&tool, p, None));
        let pids = tokio::select! {
            _ = &mut fut => panic!("command should still be running"),
            pids = read_pids(dir.path()) => pids,
        };
        let _cleanup = KillRecorded(pids.clone());
        drop(fut);
        assert_all_dead(&pids).await;
    }

    #[tokio::test]
    async fn aborting_the_task_kills_group_including_grandchildren() {
        let dir = tempfile::TempDir::new().unwrap();
        let tool = BashTool::new();
        let p = params(dir.path(), GROUP_CMD);
        let run = tokio::spawn(async move { Tool::execute(&tool, p, None).await });
        let pids = read_pids(dir.path()).await;
        let _cleanup = KillRecorded(pids.clone());
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        assert_all_dead(&pids).await;
    }

    #[test]
    fn dropping_the_runtime_kills_group_including_grandchildren() {
        let dir = tempfile::TempDir::new().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let tool = BashTool::new();
        let p = params(dir.path(), GROUP_CMD);
        rt.spawn(async move { Tool::execute(&tool, p, None).await });
        let pids = rt.block_on(read_pids(dir.path()));
        let _cleanup = KillRecorded(pids.clone());
        drop(rt);
        let check = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        check.block_on(assert_all_dead(&pids));
    }

    #[tokio::test]
    async fn dropping_the_future_kills_group_that_ignores_sigterm() {
        let dir = tempfile::TempDir::new().unwrap();
        let tool = BashTool::new();
        let p = params(dir.path(), GROUP_CMD_IGNORE_TERM);
        let mut fut = Box::pin(Tool::execute(&tool, p, None));
        let pids = tokio::select! {
            _ = &mut fut => panic!("command should still be running"),
            pids = read_pids(dir.path()) => pids,
        };
        let _cleanup = KillRecorded(pids.clone());
        // Sanity: the tree really ignores SIGTERM, so survival would prove
        // the SIGKILL escalation never ran.
        unsafe { libc::kill(pids[3], libc::SIGTERM) };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(is_alive(pids[3]), "sleep did not ignore SIGTERM");
        drop(fut);
        assert_all_dead(&pids).await;
    }

    #[tokio::test]
    async fn dropping_the_future_lets_bash_run_its_term_trap() {
        // bash must get the SIGTERM grace period, not an immediate SIGKILL,
        // so its TERM trap runs and writes the marker.
        //
        // The trap waits 25 ms before writing, so an immediate SIGKILL (as
        // `kill_on_drop` would send) lands before the marker. The guard's
        // SIGKILL escalation is held back by the test until the marker
        // appears, so the result does not depend on bash being scheduled
        // within the production 100 ms grace period. The production
        // escalation is covered by the other tests, in particular
        // `dropping_the_future_kills_group_that_ignores_sigterm`.
        let dir = tempfile::TempDir::new().unwrap();
        let tool = BashTool::new();
        let p = BashToolParams {
            command: "trap 'sleep 0.025; echo done > term.marker' TERM; echo $$ > leader.pid; sleep 60 & echo $! > sibling.pid; wait"
                .to_string(),
            timeout: Some(90),
            working_dir: Some(dir.path().to_string_lossy().into_owned()),
            env: HashMap::new(),
        };
        let mut fut = Box::pin(Tool::execute(&tool, p, None));
        let pids = tokio::select! {
            _ = &mut fut => panic!("command should still be running"),
            pids = read_pids_named(dir.path(), &["leader.pid", "sibling.pid"]) => pids,
        };
        let _cleanup = KillRecorded(pids.clone());
        let hold = crate::tools::bash::bash::test_hooks::hold_escalation(pids[0]);
        drop(fut);
        let marker = dir.path().join("term.marker");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker.exists() {
            assert!(
                Instant::now() < deadline,
                "bash did not run its TERM trap before exiting"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        hold.release();
        assert_all_dead(&pids).await;
    }

    #[tokio::test]
    async fn error_after_spawn_kills_group() {
        // An error on one of the `?` paths after spawn returns from
        // `execute_command` with the guard still armed, so the group is killed.
        let dir = tempfile::TempDir::new().unwrap();
        crate::tools::bash::bash::test_hooks::fail_after_spawn_when_released(dir.path());
        let tool = BashTool::new();
        let p = params(dir.path(), GROUP_CMD);
        let mut fut = Box::pin(Tool::execute(&tool, p, None));
        let pids = tokio::select! {
            r = &mut fut => panic!("command ended before its PIDs were recorded: {r:?}"),
            pids = read_pids(dir.path()) => pids,
        };
        let _cleanup = KillRecorded(pids.clone());
        std::fs::write(dir.path().join(".shai-test-fail-after-spawn"), b"").unwrap();
        let result = fut.await;
        assert!(
            error_text(&result).contains("forced error after spawn"),
            "{result:?}"
        );
        assert_all_dead(&pids).await;
    }

    #[tokio::test]
    async fn normal_exit_leaves_backgrounded_children_alone() {
        // Disarm on success: a deliberately backgrounded process must survive.
        let dir = tempfile::TempDir::new().unwrap();
        let tool = BashTool::new();
        let p = BashToolParams {
            command: "sleep 20 >/dev/null 2>&1 & echo $! > bg.pid".to_string(),
            timeout: Some(30),
            working_dir: Some(dir.path().to_string_lossy().into_owned()),
            env: HashMap::new(),
        };
        let result = Tool::execute(&tool, p, None).await;
        assert!(result.is_success(), "{result:?}");
        let pid: i32 = std::fs::read_to_string(dir.path().join("bg.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _cleanup = KillRecorded(vec![pid]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            is_alive(pid),
            "backgrounded child was killed on normal exit"
        );
    }
}

// --- Windows Job Object: timeout/cancel must kill the descendant tree --------

#[cfg(windows)]
mod windows_job_object {
    use super::*;
    use crate::tools::test_proc::{process_is_alive as is_alive, KillRecorded};
    use crate::tools::types::ToolResult;
    use std::path::Path;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    /// Spawn a real Win32 PowerShell child that records `$PID` (Win32, not the
    /// MSYS2 POSIX id Git Bash would write for `$$` / `$!`) and then loops.
    /// Single-quoted so bash does not expand `$PID` / `$true`.
    const WIN32_CHILD_LOOP: &str = "powershell.exe -NoProfile -NonInteractive -Command \
         'Set-Content -Path child.pid -Value $PID -Encoding ascii; \
          while ($true) { Start-Sleep -Seconds 1 }'";

    /// Same Win32 child, but keeps writing so a leaked descendant would hold
    /// the inherited stdout pipe open across a timeout.
    const WIN32_CHILD_HELD_STDOUT: &str = "powershell.exe -NoProfile -NonInteractive -Command \
         'Set-Content -Path child.pid -Value $PID -Encoding ascii; \
          while ($true) { Write-Output HELD; Start-Sleep -Seconds 1 }'";

    fn params(dir: &Path, command: &str, timeout: u32) -> BashToolParams {
        BashToolParams {
            command: command.to_string(),
            timeout: Some(timeout),
            working_dir: Some(dir.to_string_lossy().into_owned()),
            env: HashMap::new(),
        }
    }

    async fn read_win32_child_pid(dir: &Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(s) = std::fs::read_to_string(dir.join("child.pid")) {
                if let Ok(pid) = s.trim().parse::<i32>() {
                    if pid > 0 {
                        return pid;
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "Win32 child never wrote child.pid under {dir:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn assert_dead(pid: i32) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if !is_alive(pid) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "Win32 child {pid} survived job teardown"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Fail fast if `is_alive` cannot see the PID we recorded -- otherwise
    /// `assert_dead` would pass vacuously on a bogus (e.g. MSYS) id.
    fn assert_alive_now(pid: i32) {
        assert!(
            is_alive(pid),
            "recorded PID {pid} is not a live Win32 process before teardown \
             (MSYS2 POSIX ids from $$/$! are not valid here)"
        );
    }

    #[tokio::test]
    async fn cmd_preserves_embedded_double_quotes() {
        use crate::tools::bash::shell::ResolvedShell;
        let shell = ResolvedShell::Cmd(
            std::env::var_os("SystemRoot")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
                .join("System32")
                .join("cmd.exe"),
        );
        let mut cmd = tokio::process::Command::new(shell.program());
        shell.apply_args(&mut cmd, r#"echo "quoted-ok""#);
        let output = cmd.output().await.expect("cmd.exe should spawn");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "cmd failed: status={:?} stdout={stdout} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("\"quoted-ok\""),
            "cmd did not receive the quoted argument intact: {stdout:?}"
        );
        assert!(
            !stdout.contains(r#"\"quoted-ok\""#),
            "cmd saw backslash-escaped quotes: {stdout:?}"
        );
    }

    #[tokio::test]
    async fn powershell_wrapper_propagates_native_exit_code() {
        use crate::tools::bash::shell::ResolvedShell;
        let shell = ResolvedShell::PowerShell(
            std::env::var_os("SystemRoot")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe"),
        );
        let mut cmd = tokio::process::Command::new(shell.program());
        shell.apply_args(&mut cmd, "cmd.exe /c exit 7");
        let status = cmd.status().await.expect("powershell.exe should spawn");
        assert_eq!(
            status.code(),
            Some(7),
            "PowerShell wrapper must surface the native exit code, got {status:?}"
        );
    }

    fn windows_powershell_shell() -> crate::tools::bash::shell::ResolvedShell {
        crate::tools::bash::shell::ResolvedShell::PowerShell(
            std::env::var_os("SystemRoot")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
                .join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe"),
        )
    }

    #[tokio::test]
    async fn powershell_wrapper_success_after_native_failure_is_success() {
        let shell = windows_powershell_shell();
        let mut cmd = tokio::process::Command::new(shell.program());
        shell.apply_args(&mut cmd, "cmd.exe /c exit 7; Write-Output ok");
        let output = cmd.output().await.expect("powershell.exe should spawn");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(0),
            "a successful cmdlet after a native failure must exit 0, got {:?} stdout={stdout} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.to_ascii_lowercase().contains("ok"), "{stdout}");
    }

    #[tokio::test]
    async fn powershell_wrapper_allows_trailing_comment() {
        let shell = windows_powershell_shell();
        let mut cmd = tokio::process::Command::new(shell.program());
        shell.apply_args(&mut cmd, "Write-Output ok # comment");
        let output = cmd.output().await.expect("powershell.exe should spawn");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.status.code(),
            Some(0),
            "trailing comment must not break the wrapper, got {:?} stdout={stdout} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.to_ascii_lowercase().contains("ok"), "{stdout}");
    }

    #[tokio::test]
    async fn windows_basic_command_execution() {
        let (_wd_guard, wd) = isolated_dir();
        let tool = BashTool::new();
        let params = BashToolParams {
            command: "echo windows-ok".to_string(),
            timeout: Some(30),
            working_dir: wd,
            env: HashMap::new(),
        };
        let result = Tool::execute(&tool, params, None).await;
        assert!(result.is_success(), "{result:?}");
        if let ToolResult::Success { output, .. } = result {
            assert!(
                output.to_ascii_lowercase().contains("windows-ok"),
                "{output}"
            );
        }
    }

    #[tokio::test]
    async fn timeout_kills_descendant_holding_stdout_promptly() {
        let dir = tempfile::TempDir::new().unwrap();
        let started = Instant::now();
        let run = tokio::spawn({
            let tool = BashTool::new();
            let p = params(dir.path(), WIN32_CHILD_HELD_STDOUT, 2);
            async move { Tool::execute(&tool, p, None).await }
        });
        let pid = read_win32_child_pid(dir.path()).await;
        let _cleanup = KillRecorded(vec![pid]);
        assert_alive_now(pid);
        let result = run.await.unwrap();
        assert!(
            started.elapsed().as_secs() < 6,
            "timeout should return promptly, took {:?}",
            started.elapsed()
        );
        assert!(result.is_error(), "{result:?}");
        let err = error_text(&result);
        assert!(err.contains("killed after 2"), "{err}");
        assert_dead(pid).await;
    }

    #[tokio::test]
    async fn cancel_token_kills_descendant_tree() {
        let dir = tempfile::TempDir::new().unwrap();
        let token = CancellationToken::new();
        let tool = BashTool::new();
        let p = params(dir.path(), WIN32_CHILD_LOOP, 90);
        let run = tokio::spawn({
            let token = token.clone();
            async move { Tool::execute(&tool, p, Some(token)).await }
        });
        let pid = read_win32_child_pid(dir.path()).await;
        let _cleanup = KillRecorded(vec![pid]);
        assert_alive_now(pid);
        token.cancel();
        let result = run.await.unwrap();
        assert!(matches!(result, ToolResult::Error { .. }), "{result:?}");
        assert_dead(pid).await;
    }

    #[tokio::test]
    async fn dropping_the_future_kills_descendant_tree_via_job() {
        let dir = tempfile::TempDir::new().unwrap();
        let tool = BashTool::new();
        let p = params(dir.path(), WIN32_CHILD_LOOP, 90);
        let mut fut = Box::pin(Tool::execute(&tool, p, None));
        let pid = tokio::select! {
            _ = &mut fut => panic!("command should still be running"),
            pid = read_win32_child_pid(dir.path()) => pid,
        };
        let _cleanup = KillRecorded(vec![pid]);
        assert_alive_now(pid);
        drop(fut);
        assert_dead(pid).await;
    }
}
