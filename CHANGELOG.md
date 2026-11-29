# Changelog

## v0.4.0

- **Encryption:** `disql encrypt` scrambles every row message on Discord with XChaCha20-Poly1305 (key in
  `[encryption]` or `DISQL_KEY`). `disql decrypt` turns it off, `disql rekey` switches keys; DisQL rewrites rows that
  don't match the settings when it starts. The crash-recovery journal and the backups posted on Discord are encrypted
  too. Plain rows posted by hand are accepted and replaced with encrypted ones. `disql settings` can turn it on/off.
- `SECURITY.md`, `CONTRIBUTING.md`, issue and pull request templates.
- CI checks formatting too, and the GitHub Actions use their Node 24 versions.

## v0.3.0

- **DisQL is now open source** under the GNU AGPL-3.0 (it was source-available before).
- **HTTP API** in `disql serve` (port 8080): `POST /query` with SQL and `?`/`$1` parameters, REST endpoints per table
  (list with filters, sorting and paging; get, insert, update, delete by primary key), and `POST /call/<procedure>`.
  JSON in, JSON out.
- **API keys**, made in `disql settings` → API keys: shown once, stored only as a hash, optionally read-only.
- **CORS**: list the websites allowed to call the API from a browser.
- The Postgres server and the HTTP API can each be turned off (`enabled` under `[postgres]` / `[http]`).
- **Run 24/7:** `disql service install|uninstall|start|stop|restart|status|logs` sets up `disql serve` as a systemd
  service (Linux), a Windows service, or a LaunchDaemon (`com.ctk.disql`, macOS). It starts with the computer and
  restarts after a crash.
- **Docker:** each release publishes `ghcr.io/stacikm/disql` (x64 + ARM); `Dockerfile` and `docker-compose.yml` included.
- DisQL now shuts down cleanly on SIGTERM (systemd, launchd, Docker) and Windows service stop, releasing its lock so
  it can start again straight away.

## v0.2.1

- **Export:** `disql export [file.sql|file.json]` saves every table, row, trigger, procedure and function. Works while
  `disql serve` is running.
- **Import:** `disql import` loads `.sql` / `.sql.gz` files, JSON (DisQL exports, or plain data like a list of objects,
  with column types worked out for you) and SQLite databases, all in one transaction. `--table` and `--append` let you
  pick the table and add to existing ones.
- **Automatic backups:** once a day while DisQL runs, to a `backups/` folder and as a compressed file in the `_disql`
  forum's new **backups** post, keeping the last 7. `disql backup` makes one right away. Settings under `[backups]`.
- **`disql settings`:** change every option from a menu; comments in `disql.toml` are kept.
- **Colorful terminal:** a DisQL banner, SQL syntax highlighting while you type, Tab completion for keywords, tables
  and columns, colored result tables (numbers right-aligned, NULL dimmed), and ✔ / ✘ for success and errors.
  The prompt turns yellow inside a transaction. Colors switch off when output is piped or `NO_COLOR` is set.
- **One bot only:** support for several bot tokens is gone, because using extra bots to get past rate limits goes
  against Discord's developer policy. Old `tokens = [...]` configs still work (the first token is used); `disql.toml`
  now has `token = "..."`, and the environment variable is `DISQL_TOKEN`.
- README FAQ now explains what Discord's developer rules actually say, including not storing sensitive data.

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
