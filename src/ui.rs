//! Rendering of the dashboard.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, Paragraph, Row, Sparkline, Table, TableState, Tabs, Wrap,
};

use crate::app::{App, Pane, age_of, format_age};

const PANES: [Pane; 3] = [Pane::Workflows, Pane::Queued, Pane::Running];

pub fn draw(frame: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(5),
            Constraint::Min(6),
            Constraint::Length(1),
        ])
        .split(frame.area());

    draw_summary(frame, app, chunks[0]);
    draw_history(frame, app, chunks[1]);
    draw_main(frame, app, chunks[2]);
    draw_footer(frame, app, chunks[3]);

    if app.pending.is_some() {
        draw_confirmation(frame, app, frame.area());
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

    let color = if pending.force {
        Color::Red
    } else {
        Color::Yellow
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

fn draw_summary(frame: &mut Frame, app: &App, area: Rect) {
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
        spans.push(Span::raw("   "));
        spans.push(Span::styled(
            format!("running {}", snapshot.in_progress_total),
            Style::default().fg(Color::Green).bold(),
        ));
        if let Some(oldest) = app.oldest_queued() {
            spans.push(Span::raw("   "));
            spans.push(Span::raw(format!("oldest wait {}", format_age(oldest))));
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
        lines.push(Line::from(Span::styled(
            format!(
                "{} repo(s) unreadable: {}",
                snapshot.failures.len(),
                snapshot.failures.join("; ")
            ),
            Style::default().fg(Color::Yellow),
        )));
    }
    if let Some(error) = &app.error {
        lines.push(Line::from(Span::styled(
            error.clone(),
            Style::default().fg(Color::Red),
        )));
    }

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
    let title = format!(" queued over time (now {last}, peak {peak}) ");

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

fn draw_workflows(frame: &mut Frame, app: &App, area: Rect) {
    let stats = app.workflow_stats();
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
        .map(|stat| {
            let filled = (stat.queued + stat.running) * bar_width / busiest;
            Row::new(vec![
                Cell::from(stat.name.clone()),
                Cell::from(stat.queued.to_string()).style(Style::default().fg(Color::Yellow)),
                Cell::from(stat.running.to_string()).style(Style::default().fg(Color::Green)),
                Cell::from(format_age(stat.oldest)),
                Cell::from("\u{2588}".repeat(filled)).style(Style::default().fg(Color::Yellow)),
            ])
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
    .block(bordered(&format!(" {} workflows ", stats.len())))
    .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    frame.render_stateful_widget(table, area, &mut table_state(app));
}

fn draw_runs(frame: &mut Frame, app: &App, area: Rect) {
    let runs = if app.pane == Pane::Queued {
        app.queued_by_age()
    } else {
        app.running_by_age()
    };
    let with_repo = app.target.is_owner();
    let rows: Vec<Row> = runs
        .iter()
        .map(|run| {
            let mut cells = vec![
                Cell::from(format_age(age_of(run.created_at)))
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
            Row::new(cells)
        })
        .collect();

    let truncated = app
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| app.pane == Pane::Queued && snapshot.queued_truncated);
    let title = if truncated {
        format!(" {} runs shown (sampled, oldest first) ", runs.len())
    } else {
        format!(" {} runs, oldest first ", runs.len())
    };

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
            "q quit  r refresh  p {}  tab/1-3 pane  arrows move  enter open  k kill  K force-kill  next refresh in {}s",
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
