//! A terminal dashboard for the GitHub Actions queue of a repository.

mod app;
mod details;
mod github;
mod hidden;
mod trend;
mod ui;

use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use clap::Parser;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::app::{Action, App, Pane, format_oldest};
use crate::github::Target;
use crate::hidden::Hidden;

#[derive(Parser)]
#[command(
    version,
    about = "Watch the GitHub Actions queue of a repository from the terminal"
)]
struct Args {
    /// What to watch: a repository as owner/name (a GitHub URL works too), or
    /// just an organisation/user name to watch all of its repositories at once.
    #[arg(default_value = "uutils/coreutils")]
    target: String,

    /// Seconds between two refreshes.
    #[arg(short, long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(10..))]
    interval: u64,

    /// Print a one-shot summary instead of starting the dashboard.
    #[arg(long)]
    once: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let interval = Duration::from_secs(args.interval);

    let target = normalize_target(&args.target);

    if args.once {
        return print_once(&target);
    }
    run_dashboard(App::new(target, interval))
}

/// Accepts `owner/name`, `https://github.com/owner/name` and anything in
/// between; a bare `owner` means every repository of that organisation or user,
/// since GitHub only exposes workflow runs per repository.
fn normalize_target(input: &str) -> Target {
    let trimmed = input.trim().trim_end_matches('/');
    let path = trimmed
        .rsplit_once("github.com")
        .map_or(trimmed, |(_, path)| path.trim_start_matches([':', '/']));
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let owner = parts.next().unwrap_or_default().to_owned();
    match parts.next() {
        Some(name) => Target::Repo(format!("{owner}/{name}")),
        None => Target::Owner(owner),
    }
}

fn print_once(target: &Target) -> Result<()> {
    let mut snapshot = github::snapshot(target)?;
    let hidden = Hidden::load()?.take_from(&mut snapshot);
    println!("{target}");
    if target.is_owner() {
        println!("repos       {}", snapshot.repos);
    }
    println!("queued      {}", snapshot.queued_total);
    if !hidden.is_empty() {
        println!("hidden      {}", hidden.len());
    }
    println!("in progress {}", snapshot.in_progress_total);
    if let Some(oldest) = snapshot.queued.iter().map(github::Run::since).min() {
        println!(
            "oldest wait {}",
            format_oldest(Utc::now() - oldest, snapshot.oldest_known)
        );
    }
    for failure in &snapshot.failures {
        eprintln!("warning: {failure}");
    }
    Ok(())
}

fn run_dashboard(mut app: App) -> Result<()> {
    // Also installs a panic hook that gives the terminal back.
    let result = ratatui::try_init()
        .map_err(Into::into)
        .and_then(|mut terminal| event_loop(&mut terminal, &mut app));
    ratatui::restore();
    result
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    loop {
        app.tick();
        terminal.draw(|frame| ui::draw(frame, app))?;

        if event::poll(Duration::from_millis(250))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && !handle_key(app, key)
        {
            return Ok(());
        }
    }
}

/// Returns false when the user asked to quit.
fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    app.status = None;

    if app.pending.is_some() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Enter => app.confirm_kill(),
            _ => app.dismiss_kill(),
        }
        return true;
    }

    if app.inspected.is_some() {
        match key.code {
            KeyCode::Enter => app.open_selected(),
            KeyCode::Char('p') => app.open_pull_request(),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return false,
            KeyCode::Char('?' | 'q') | KeyCode::Esc => app.inspected = None,
            _ => {}
        }
        return true;
    }

    // With shift, moving selects all the rows on the way.
    let extend = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        KeyCode::Esc if app.clear_marks() => {}
        KeyCode::Char('q') | KeyCode::Esc => return false,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return false,
        KeyCode::Char('r') => app.refresh(),
        KeyCode::Char('p') => app.paused = !app.paused,
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
            let pane = app.pane.next();
            app.select_pane(pane);
        }
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
            let pane = app.pane.previous();
            app.select_pane(pane);
        }
        KeyCode::Char('1') => app.select_pane(Pane::Workflows),
        KeyCode::Char('2') => app.select_pane(Pane::Queued),
        KeyCode::Char('3') => app.select_pane(Pane::Running),
        KeyCode::Down => app.move_selection(1, extend),
        KeyCode::Up => app.move_selection(-1, extend),
        KeyCode::PageDown => app.move_selection(10, extend),
        KeyCode::PageUp => app.move_selection(-10, extend),
        KeyCode::Home => app.select_edge(false, extend),
        KeyCode::End => app.select_edge(true, extend),
        KeyCode::Enter => app.open_selected(),
        KeyCode::Char('?') => app.inspect_selected(),
        KeyCode::Char('k') | KeyCode::Delete => app.request_kill(Action::Cancel),
        KeyCode::Char('K') => app.request_kill(Action::ForceCancel),
        KeyCode::Char('D') => app.request_delete(),
        KeyCode::Char('H') => app.hide_selected(),
        KeyCode::Char('U') => app.show_hidden(),
        _ => {}
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{Target, normalize_target};

    fn repo(slug: &str) -> Target {
        Target::Repo(slug.to_owned())
    }

    #[test]
    fn a_repo_argument_may_be_a_slug_or_a_url() {
        assert_eq!(
            normalize_target("uutils/findutils"),
            repo("uutils/findutils")
        );
        assert_eq!(
            normalize_target("  uutils/diffutils/ "),
            repo("uutils/diffutils")
        );
        assert_eq!(
            normalize_target("https://github.com/rust-lang/cargo"),
            repo("rust-lang/cargo")
        );
        assert_eq!(
            normalize_target("git@github.com:uutils/coreutils"),
            repo("uutils/coreutils")
        );
    }

    #[test]
    fn a_bare_name_watches_the_whole_owner() {
        assert_eq!(normalize_target("uutils"), Target::Owner("uutils".into()));
        assert_eq!(normalize_target("uutils/"), Target::Owner("uutils".into()));
        assert_eq!(
            normalize_target("https://github.com/uutils"),
            Target::Owner("uutils".into())
        );
    }
}
