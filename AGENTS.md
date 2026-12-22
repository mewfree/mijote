# AGENTS.md — mijote

`project.org` is the canonical task tracker. Check it before starting work and
mark tasks `** DONE` when finished. Do not add features without a task entry.

## source layout

| Path | Purpose |
|------|---------|
| `src/main.rs` | clap, TUI lifecycle, event loop, `ask` and other subcommands |
| `src/app.rs` | app state and key/mouse handling (no rendering) |
| `src/agent/` | agent registry, ACP client, adapter install, account quota |
| `src/session.rs` | one agent session: transcript, prompt queue, worker thread |
| `src/store.rs` | on-disk session records, prompt history, UI preferences |
| `src/worktree.rs` | git worktree per session |
| `src/git_status.rs` | background git and GitHub PR status polling |
| `src/files.rs` | `@` mentions, image attachments, prompt expansion |
| `src/clipboard.rs`, `src/selection.rs` | clipboard access, mouse text selection |
| `src/editor.rs` | prompt buffer, cursor, vim normal mode (no ui deps) |
| `src/ui/` | ratatui rendering, markdown, Kitty image thumbnails |

Rule: `agent/`, `session.rs` and `worktree.rs` never import from `ui/` or `app.rs`,
so they can be lifted into a core crate later if a second frontend appears.

## conventions

- Rust edition 2021, stable; `make fmt` and `make lint` before finishing
- No `unwrap()` in non-test code; `thiserror` for typed errors in `agent/`, `anyhow` in `main.rs`
- Unit tests in-file (`#[cfg(test)]`), integration tests in `tests/`
- Backends wrap official agent CLIs; never extract or proxy subscription credentials
