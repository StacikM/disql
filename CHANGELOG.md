# Changelog

## v0.2.0

- **Updates:** DisQL tells you on startup when a new version is out, and `disql update` downloads it,
  checks its checksum and installs it. Turn the check off with `check_updates = false`.
- **Faster small tables:** a few rows now go on one page instead of up to four, so creating a table and adding the
  first rows needs fewer Discord requests.
- **Readable errors:** `another row already has 4 in column `id`, which must be unique` instead of
  `duplicate entry 'I64(4)'`, and syntax errors without Rust's debug formatting.
- **Setup:** bots owned by a Discord Developer Team now offer the team's real members, instead of a placeholder
  `team123...` user.
- Trusts the computer's own certificates too, so DisQL works behind company or school proxies.
- New README with a quick start, diagrams and an FAQ.

## v0.1.0

First release: SQL on Discord forums, transactions, triggers, stored procedures, Postgres server, slash commands,
private channels, setup wizard.
