use crate::platform::sleep_inhibitor::SleepInhibitor;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::{Duration, timeout};
use tracing::{info, warn};

const CWD_MARKER: &str = "___UZICLAW_CWD___";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalResult {
    pub status: String, // "SUCCESS" | "CANCELLED" | "TIMEOUT" | "ERROR"
    pub output: String,
    pub exit_code: i32,
    pub new_cwd: Option<String>,
    pub timeout_secs: u64,
}

#[derive(Default)]
struct RunningChild {
    pid: Option<u32>,
    cancelled: bool,
}

#[derive(Clone)]
pub struct TerminalRunner {
    shell: String,
    sleep: Arc<SleepInhibitor>,
    running: Arc<Mutex<RunningChild>>,
}

impl TerminalRunner {
    pub fn new(shell: String, sleep: Arc<SleepInhibitor>) -> Self {
        Self {
            shell,
            sleep,
            running: Arc::new(Mutex::new(RunningChild::default())),
        }
    }

    pub async fn is_running(&self) -> bool {
        self.running.lock().await.pid.is_some()
    }

    pub async fn interrupt(&self) -> bool {
        let mut guard = self.running.lock().await;
        let Some(pid) = guard.pid else {
            return false;
        };
        guard.cancelled = true;
        drop(guard);
        signal_process_tree(pid, false).await;
        true
    }

    pub async fn cancel(&self) -> bool {
        let mut guard = self.running.lock().await;
        let Some(pid) = guard.pid else {
            return false;
        };
        guard.cancelled = true;
        drop(guard);
        signal_process_tree(pid, true).await;
        true
    }

    pub async fn run(&self, command: &str, cwd: &str, timeout_secs: u64) -> TerminalResult {
        let _guard = self.sleep.hold("terminal");
        let work_dir = if Path::new(cwd).is_dir() {
            cwd.to_string()
        } else {
            crate::config::Config::home_dir().to_string_lossy().to_string()
        };

        let mut cmd = build_shell_command(&self.shell, command);
        cmd.current_dir(&work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        }

        info!("Executing shell command in {}: {}", work_dir, command);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return TerminalResult {
                    status: "ERROR".into(),
                    output: format!("Failed to spawn shell: {e}"),
                    exit_code: -1,
                    new_cwd: None,
                    timeout_secs,
                };
            }
        };

        let pid = child.id();
        {
            let mut g = self.running.lock().await;
            g.pid = pid;
            g.cancelled = false;
        }

        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();

        let out_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut s) = stdout.take() {
                let _ = s.read_to_end(&mut buf).await;
            }
            String::from_utf8_lossy(&buf).into_owned()
        });
        let err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr.take() {
                let _ = s.read_to_end(&mut buf).await;
            }
            String::from_utf8_lossy(&buf).into_owned()
        });

        let wait_res = timeout(Duration::from_secs(timeout_secs), child.wait()).await;

        let was_cancelled;
        let result = match wait_res {
            Err(_) => {
                if let Some(p) = pid {
                    signal_process_tree(p, true).await;
                }
                let _ = child.kill().await;
                was_cancelled = self.running.lock().await.cancelled;
                TerminalResult {
                    status: if was_cancelled { "CANCELLED" } else { "TIMEOUT" }.into(),
                    output: String::new(),
                    exit_code: -1,
                    new_cwd: None,
                    timeout_secs,
                }
            }
            Ok(Ok(exit_status)) => {
                let raw_out = out_task.await.unwrap_or_default();
                let raw_err = err_task.await.unwrap_or_default();
                was_cancelled = self.running.lock().await.cancelled;

                let (clean_out, new_cwd) = extract_cwd_marker(&raw_out);
                let combined = match (clean_out.trim().is_empty(), raw_err.trim().is_empty()) {
                    (false, false) => format!("{}\n{}", clean_out.trim_end(), raw_err.trim_end()),
                    (false, true) => clean_out,
                    (true, false) => raw_err,
                    (true, true) => String::new(),
                };

                let code = exit_status.code().unwrap_or(-1);
                if was_cancelled {
                    TerminalResult {
                        status: "CANCELLED".into(),
                        output: combined,
                        exit_code: code,
                        new_cwd,
                        timeout_secs,
                    }
                } else {
                    TerminalResult {
                        status: "SUCCESS".into(),
                        output: combined,
                        exit_code: code,
                        new_cwd,
                        timeout_secs,
                    }
                }
            }
            Ok(Err(e)) => {
                warn!("Terminal wait error: {e}");
                TerminalResult {
                    status: "ERROR".into(),
                    output: format!("Wait error: {e}"),
                    exit_code: -1,
                    new_cwd: None,
                    timeout_secs,
                }
            }
        };

        {
            let mut g = self.running.lock().await;
            g.pid = None;
            g.cancelled = false;
        }
        result
    }
}

fn build_shell_command(shell: &str, command: &str) -> Command {
    let sh_lower = shell.to_lowercase();
    if cfg!(windows) || sh_lower.contains("powershell") || sh_lower == "pwsh" {
        let wrapped = format!(
            "{command}; $__ec = $LASTEXITCODE; if ($null -eq $__ec) {{ $__ec = if ($?) {{ 0 }} else {{ 1 }} }}; Write-Output \"{CWD_MARKER}$((Get-Location).Path)\"; exit $__ec"
        );
        let mut c = Command::new(if sh_lower.contains("pwsh") {
            "pwsh"
        } else {
            "powershell"
        });
        c.args(["-NoProfile", "-NonInteractive", "-Command", &wrapped]);
        c
    } else {
        let wrapped = format!(
            "{command}\n__UZI_EC=$?\nprintf '\\n{CWD_MARKER}%s\\n' \"$PWD\"\nexit $__UZI_EC"
        );
        let mut c = Command::new(shell);
        c.args(["-c", &wrapped]);
        c
    }
}

fn extract_cwd_marker(raw: &str) -> (String, Option<String>) {
    let mut new_cwd = None;
    let mut out_lines = Vec::new();
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix(CWD_MARKER) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() && Path::new(trimmed).is_dir() {
                new_cwd = Some(trimmed.to_string());
            }
        } else {
            out_lines.push(line);
        }
    }
    (out_lines.join("\n"), new_cwd)
}

pub async fn signal_process_tree(pid: u32, force: bool) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal, killpg};
        use nix::unistd::Pid;
        let pgid = Pid::from_raw(pid as i32);
        let sig = if force {
            Signal::SIGTERM
        } else {
            Signal::SIGINT
        };
        let _ = killpg(pgid, sig);
        if force {
            tokio::time::sleep(Duration::from_millis(800)).await;
            let _ = killpg(pgid, Signal::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let mut args = vec!["/PID".to_string(), pid.to_string(), "/T".to_string()];
        if force {
            args.push("/F".to_string());
        }
        let mut c = Command::new("taskkill");
        c.args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c.creation_flags(0x0800_0000);
        let _ = c.status().await;
    }
}
