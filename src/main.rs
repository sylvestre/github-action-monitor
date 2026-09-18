//! A terminal dashboard for the GitHub Actions queue of a repository.

mod app;
mod github;
mod ui;

use std::io;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::app::{App, Pane, format_age};

#[derive(Parser)]
#[command(
    version,
    about = "Watch the GitHub Actions queue of a repository from the terminal"
)]
struct Args {
    /// Repository to watch, as owner/name (a GitHub URL works too).
    #[arg(default_value = "uutils/coreutils")]
    repo: String,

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

    let repo = normalize_repo(&args.repo);

    if args.once {
        return print_once(&repo);
    }
    run_dashboard(App::new(repo, interval))
}

/// Accepts `owner/name`, `https://github.com/owner/name` and anything in between.
fn normalize_repo(input: &str) -> String {
    let trimmed = input.trim().trim_end_matches('/');
    let path = trimmed
        .rsplit_once("github.com")
        .map_or(trimmed, |(_, path)| path.trim_start_matches([':', '/']));
    path.split('/').take(2).collect::<Vec<_>>().join("/")
}

fn print_once(repo: &str) -> Result<()> {
    let snapshot = github::snapshot(repo)?;
    println!("{repo}");
    println!("queued      {}", snapshot.queued_total);
    println!("in progress {}", snapshot.in_progress_total);
    if let Some(oldest) = snapshot.queued.iter().map(|run| run.created_at).min() {
        println!("oldest wait {}", format_age(app::age_of(oldest)));
    }
    Ok(())
}

fn run_dashboard(mut app: App) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    let result = event_loop(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

fn event_loop<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
) -> Result<()> {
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

    match key.code {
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
        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
        KeyCode::PageDown => app.move_selection(10),
        KeyCode::PageUp => app.move_selection(-10),
        KeyCode::Home => app.select_edge(false),
        KeyCode::End => app.select_edge(true),
        KeyCode::Enter => app.open_selected(),
        KeyCode::Char('x') | KeyCode::Delete => app.request_kill(false),
        KeyCode::Char('X') => app.request_kill(true),
        _ => {}
    }
    true
}

#[cfg(test)]
mod tests {
    use super::normalize_repo;

    #[test]
    fn a_repo_argument_may_be_a_slug_or_a_url() {
        assert_eq!(normalize_repo("uutils/findutils"), "uutils/findutils");
        assert_eq!(normalize_repo("  uutils/diffutils/ "), "uutils/diffutils");
        assert_eq!(
            normalize_repo("https://github.com/rust-lang/cargo"),
            "rust-lang/cargo"
        );
        assert_eq!(
            normalize_repo("git@github.com:uutils/coreutils"),
            "uutils/coreutils"
        );
    }
}
