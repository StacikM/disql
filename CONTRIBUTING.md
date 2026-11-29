# Contributing to DisQL

Thanks for wanting to help! Bug reports, ideas and pull requests are all welcome.

## Reporting bugs and asking for features

Open an [issue](https://github.com/StacikM/disql/issues/new/choose). For bugs, include `disql --version`, your
system (Windows / macOS / Linux), what you did and what happened. Security problems go through
[SECURITY.md](SECURITY.md) instead.

## Working on the code

You need [Rust](https://rustup.rs). No Discord bot is needed: the tests use a pretend Discord kept in memory.

```bash
git clone https://github.com/StacikM/disql
cd disql
cargo test                                   # all tests
cargo clippy --all-targets -- -D warnings    # lint (CI fails on any warning)
cargo fmt                                    # format
cargo run -- --offline repl                  # try it without Discord
```

Where things are:

| File | What it does |
|---|---|
| `src/engine.rs` | `Disql` and `Session`: running statements, transactions, triggers, procedures |
| `src/storage.rs` | The SQL engine's storage: the in-memory copy of the database |
| `src/sync.rs` | Loading from Discord and writing changes back (pages, journal) |
| `src/codec.rs` | Rows ↔ JSON message text |
| `src/discord.rs` | The real Discord connection (REST, gateway, slash commands) |
| `src/mock.rs` | The pretend Discord used by tests and `--offline` |
| `src/pg.rs`, `src/http.rs` | The Postgres server and the HTTP API |
| `src/main.rs`, `src/term.rs` | The `disql` command and its terminal output |

## Pull requests

- Keep a pull request to one change, and add a test for it when you can.
- Make sure `cargo test`, `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` pass.
- Add a line to `CHANGELOG.md` under the next version for anything users will notice.

By contributing, you agree that your contribution is licensed under the project's license,
the [GNU AGPL-3.0-or-later](LICENSE).
