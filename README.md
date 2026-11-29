<div align="center">

<img src="assets/logo.svg" alt="DisQL logo" width="140">

# DisQL

**A SQL database that stores its data on a Discord server instead of on disk.**

[![Release](https://img.shields.io/github/v/release/StacikM/disql?color=5865F2&label=release)](https://github.com/StacikM/disql/releases/latest)
[![CI](https://github.com/StacikM/disql/actions/workflows/ci.yml/badge.svg)](https://github.com/StacikM/disql/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-5865F2)
![Made with Rust](https://img.shields.io/badge/made%20with-Rust-dea584)
[![License: AGPL v3](https://img.shields.io/badge/license-AGPL--3.0-blue)](LICENSE)

</div>

Write normal SQL (tables, `JOIN`s, `GROUP BY`, transactions...) and DisQL keeps the data as **forums, posts and
messages** on your Discord server. You can query it from your terminal, from any Postgres tool or library, with
slash commands, or just browse and edit the rows in Discord.

```
disql> CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
disql> INSERT INTO users VALUES (1, 'alice', 30), (2, 'bob', 25);
disql> SELECT name FROM users WHERE age > 26;
 name
-------
 alice
(1 row)
```

## Quick start

1. **Download** DisQL for your computer from the [latest release](https://github.com/StacikM/disql/releases/latest) and unpack it.
2. **Make a Discord bot**: [Developer Portal](https://discord.com/developers/applications) → **New Application** →
   **Bot** tab → **Reset Token** (copy it) → turn on **MESSAGE CONTENT INTENT**.
3. **Run `disql`** (double-click `disql.exe` on Windows). It asks a few questions, sets everything up, and opens a SQL prompt.

That's it. To look around first without a bot, run `disql --offline repl`. It uses a pretend Discord kept in
memory, so nothing is saved.

> **macOS:** the download isn't signed by Apple, so run `xattr -d com.apple.quarantine disql` once before starting it.

## How it works

```mermaid
flowchart TD
    S["Discord server"] --> C["Category 'DisQL: main'<br/><i>the database</i>"]
    C --> M["Forum '_disql'<br/><i>schemas, triggers, procedures, journal, lock</i>"]
    C --> T1["Forum 'users'<br/><i>a table</i>"]
    C --> T2["Forum 'posts'<br/><i>another table</i>"]
    T1 --> P1["Post 'page 1'<br/><i>a page of rows</i>"]
    T1 --> P2["Post 'page 2'"]
    P1 --> R1["Message: id 1, name alice<br/><i>a row, stored as JSON</i>"]
    P1 --> R2["Message: id 2, name bob"]
```

| Database | On Discord |
|---|---|
| Database | A category (`DisQL: main`) |
| Table | A **forum channel** |
| Page of rows | A **forum post**, tagged 📄 `page` (and 🔒 `full` when it's full) |
| Row | A **message**, written as JSON: `{"id":1,"name":"alice"}` |
| Primary key | The `PRIMARY KEY` column, or the message ID if there isn't one |
| Schemas, triggers, procedures | Posts in the `_disql` forum |
| Transaction | `BEGIN ... COMMIT`. Nothing reaches Discord before `COMMIT`, and a journal finishes it if DisQL crashes halfway |

```mermaid
flowchart LR
    A["Terminal<br/>disql repl"] --> D
    B["Postgres tools & libraries<br/>psql, DBeaver, Python, Node..."] -->|Postgres protocol| D
    E["Slash commands<br/>/sql /call /tables"] --> D
    D["DisQL<br/><i>whole database in memory</i>"] <-->|"loads on start,<br/>writes every change"| F["Discord server"]
```

Queries run on a copy of the database kept in memory, so reads are instant. Every change is written to Discord,
spread over several posts at once, because Discord rate-limits each channel separately.

## Features

- **Real SQL**, powered by [GlueSQL](https://github.com/gluesql/gluesql): `JOIN`, `GROUP BY`, `HAVING`, subqueries,
  `CASE`, aggregates, `ALTER TABLE`, `PRIMARY KEY` / `UNIQUE` / `NOT NULL` / `DEFAULT` / `REFERENCES`, and 25 data types.
- **Transactions** with `BEGIN` / `COMMIT` / `ROLLBACK`, crash recovery, and one transaction at a time across connections.
- **Postgres-compatible server** (`disql serve`): connect with `psql`, DBeaver, or the Postgres library of almost any language.
- **HTTP API** (also in `disql serve`): send SQL or use REST endpoints per table and get JSON back, with API keys
  and read-only keys. Good for websites, bots and game plugins.
- **Edit data in Discord**: post a JSON message to add a row, delete one to delete it, or use **Apps → Edit row**.
  Invalid rows get a ❌ reaction.
- **Slash commands**: `/sql`, `/call`, `/tables`, `/describe`.
- **Triggers** that run SQL or post a message when rows change, and **stored procedures**.
- **Private by default**: only the bots and the roles/users you choose can see the database's channels.
- **Optional encryption**: `disql encrypt` scrambles every row on Discord so only DisQL with your key can read it.
- **Setup wizard**: `disql setup` checks your bot, finds your server and writes the config for you.
- **Updates**: tells you when there's a new version, and `disql update` installs it.
- **Runs 24/7**: `disql service install` (systemd, Windows service, launchd), or the Docker image.
- **Backups, import & export**: daily automatic backups (to a folder and to Discord), and import from `.sql`, JSON or SQLite.
- **Nice terminal**: syntax highlighting, Tab completion, colored results, and `disql settings` to change options from a menu.

## Using it

```bash
disql                      # first time: setup; after that: the SQL prompt
disql setup                # run the setup questions again
disql settings             # change settings from a menu
disql repl                 # SQL prompt (with highlighting and Tab completion)
disql serve                # Postgres server (:5432), HTTP API (:8080) and the Discord bot
disql bot                  # only the Discord bot (slash commands, watching edits)
disql exec "SELECT 1"      # run SQL once and print the result
disql export backup.sql    # save everything to a file (.sql or .json)
disql import data.json     # load a .sql, .sql.gz, .json or SQLite file
disql backup               # make a backup right now
disql service install      # run `disql serve` in the background, starting with the computer
disql encrypt              # encrypt every row on Discord (also: decrypt, rekey)
disql --offline repl       # try it without Discord (nothing is saved)
disql update               # update to the newest release
```

### Running 24/7

**As a system service** (starts with the computer, restarts if it crashes):

```bash
sudo ./disql service install     # Linux (systemd) and macOS (launchd)
```

On Windows, open a terminal with **Run as administrator** and run `disql service install` there. It becomes the
**DisQL** service, which you can also see in the Services app.

Installing copies DisQL to `/usr/local/bin/disql` (or `C:\Program Files\DisQL\disql.exe`) and runs `disql serve`
with your `disql.toml`. Then:

```bash
disql service status       # is it running?
disql service logs         # latest log lines (Linux: journalctl -u disql -f)
sudo disql service restart # after changing settings or updating
sudo disql service uninstall
```

**With Docker** (each release publishes `ghcr.io/stacikm/disql` for x64 and ARM):

```bash
docker run -it -v disql:/data ghcr.io/stacikm/disql setup          # first time: the setup questions
docker run -d --name disql --restart unless-stopped \
  -v disql:/data -p 127.0.0.1:8080:8080 -p 127.0.0.1:5432:5432 ghcr.io/stacikm/disql
```

Or with Docker Compose: `docker compose run --rm disql setup`, then `docker compose up -d`
(see [docker-compose.yml](docker-compose.yml)). `disql.toml` and backups live in the `/data` volume.

### Import, export and backups

```bash
disql export                       # → disql-main-2026-11-28_12-00.sql
disql export everything.json       # JSON instead
disql import backup.sql            # rebuild a database from an export or backup
disql import waitlist.json         # a JSON list of objects becomes a table
disql import waitlist.json --table people --append   # add to an existing table
disql import game.db               # copy every table from a SQLite database
```

- **Exports** contain every table and row, plus triggers, procedures and functions. A `.sql` export rebuilds the whole
  database with `disql import`. Exporting works even while `disql serve` is running.
- **Imports** happen in one transaction: if anything goes wrong, nothing is added. For JSON, DisQL works out the column
  types, and makes an `id` field the primary key when it can. It understands a list of objects, an object of lists (one
  table each), objects keyed by name (`{"bob": {...}}`, the names go in a `key` column) and lists of plain values.
- **Automatic backups** happen once a day while `repl`, `serve` or `bot` runs. Each one is a `.sql` file in `backups/`
  plus a compressed copy posted in the `_disql` forum's **backups** post, and the last 7 are kept. Change it all under
  `[backups]` in `disql.toml` or with `disql settings`. Restore one with `disql import <file>` (`.sql.gz` works too).

### Updating

DisQL checks for a new version when it starts and prints a note if there is one. It never updates by itself.
Run `disql update` to download the new version, check it against the release's checksums, and replace the program.
(`disql update --check` only looks.) To turn the startup check off, set `check_updates = false` in `disql.toml`.

### SQL basics

New to SQL? These cover most things:

```sql
CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL, age INT, joined TIMESTAMP);
INSERT INTO users VALUES (1, 'alice', 30, NOW());
SELECT * FROM users WHERE age > 18 ORDER BY name;
UPDATE users SET age = 31 WHERE id = 1;
DELETE FROM users WHERE id = 1;
SHOW TABLES;
SHOW COLUMNS FROM users;
```

Types to use: `INT` for whole numbers, `FLOAT` for decimals, `TEXT` for text, `BOOLEAN` for true/false,
`TIMESTAMP` for dates and times. All types: `BOOLEAN`, `INT8/16/32`, `INT`, `INT128`, `UINT8`–`UINT128`, `FLOAT32`,
`FLOAT`, `DECIMAL`, `TEXT`, `BYTEA`, `DATE`, `TIME`, `TIMESTAMP`, `INTERVAL`, `UUID`, `INET`, `POINT`, `MAP`, `LIST`.

Schemaless tables work too: `CREATE TABLE docs;` then `INSERT INTO docs VALUES ('{"any": "json"}')`.

### Triggers

Triggers run after rows change, whether the change came from SQL or from someone editing messages in Discord.

```sql
-- Post in #signups when a user is added. {new.col}, {old.col}, {table} and {event} are filled in.
CREATE TRIGGER welcome AFTER INSERT ON users NOTIFY signups 'New user: {new.name}';

-- Run SQL. :new.col and :old.col are the row's values.
CREATE TRIGGER audit AFTER UPDATE OR DELETE ON users
    DO INSERT INTO audit_log VALUES (:old.id, :event);

SHOW TRIGGERS;
CREATE OR REPLACE TRIGGER welcome AFTER INSERT ON users NOTIFY signups 'Welcome {new.name}!';
DROP TRIGGER welcome;
```

### Stored procedures

A stored procedure is a saved list of SQL statements you run by name, like a function for your database.

```sql
CREATE PROCEDURE add_user(id, name) AS $$
    INSERT INTO users VALUES (:id, :name, NULL, NOW());
    SELECT * FROM users WHERE id = :id;
$$;

CALL add_user(3, 'carol');   -- or /call in Discord
SHOW PROCEDURES;
DROP PROCEDURE add_user;
```

### From other programs (Postgres protocol)

Run `disql serve`, then connect like it's a Postgres database. The user is `disql`, and `disql setup` made the password
(it's in `disql.toml`).

```bash
psql -h 127.0.0.1 -p 5432 -U disql
```

```python
import psycopg2
conn = psycopg2.connect(host="127.0.0.1", port=5432, user="disql", password="your-password")
cur = conn.cursor()
cur.execute("SELECT * FROM users WHERE age > %s", (18,))
print(cur.fetchall())
```

```js
// Node.js with the "pg" package
const { Client } = require("pg");
const db = new Client({ host: "127.0.0.1", port: 5432, user: "disql", password: "your-password" });
await db.connect();
const { rows } = await db.query("SELECT * FROM users WHERE id = $1", [1]);
```

Postgres's own catalog tables don't exist, so tools that inspect them (like psql's `\d`) won't work.
Use `SHOW TABLES;` and `SHOW COLUMNS FROM users;` instead.

### HTTP API

`disql serve` also runs a web API, on `http://127.0.0.1:8080` by default. Make a key first:
**`disql settings` → API keys → Create a key**. The key is shown once; `disql.toml` only keeps a hash of it.
Send it with every request as `Authorization: Bearer dsql_...`.

| Request | What it does |
|---|---|
| `POST /query` `{"sql": "...", "params": [...]}` | Runs any SQL. `?` or `$1` in the SQL are filled in from `params` safely. |
| `GET /tables` | Lists the tables and their columns. |
| `GET /tables/users` | Lists rows. Filters: `?age=30`, `?age.gt=18` (also `gte`, `lt`, `lte`, `ne`, `like`), `?name=null`. Plus `order=-age`, `limit=10`, `offset=20`, `columns=id,name`. |
| `GET /tables/users/1` | One row, by primary key. |
| `POST /tables/users` | Inserts an object, or a list of objects. |
| `PATCH /tables/users/1` | Changes the columns you send. |
| `DELETE /tables/users/1` | Deletes the row. |
| `POST /call/add_user` | Runs a stored procedure, with `[3, "carol"]` or `{"id": 3, "name": "carol"}`. |
| `GET /health` | Checks it's running (no key needed). |

```bash
curl -H "Authorization: Bearer $KEY" "http://127.0.0.1:8080/tables/users?age.gt=18&order=-age"
```

```js
// From a website or Node.js
const res = await fetch("http://127.0.0.1:8080/query", {
  method: "POST",
  headers: { "Authorization": `Bearer ${KEY}`, "Content-Type": "application/json" },
  body: JSON.stringify({ sql: "SELECT * FROM users WHERE id = ?", params: [1] }),
});
const { results } = await res.json();   // results[0].rows → [{ id: 1, name: "alice", ... }]
```

- **Read-only keys** can use `GET` requests and `/query` with `SELECT`/`SHOW` only.
- **Browsers** can only call the API from the websites you list under **websites (CORS)** in `disql settings`.
- Each request runs on its own. To do several changes all-or-nothing, send them in one `/query`:
  `BEGIN; ...; COMMIT`.
- Errors come back as `{"error": "..."}` with a 4xx status (5xx if Discord had a problem).
- To use it from other computers, set the address to `0.0.0.0:8080`, and put it behind HTTPS (like a reverse proxy
  such as Caddy or nginx). Plain HTTP sends your keys unencrypted.

### From Rust

```toml
[dependencies]
disql = { git = "https://github.com/StacikM/disql" }
tokio = { version = "1", features = ["full"] }
```

```rust
use std::sync::Arc;
use disql::{Disql, Options, config::Config, discord::DiscordRemote};

#[tokio::main]
async fn main() -> disql::Result<()> {
    let config = Config::load("disql.toml".as_ref())?;
    let remote = Arc::new(DiscordRemote::connect(&config).await?);
    let (db, _report) = Disql::open(remote, Options::default()).await?;

    db.execute("CREATE TABLE IF NOT EXISTS notes (id INT PRIMARY KEY, text TEXT)").await?;
    db.execute("INSERT INTO notes VALUES (1, 'hello')").await?;
    for result in db.execute("SELECT * FROM notes").await? {
        println!("{}", disql::render(&result));
    }

    // Each connection or user should get its own session for transactions.
    let mut session = db.session();
    session.execute("BEGIN; UPDATE notes SET text = 'hi' WHERE id = 1; COMMIT").await?;

    db.close().await
}
```

For tests, use `disql::mock::MockRemote::new()` instead of `DiscordRemote`.

## Who can see the data

The database is **private by default**. DisQL hides its category and forums from `@everyone`. Only these can see them:

- the DisQL bots,
- the roles and users under `[access]` in `disql.toml` (`disql setup` asks you),
- server admins and the owner. Discord doesn't allow hiding channels from them, so only give admin to people you trust.

DisQL puts these permissions back every time it starts. To manage them yourself, set `private = false`.

### Encryption

For extra safety, DisQL can encrypt every row message, so people who can see the channels (like server admins) only
see `🔒 enc1:...` instead of your data:

```bash
disql encrypt     # makes a key, saves it in disql.toml, and encrypts every row
disql rekey       # switches to a new key (rewrites every row)
disql decrypt     # back to plain JSON
```

- It uses XChaCha20-Poly1305. Changed or damaged messages are refused instead of being read wrong.
- Table names, columns, triggers and procedures stay readable; only the rows are encrypted.
- Backups posted on Discord are encrypted too (`.sql.gz.enc`; `disql import` reads them with your key). Backup files
  on your own disk stay plain.
- You can still post a plain JSON row by hand: DisQL adds it and replaces your message with an encrypted one.
- **Keep a copy of the key** (it's in `disql.toml` under `[encryption]`, or set `DISQL_KEY`). Without it, the rows on
  Discord can't be read. Local backup files can always be restored.
- Turning encryption on or off, or a new key, rewrites every row, which takes a while for big databases.

Slash commands need the **Manage Server** permission by default. You can change that in
**Server Settings → Integrations → your bot**, or limit the commands to certain users with `allowed_users`.

## Configuration

`disql setup` writes `disql.toml` for you, and `disql settings` changes it from a menu (keeping your comments).
`disql init` writes a blank one with comments, if you'd rather fill it in yourself.

| Setting | What it does |
|---|---|
| `guild_id` | The Discord server the database lives on |
| `database` | The database's name. Its category is called `DisQL: <name>` |
| `token` | The bot's token |
| `page_size`, `write_pages` | Rows per post, and how many posts per table take new rows at once |
| `[access]` | `private`, plus the `roles` and `users` who can see the database |
| `[postgres]` | `enabled`, `listen` address, `user` and `password` for the Postgres server in `disql serve` |
| `[encryption]` | `enabled`, `key` (or `DISQL_KEY`) and `old_keys`; see [Encryption](#encryption) |
| `[http]` | `enabled`, `listen` address, `cors_origins` (websites allowed from a browser) and API `keys` |
| `[discord_commands]` | Turn slash commands on or off, and limit them to certain users |
| `check_updates` | Look for a new version on startup (only prints a note) |
| `[backups]` | `enabled`, `every_hours`, `keep`, `folder` and `discord` for automatic backups |

Environment variables override the file: `DISQL_TOKEN`, `DISQL_GUILD_ID`, `DISQL_DATABASE`,
`DISQL_PG_PASSWORD`. `disql.toml` is in `.gitignore`, because it holds your bot token. Never upload it anywhere:
Discord's terms require you to keep bot tokens secret.

### Inviting the bot by hand

`disql setup` gives you this link with your Application ID filled in:

```
https://discord.com/oauth2/authorize?client_id=YOUR_APPLICATION_ID&scope=bot+applications.commands&permissions=326686059600
```

It asks for: View Channels, Manage Channels, Manage Roles (to hide the database), Send Messages,
Send Messages in Threads, Create Public Threads, Manage Threads, Manage Messages, Read Message History,
Attach Files and Add Reactions.

## Building from source

You need [Rust](https://rustup.rs).

```bash
git clone https://github.com/StacikM/disql
cd disql
cargo build --release
```

The program ends up in `target/release/`. The first build takes a few minutes because it compiles about 300
libraries. Later builds take seconds. Run the tests with `cargo test`; they use a pretend Discord, so no bot is needed.

## FAQ

<details>
<summary><b>Is this allowed by Discord?</b></summary>

Discord's [Developer Policy](https://support-dev.discord.com/hc/articles/8563934450327-Discord-Developer-Policy)
and [Developer Terms](https://support-dev.discord.com/hc/articles/8562894815383-Discord-Developer-Terms-of-Service)
(July 2024 versions) have **no rule against storing data in messages** or using channels as a database. But a few
rules matter here:

- **Rate limits.** The policy says you *"will not attempt to circumvent"* Discord's API limits, and the terms forbid
  usage Discord *"believe[s] constitutes excessive or abusive usage"*. DisQL sticks to one bot and waits whenever
  Discord tells it to slow down. Don't run it with several bots to go faster.
- **No sensitive data.** The policy forbids sending Discord *"protected health information, financial information, or
  other sensitive information"*. Don't keep things like passwords, card numbers, health records or other people's
  private data in DisQL.
- **Discord decides.** Discord can limit or remove an app that it thinks *"is negatively impacting us, the APIs or other
  Discord services"*, even if no specific rule was broken. A small personal database is unlikely to bother anyone;
  a huge one hammering the API all day might.
- **If other people use your bot**, the terms require a privacy policy for it. A private database only you use doesn't need one.

This isn't legal advice. Read the documents yourself if you plan anything big, and use a server made for DisQL.
</details>

<details>
<summary><b>How fast is it?</b></summary>

Reads are instant, because the whole database is in memory. Writes take about as long as a Discord request
(usually under a second for a few rows). Big inserts are spread over several posts at once. Discord allows roughly
5 messages per 5 seconds per post and 50 requests per second per bot.
Starting up reads every row: about one request per 100 rows.
</details>

<details>
<summary><b>Can I lose data?</b></summary>

Changes are saved to Discord before DisQL reports them done. If DisQL crashes in the middle of a transaction, a
journal message lets it finish the transaction on the next start. You can still lose data the same ways any
Discord content can disappear: someone with access deleting channels, or Discord removing the server or bot.
Don't keep the only copy of anything important here.
</details>

<details>
<summary><b>My bot token stopped working</b></summary>

Discord may switch off bot tokens that haven't been used for 30 days or more. Your data is still on the server: get a
new token (Developer Portal → your app → **Bot** → **Reset Token**) and run `disql setup` again with the same server
and database name.
</details>

<details>
<summary><b>Can two programs use the same database at the same time?</b></summary>

Not two copies of DisQL: the second one refuses to start, because they would overwrite each other's changes. Instead,
run one `disql serve` and connect as many programs to it as you like. If DisQL crashed, wait 90 seconds or start with `--force`.
</details>

<details>
<summary><b>Why can't I edit the bot's messages in Discord?</b></summary>

Discord only lets people edit their own messages. To change a row the bot wrote, right-click it → **Apps → Edit row**,
use `/sql UPDATE ...`, or delete the message and post a new one. Rows you posted yourself can be edited normally.
</details>

<details>
<summary><b>How big can it get?</b></summary>

A message holds 2000 characters; longer rows go into an attached `row.json`. A category holds 50 channels (DisQL makes
`DisQL: main 2` and so on when one fills up), and a server holds 500 channels in total. Since everything is in memory,
your computer's RAM limits the total size, though a lot of rows fit in a few hundred MB.
</details>

<details>
<summary><b>Why Rust?</b></summary>

It's fast, it builds a single program with nothing else to install, and it runs the same on Windows, macOS and Linux.
</details>

## License

DisQL is open source under the [GNU Affero General Public License v3.0](LICENSE) (AGPL-3.0-or-later).
Copyright (C) 2026 StacikM.

In short: you can use, change and share DisQL, including in your own projects. If you share it or a changed version,
or run a changed version for other people over a network (like a hosted service), you have to share the full source
under the same license and keep the copyright notices. See [LICENSE](LICENSE) for the exact terms.
