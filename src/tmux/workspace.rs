static SESSION_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_session_name() -> Result<String> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let seq = SESSION_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(format!("slurm-logs-{nanos}-{}-{seq}", std::process::id()))
}

struct SessionGuard<'a> {
    session: &'a str,
    armed: bool,
}

impl<'a> SessionGuard<'a> {
    fn new(session: &'a str) -> Self {
        Self {
            session,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            stop_monitor(self.session);
            let _ = tmux(["kill-session", "-t", self.session]);
        }
    }
}

pub fn open(config: &Config, jobs: &[Job], lines: usize, show_log_warnings: bool) -> Result<i32> {
    if jobs.is_empty() {
        return Ok(0);
    }
    let session = next_session_name()?;
    let mut args = vec![
        "new-session".into(),
        "-d".into(),
        "-s".into(),
        session.clone(),
    ];
    // A detached tmux session otherwise starts at tmux's small fallback size
    // (commonly 80x24). Repeated splits then fail before the client attaches,
    // even when the real terminal has ample room.
    if let Ok((columns, rows)) = crossterm::terminal::size() {
        args.extend([
            "-x".into(),
            columns.max(20).to_string(),
            "-y".into(),
            rows.max(5).to_string(),
        ]);
    }
    // Keep the first pane alive while its options and identity are installed.
    // A newly submitted job may not be visible to scontrol yet; starting the
    // follower first lets that transient failure remove the entire session.
    args.extend(["sh".into(), "-c".into(), "while :; do sleep 60; done".into()]);
    let first = tmux(args)?;
    if !first.status.success() {
        bail!("tmux new-session failed");
    }
    let mut guard = SessionGuard::new(&session);
    let first_pane = String::from_utf8_lossy(
        &tmux(["display-message", "-p", "-t", &session, "#{pane_id}"])?.stdout,
    )
    .trim()
    .to_string();
    label(&first_pane, &jobs[0])?;
    setup(config, &session)?;
    let mut first_watcher = vec!["respawn-pane".into(), "-k".into(), "-t".into(), first_pane];
    first_watcher.extend(watcher(config, &jobs[0], lines, show_log_warnings));
    let started = tmux(first_watcher)?;
    if !started.status.success() {
        return Err(first_watcher_error(&started.stderr));
    }
    for job in &jobs[1..] {
        let args = split_watcher_args(config, &session, job, lines, show_log_warnings);
        let out = tmux(args)?;
        if !out.status.success() {
            let opened = panes(&session).map_or(1, |panes| panes.len());
            return Err(split_watcher_error(&out.stderr, opened, jobs.len()));
        }
        label(String::from_utf8_lossy(&out.stdout).trim(), job)?;
        // Redistribute after every split. Without this, tmux keeps halving the
        // same pane and reaches its minimum height after only a few jobs.
        tmux(["select-layout", "-t", &session, "tiled"])?;
    }
    tmux(["select-layout", "-t", &session, "tiled"])?;
    guard.disarm();
    let action = if env::var_os("TMUX").is_some() {
        "switch-client"
    } else {
        "attach-session"
    };
    Ok(Command::new("tmux")
        .args([action, "-t", &session])
        .status()?
        .code()
        .unwrap_or(1))
}

fn split_watcher_args(
    config: &Config,
    session: &str,
    job: &Job,
    lines: usize,
    show_log_warnings: bool,
) -> Vec<String> {
    let mut args = vec![
        "split-window".into(),
        "-d".into(),
        "-P".into(),
        "-F".into(),
        "#{pane_id}".into(),
        "-t".into(),
        session.into(),
    ];
    args.extend(watcher(config, job, lines, show_log_warnings));
    args
}

fn first_watcher_error(stderr: &[u8]) -> anyhow::Error {
    let reason = String::from_utf8_lossy(stderr).trim().to_string();
    anyhow::anyhow!(
        "could not start the first log follower: {}",
        if reason.is_empty() {
            "tmux respawn failed"
        } else {
            &reason
        }
    )
}

fn split_watcher_error(stderr: &[u8], opened: usize, total: usize) -> anyhow::Error {
    let reason = String::from_utf8_lossy(stderr).trim().to_string();
    anyhow::anyhow!(
        "could not open all selected panels (opened {} of {}): {}",
        opened,
        total,
        if reason.is_empty() {
            "tmux split failed"
        } else {
            &reason
        }
    )
}
fn quoted_exe_and_args(config: &Config) -> String {
    let mut parts =
        vec![shell_words::quote(&config.executable.display().to_string()).into_owned()];
    parts.extend(
        config
            .child_args()
            .into_iter()
            .map(|v| shell_words::quote(&v).into_owned()),
    );
    parts.join(" ")
}

fn setup_batch(config: &Config, session: &str, auto_add_enabled: bool) -> Vec<String> {
    let mut batch: Vec<String> = Vec::with_capacity(128);
    let mut push_cmd = |args: &[&str]| {
        if !batch.is_empty() {
            batch.push(";".into());
        }
        batch.extend(args.iter().map(|s| (*s).to_string()));
    };

    push_cmd(&["set-option", "-t", session, "mouse", "on"]);
    push_cmd(&["set-option", "-t", session, "history-limit", "50000"]);
    push_cmd(&["set-option", "-w", "-t", session, "remain-on-exit", "on"]);
    push_cmd(&["set-option", "-t", session, "bell-action", "any"]);
    push_cmd(&["set-option", "-t", session, "visual-bell", "off"]);
    push_cmd(&["set-option", "-t", session, "status-left", ""]);
    push_cmd(&["set-option", "-t", session, "status-right", ""]);
    push_cmd(&["set-option", "-t", session, "status-justify", "centre"]);
    push_cmd(&[
        "set-option",
        "-t",
        session,
        "status-style",
        "fg=colour0,bg=colour2",
    ]);
    push_cmd(&["set-option", "-t", session, "window-status-format", ""]);
    let format = persistent_job_status_format();
    push_cmd(&[
        "set-option",
        "-t",
        session,
        "window-status-current-format",
        format,
    ]);
    push_cmd(&[
        "set-option",
        "-t",
        session,
        "window-status-current-style",
        "fg=colour0,bg=colour2",
    ]);
    push_cmd(&["set-option", "-s", "set-clipboard", "on"]);

    for table in ["copy-mode", "copy-mode-vi"] {
        for (key, command) in [
            ("MouseDragEnd1Pane", "send-keys -X stop-selection"),
            ("MouseDown3Pane", "send-keys -X copy-selection-and-cancel"),
            (
                "MouseUp3Pane",
                "display-message -d 1500 'Copied to clipboard'",
            ),
            ("MouseUp1Pane", "send-keys -X cancel"),
        ] {
            push_cmd(&["bind-key", "-T", table, key, command]);
        }
    }
    push_cmd(&[
        "bind-key",
        "-T",
        "root",
        "MouseUp3Pane",
        "display-message -d 1500 'Copied to clipboard'",
    ]);

    let cmd = quoted_exe_and_args(config);
    let popup = format!("SLURM_LOG_POPUP=1 {cmd} pick-add '#{{session_name}}'");
    for key in ["j", "a"] {
        push_cmd(&[
            "bind-key",
            key,
            "display-popup",
            "-E",
            "-w",
            "80%",
            "-h",
            "45%",
            &popup,
            "\\;",
            "refresh-client",
        ]);
    }

    let details = format!("{cmd} toggle-details '#{{pane_id}}'");
    push_cmd(&["bind-key", "i", "run-shell", &details]);

    let close_pane = format!("{cmd} close-pane '#{{session_name}}' '#{{pane_id}}'");
    push_cmd(&["bind-key", "x", "run-shell", &close_pane]);

    let toggle = format!("{cmd} toggle-auto '#{{session_name}}'");
    push_cmd(&["bind-key", "A", "run-shell", &toggle]);

    let single = format!("{cmd} single-pane '#{{session_name}}'");
    let close = "kill-session -t #{session_name}";
    let confirm = format!(
        "confirm-before -p 'Close the entire slurm-log workspace? (y/n)' '{close}'"
    );
    push_cmd(&["unbind-key", "-q", "Q"]);
    push_cmd(&["bind-key", "q", "if-shell", &single, close, &confirm]);

    let auto_add_val = if auto_add_enabled { "on" } else { "off" };
    push_cmd(&["set-option", "-t", session, "@slurm_log_auto_add", auto_add_val]);

    batch
}

fn setup(config: &Config, session: &str) -> Result<()> {
    let ledger = crate::state::Ledger::load(&config.state_path)?;
    let batch = setup_batch(config, session, ledger.auto_add_default);
    tmux(batch)?;

    if ledger.auto_add_default {
        start_monitor(config, session)?;
    }
    Ok(())
}
