mod config;
mod db;
mod formatters;
mod harness;
mod media;
mod mesh;
mod platform;
mod scheduler;
mod sessions;
mod telegram;
mod terminal_runner;
mod tls;
mod web;
mod web_auth;

use crate::config::{Config, save_dotenv_bool};
use crate::db::{ScheduleDb, SessionDb};
use crate::harness::HarnessRegistry;
use crate::media::cleanup_old_media;
use crate::mesh::client::{ask_peer, cancel_peer_job, check_peer_health, load_known_peers, wait_peer_job};
use crate::mesh::server::MeshService;
use crate::platform::sleep_inhibitor::SleepInhibitor;
use crate::scheduler::{SchedulerService, compute_next_run, format_timestamp};
use crate::sessions::SessionManager;
use crate::telegram::api::TelegramClient;
use crate::telegram::auth::TelegramAuth;
use crate::telegram::commands::BotContext;
use crate::web::{WebContext, WebServerHandle, start_web_server};
use crate::web_auth::WebAuthManager;
use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::time::Duration;
use tracing::{error, info, warn};

#[derive(Parser)]
#[command(
    name = "uziclaw",
    version,
    about = "UziClaw — Multi-harness AI agent bridge for Telegram, UziMesh LAN, and Uzi HTTPS Web UI"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the UziClaw daemon (Telegram bot + HTTPS Web UI + UziMesh + Scheduler + Tray)
    Serve,
    /// Gracefully drain active turns and restart the running UziClaw daemon
    Reload,
    /// Print the current 6-digit Web UI PIN
    Pin,
    /// Rotate the 6-digit Web UI PIN and revoke all paired devices
    RotatePin,
    /// List available AI CLI harnesses and detection status
    Harnesses,
    /// Send a custom Telegram text message to authorized users or a specific chat/topic
    Notify {
        /// Message text to send (supports Markdown; omit when using --stdin)
        message: Option<String>,
        /// Target a specific Telegram chat ID (defaults to all numeric IDs in authorized_users.txt)
        #[arg(long, allow_negative_numbers = true)]
        chat_id: Option<i64>,
        /// Optional forum topic/thread ID
        #[arg(long)]
        thread_id: Option<i64>,
        /// Send to the configured FORUM_GROUP_ID instead of private DMs
        #[arg(long)]
        forum: bool,
        /// Send silently without notification sound
        #[arg(long)]
        silent: bool,
        /// Read message text from stdin
        #[arg(long)]
        stdin: bool,
    },
    /// Send a file/photo/audio/video to a Telegram chat or topic
    Media {
        #[command(subcommand)]
        action: MediaAction,
    },
    /// Manage scheduled tasks directly via CLI
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// UziMesh LAN agent-to-agent CLI commands
    Mesh {
        #[command(subcommand)]
        action: MeshAction,
    },
}

#[derive(Subcommand)]
enum MediaAction {
    /// Send a file or media to Telegram
    Send {
        #[arg(long, allow_negative_numbers = true)]
        chat_id: i64,
        #[arg(long)]
        thread_id: Option<i64>,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        caption: Option<String>,
        #[arg(long, default_value = "auto")]
        r#type: String,
    },
}

#[derive(Subcommand)]
enum ScheduleAction {
    /// Register a new scheduled task
    Add {
        #[arg(long, allow_negative_numbers = true)]
        chat_id: i64,
        #[arg(long)]
        thread_id: Option<i64>,
        #[arg(long, default_value = "once")]
        r#type: String,
        #[arg(long)]
        expr: String,
        #[arg(long)]
        desc: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        cwd: Option<String>,
    },
    /// List scheduled tasks
    List {
        #[arg(long, allow_negative_numbers = true)]
        chat_id: Option<i64>,
    },
    /// Cancel a scheduled task by ID
    Cancel { id: i64 },
}

#[derive(Subcommand)]
enum MeshAction {
    /// List discovered/static LAN peers and probe health
    Peers,
    /// Delegate a prompt/task to a remote UziMesh peer
    Ask {
        #[arg(long)]
        to: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        conversation_id: Option<String>,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// Resume waiting for an existing remote job on a peer
    Wait {
        #[arg(long)]
        to: String,
        #[arg(long)]
        job_id: String,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// Cancel a running remote job on a peer
    Cancel {
        #[arg(long)]
        to: String,
        #[arg(long)]
        job_id: String,
    },
}

#[cfg(target_os = "windows")]
struct FileAndStderrWriter {
    file: Arc<std::sync::Mutex<std::fs::File>>,
}

#[cfg(target_os = "windows")]
struct FileAndStderrGuard {
    file: Arc<std::sync::Mutex<std::fs::File>>,
}

#[cfg(target_os = "windows")]
impl std::io::Write for FileAndStderrGuard {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut f) = self.file.lock() {
            let _ = std::io::Write::write_all(&mut *f, buf);
        }
        let _ = std::io::Write::write_all(&mut std::io::stderr(), buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut f) = self.file.lock() {
            let _ = std::io::Write::flush(&mut *f);
        }
        let _ = std::io::Write::flush(&mut std::io::stderr());
        Ok(())
    }
}

#[cfg(target_os = "windows")]
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for FileAndStderrWriter {
    type Writer = FileAndStderrGuard;

    fn make_writer(&'a self) -> Self::Writer {
        FileAndStderrGuard {
            file: Arc::clone(&self.file),
        }
    }
}

fn init_logging(to_file: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,hyper=warn,reqwest=warn"));

    #[cfg(target_os = "windows")]
    if to_file {
        let log_path = Config::log_file_path();
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Truncate log file on fresh startup if it exceeds 5 MB
        let should_trunc = std::fs::metadata(&log_path)
            .map(|m| m.len() > 5 * 1024 * 1024)
            .unwrap_or(false);
        let open_res = if should_trunc {
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&log_path)
        } else {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
        };
        if let Ok(file) = open_res {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_ansi(false)
                .with_writer(FileAndStderrWriter {
                    file: Arc::new(std::sync::Mutex::new(file)),
                })
                .init();
            return;
        }
    }

    #[cfg(not(target_os = "windows"))]
    let _ = to_file;

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let is_serve = matches!(cli.command, None | Some(Commands::Serve));
    init_logging(is_serve);

    let cfg = Config::load();

    match cli.command.unwrap_or(Commands::Serve) {
        Commands::Serve => run_daemon(cfg).await,
        Commands::Reload => trigger_graceful_reload(&cfg),
        Commands::Pin => {
            let auth = WebAuthManager::load_or_create()?;
            println!("{}", auth.pin());
            Ok(())
        }
        Commands::RotatePin => {
            let auth = WebAuthManager::load_or_create()?;
            let new_pin = auth.rotate()?;
            println!("Rotated Web UI PIN: {new_pin}");
            Ok(())
        }
        Commands::Harnesses => {
            let sleep = SleepInhibitor::new(false);
            let reg = HarnessRegistry::from_config(&cfg, sleep);
            for h in reg.list_infos() {
                let mark = if h.available { "OK" } else { "MISSING" };
                let def = if h.id == reg.default_id() { " (default)" } else { "" };
                println!("[{mark}] {:8} {} — {}{def}", h.id, h.display_name, h.bin_path);
            }
            Ok(())
        }
        Commands::Notify {
            message,
            chat_id,
            thread_id,
            forum,
            silent,
            stdin,
        } => {
            if cfg.telegram_token.is_empty() {
                bail!("TELEGRAM_TOKEN is not configured");
            }
            let text = if stdin {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            } else {
                match message {
                    Some(m) => m,
                    None => bail!("Provide a message argument or pass --stdin"),
                }
            };
            let text = text.trim();
            if text.is_empty() {
                bail!("Notification message is empty");
            }

            let targets: Vec<i64> = if let Some(cid) = chat_id {
                vec![cid]
            } else if forum {
                match cfg.forum_group_id {
                    Some(fgid) => vec![fgid],
                    None => bail!("FORUM_GROUP_ID is not configured in .env"),
                }
            } else {
                let auth = TelegramAuth::new(cfg.authorized_users_file.clone());
                let mut ids = auth.numeric_admin_ids();
                ids.sort_unstable();
                ids.dedup();
                if ids.is_empty() {
                    if let Some(fgid) = cfg.forum_group_id {
                        vec![fgid]
                    } else {
                        bail!(
                            "No numeric user IDs found in {} and no --chat-id / FORUM_GROUP_ID set",
                            cfg.authorized_users_file.display()
                        );
                    }
                } else {
                    ids
                }
            };

            let tg = TelegramClient::new(cfg.telegram_token.clone());
            let chunks = crate::formatters::split_message(text, crate::formatters::TELEGRAM_MAX_LENGTH);
            let mut sent_to = Vec::new();
            let mut errors = Vec::new();

            for cid in targets {
                let mut last_mid = None;
                let mut ok = true;
                for chunk in &chunks {
                    let res = if silent {
                        tg.safe_send_silent(cid, chunk, thread_id, None).await
                    } else {
                        tg.safe_send(cid, chunk, thread_id, None).await
                    };
                    match res {
                        Ok(m) => last_mid = Some(m.message_id),
                        Err(e) => {
                            errors.push(format!("chat {cid}: {e}"));
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    sent_to.push(serde_json::json!({
                        "chat_id": cid,
                        "message_id": last_mid,
                    }));
                }
            }

            if sent_to.is_empty() {
                bail!("Failed to send notification: {}", errors.join("; "));
            }
            println!(
                "{}",
                serde_json::json!({
                    "status": "ok",
                    "sent_to": sent_to,
                    "chunks": chunks.len(),
                    "errors": errors,
                })
            );
            Ok(())
        }
        Commands::Media { action } => match action {
            MediaAction::Send {
                chat_id,
                thread_id,
                file,
                caption,
                r#type,
            } => {
                if cfg.telegram_token.is_empty() {
                    bail!("TELEGRAM_TOKEN is not configured");
                }
                let tg = TelegramClient::new(cfg.telegram_token.clone());
                let sent = tg
                    .send_media_file(chat_id, &file, caption.as_deref(), thread_id, &r#type)
                    .await?;
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "ok",
                        "message_id": sent.message_id,
                        "chat_id": chat_id,
                        "file": file.display().to_string(),
                    })
                );
                Ok(())
            }
        },
        Commands::Schedule { action } => {
            let db = ScheduleDb::open(&cfg.schedules_db_path)?;
            match action {
                ScheduleAction::Add {
                    chat_id,
                    thread_id,
                    r#type,
                    expr,
                    desc,
                    prompt,
                    cwd,
                } => {
                    let Some(next_run) = compute_next_run(&r#type, &expr, None) else {
                        bail!("Invalid schedule type '{type}' or expression '{expr}'");
                    };
                    let rec = db.add_schedule(
                        chat_id,
                        &prompt,
                        &r#type,
                        &expr,
                        &desc,
                        next_run,
                        cwd.as_deref(),
                        thread_id,
                    )?;
                    println!(
                        "{}",
                        serde_json::json!({
                            "status": "ok",
                            "id": rec.id,
                            "next_run": format_timestamp(Some(rec.next_run)),
                            "topic_id": rec.forum_topic_id,
                        })
                    );
                    Ok(())
                }
                ScheduleAction::List { chat_id } => {
                    let items = db.list_schedules(chat_id, false)?;
                    for it in items {
                        let dot = if it.status == "active" { "🟢" } else { "⚪" };
                        println!(
                            "{dot} #{} [{}] {} (expr: {}, next: {})",
                            it.id,
                            it.schedule_type.to_uppercase(),
                            it.human_desc,
                            it.expression,
                            format_timestamp(Some(it.next_run))
                        );
                    }
                    Ok(())
                }
                ScheduleAction::Cancel { id } => {
                    let ok = db.cancel_schedule(id)?;
                    println!("{}", serde_json::json!({"cancelled": ok, "id": id}));
                    Ok(())
                }
            }
        }
        Commands::Mesh { action } => match action {
            MeshAction::Peers => {
                let peers = load_known_peers(&cfg);
                if peers.is_empty() {
                    println!("No UziMesh peers found.");
                    return Ok(());
                }
                let mut names: Vec<String> = peers.keys().cloned().collect();
                names.sort();
                for name in names {
                    let p = &peers[&name];
                    let (ok, _) = check_peer_health(&cfg, p).await;
                    let dot = if ok { "🟢" } else { "🔴" };
                    println!("{dot} {} ({}) [{}] {}", p.name, p.url, p.os, p.desc);
                }
                Ok(())
            }
            MeshAction::Ask {
                to,
                prompt,
                cwd,
                conversation_id,
                timeout,
            } => {
                let res = ask_peer(
                    &cfg,
                    &to,
                    &prompt,
                    cwd.as_deref(),
                    conversation_id.as_deref(),
                    timeout,
                )
                .await?;
                print_mesh_result(&res)?;
                Ok(())
            }
            MeshAction::Wait {
                to,
                job_id,
                timeout,
            } => {
                let res = wait_peer_job(&cfg, &to, &job_id, timeout).await?;
                print_mesh_result(&res)?;
                Ok(())
            }
            MeshAction::Cancel { to, job_id } => {
                let res = cancel_peer_job(&cfg, &to, &job_id).await?;
                println!("{}", serde_json::to_string_pretty(&res)?);
                Ok(())
            }
        },
    }
}

async fn run_daemon(cfg: Config) -> Result<()> {
    info!(
        "Starting UziClaw v{} (node={}, default_harness={})",
        env!("CARGO_PKG_VERSION"),
        cfg.mesh_node_name,
        cfg.default_harness
    );

    cleanup_old_media(&cfg.media_dir, 24);

    let sleep = SleepInhibitor::new(cfg.prevent_sleep_while_busy);
    let session_db = SessionDb::open(&cfg.sessions_db_path)?;
    let schedule_db = ScheduleDb::open(&cfg.schedules_db_path)?;
    let harnesses = Arc::new(HarnessRegistry::from_config(&cfg, Arc::clone(&sleep)));
    let sessions = Arc::new(SessionManager::new(session_db, cfg.clone(), Arc::clone(&sleep)));
    let web_auth = Arc::new(WebAuthManager::load_or_create()?);

    let tg_opt = if cfg.telegram_token.is_empty() {
        None
    } else {
        Some(Arc::new(TelegramClient::new(cfg.telegram_token.clone())))
    };

    let scheduler = SchedulerService::new(
        schedule_db,
        cfg.clone(),
        Arc::clone(&harnesses),
        Arc::clone(&sessions),
        tg_opt.clone(),
    );
    scheduler.start_background();

    let mesh = MeshService::new(
        cfg.clone(),
        Arc::clone(&harnesses),
        Arc::clone(&sessions),
        tg_opt.clone(),
    );
    mesh.start().await;

    let web_ctx = WebContext::new(
        cfg.clone(),
        Arc::clone(&web_auth),
        Arc::clone(&harnesses),
        Arc::clone(&sessions),
        Arc::clone(&scheduler),
        Arc::clone(&mesh),
        Arc::clone(&sleep),
    );
    let initial_web_handle: Option<WebServerHandle> = if cfg.web_enabled {
        match start_web_server(Arc::clone(&web_ctx)).await {
            Ok(h) => {
                info!("Web UI URL: {} | 6-digit PIN: {}", web_ctx.url(), web_auth.pin());
                Some(h)
            }
            Err(e) => {
                error!("Failed to start Web UI server: {e}");
                None
            }
        }
    } else {
        info!("UziClaw Web UI disabled (WEB_ENABLED=false)");
        None
    };
    let web_running_initial = initial_web_handle.is_some();
    let web_server = Arc::new(tokio::sync::Mutex::new(initial_web_handle));

    // Native system tray
    if cfg.enable_tray_icon {
        let web_url = web_ctx.url();
        let web_pin = web_auth.pin();
        let env_path = cfg.project_root.join(".env");

        #[cfg(target_os = "linux")]
        {
            let initial_activity = sessions.tray_activity(mesh.active_job_count().await).await;
            match crate::platform::tray_linux::start_tray(
                cfg.mesh_node_name.clone(),
                cfg.icons_dir.clone(),
                env_path.clone(),
                web_running_initial,
                web_url.clone(),
                web_pin.clone(),
                initial_activity.clone(),
            )
            .await
            {
                Ok((tray_handle, mut tray_rx)) => {
                    let auth_tray = Arc::clone(&web_auth);
                    let sess_cmd = Arc::clone(&sessions);
                    let mesh_cmd = Arc::clone(&mesh);
                    let web_srv_cmd = Arc::clone(&web_server);
                    let web_ctx_cmd = Arc::clone(&web_ctx);
                    let env_cmd = env_path.clone();
                    let handle_cmd = tray_handle.clone();
                    let url_cmd = web_url.clone();
                    tokio::spawn(async move {
                        use crate::platform::tray_linux::TrayCommand;
                        while let Some(cmd) = tray_rx.recv().await {
                            match cmd {
                                TrayCommand::InterruptTask => {
                                    let sess_count = sess_cmd.interrupt_all_running().await;
                                    let mesh_count = mesh_cmd.cancel_all_active_jobs().await;
                                    info!(
                                        "Tray interrupt completed (sessions={sess_count}, mesh_jobs={mesh_count})"
                                    );
                                    let act = sess_cmd
                                        .tray_activity(mesh_cmd.active_job_count().await)
                                        .await;
                                    handle_cmd.set_activity(act);
                                }
                                TrayCommand::ToggleWeb => {
                                    let mut guard = web_srv_cmd.lock().await;
                                    let now_enabled = if let Some(h) = guard.take() {
                                        h.stop().await;
                                        false
                                    } else {
                                        match start_web_server(Arc::clone(&web_ctx_cmd)).await {
                                            Ok(h) => {
                                                *guard = Some(h);
                                                true
                                            }
                                            Err(e) => {
                                                error!("Failed to start Web UI server: {e}");
                                                false
                                            }
                                        }
                                    };
                                    let _ = save_dotenv_bool(&env_cmd, "WEB_ENABLED", now_enabled);
                                    handle_cmd.set_web_state(
                                        now_enabled,
                                        url_cmd.clone(),
                                        auth_tray.pin(),
                                    );
                                }
                                TrayCommand::ResetPin => {
                                    if let Ok(new_pin) = auth_tray.rotate() {
                                        let is_on = web_srv_cmd.lock().await.is_some();
                                        handle_cmd.set_web_state(is_on, url_cmd.clone(), new_pin);
                                    }
                                }
                                TrayCommand::Quit => break,
                            }
                        }
                    });

                    let sess_tray = Arc::clone(&sessions);
                    let mesh_tray = Arc::clone(&mesh);
                    let auth_poll = Arc::clone(&web_auth);
                    let web_srv_poll = Arc::clone(&web_server);
                    let url_poll = web_url.clone();
                    tokio::spawn(async move {
                        let mut last_activity = initial_activity;
                        let mut last_pin = web_pin;
                        let mut last_web = web_running_initial;
                        loop {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            let current_pin = auth_poll.pin();
                            let current_web = web_srv_poll.lock().await.is_some();
                            if current_pin != last_pin || current_web != last_web {
                                last_pin = current_pin.clone();
                                last_web = current_web;
                                tray_handle.set_web_state(current_web, url_poll.clone(), current_pin);
                            }
                            let act = sess_tray
                                .tray_activity(mesh_tray.active_job_count().await)
                                .await;
                            if act != last_activity {
                                last_activity = act.clone();
                                tray_handle.set_activity(act);
                            }
                        }
                    });
                }
                Err(e) => warn!("System tray unavailable (headless mode): {e}"),
            }
        }

        #[cfg(target_os = "windows")]
        {
            let initial_activity = sessions.tray_activity(mesh.active_job_count().await).await;
            match crate::platform::tray_windows::start_tray(
                cfg.mesh_node_name.clone(),
                cfg.icons_dir.clone(),
                env_path.clone(),
                web_running_initial,
                web_url.clone(),
                web_pin.clone(),
                initial_activity.clone(),
            )
            .await
            {
                Ok((tray_handle, mut tray_rx)) => {
                    let auth_tray = Arc::clone(&web_auth);
                    let sess_cmd = Arc::clone(&sessions);
                    let mesh_cmd = Arc::clone(&mesh);
                    let web_srv_cmd = Arc::clone(&web_server);
                    let web_ctx_cmd = Arc::clone(&web_ctx);
                    let env_cmd = env_path.clone();
                    let handle_cmd = tray_handle.clone();
                    let url_cmd = web_url.clone();
                    tokio::spawn(async move {
                        use crate::platform::tray_windows::TrayCommand;
                        while let Some(cmd) = tray_rx.recv().await {
                            match cmd {
                                TrayCommand::InterruptTask => {
                                    let sess_count = sess_cmd.interrupt_all_running().await;
                                    let mesh_count = mesh_cmd.cancel_all_active_jobs().await;
                                    info!(
                                        "Tray interrupt completed (sessions={sess_count}, mesh_jobs={mesh_count})"
                                    );
                                    let act = sess_cmd
                                        .tray_activity(mesh_cmd.active_job_count().await)
                                        .await;
                                    handle_cmd.set_activity(act);
                                }
                                TrayCommand::ToggleWeb => {
                                    let mut guard = web_srv_cmd.lock().await;
                                    let now_enabled = if let Some(h) = guard.take() {
                                        h.stop().await;
                                        false
                                    } else {
                                        match start_web_server(Arc::clone(&web_ctx_cmd)).await {
                                            Ok(h) => {
                                                *guard = Some(h);
                                                true
                                            }
                                            Err(e) => {
                                                error!("Failed to start Web UI server: {e}");
                                                false
                                            }
                                        }
                                    };
                                    let _ = save_dotenv_bool(&env_cmd, "WEB_ENABLED", now_enabled);
                                    handle_cmd.set_web_state(
                                        now_enabled,
                                        url_cmd.clone(),
                                        auth_tray.pin(),
                                    );
                                }
                                TrayCommand::ResetPin => {
                                    if let Ok(new_pin) = auth_tray.rotate() {
                                        let is_on = web_srv_cmd.lock().await.is_some();
                                        handle_cmd.set_web_state(is_on, url_cmd.clone(), new_pin);
                                    }
                                }
                                TrayCommand::Quit => break,
                            }
                        }
                    });

                    let sess_tray = Arc::clone(&sessions);
                    let mesh_tray = Arc::clone(&mesh);
                    let auth_poll = Arc::clone(&web_auth);
                    let web_srv_poll = Arc::clone(&web_server);
                    let url_poll = web_url.clone();
                    tokio::spawn(async move {
                        let mut last_activity = initial_activity;
                        let mut last_pin = web_pin;
                        let mut last_web = web_running_initial;
                        loop {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            let current_pin = auth_poll.pin();
                            let current_web = web_srv_poll.lock().await.is_some();
                            if current_pin != last_pin || current_web != last_web {
                                last_pin = current_pin.clone();
                                last_web = current_web;
                                tray_handle.set_web_state(
                                    current_web,
                                    url_poll.clone(),
                                    current_pin,
                                );
                            }
                            let act = sess_tray
                                .tray_activity(mesh_tray.active_job_count().await)
                                .await;
                            if act != last_activity {
                                last_activity = act.clone();
                                tray_handle.set_activity(act);
                            }
                        }
                    });
                }
                Err(e) => warn!("System tray unavailable (headless mode): {e}"),
            }
        }
    }

    // Clear any stale graceful-reload flag from a previous run
    let reload_flag = reload_flag_path(&cfg);
    let _ = std::fs::remove_file(&reload_flag);

    // Start Telegram bot polling
    let (drain_tx, drain_rx) = tokio::sync::watch::channel(false);
    let sessions_drain = Arc::clone(&sessions);
    let mesh_drain = Arc::clone(&mesh);

    if let Some(tg) = tg_opt {
        let tg_auth = Arc::new(TelegramAuth::new(cfg.authorized_users_file.clone()));
        let bot_ctx = BotContext {
            cfg: cfg.clone(),
            tg,
            harnesses,
            sessions,
            scheduler,
            mesh,
        };
        tokio::spawn(async move {
            telegram::run_telegram_polling(bot_ctx, tg_auth, drain_rx).await;
        });
    }

    // Wait for Ctrl+C / SIGTERM (immediate) or SIGUSR1 / reload flag (graceful drain)
    let reload_requested = wait_for_shutdown_or_reload(&reload_flag).await?;

    if reload_requested {
        let _ = std::fs::remove_file(&reload_flag);
        let _ = drain_tx.send(true);
        info!("Graceful reload requested: paused Telegram polling, draining active turns/jobs...");

        let drain_start = tokio::time::Instant::now();
        let max_drain = Duration::from_secs(600);
        loop {
            let busy = sessions_drain.any_busy().await || mesh_drain.active_job_count().await > 0;
            if !busy {
                // Brief settle window so any final HTTP response flushes cleanly
                tokio::time::sleep(Duration::from_millis(400)).await;
                let still_busy =
                    sessions_drain.any_busy().await || mesh_drain.active_job_count().await > 0;
                if !still_busy {
                    info!(
                        "All active turns drained in {:.1}s — exiting cleanly for restart.",
                        drain_start.elapsed().as_secs_f64()
                    );
                    break;
                }
            }
            if drain_start.elapsed() >= max_drain {
                warn!("Graceful reload drain timed out after 600s — forcing exit.");
                break;
            }
            // Still allow SIGINT/SIGTERM to interrupt drain immediately
            #[cfg(unix)]
            {
                use tokio::signal::unix::{SignalKind, signal};
                let mut sigterm = signal(SignalKind::terminate())?;
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        info!("Received SIGINT during drain, exiting immediately.");
                        break;
                    }
                    _ = sigterm.recv() => {
                        info!("Received SIGTERM during drain, exiting immediately.");
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
            #[cfg(not(unix))]
            {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        info!("Received Ctrl+C during drain, exiting immediately.");
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }
        }
    }

    Ok(())
}

fn print_mesh_result(res: &serde_json::Value) -> Result<()> {
    let job_id = res.get("job_id").and_then(|v| v.as_str()).unwrap_or("");
    let conv_id = res
        .get("conversation_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !job_id.is_empty() || !conv_id.is_empty() {
        eprintln!("[mesh job_id={job_id} conversation_id={conv_id}]");
    }
    if let Some(resp) = res.get("response").and_then(|v| v.as_str()) {
        println!("{resp}");
    } else {
        println!("{}", serde_json::to_string_pretty(res)?);
    }
    Ok(())
}

fn reload_flag_path(cfg: &Config) -> PathBuf {
    cfg.config_dir.join(".reload_requested")
}

fn trigger_graceful_reload(cfg: &Config) -> Result<()> {
    let flag = reload_flag_path(cfg);
    if let Some(parent) = flag.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&flag, format!("{}\n", chrono::Utc::now().to_rfc3339()))?;

    #[cfg(target_os = "linux")]
    {
        let status = std::process::Command::new("systemctl")
            .args([
                "--user",
                "kill",
                "--kill-who=main",
                "-s",
                "USR1",
                "uziclaw.service",
            ])
            .status();
        if let Ok(s) = status {
            if s.success() {
                println!(
                    "Graceful reload signaled via SIGUSR1 (uziclaw.service will restart once active turns finish)."
                );
                return Ok(());
            }
        }
    }

    println!(
        "Graceful reload requested via {} (daemon will restart once active turns finish).",
        flag.display()
    );
    Ok(())
}

async fn wait_for_shutdown_or_reload(reload_flag: &std::path::Path) -> Result<bool> {
    let flag_path = reload_flag.to_path_buf();
    let poll_flag = async move {
        loop {
            if flag_path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    };

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        let mut sigusr1 = signal(SignalKind::user_defined1())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Received SIGINT, shutting down UziClaw...");
                Ok(false)
            }
            _ = sigterm.recv() => {
                info!("Received SIGTERM, shutting down UziClaw...");
                Ok(false)
            }
            _ = sigusr1.recv() => {
                info!("Received SIGUSR1, initiating graceful reload...");
                Ok(true)
            }
            _ = poll_flag => {
                info!("Detected reload flag file, initiating graceful reload...");
                Ok(true)
            }
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Received Ctrl+C, shutting down UziClaw...");
                Ok(false)
            }
            _ = poll_flag => {
                info!("Detected reload flag file, initiating graceful reload...");
                Ok(true)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_negative_chat_ids_across_all_cli_commands() {
        let cli = Cli::try_parse_from([
            "uziclaw",
            "notify",
            "--chat-id",
            "-1004330361961",
            "--thread-id",
            "2622",
            "hello",
        ])
        .expect("notify should parse negative chat_id");
        match cli.command {
            Some(Commands::Notify {
                chat_id,
                thread_id,
                message,
                ..
            }) => {
                assert_eq!(chat_id, Some(-1004330361961));
                assert_eq!(thread_id, Some(2622));
                assert_eq!(message.as_deref(), Some("hello"));
            }
            _ => panic!("expected Notify"),
        }

        let cli = Cli::try_parse_from([
            "uziclaw",
            "media",
            "send",
            "--chat-id",
            "-1004330361961",
            "--file",
            "/tmp/test.png",
        ])
        .expect("media send should parse negative chat_id");
        match cli.command {
            Some(Commands::Media {
                action: MediaAction::Send { chat_id, .. },
            }) => assert_eq!(chat_id, -1004330361961),
            _ => panic!("expected Media::Send"),
        }

        let cli = Cli::try_parse_from([
            "uziclaw",
            "schedule",
            "add",
            "--chat-id",
            "-1004330361961",
            "--expr",
            "10m",
            "--desc",
            "test",
            "--prompt",
            "ping",
        ])
        .expect("schedule add should parse negative chat_id");
        match cli.command {
            Some(Commands::Schedule {
                action: ScheduleAction::Add { chat_id, .. },
            }) => assert_eq!(chat_id, -1004330361961),
            _ => panic!("expected Schedule::Add"),
        }

        let cli = Cli::try_parse_from(["uziclaw", "schedule", "list", "--chat-id", "-1004330361961"])
            .expect("schedule list should parse negative chat_id");
        match cli.command {
            Some(Commands::Schedule {
                action: ScheduleAction::List { chat_id },
            }) => assert_eq!(chat_id, Some(-1004330361961)),
            _ => panic!("expected Schedule::List"),
        }

        assert!(
            Cli::try_parse_from(["uziclaw", "schedule", "list", "--chat-id", "--bad"]).is_err(),
            "non-numeric flags should still be rejected"
        );
    }
}
