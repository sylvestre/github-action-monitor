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
use crate::github::Target;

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
    let snapshot = github::snapshot(target)?;
    println!("{target}");
    if target.is_owner() {
        println!("repos       {}", snapshot.repos);
    }
    println!("queued      {}", snapshot.queued_total);
    println!("in progress {}", snapshot.in_progress_total);
    if let Some(oldest) = snapshot.queued.iter().map(|run| run.created_at).min() {
        println!("oldest wait {}", format_age(app::age_of(oldest)));
    }
    for failure in &snapshot.failures {
        eprintln!("warning: {failure}");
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
