#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! Silent background launcher for UziClaw (analogous to `pythonw.exe` / `javaw.exe`).
//!
//! Spawns the sibling `uziclaw` binary with `serve` and `CREATE_NO_WINDOW` on Windows so
//! login autostart, shortcuts, and tray restarts never open or flash a console window,
//! while keeping `uziclaw.exe` a standard synchronous console CLI for subcommands.

use std::process::{Command, Stdio};

fn main() {
    let Ok(exe) = std::env::current_exe() else {
        std::process::exit(1);
    };
    let Some(dir) = exe.parent() else {
        std::process::exit(1);
    };

    let target_name = if cfg!(windows) {
        "uziclaw.exe"
    } else {
        "uziclaw"
    };
    let target = dir.join(target_name);
    let extra_args: Vec<String> = std::env::args().skip(1).collect();

    let mut cmd = Command::new(&target);
    if extra_args.is_empty() {
        cmd.arg("serve");
    } else {
        cmd.args(&extra_args);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }

    if cmd.spawn().is_err() {
        std::process::exit(1);
    }
}
