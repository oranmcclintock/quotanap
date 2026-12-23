#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::{Child, Command, Stdio};

#[cfg(windows)]
const ES_CONTINUOUS: u32 = 0x8000_0000;
#[cfg(windows)]
const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

#[cfg(windows)]
unsafe extern "system" {
    fn SetThreadExecutionState(es_flags: u32) -> u32;
}

/// RAII guard that best-effort inhibits OS sleep while a `quotanap` slice is active.
///
/// Strictly non-blocking: if the underlying OS tool is unavailable, acquisition
/// still succeeds as a no-op guard.
#[derive(Debug)]
pub struct SleepInhibitGuard {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    child: Option<Child>,
    #[cfg(windows)]
    active: bool,
}

impl SleepInhibitGuard {
    pub fn acquire() -> Self {
        #[cfg(target_os = "linux")]
        {
            let child = Command::new("systemd-inhibit")
                .args([
                    "--what=sleep",
                    "--who=quotanap",
                    "--why=Active quotanap slice",
                    "--mode=block",
                    "sleep",
                    "infinity",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }

        #[cfg(target_os = "macos")]
        {
            let pid = std::process::id().to_string();
            let child = Command::new("caffeinate")
                .args(["-i", "-w", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }

        #[cfg(windows)]
        {
            // SAFETY: Standard Win32 thread-local power-management API.
            let prev = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
            Self { active: prev != 0 }
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            Self {}
        }
    }
}

impl Drop for SleepInhibitGuard {
    fn drop(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }

        #[cfg(windows)]
        if self.active {
            // SAFETY: Clears the thread execution state set in `acquire`.
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_and_drop_never_panics_or_blocks() {
        let guard = SleepInhibitGuard::acquire();
        drop(guard);
    }
}
