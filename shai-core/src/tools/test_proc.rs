//! Helpers shared by unix tests that check whether spawned processes are gone.

/// State letter from `ps`, which works on Linux and the BSDs/macOS.
fn ps_state(pid: i32) -> Option<char> {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().chars().next()
}

/// Alive means running or stopped; a zombie awaiting reaping is gone.
/// On Linux the state comes from /proc; elsewhere from `ps`. If neither
/// reports a state, an existing PID is conservatively counted as alive.
pub(crate) fn process_is_alive(pid: i32) -> bool {
    if pid <= 0 || unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    let proc_state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit(')')
                .next()
                .and_then(|rest| rest.trim_start().chars().next())
        });
    proc_state.or_else(|| ps_state(pid)) != Some('Z')
}

/// Kills the PIDs a test recorded when the test ends, including when it
/// panics, so a failing assertion never leaks a test process. Only the exact
/// recorded PIDs (and, when one of them leads a group, that group) are
/// signalled.
pub(crate) struct KillRecorded(pub(crate) Vec<i32>);

impl Drop for KillRecorded {
    fn drop(&mut self) {
        for &p in &self.0 {
            // `p > 1`: never signal PID 1 or the `kill(-1)` broadcast to every process.
            if p > 1 {
                unsafe {
                    libc::kill(-p, libc::SIGKILL);
                    libc::kill(p, libc::SIGKILL);
                }
            }
        }
    }
}
