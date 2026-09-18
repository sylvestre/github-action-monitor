# github-action-monitor

A terminal dashboard for the GitHub Actions queue of a repository: how many runs
are queued, which workflows they belong to, and how long the oldest one has been
waiting.

## Requirements

The [GitHub CLI](https://cli.github.com/) (`gh`) must be installed and
authenticated (`gh auth login`); the app calls `gh api` so it reuses that token.
Self-hosted runner stats are shown only when the token has admin rights on the
repository, and cancelling runs needs write access to it.

## Usage

```bash
cargo run --release                                  # defaults to uutils/coreutils
cargo run --release -- uutils/findutils --interval 30
cargo run --release -- https://github.com/rust-lang/cargo
cargo run --release -- --once                        # plain text summary, no TUI
```

| key | action |
| --- | --- |
| `q` / `Esc` | quit |
| `r` | refresh now |
| `p` | pause / resume auto-refresh |
| `Tab`, `1`..`3` | switch pane |
| `j` / `k`, arrows, `PgUp` / `PgDn` | move the selection |
| `Enter` | open the selected run in a browser |
| `x` | cancel the selected run (the whole workflow queue in the Workflows pane) |
| `X` | force-cancel, for runs GitHub refuses to cancel (the ones stuck in `queued` forever) |
| `y` / `n` | confirm or dismiss a pending cancellation |

Nothing is ever cancelled without a confirmation prompt.

## Panes

- **Workflows** - queued and running counts per workflow, with the longest wait.
- **Queued runs** - queued runs, oldest first: what is actually blocking.
- **Running** - runs currently executing.

Counts come from the API `total_count`, so they are exact. The per-run lists are
sampled (up to 400 queued runs) to keep the refresh cheap; the pane title says so
when the list is truncated.
