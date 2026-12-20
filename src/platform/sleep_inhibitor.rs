use std::sync::{Arc, Mutex};
use tracing::debug;

#[derive(Default)]
struct Inner {
    ref_count: usize,
    #[cfg(target_os = "linux")]
    child: Option<std::process::Child>,
}

/// Ref-counted OS idle-sleep inhibitor (systemd-inhibit on Linux, SetThreadExecutionState on Windows).
pub struct SleepInhibitor {
    enabled: bool,
    inner: Mutex<Inner>,
}

pub struct SleepGuard {
    inhibitor: Arc<SleepInhibitor>,
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        self.inhibitor.release();
    }
}

impl SleepInhibitor {
    pub fn new(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            inner: Mutex::new(Inner::default()),
        })
    }

    pub fn hold(self: &Arc<Self>, reason: &str) -> SleepGuard {
        if self.enabled {
            let mut g = self.inner.lock().unwrap();
            g.ref_count += 1;
            if g.ref_count == 1 {
                self.acquire_os_lock(&mut g, reason);
            }
        }
        SleepGuard {
            inhibitor: Arc::clone(self),
        }
    }

    fn release(&self) {
        if !self.enabled {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        if g.ref_count > 0 {
            g.ref_count -= 1;
            if g.ref_count == 0 {
                self.release_os_lock(&mut g);
            }
        }
    }

    fn acquire_os_lock(&self, inner: &mut Inner, reason: &str) {
        #[cfg(target_os = "linux")]
        {
            use std::process::{Command, Stdio};
            let why = format!("UziClaw running {reason}");
            match Command::new("systemd-inhibit")
                .args([
                    "--what=idle:sleep",
                    "--who=UziClaw",
                    &format!("--why={why}"),
                    "--mode=block",
                    "sleep",
                    "86400",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => {
                    debug!("Acquired systemd-inhibit sleep lock (pid={})", child.id());
                    inner.child = Some(child);
                }
                Err(e) => {
                    debug!("systemd-inhibit unavailable: {e}");
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            let _ = (inner, reason);
            use windows_sys::Win32::System::Power::{
                ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
            };
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
            }
            debug!("Acquired Windows SetThreadExecutionState sleep lock");
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = (inner, reason);
        }
    }

    fn release_os_lock(&self, inner: &mut Inner) {
        #[cfg(target_os = "linux")]
        {
            if let Some(mut child) = inner.child.take() {
                let _ = child.kill();
                let _ = child.wait();
                debug!("Released systemd-inhibit sleep lock");
            }
        }
        #[cfg(target_os = "windows")]
        {
            let _ = inner;
            use windows_sys::Win32::System::Power::{ES_CONTINUOUS, SetThreadExecutionState};
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
            debug!("Released Windows sleep lock");
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = inner;
        }
    }
}
