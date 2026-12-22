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

use std::io::{BufRead, Write};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::Value;

use agent::acp::{
    AcpClient, ElicitationRequest, ElicitationResponse, Event, FieldKind, SelectOptionInfo,
    StopReason,
};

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
        let chosen = find_option("effort", &state.available, want)?;
        client.set_effort(&session, &chosen)?;
    }
    if let Some(want) = mode {
        let state = client.modes();
        if state.available.is_empty() {
            bail!("{} does not offer session modes", spec.name);
        }
        let chosen = find_option("mode", &state.available, want)?;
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
            answer_questions(req, &mut std::io::stdin().lock(), &mut std::io::stderr())
                .map_or(ElicitationResponse::Cancel, ElicitationResponse::Accept)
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

/// Id of the option whose id or name matches `want`, ignoring case.
fn find_option(kind: &str, options: &[SelectOptionInfo], want: &str) -> Result<String> {
    if let Some(o) = options
        .iter()
        .find(|o| o.id.eq_ignore_ascii_case(want) || o.name.eq_ignore_ascii_case(want))
    {
        return Ok(o.id.clone());
    }
    let names: Vec<_> = options.iter().map(|o| o.name.as_str()).collect();
    bail!("unknown {kind} `{want}`; try: {}", names.join(", "))
}

/// Ask each question of an elicitation on a plain terminal and collect the
/// answers. Blank or unusable input skips a field.
fn answer_questions<R: BufRead, W: Write>(
    req: &ElicitationRequest,
    reader: &mut R,
    out: &mut W,
) -> std::io::Result<serde_json::Map<String, Value>> {
    let mut content = serde_json::Map::new();
    writeln!(out, "\nquestion: {}", req.message)?;
    for item in app::pair_question_fields(&req.fields) {
        let field = &req.fields[item.field_idx];
        let custom = item.custom_idx.map(|ci| &req.fields[ci]);
        if let Some(t) = &field.title {
            writeln!(out, "  {t}")?;
        }
        if let Some(d) = &field.description {
            writeln!(out, "  {d}")?;
        }
        match &field.kind {
            FieldKind::SingleSelect { options, .. } | FieldKind::MultiSelect { options, .. } => {
                let multi = matches!(field.kind, FieldKind::MultiSelect { .. });
                let other = custom.map(|c| (c, c.title.as_deref().unwrap_or("Other")));
                for (i, o) in options.iter().enumerate() {
                    writeln!(out, "    {}) {}", i + 1, o.label)?;
                }
                if let Some((_, label)) = other {
                    writeln!(out, "    {}) {label}", options.len() + 1)?;
                }
                let nums: Vec<usize> = if multi {
                    ask_line(
                        reader,
                        out,
                        "  choices (comma-separated numbers, empty = skip): ",
                    )?
                    .split(',')
                    .filter_map(|p| p.trim().parse().ok())
                    .collect()
                } else {
                    let line = ask_line(reader, out, "  choice (empty = skip): ")?;
                    line.parse().ok().into_iter().collect()
                };
                let mut picked = nums
                    .iter()
                    .filter_map(|n| options.get(n.checked_sub(1)?))
                    .map(|o| Value::from(o.value.as_str()));
                if multi {
                    let picked: Vec<Value> = picked.collect();
                    if !picked.is_empty() {
                        content.insert(field.key.clone(), Value::Array(picked));
                    }
                } else if let Some(value) = picked.next() {
                    content.insert(field.key.clone(), value);
                }
                if let Some((c, label)) = other.filter(|_| nums.contains(&(options.len() + 1))) {
                    let text = ask_line(reader, out, &format!("  {label}: "))?;
                    if !text.is_empty() {
                        content.insert(c.key.clone(), Value::from(text));
                    }
                }
            }
            FieldKind::Bool { .. } => {
                let answer = ask_line(reader, out, "  yes/no (empty = skip): ")?;
                match answer.to_ascii_lowercase().as_str() {
                    "y" | "yes" | "true" | "1" => {
                        content.insert(field.key.clone(), Value::Bool(true));
                    }
                    "n" | "no" | "false" | "0" => {
                        content.insert(field.key.clone(), Value::Bool(false));
                    }
                    _ => {}
                }
            }
            FieldKind::Text { .. } | FieldKind::Number { .. } => {
                let answer = ask_line(reader, out, "  answer (empty = skip): ")?;
                let value = match &field.kind {
                    _ if answer.is_empty() => None,
                    FieldKind::Number { integer: true, .. } => {
                        answer.parse::<i64>().ok().map(Value::from)
                    }
                    FieldKind::Number { integer: false, .. } => {
                        answer.parse::<f64>().ok().map(Value::from)
                    }
                    _ => Some(Value::from(answer)),
                };
                if let Some(value) = value {
                    content.insert(field.key.clone(), value);
                }
            }
        }
    }
    Ok(content)
}

/// Show `prompt` and read one trimmed line (empty at end of input).
fn ask_line<R: BufRead, W: Write>(
    reader: &mut R,
    out: &mut W,
    prompt: &str,
) -> std::io::Result<String> {
    write!(out, "{prompt}")?;
    out.flush()?;
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn tui(resume: bool, default_mode: Option<String>) -> Result<()> {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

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
    // Redraw on input, agent messages, or a running spinner; otherwise once a
    // second, which keeps elapsed times and countdowns current.
    const IDLE_REDRAW: Duration = Duration::from_secs(1);
    let mut dirty = true;
    let mut last_draw = Instant::now();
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
                dirty = true;
            }
            dirty |= app.tick();
            if app.pending_image_paste {
                app.pending_image_paste = false;
                let result = clipboard::read_image();
                app.handle_clipboard_image(result);
                dirty = true;
            }
            if app.pending_bell {
                app.pending_bell = false;
                let mut out = std::io::stdout();
                let _ = out.write_all(b"\x07");
                let _ = out.flush();
            }
            if dirty || app.is_animating() || last_draw.elapsed() >= IDLE_REDRAW {
                dirty = false;
                last_draw = Instant::now();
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
            }
            if let Some(text) = app.pending_copy.take() {
                if clipboard::copy(&text).is_err() {
                    app.set_message("copy failed");
                    dirty = true;
                }
            }
            if event::poll(Duration::from_millis(50))? {
                dirty = true;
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

fn prompt_kept_worktree<R: BufRead, W: Write>(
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

    #[test]
    fn answer_questions_collects_each_field_kind_and_skips_blanks() {
        use agent::acp::{QuestionField, QuestionOption};
        let field = |key: &str, kind| QuestionField {
            key: key.into(),
            title: None,
            description: None,
            required: false,
            kind,
        };
        let options = || {
            ["a", "b"]
                .map(|v| QuestionOption {
                    value: v.into(),
                    label: v.to_uppercase(),
                    description: None,
                })
                .to_vec()
        };
        let single = || FieldKind::SingleSelect {
            options: options(),
            default: None,
        };
        let text = || FieldKind::Text { default: None };
        let number = |integer| FieldKind::Number {
            integer,
            default: None,
        };
        let req = ElicitationRequest {
            session_id: None,
            message: "setup".into(),
            fields: vec![
                field("one", single()),
                field("other", single()),
                field("other_custom", text()),
                field(
                    "many",
                    FieldKind::MultiSelect {
                        options: options(),
                        default: vec![],
                    },
                ),
                field("many_custom", text()),
                field("yes", FieldKind::Bool { default: None }),
                field("int", number(true)),
                field("float", number(false)),
                field("bad_int", number(true)),
                field("text", text()),
                field("blank", text()),
                field("out_of_range", single()),
                field("at_eof", text()),
            ],
        };
        let input = "2\n3\n mine \n1, 2,3\nextra\nYES\n4\n1.5\nx\n hi there \n\n9\n";
        let mut out = Vec::new();
        let got = answer_questions(&req, &mut std::io::Cursor::new(input), &mut out).unwrap();
        assert_eq!(
            Value::Object(got),
            serde_json::json!({
                "one": "b",
                "other_custom": "mine",
                "many": ["a", "b"],
                "many_custom": "extra",
                "yes": true,
                "int": 4,
                "float": 1.5,
                "text": "hi there",
            })
        );
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("question: setup"));
        assert!(out.contains("    3) Other"));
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
