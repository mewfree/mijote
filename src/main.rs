mod agent;
mod app;
mod clipboard;
mod editor;
mod files;
mod git_status;
mod selection;
mod session;
mod store;
mod ui;
mod worktree;

use std::io::Write;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use agent::acp::{AcpClient, ElicitationResponse, Event, FieldKind, StopReason};

#[derive(Parser)]
#[command(name = "mijote", version, about)]
struct Cli {
    /// Reopen the most recent saved session for the current directory instead of starting a new one
    #[arg(short, long)]
    resume: bool,
    /// Default ACP session mode for new sessions (e.g. default, plan, acceptEdits, auto)
    #[arg(long)]
    mode: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Open the TUI (default)
    Tui {
        /// Reopen the most recent saved session for the current directory instead of starting a new one
        #[arg(short, long)]
        resume: bool,
        /// Default ACP session mode for new sessions (e.g. default, plan, acceptEdits, auto)
        #[arg(long)]
        mode: Option<String>,
    },
    /// List known agent backends and whether they are on PATH
    Agents,
    /// Install an agent's ACP adapter into mijote's data dir
    Install {
        /// Agent id (see `mijote agents`)
        agent: String,
    },
    /// Send one prompt to an agent over ACP and stream the reply
    Ask {
        /// Agent id (see `mijote agents`)
        agent: String,
        /// The prompt
        prompt: String,
        /// Model reasoning/effort level (e.g. low, medium, high, max)
        #[arg(short, long)]
        effort: Option<String>,
        /// ACP session mode (e.g. default, plan, acceptEdits, bypassPermissions)
        #[arg(short, long)]
        mode: Option<String>,
        /// Attach one or more image files to the prompt
        #[arg(short, long = "image")]
        images: Vec<std::path::PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Tui {
        resume: false,
        mode: None,
    }) {
        Command::Tui { resume, mode } => tui(cli.resume || resume, mode.or(cli.mode)),
        Command::Agents => list_agents(),
        Command::Install { agent } => install(&agent),
        Command::Ask {
            agent,
            prompt,
            effort,
            mode,
            images,
        } => ask(&agent, &prompt, effort.as_deref(), mode.as_deref(), &images),
    }
}

fn list_agents() -> Result<()> {
    for spec in agent::KNOWN {
        let found = match agent::install::locate(spec) {
            Some(p) => p.display().to_string(),
            None => "(not found)".to_string(),
        };
        println!(
            "{:<12} {:<12} {:<18} {}",
            spec.id, spec.name, spec.bin, found
        );
        println!("{:<12} {}", "", spec.note);
    }
    Ok(())
}

fn resolve(id: &str) -> Result<(&'static agent::AgentSpec, std::path::PathBuf)> {
    let Some(spec) = agent::find(id) else {
        bail!("unknown agent `{id}` (try `mijote agents`)");
    };
    if agent::install::locate(spec).is_none() {
        eprintln!(
            "installing {} adapter into {}...",
            spec.name,
            agent::install::data_dir().display()
        );
    }
    Ok((spec, agent::install::ensure(spec)?))
}

fn install(id: &str) -> Result<()> {
    let (spec, program) = resolve(id)?;
    println!("{} ready: {}", spec.name, program.display());
    Ok(())
}

fn ask(
    id: &str,
    prompt: &str,
    effort: Option<&str>,
    mode: Option<&str>,
    images: &[std::path::PathBuf],
) -> Result<()> {
    let mut loaded_images = Vec::with_capacity(images.len());
    for path in images {
        let img = files::load_image_file(path)
            .map_err(|e| anyhow::anyhow!("--image {}: {e}", path.display()))?;
        loaded_images.push(img);
    }
    let (spec, program) = resolve(id)?;
    let cwd = std::env::current_dir()?;
    let mut client = AcpClient::spawn(&program.to_string_lossy(), spec.args, &cwd)
        .with_context(|| format!("starting {}", spec.name))?;
    let name = client.initialize()?;
    eprintln!("connected to {name}");
    let session = client.new_session(&cwd)?;
    if let Some(want) = effort {
        let state = client.effort();
        if state.available.is_empty() {
            bail!("{} does not offer effort selection", spec.name);
        }
        let Some(chosen) = state
            .available
            .iter()
            .find(|e| e.id.eq_ignore_ascii_case(want) || e.name.eq_ignore_ascii_case(want))
            .map(|e| e.id.clone())
        else {
            let names: Vec<_> = state.available.iter().map(|e| e.name.as_str()).collect();
            bail!("unknown effort `{want}`; try: {}", names.join(", "));
        };
        client.set_effort(&session, &chosen)?;
    }
    if let Some(want) = mode {
        let state = client.modes();
        if state.available.is_empty() {
            bail!("{} does not offer session modes", spec.name);
        }
        let Some(chosen) = state
            .available
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(want) || m.name.eq_ignore_ascii_case(want))
            .map(|m| m.id.clone())
        else {
            let names: Vec<_> = state.available.iter().map(|m| m.name.as_str()).collect();
            bail!("unknown mode `{want}`; try: {}", names.join(", "));
        };
        client.set_mode(&session, &chosen)?;
    }

    if !loaded_images.is_empty() && !client.supports_image() {
        eprintln!(
            "note: {} does not advertise image support; sending image file link(s)",
            spec.name
        );
    }
    let (blocks, _) = files::expand_prompt(
        prompt,
        &loaded_images,
        &cwd,
        client.supports_embedded_context(),
        client.supports_image(),
    );
    let mut usage = session::SessionUsage::default();
    if let Some(u) = client.usage().cloned() {
        usage.apply_update(u);
    }
    let stop = client.prompt_blocks(
        &session,
        &blocks,
        |event| match event {
            Event::AgentText(t) => {
                print!("{t}");
                let _ = std::io::stdout().flush();
            }
            Event::ToolCall { title, kind, .. } => eprintln!("\n[tool:{kind}] {title}"),
            Event::ToolUpdate {
                id,
                status: Some(s),
                ..
            } => eprintln!("[tool {id}] {s}"),
            Event::SubagentUpdated(sub) => {
                let label = sub
                    .title
                    .as_deref()
                    .or(sub.description.as_deref())
                    .unwrap_or(&sub.session_id);
                let state = match &sub.state {
                    Some(agent::acp::SubagentState::Running) => "running",
                    Some(agent::acp::SubagentState::RequiresAction) => "waiting",
                    Some(agent::acp::SubagentState::Idle {
                        stop_reason: Some(r),
                        ..
                    }) => r.as_str(),
                    Some(agent::acp::SubagentState::Idle { .. }) => "done",
                    Some(agent::acp::SubagentState::Unknown) | None => "updated",
                };
                eprintln!("\n[subagent:{label}] {state}");
            }
            Event::SubagentActivity { session_id, event } => {
                if let Event::ToolCall { title, kind, .. } = *event {
                    eprintln!("[subagent:{session_id} tool:{kind}] {title}");
                }
            }
            Event::UsageUpdated(u) => usage.apply_update(u),
            Event::TurnUsage(t) => usage.apply_tokens(t),
            _ => {}
        },
        |req| {
            eprintln!(
                "\npermission requested: {}",
                req.title.as_deref().unwrap_or(&req.tool_call_id)
            );
            for (i, o) in req.options.iter().enumerate() {
                eprintln!("  {}) {} [{}]", i + 1, o.name, o.kind);
            }
            eprint!("choice (empty = cancel): ");
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).ok()?;
            let n: usize = line.trim().parse().ok()?;
            req.options.get(n.checked_sub(1)?).map(|o| o.id.clone())
        },
        |req| {
            eprintln!("\nquestion: {}", req.message);
            let mut content = serde_json::Map::new();
            for item in app::pair_question_fields(&req.fields) {
                let field = &req.fields[item.field_idx];
                let custom = item.custom_idx.map(|ci| &req.fields[ci]);
                if let Some(t) = &field.title {
                    eprintln!("  {t}");
                }
                if let Some(d) = &field.description {
                    eprintln!("  {d}");
                }
                match &field.kind {
                    FieldKind::SingleSelect { options, .. } => {
                        for (i, o) in options.iter().enumerate() {
                            eprintln!("    {}) {}", i + 1, o.label);
                        }
                        if let Some(c) = custom {
                            let label = c.title.as_deref().unwrap_or("Other");
                            eprintln!("    {}) {label}", options.len() + 1);
                        }
                        eprint!("  choice (empty = skip): ");
                        let mut line = String::new();
                        if std::io::stdin().read_line(&mut line).is_err() {
                            return ElicitationResponse::Cancel;
                        }
                        if let Ok(n) = line.trim().parse::<usize>() {
                            if let Some(opt) = n.checked_sub(1).and_then(|i| options.get(i)) {
                                content.insert(
                                    field.key.clone(),
                                    serde_json::Value::String(opt.value.clone()),
                                );
                            } else if let Some(c) = custom.filter(|_| n == options.len() + 1) {
                                let label = c.title.as_deref().unwrap_or("Other");
                                eprint!("  {label}: ");
                                let mut custom_line = String::new();
                                if std::io::stdin().read_line(&mut custom_line).is_err() {
                                    return ElicitationResponse::Cancel;
                                }
                                let trimmed = custom_line.trim();
                                if !trimmed.is_empty() {
                                    content.insert(
                                        c.key.clone(),
                                        serde_json::Value::String(trimmed.to_string()),
                                    );
                                }
                            }
                        }
                    }
                    FieldKind::MultiSelect { options, .. } => {
                        for (i, o) in options.iter().enumerate() {
                            eprintln!("    {}) {}", i + 1, o.label);
                        }
                        if let Some(c) = custom {
                            let label = c.title.as_deref().unwrap_or("Other");
                            eprintln!("    {}) {label}", options.len() + 1);
                        }
                        eprint!("  choices (comma-separated numbers, empty = skip): ");
                        let mut line = String::new();
                        if std::io::stdin().read_line(&mut line).is_err() {
                            return ElicitationResponse::Cancel;
                        }
                        let nums: Vec<usize> = line
                            .split(',')
                            .filter_map(|p| p.trim().parse::<usize>().ok())
                            .collect();
                        let picked: Vec<serde_json::Value> = nums
                            .iter()
                            .filter_map(|n| n.checked_sub(1).and_then(|i| options.get(i)))
                            .map(|o| serde_json::Value::String(o.value.clone()))
                            .collect();
                        if !picked.is_empty() {
                            content.insert(field.key.clone(), serde_json::Value::Array(picked));
                        }
                        if let Some(c) = custom.filter(|_| nums.contains(&(options.len() + 1))) {
                            let label = c.title.as_deref().unwrap_or("Other");
                            eprint!("  {label}: ");
                            let mut custom_line = String::new();
                            if std::io::stdin().read_line(&mut custom_line).is_err() {
                                return ElicitationResponse::Cancel;
                            }
                            let trimmed = custom_line.trim();
                            if !trimmed.is_empty() {
                                content.insert(
                                    c.key.clone(),
                                    serde_json::Value::String(trimmed.to_string()),
                                );
                            }
                        }
                    }
                    FieldKind::Bool { .. } => {
                        eprint!("  yes/no (empty = skip): ");
                        let mut line = String::new();
                        if std::io::stdin().read_line(&mut line).is_err() {
                            return ElicitationResponse::Cancel;
                        }
                        match line.trim().to_ascii_lowercase().as_str() {
                            "y" | "yes" | "true" | "1" => {
                                content.insert(field.key.clone(), serde_json::Value::Bool(true));
                            }
                            "n" | "no" | "false" | "0" => {
                                content.insert(field.key.clone(), serde_json::Value::Bool(false));
                            }
                            _ => {}
                        }
                    }
                    FieldKind::Text { .. } | FieldKind::Number { .. } => {
                        eprint!("  answer (empty = skip): ");
                        let mut line = String::new();
                        if std::io::stdin().read_line(&mut line).is_err() {
                            return ElicitationResponse::Cancel;
                        }
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            match &field.kind {
                                FieldKind::Number { integer: true, .. } => {
                                    if let Ok(v) = trimmed.parse::<i64>() {
                                        content.insert(field.key.clone(), serde_json::json!(v));
                                    }
                                }
                                FieldKind::Number { integer: false, .. } => {
                                    if let Ok(v) = trimmed.parse::<f64>() {
                                        content.insert(field.key.clone(), serde_json::json!(v));
                                    }
                                }
                                _ => {
                                    content.insert(
                                        field.key.clone(),
                                        serde_json::Value::String(trimmed.to_string()),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            ElicitationResponse::Accept(content)
        },
    )?;
    println!();
    if let Some(summary) = ui::format_usage_summary(&usage) {
        eprintln!("context: {summary}");
    }
    if stop != StopReason::EndTurn {
        eprintln!("stopped: {stop:?}");
    }
    Ok(())
}

fn tui(resume: bool, default_mode: Option<String>) -> Result<()> {
    use std::sync::mpsc;
    use std::time::Duration;

    use crossterm::event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event as TermEvent, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    };
    use crossterm::execute;

    let (tx, rx) = mpsc::channel();
    let store = store::Store::new(agent::install::data_dir().join("sessions"));
    let mut app = app::App::new(
        std::env::current_dir()?,
        agent::install::data_dir().join("worktrees"),
        store.clone(),
        tx,
    );
    app.default_mode = default_mode;
    if resume {
        app.restore();
    } else {
        app.open_default_session();
    }
    app.start_status_poller();
    app.start_quota_fetcher();
    let mut terminal = ratatui::init();
    // Without the kitty protocol Shift+Enter is indistinguishable from Enter.
    let enhanced = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        let _ = execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let mut graphics = ui::KittyGraphics::probe();
    app.image_previews = graphics.is_enabled();
    app.thumb_cols = graphics.thumb_cols();
    let mut mouse_on = false;
    let mut prev_buf: Option<ratatui::buffer::Buffer> = None;
    let mut prev_links: Vec<ui::ScreenLink> = Vec::new();
    let result = (|| -> Result<()> {
        while !app.should_quit {
            if app.mouse != mouse_on {
                mouse_on = app.mouse;
                if mouse_on {
                    execute!(std::io::stdout(), EnableMouseCapture)?;
                } else {
                    execute!(std::io::stdout(), DisableMouseCapture)?;
                }
            }
            while let Ok(msg) = rx.try_recv() {
                app.handle_msg(msg);
            }
            app.tick();
            if app.pending_image_paste {
                app.pending_image_paste = false;
                let result = clipboard::read_image();
                app.handle_clipboard_image(result);
            }
            if app.pending_bell {
                app.pending_bell = false;
                let mut out = std::io::stdout();
                let _ = out.write_all(b"\x07");
                let _ = out.flush();
            }
            let completed = terminal.draw(|f| ui::render(f, &app))?;
            let links = app.visible_links.borrow().clone();
            let thumbs = app.visible_thumbs.borrow().clone();
            let buf_changed = prev_buf.as_ref() != Some(completed.buffer);
            if buf_changed || prev_links != links {
                if !links.is_empty() {
                    let _ = ui::write_osc8_links(
                        &mut std::io::stdout(),
                        &links,
                        completed.buffer,
                        app.cursor_pos.get(),
                    );
                }
                prev_links = links;
            }
            if graphics.is_enabled() {
                let retained = app.retained_image_ids();
                let _ = graphics.sync(
                    &mut std::io::stdout(),
                    &thumbs,
                    |id| app.image_by_id(id),
                    &retained,
                    prev_buf.as_ref(),
                    completed.buffer,
                    app.cursor_pos.get(),
                );
            }
            if buf_changed {
                prev_buf = Some(completed.buffer.clone());
            }
            if let Some(text) = app.pending_copy.take() {
                if clipboard::copy(&text).is_err() {
                    app.set_message("copy failed");
                }
            }
            if event::poll(Duration::from_millis(50))? {
                match event::read()? {
                    TermEvent::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key),
                    TermEvent::Paste(text) => app.handle_paste(&text),
                    TermEvent::Mouse(m) => app.handle_mouse(m, terminal.size()?.into()),
                    TermEvent::Resize(_, _) => {
                        let _ = graphics.refresh_cell_size(&mut std::io::stdout());
                        app.thumb_cols = graphics.thumb_cols();
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    })();
    let _ = graphics.clear_all(&mut std::io::stdout());
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    if mouse_on {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
    }
    if enhanced {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    ratatui::restore();

    // Stop agents and release untouched worktrees; prompt for any that have changes.
    let mut pending = app.close_all();
    let mut kept = Vec::new();
    while pending > 0 {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(session::Msg {
                body: session::UiMsg::Closed(closed),
                ..
            }) => {
                if closed.worktree_removed {
                    store.clear_worktree(&closed.key);
                }
                if closed.kept_worktree.is_some() {
                    kept.push(closed);
                } else {
                    println!("{}", closed.message);
                }
                pending -= 1;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    if !kept.is_empty() {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            let stdout = std::io::stdout();
            let mut writer = stdout.lock();
            for closed in kept {
                if let Some(kept_wt) = &closed.kept_worktree {
                    prompt_kept_worktree(
                        &closed.name,
                        &closed.key,
                        kept_wt,
                        &store,
                        &mut reader,
                        &mut writer,
                    );
                }
            }
        } else {
            for closed in kept {
                println!("{}", closed.message);
            }
        }
    }
    result
}

fn format_worktree_changes(state: worktree::State) -> String {
    let commits = match state.commits {
        0 => None,
        1 => Some("1 commit".to_string()),
        n => Some(format!("{n} commits")),
    };
    match (state.dirty, commits) {
        (true, Some(c)) => format!("uncommitted changes, {c}"),
        (true, None) => "uncommitted changes".to_string(),
        (false, Some(c)) => c,
        (false, None) => "changes".to_string(),
    }
}

fn prompt_kept_worktree<R: std::io::BufRead, W: Write>(
    name: &str,
    key: &str,
    kept: &session::KeptWorktree,
    store: &store::Store,
    reader: &mut R,
    writer: &mut W,
) {
    let wt = &kept.worktree;
    let changes = format_worktree_changes(kept.state);
    let _ = writeln!(
        writer,
        "{name} session closed; worktree {} ({changes}) at {}",
        wt.branch,
        wt.path.display()
    );
    let _ = write!(writer, "Delete worktree and branch {}? [y/N] ", wt.branch);
    let _ = writer.flush();

    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => {
            let _ = writeln!(writer);
            let _ = writeln!(writer, "kept {} at {}", wt.branch, wt.path.display());
        }
        Ok(_) => {
            let answer = line.trim();
            if answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes") {
                match wt.remove() {
                    Ok(()) => {
                        store.clear_worktree(key);
                        let _ = writeln!(writer, "deleted {}", wt.branch);
                    }
                    Err(e) => {
                        let _ = writeln!(writer, "worktree cleanup failed: {e}");
                    }
                }
            } else {
                let _ = writeln!(writer, "kept {} at {}", wt.branch, wt.path.display());
            }
        }
        Err(_) => {
            let _ = writeln!(writer);
            let _ = writeln!(writer, "kept {} at {}", wt.branch, wt.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_defaults_to_new_session_and_supports_resume() {
        let cli = Cli::try_parse_from(["mijote"]).unwrap();
        assert!(!cli.resume);
        assert!(cli.command.is_none());

        let cli = Cli::try_parse_from(["mijote", "--resume"]).unwrap();
        assert!(cli.resume);

        let cli = Cli::try_parse_from(["mijote", "-r"]).unwrap();
        assert!(cli.resume);

        let cli = Cli::try_parse_from(["mijote", "tui", "--resume"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Tui {
                resume: true,
                mode: None,
            })
        ));

        let cli = Cli::try_parse_from(["mijote", "--mode", "auto"]).unwrap();
        assert_eq!(cli.mode.as_deref(), Some("auto"));

        let cli = Cli::try_parse_from(["mijote", "tui", "--mode", "plan"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Tui {
                resume: false,
                mode: Some(m),
            }) if m == "plan"
        ));

        let cli =
            Cli::try_parse_from(["mijote", "ask", "claude", "--effort", "high", "hi"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Ask {
                agent,
                prompt,
                effort: Some(e),
                mode: None,
                images,
            }) if agent == "claude" && prompt == "hi" && e == "high" && images.is_empty()
        ));

        let cli = Cli::try_parse_from([
            "mijote", "ask", "-e", "low", "-m", "plan", "-i", "a.png", "--image", "b.jpg",
            "claude", "hi",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Ask {
                effort: Some(e),
                mode: Some(m),
                images,
                ..
            }) if e == "low"
                && m == "plan"
                && images == vec![std::path::PathBuf::from("a.png"), std::path::PathBuf::from("b.jpg")]
        ));
    }

    fn init_git_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn format_worktree_changes_describes_dirty_and_commits() {
        assert_eq!(
            format_worktree_changes(worktree::State {
                dirty: true,
                commits: 0
            }),
            "uncommitted changes"
        );
        assert_eq!(
            format_worktree_changes(worktree::State {
                dirty: false,
                commits: 1
            }),
            "1 commit"
        );
        assert_eq!(
            format_worktree_changes(worktree::State {
                dirty: false,
                commits: 3
            }),
            "3 commits"
        );
        assert_eq!(
            format_worktree_changes(worktree::State {
                dirty: true,
                commits: 2
            }),
            "uncommitted changes, 2 commits"
        );
    }

    #[test]
    fn prompt_kept_worktree_deletes_on_yes_and_clears_record() {
        let repo = init_git_repo();
        let root = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = store::Store::new(store_dir.path().to_path_buf());

        let wt = worktree::Worktree::create(repo.path(), root.path(), "claude").unwrap();
        std::fs::write(wt.path.join("dirty.txt"), "x").unwrap();
        let state = wt.state().unwrap();
        let rec = store::Record {
            agent: "claude".into(),
            cwd: repo.path().to_path_buf(),
            worktree: Some(wt.clone()),
            entries: vec![],
            model: None,
            effort: None,
            mode: None,
            label: None,
            session_id: None,
            task: None,
            closed: false,
            updated_at: None,
            pr: None,
        };
        store.save("1-claude", &rec).unwrap();

        let kept = session::KeptWorktree {
            worktree: wt.clone(),
            state,
        };
        let mut reader = std::io::Cursor::new("y\n");
        let mut out = Vec::new();
        prompt_kept_worktree(
            "Claude Code",
            "1-claude",
            &kept,
            &store,
            &mut reader,
            &mut out,
        );

        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Delete worktree and branch"));
        assert!(text.contains(&format!("deleted {}", wt.branch)));
        assert!(!wt.path.exists());
        let loaded = store.load(repo.path());
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0].1.worktree.is_none());
    }

    #[test]
    fn prompt_kept_worktree_keeps_on_default_or_eof() {
        let repo = init_git_repo();
        let root = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = store::Store::new(store_dir.path().to_path_buf());

        let wt = worktree::Worktree::create(repo.path(), root.path(), "claude").unwrap();
        std::fs::write(wt.path.join("dirty.txt"), "x").unwrap();
        let state = wt.state().unwrap();
        let kept = session::KeptWorktree {
            worktree: wt.clone(),
            state,
        };

        // Empty Enter defaults to keep.
        let mut reader = std::io::Cursor::new("\n");
        let mut out = Vec::new();
        prompt_kept_worktree(
            "Claude Code",
            "1-claude",
            &kept,
            &store,
            &mut reader,
            &mut out,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(&format!("kept {}", wt.branch)));
        assert!(wt.path.exists());

        // EOF (Ctrl-D) also keeps and prints a newline first.
        let mut eof = std::io::Cursor::new("");
        let mut out = Vec::new();
        prompt_kept_worktree("Claude Code", "1-claude", &kept, &store, &mut eof, &mut out);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(&format!("\nkept {}", wt.branch)));
        assert!(wt.path.exists());
    }
}
