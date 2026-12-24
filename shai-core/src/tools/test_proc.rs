//! Helpers shared by tests that check whether spawned processes are gone.

/// State letter from `ps`, which works on Linux and the BSDs/macOS.
#[cfg(unix)]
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
#[cfg(unix)]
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

/// On Windows, query the process directly so we do not mis-parse `tasklist`
/// output (substring collisions like PID 123 matching 1234) and so we only
/// accept real Win32 PIDs.
#[cfg(windows)]
pub(crate) fn process_is_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if handle.is_null() {
            return false;
        }
        let mut exit_code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        CloseHandle(handle);
        // STILL_ACTIVE is 259 (STATUS_PENDING). Compare as u32 so we do not
        // depend on NTSTATUS's signedness in windows-sys.
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }
}

/// Kills the PIDs a test recorded when the test ends, including when it
/// panics, so a failing assertion never leaks a test process.
pub(crate) struct KillRecorded(pub(crate) Vec<i32>);

impl Drop for KillRecorded {
    fn drop(&mut self) {
        for &p in &self.0 {
            // `p > 1`: never signal PID 1 or the `kill(-1)` broadcast to every process.
            if p > 1 {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-p, libc::SIGKILL);
                    libc::kill(p, libc::SIGKILL);
                }
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("taskkill")
                        .args(["/F", "/T", "/PID", &p.to_string()])
                        .output();
                }
            }
        }
    }
}
