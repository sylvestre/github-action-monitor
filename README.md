# github-action-monitor

[![Crates.io](https://img.shields.io/crates/v/github-action-monitor.svg)](https://crates.io/crates/github-action-monitor)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/sylvestre/github-action-monitor/blob/main/LICENSE)
[![dependency status](https://deps.rs/repo/github/sylvestre/github-action-monitor/status.svg)](https://deps.rs/repo/github/sylvestre/github-action-monitor)
[![CodeCov](https://codecov.io/gh/sylvestre/github-action-monitor/branch/main/graph/badge.svg)](https://codecov.io/gh/sylvestre/github-action-monitor)

A terminal dashboard for the GitHub Actions queue of a repository - or of a whole
organisation: how many runs are queued, which workflows they belong to, and how
long the oldest one has been waiting.

![The dashboard watching the uutils/coreutils queue](docs/screenshot.png)

## Requirements

The [GitHub CLI](https://cli.github.com/) (`gh`) must be installed and
authenticated (`gh auth login`); the app calls `gh api` so it reuses that token.
Self-hosted runner stats are shown only when the token has admin rights on the
repository (or on the organisation), and cancelling runs needs write access.

## Installation

```bash
cargo binstall github-action-monitor   # prebuilt binary
cargo install github-action-monitor    # from source
```

Prebuilt binaries for Linux, macOS and Windows are also attached to the
[releases](https://github.com/sylvestre/github-action-monitor/releases).

## Usage

```bash
cargo run --release                                  # defaults to uutils/coreutils
cargo run --release -- uutils/findutils --interval 30
cargo run --release -- https://github.com/rust-lang/cargo
cargo run --release -- uutils                        # the whole organisation
cargo run --release -- --once                        # plain text summary, no TUI
```

| key | action |
| --- | --- |
| `q` / `Esc` | quit (`Esc` first drops a selection of several rows) |
| `r` | refresh now |
| `p` | pause / resume auto-refresh |
| `Tab`, `1`..`3` | switch pane |
| arrows, `PgUp` / `PgDn`, `Home` / `End` | move the selection |
| the same keys with `Shift` | select several rows, for `k`, `K`, `D` and `H` to act on all of them |
| `Enter` | open the selected run in a browser |
| `?` | show the details of the selected run: its pull request (`p` opens it), its jobs and which runners they wait for |
| `k` | cancel the selected run (the whole workflow queue in the Workflows pane) |
| `K` | force-cancel, for runs GitHub refuses to cancel |
| `D` | permanently delete the selected queued run, for the ones stuck in `queued` that even `K` cannot cancel |
| `H` | hide the selected queued run, for the ones that `D` cannot delete either |
| `U` | show the hidden runs again |
| `y` / `n` | confirm or dismiss a pending cancellation |

Nothing is ever cancelled or deleted without a confirmation prompt.

A selection of several rows stays on the same runs when the list is refreshed. The
runs that an action could not handle stay selected too, so that another key can be
tried on them: `K`, then `D`, then `H`.

GitHub sometimes keeps a run in the queue forever and refuses to cancel it, because
its jobs were never created or because its state is inconsistent. Such a run can only
be deleted, with `D`, which refuses the runs queued for less than a day. When the run
has jobs, try `K` first: `D` accepts it only once GitHub refused the force-cancel, as
the logs of these jobs are deleted too.

GitHub even refuses to delete some of them ("Could not delete the workflow run"): only
its support can help then. `H` hides such a run from the lists, the counters and the
longest wait. The hidden runs are remembered in
`~/.local/state/github-action-monitor/hidden-runs` (`XDG_STATE_HOME` is honoured;
`%LOCALAPPDATA%` is used on Windows).

## Repository or organisation

GitHub exposes workflow runs **per repository only**: there is no organisation-wide
runs endpoint. An argument without a `/` is therefore treated as an organisation
(or user) name, expanded into its repositories, and the results are merged into a
single view - the header then shows `owner/*` and how many repositories it covers.

Archived, disabled and forked repositories are skipped, and the remaining ones are
queried a few at a time. A repository that cannot be read (no access, Actions
disabled) is listed as a warning in the header instead of failing the refresh.
Each repository costs two API calls per refresh (a few more when it has over 100
queued or running runs), so `--interval` matters more here:
with a few dozen repositories, the default 60s already uses a good share of the
5000 calls/hour budget.

## Panes

- **Workflows** - queued and running counts per workflow, with the longest wait.
  In organisation mode, rows are grouped per `repository / workflow`, and the run
  panes gain a `repo` column.
- **Queued runs** - queued runs, oldest first: what is actually blocking.
- **Running** - runs currently executing.

Counts come from the API `total_count`, so they are exact. The per-run lists are
sampled to keep the refresh cheap: past 400 queued runs for a single repository, or
200 per repository in organisation mode, only the newest and the oldest ones are
fetched. The title of the queued pane says so when the list is truncated.

After 15 minutes, the title of the graph tells whether the queue is growing, steady or
draining, and how long it would take to empty at the pace of the last half hour. Runs
cancelled or deleted from the dashboard do not count as progress.

Waiting times are counted from the latest attempt, so re-running an old run does not
make it look stuck. With several thousand queued runs the oldest one may be out of
reach; the header then shows `oldest wait over ...`.

## License

MIT - see [LICENSE](LICENSE). Copyright (c) 2026 Sylvestre Ledru.
