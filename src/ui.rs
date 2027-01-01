//! Rendering of the dashboard.

use chrono::{Local, Utc};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Padding, Paragraph, Row, Sparkline, Table, TableState, Tabs, Wrap,
};

use crate::app::{Action, App, Inspected, Pane, format_age, format_oldest};
use crate::details::Job;
use crate::github::Run;

/// Longest message shown in the header, in lines.
const MAX_MESSAGE_LINES: usize = 3;

const PANES: [Pane; 3] = [Pane::Workflows, Pane::Queued, Pane::Running];

pub fn draw(frame: &mut Frame, app: &App) {
    let summary = summary_lines(app, frame.area().width.saturating_sub(2));
    let summary_height = u16::try_from(summary.len() + 2).unwrap_or(u16::MAX);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(summary_height),
            Constraint::Length(5),
            Constraint::Min(6),
            Constraint::Length(1),
        ])
        .split(frame.area());

    draw_summary(frame, app, summary, chunks[0]);
    draw_history(frame, app, chunks[1]);
    draw_main(frame, app, chunks[2]);
    draw_footer(frame, app, chunks[3]);

    if app.pending.is_some() {
        draw_confirmation(frame, app, frame.area());
    }
    if let Some(inspected) = &app.inspected {
        draw_details(frame, inspected, frame.area());
    }
}

/// Modal shown before anything is cancelled - nothing is killed without a `y`.
fn draw_confirmation(frame: &mut Frame, app: &App, area: Rect) {
    let Some(pending) = &app.pending else {
        return;
    };

    let horizontal = Layout::horizontal([Constraint::Max(70)]).flex(Flex::Center);
    let vertical = Layout::vertical([Constraint::Length(6)]).flex(Flex::Center);
    let [area] = horizontal.areas(area);
    let [area] = vertical.areas(area);

    let color = if pending.action == Action::Cancel {
        Color::Yellow
    } else {
        Color::Red
    };
    let text = vec![
        Line::from(Span::styled(
            pending.question(),
            Style::default().fg(color).bold(),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "y / enter confirm     n / esc keep it",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: true })
            .alignment(Alignment::Center)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(color))
                    .title(" confirm "),
            ),
        area,
    );
}

/// Unfinished jobs listed in the window about a run.
const MAX_LISTED_JOBS: usize = 6;

/// The window about a single run.
fn draw_details(frame: &mut Frame, inspected: &Inspected, area: Rect) {
    let [area] = Layout::horizontal([Constraint::Max(100)])
        .flex(Flex::Center)
        .areas(area);
    let lines = details_lines(inspected, area.width.saturating_sub(4));
    let height = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(area);

    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_style(Style::default().fg(Color::Cyan))
                .padding(Padding::horizontal(1))
                .title(format!(" run {} ", inspected.run.id))
                .title_bottom(" p open the PR   enter open the run   esc close "),
        ),
        area,
    );
}

fn details_lines(inspected: &Inspected, width: u16) -> Vec<Line<'static>> {
    let run = &inspected.run;
    let mut lines = Vec::new();
    // Long values continue on the next lines, below the first one.
    let mut field = |label: &str, value: &str, color: Color| {
        let width = usize::from(width.saturating_sub(12)).max(1);
        let text: Vec<char> = value.chars().collect();
        for (index, part) in text.chunks(width).enumerate() {
            let label = if index == 0 { label } else { "" };
            lines.push(Line::from(vec![
                Span::styled(format!("{label:<12}"), Style::default().fg(Color::Cyan)),
                Span::styled(part.iter().collect::<String>(), color),
            ]));
        }
    };

    field("repository", &run.repo, Color::Reset);
    field("workflow", run.workflow(), Color::Reset);
    field("title", run.title(), Color::Reset);

    let details = inspected.details.as_ref();
    match details.map(|details| &details.pull_request) {
        None => field("PR", "searching...", Color::DarkGray),
        Some(Ok(Some(pr))) => {
            let title = format!("#{} {} ({})", pr.number, pr.title, pr.state());
            field("PR", &title, Color::Green);
            field("", &pr.html_url, Color::Green);
        }
        Some(Ok(None)) => field("PR", no_pull_request(run), Color::DarkGray),
        Some(Err(error)) => field("PR", error, Color::Red),
    }

    let owner = run
        .head_repository
        .as_ref()
        .and_then(|repository| repository.full_name.split('/').next())
        .map_or_else(String::new, |owner| format!("{owner}:"));
    let commit = run.head_sha.as_deref().map_or_else(String::new, |sha| {
        format!(" at {}", sha.get(..10).unwrap_or(sha))
    });
    let branch = format!("{owner}{}{commit}", run.branch());
    field("branch", &branch, Color::Magenta);
    let actor = run
        .actor
        .as_ref()
        .map_or_else(String::new, |actor| format!(", by {}", actor.login));
    field("event", &format!("{}{actor}", run.event()), Color::Reset);

    let since = run.since().with_timezone(&Local);
    let attempt = match run.attempt {
        Some(attempt @ 2..) => format!(", attempt {attempt}"),
        _ => String::new(),
    };
    let age = format!(
        "{} ago, {}{attempt}",
        format_age(run.waiting_for(Utc::now())),
        since.format("%Y-%m-%d %H:%M")
    );
    field("triggered", &age, Color::Yellow);
    field("run", &run.html_url, Color::Reset);

    match details.map(|details| &details.jobs) {
        None => field("jobs", "fetching...", Color::DarkGray),
        Some(Err(error)) => field("jobs", error, Color::Red),
        Some(Ok(jobs)) if jobs.total_count == 0 => {
            field("jobs", "none", Color::Yellow);
        }
        Some(Ok(jobs)) => {
            field("jobs", &jobs.summary(), Color::Reset);
            let unfinished: Vec<&Job> = jobs.jobs.iter().filter(|job| !job.finished()).collect();
            for job in unfinished.iter().take(MAX_LISTED_JOBS) {
                let runner = if job.labels.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", job.labels.join(", "))
                };
                let text = format!("{}: {}{runner}", job.state(), job.name);
                field("", &text, Color::DarkGray);
            }
            if unfinished.len() > MAX_LISTED_JOBS {
                let more = format!("... and {} more", unfinished.len() - MAX_LISTED_JOBS);
                field("", &more, Color::DarkGray);
            }
        }
    }
    lines
}

/// Why no pull request is shown for a run.
fn no_pull_request(run: &Run) -> &'static str {
    match run.event() {
        "workflow_run" => "unknown: started by another workflow, GitHub does not say for which PR",
        event if event.starts_with("pull_request") => "not found, its branch may be gone",
        _ => "none",
    }
}

/// Cuts a message into lines of `width` characters. The header grows by as many
/// lines, so it has to be exact.
fn message_lines(message: &str, width: u16, color: Color) -> Vec<Line<'static>> {
    let width = usize::from(width).max(1);
    let words: Vec<&str> = message.split_whitespace().collect();
    let mut text: Vec<char> = words.join(" ").chars().collect();
    if text.len() > width * MAX_MESSAGE_LINES {
        text.truncate(width * MAX_MESSAGE_LINES - 1);
        text.push('\u{2026}');
    }
    text.chunks(width)
        .map(|line| Line::styled(line.iter().collect::<String>(), color))
        .collect()
}

/// The content of the header: the counters, then what went wrong if anything did.
fn summary_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let mut spans = vec![
        Span::styled(
            app.target.to_string(),
            Style::default().fg(Color::Cyan).bold(),
        ),
        Span::raw("  "),
    ];

    if let Some(snapshot) = &app.snapshot {
        if app.target.is_owner() {
            spans.push(Span::raw(format!("{} repos   ", snapshot.repos)));
        }
        spans.push(Span::styled(
            format!("queued {}", snapshot.queued_total),
            Style::default().fg(Color::Yellow).bold(),
        ));
        if !app.hidden_runs.is_empty() {
            spans.push(Span::styled(
                format!(" (+{} hidden, U shows)", app.hidden_runs.len()),
                Style::default().fg(Color::DarkGray),
            ));
        }
        spans.push(Span::raw("   "));
        spans.push(Span::styled(
            format!("running {}", snapshot.in_progress_total),
            Style::default().fg(Color::Green).bold(),
        ));
        if let Some(oldest) = app.oldest_queued() {
            spans.push(Span::raw("   "));
            spans.push(Span::raw(format!(
                "oldest wait {}",
                format_oldest(oldest, snapshot.oldest_known)
            )));
        }
        if !snapshot.runners.is_empty() {
            let busy = snapshot.runners.iter().filter(|runner| runner.busy).count();
            let online = snapshot
                .runners
                .iter()
                .filter(|runner| runner.online())
                .count();
            spans.push(Span::raw("   "));
            spans.push(Span::raw(format!(
                "self-hosted {busy}/{online} busy ({} registered)",
                snapshot.runners.len()
            )));
        }
        spans.push(Span::raw("   "));
        spans.push(Span::styled(
            format!("updated {}", snapshot.fetched_at.format("%H:%M:%S")),
            Style::default().fg(Color::DarkGray),
        ));
    } else if app.error.is_none() {
        spans.push(Span::raw("fetching..."));
    }

    let mut lines = vec![Line::from(spans)];
    if let Some(snapshot) = &app.snapshot
        && !snapshot.failures.is_empty()
    {
        let message = format!(
            "{} repo(s) unreadable: {}",
            snapshot.failures.len(),
            snapshot.failures.join("; ")
        );
        lines.extend(message_lines(&message, width, Color::Yellow));
    }
    if let Some(error) = &app.error {
        lines.extend(message_lines(error, width, Color::Red));
    }
    lines
}

fn draw_summary(frame: &mut Frame, app: &App, lines: Vec<Line>, area: Rect) {
    let title = if app.loading {
        " GitHub Actions queue (refreshing) "
    } else if app.paused {
        " GitHub Actions queue (paused) "
    } else {
        " GitHub Actions queue "
    };

    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(title)),
        area,
    );
}

fn draw_history(frame: &mut Frame, app: &App, area: Rect) {
    let data: Vec<u64> = app.history.iter().copied().collect();
    let last = data.last().copied().unwrap_or(0);
    let peak = data.iter().copied().max().unwrap_or(0);
    let trend = app
        .trend()
        .map_or_else(String::new, |trend| format!(" - {trend}"));
    let title = format!(" queued over time (now {last}, peak {peak}){trend} ");

    frame.render_widget(
        Sparkline::default()
            .block(Block::default().borders(Borders::ALL).title(title))
            .data(&data)
            .style(Style::default().fg(Color::Yellow)),
        area,
    );
}

fn draw_main(frame: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(3)])
        .split(area);

    let selected = PANES.iter().position(|pane| *pane == app.pane).unwrap_or(0);
    let titles: Vec<Line> = PANES
        .iter()
        .map(|pane| Line::from(format!(" {} ", pane.title())))
        .collect();
    frame.render_widget(
        Tabs::new(titles)
            .select(selected)
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan).bold())
            .divider(""),
        chunks[0],
    );

    match app.pane {
        Pane::Workflows => draw_workflows(frame, app, chunks[1]),
        Pane::Queued | Pane::Running => draw_runs(frame, app, chunks[1]),
    }
}

fn table_state(app: &App) -> TableState {
    TableState::default().with_selected(Some(app.selected))
}

/// Rows selected with shift stand out from the others.
fn mark(row: Row<'_>, marked: bool) -> Row<'_> {
    if marked {
        row.style(Style::default().bg(Color::Blue))
    } else {
        row
    }
}

/// Reminds in the title of a table that several rows are selected.
fn selection_hint(marked: usize) -> String {
    if marked == 0 {
        String::new()
    } else {
        format!("- {marked} selected, esc clears ")
    }
}

fn draw_workflows(frame: &mut Frame, app: &App, area: Rect) {
    let stats = app.workflow_stats();
    let marked = app.marked_rows();
    let busiest = stats
        .iter()
        .map(|stat| stat.queued + stat.running)
        .max()
        .unwrap_or(1)
        .max(1);
    // Width left for the bar once the fixed columns and the borders are taken out.
    let name_width = if app.target.is_owner() { 52 } else { 40 };
    let bar_width = usize::from(area.width.saturating_sub(name_width + 8 + 8 + 10 + 4));

    let rows: Vec<Row> = stats
        .iter()
        .enumerate()
        .map(|(index, stat)| {
            let filled = (stat.queued + stat.running) * bar_width / busiest;
            let cells = vec![
                Cell::from(stat.name.clone()),
                Cell::from(stat.queued.to_string()).style(Style::default().fg(Color::Yellow)),
                Cell::from(stat.running.to_string()).style(Style::default().fg(Color::Green)),
                Cell::from(format_age(stat.oldest)),
                Cell::from("\u{2588}".repeat(filled)).style(Style::default().fg(Color::Yellow)),
            ];
            mark(Row::new(cells), marked.contains(&index))
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(name_width),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Min(4),
        ],
    )
    .header(header_row(&["workflow", "queued", "running", "oldest", ""]))
    .block(bordered(&format!(
        " {} workflows {}",
        stats.len(),
        selection_hint(marked.len())
    )))
    .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    frame.render_stateful_widget(table, area, &mut table_state(app));
}

fn draw_runs(frame: &mut Frame, app: &App, area: Rect) {
    let runs = app.pane_runs();
    let marked = app.marked_rows();
    let now = Utc::now();
    let with_repo = app.target.is_owner();
    let rows: Vec<Row> = runs
        .iter()
        .enumerate()
        .map(|(index, run)| {
            let mut cells = vec![
                Cell::from(format_age(run.waiting_for(now)))
                    .style(Style::default().fg(Color::Yellow)),
            ];
            if with_repo {
                cells.push(
                    Cell::from(run.short_repo().to_owned()).style(Style::default().fg(Color::Cyan)),
                );
            }
            cells.extend([
                Cell::from(run.workflow().to_owned()),
                Cell::from(run.branch().to_owned()).style(Style::default().fg(Color::Magenta)),
                Cell::from(run.event().to_owned()).style(Style::default().fg(Color::DarkGray)),
                Cell::from(run.title().to_owned()),
            ]);
            mark(Row::new(cells), marked.contains(&index))
        })
        .collect();

    let truncated = app
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| app.pane == Pane::Queued && snapshot.queued_truncated);
    let mut title = if truncated {
        format!(" {} runs shown (sampled, oldest first) ", runs.len())
    } else {
        format!(" {} runs, oldest first ", runs.len())
    };

    title.push_str(&selection_hint(marked.len()));

    let mut widths = vec![Constraint::Length(10)];
    let mut labels = vec!["waiting"];
    if with_repo {
        widths.push(Constraint::Length(18));
        labels.push("repo");
    }
    widths.extend([
        Constraint::Length(24),
        Constraint::Length(22),
        Constraint::Length(14),
        Constraint::Min(20),
    ]);
    labels.extend(["workflow", "branch", "event", "title"]);

    let table = Table::new(rows, widths)
        .header(header_row(&labels))
        .block(bordered(&title))
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    frame.render_stateful_widget(table, area, &mut table_state(app));
}

fn header_row(labels: &[&str]) -> Row<'static> {
    Row::new(
        labels
            .iter()
            .map(|label| Cell::from((*label).to_owned()))
            .collect::<Vec<_>>(),
    )
    .style(Style::default().fg(Color::Cyan).bold())
    .bottom_margin(0)
}

fn bordered(title: &str) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .title(title.to_owned())
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let hint = app.status.clone().unwrap_or_else(|| {
        format!(
            "q quit  r refresh  p {}  tab/1-3 pane  arrows move (+shift: select)  enter open  ? details  k kill  K force-kill  D delete stuck  H hide  next refresh in {}s",
            if app.paused { "resume" } else { "pause" },
            app.next_refresh_in().as_secs()
        )
    });
    frame.render_widget(
        Paragraph::new(Span::styled(hint, Style::default().fg(Color::DarkGray)))
            .alignment(Alignment::Left),
        area,
    );
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::draw;
    use crate::app::tests::{app_with, recent_run, refresh_with, snapshot_of};
    use crate::app::{Action, App, Inspected, Pane};
    use crate::details::tests::sample as details_sample;
    use crate::github::{Runner, Target};

    fn repo() -> Target {
        Target::Repo("uutils/coreutils".into())
    }

    /// The screen as text, one line per row.
    fn render(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .chunks(usize::from(width))
            .map(|row| row.iter().map(ratatui::buffer::Cell::symbol).collect())
            .collect::<Vec<String>>()
            .join("\n")
    }

    #[track_caller]
    fn assert_shows(screen: &str, expected: &[&str]) {
        for text in expected {
            assert!(screen.contains(text), "{text:?} is missing from\n{screen}");
        }
    }

    #[test]
    fn a_failed_refresh_is_visible() {
        let app = app_with(repo(), Err("failed to run `gh`\nis it installed?".into()));
        let screen = render(&app, 100, 24);
        assert_shows(
            &screen,
            &["uutils/coreutils", "failed to run `gh` is it installed?"],
        );
    }

    #[test]
    fn a_long_error_is_wrapped_then_cut() {
        let app = app_with(repo(), Err(format!("start {} end", "x".repeat(60))));
        assert_shows(&render(&app, 40, 24), &["start xxx", "x end", "Workflows"]);

        let app = app_with(repo(), Err(format!("start {} end", "x".repeat(500))));
        let screen = render(&app, 40, 24);
        assert_shows(&screen, &["start xxx", "x\u{2026}", "Workflows"]);
        assert!(!screen.contains(" end"));
    }

    #[test]
    fn unreadable_repositories_are_listed_in_the_header() {
        let mut snapshot = snapshot_of(vec![recent_run(1, "CICD", 5)], vec![]);
        snapshot.repos = 2;
        snapshot.failures = vec!["uutils/secret: Not Found".into()];
        let app = app_with(Target::Owner("uutils".into()), Ok(snapshot));
        assert_shows(
            &render(&app, 120, 24),
            &[
                "uutils/*",
                "2 repos",
                "1 repo(s) unreadable: uutils/secret: Not Found",
                "coreutils / CICD",
            ],
        );
    }

    #[test]
    fn the_summary_counts_runs_and_runners() {
        let mut snapshot = snapshot_of(
            vec![recent_run(1, "CICD", 185), recent_run(2, "Docs", 5)],
            vec![recent_run(3, "CICD", 1)],
        );
        snapshot.runners = [("online", true), ("online", false), ("offline", false)]
            .map(|(status, busy)| Runner {
                status: status.into(),
                busy,
            })
            .into();
        snapshot.oldest_known = false;
        let app = app_with(repo(), Ok(snapshot));
        assert_shows(
            &render(&app, 140, 24),
            &[
                "queued 2",
                "running 1",
                "oldest wait over 3h 05m",
                "self-hosted 1/2 busy (3 registered)",
                "2 workflows",
            ],
        );
    }

    #[test]
    fn the_trend_is_shown_even_on_a_narrow_terminal() {
        let queue = |count: u64, minutes_ago| {
            let runs = (0..count).map(|id| recent_run(id, "CICD", 5)).collect();
            let mut snapshot = snapshot_of(runs, vec![]);
            snapshot.fetched_at -= chrono::TimeDelta::minutes(minutes_ago);
            snapshot
        };
        let mut app = app_with(repo(), Ok(queue(120, 30)));
        assert!(!render(&app, 80, 24).contains(") - "));
        refresh_with(&mut app, queue(100, 0));
        assert_shows(
            &render(&app, 80, 24),
            &["(now 100, peak 120) - draining by 40/h, ~3h left"],
        );
    }

    #[test]
    fn the_queued_pane_lists_the_oldest_run_first() {
        let mut run = recent_run(1, "Docs", 5);
        run.head_branch = Some("topic".into());
        run.display_title = Some("Fix the manual".into());
        let mut snapshot = snapshot_of(vec![run, recent_run(2, "CICD", 90)], vec![]);
        snapshot.queued_truncated = true;
        let mut app = app_with(repo(), Ok(snapshot));
        app.select_pane(Pane::Queued);

        let screen = render(&app, 120, 24);
        assert_shows(&screen, &["1h 30m", "topic", "Fix the manual", "sampled"]);
        assert!(screen.find("CICD") < screen.find("Docs"));
    }

    #[test]
    fn the_rows_selected_with_shift_are_highlighted() {
        let runs = (1..=4).map(|id| recent_run(id, "CICD", 5)).collect();
        let mut app = app_with(repo(), Ok(snapshot_of(runs, vec![])));
        app.select_pane(Pane::Queued);
        app.move_selection(2, true);
        assert_shows(&render(&app, 100, 24), &["first - 3 selected, esc clears"]);

        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let blue = (0..24).filter(|y| buffer[(3, *y)].bg == ratatui::style::Color::Blue);
        assert_eq!(blue.count(), 3);
    }

    #[test]
    fn the_window_about_a_run_links_to_its_pull_request() {
        let mut run = recent_run(7, "CICD", 5);
        run.event = Some("pull_request".into());
        run.html_url = "https://github.com/uutils/coreutils/actions/runs/7".into();
        let mut app = app_with(repo(), Ok(snapshot_of(vec![], vec![])));
        app.inspected = Some(Inspected { run, details: None });
        assert_shows(&render(&app, 100, 30), &["run 7", "searching..."]);

        app.inspected.as_mut().unwrap().details = Some(details_sample());
        for (width, height) in [(100, 30), (80, 24)] {
            assert_shows(
                &render(&app, width, height),
                &[
                    "#12210 dd: fix stdin (open, by someone)",
                    "https://github.com/uutils/coreutils/pull/12210 ",
                    "https://github.com/uutils/coreutils/actions/runs/7 ",
                    "3: 2 queued, 1 success",
                    "queued: Tests [ubuntu-latest]",
                    "p open the PR",
                ],
            );
        }
        render(&app, 5, 5);
    }

    #[test]
    fn a_missing_pull_request_is_explained() {
        let mut run = recent_run(7, "SizeComment", 5);
        run.event = Some("workflow_run".into());
        let mut details = details_sample();
        details.pull_request = Ok(None);
        let mut app = app_with(repo(), Ok(snapshot_of(vec![], vec![])));
        app.inspected = Some(Inspected {
            run,
            details: Some(details),
        });
        assert_shows(&render(&app, 100, 30), &["started by another workflow"]);
    }

    #[test]
    fn a_cancellation_is_confirmed_in_a_modal() {
        let snapshot = snapshot_of(
            vec![recent_run(1, "CICD", 5), recent_run(2, "CICD", 5)],
            vec![],
        );
        let mut app = app_with(repo(), Ok(snapshot));
        app.request_kill(Action::ForceCancel);
        assert_shows(
            &render(&app, 100, 24),
            &["force-cancel 2 runs of CICD?", "y / enter confirm"],
        );
        app.dismiss_kill();
        app.select_pane(Pane::Queued);
        app.hide_selected();
        assert_shows(&render(&app, 100, 24), &["queued 1 (+1 hidden, U shows)"]);
        app.dismiss_kill();
        assert_shows(&render(&app, 100, 24), &["nothing was changed"]);
    }

    #[test]
    fn a_tiny_terminal_does_not_panic() {
        let app = app_with(repo(), Err("some error".into()));
        for (width, height) in [(1, 1), (2, 3), (10, 5)] {
            render(&app, width, height);
        }
    }
}
