# DisQL

**A SQL database that keeps its data on a Discord server instead of on disk.**

You write normal SQL (`CREATE TABLE`, `INSERT`, `SELECT ... JOIN ... GROUP BY`, transactions, and more).
DisQL turns it into Discord forums, posts and messages. You can also browse and edit the data right in Discord.

```
disql> CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
disql> INSERT INTO users VALUES (1, 'alice', 30), (2, 'bob', 25);
disql> SELECT name FROM users WHERE age > 26;
 name
-------
 alice
(1 row)
```

## How it maps to Discord

| Database             | Discord                                                        |
|----------------------|----------------------------------------------------------------|
| Database             | A category on your server (`DisQL: main`)                      |
| Table                | A **forum channel** in that category                           |
| Page of rows         | A **forum post**, tagged 📄 `page` (and 🔒 `full` once it fills up) |
| Row                  | A **message** in a post, written as JSON: `{"id":1,"name":"alice"}` |
| Column               | A field in that JSON                                           |
| Primary key          | The `PRIMARY KEY` column, or the message ID if there isn't one |
| Schema, triggers, procedures | Posts in the `_disql` forum                            |
| Trigger              | `CREATE TRIGGER`: runs SQL or posts in a channel when rows change |
| Stored procedure     | `CREATE PROCEDURE` + `CALL`, or `/call` in Discord            |
| Transaction          | `BEGIN ... COMMIT`. Nothing reaches Discord until `COMMIT`, and a journal finishes it if DisQL crashes halfway |
| Query                | Runs on a copy kept **in memory**, so reads don't wait for Discord |

Rows are spread over several posts per table. Discord rate-limits each channel separately, so this lets DisQL
write to many of them at once. Extra bot tokens give each bot its own limits, which makes writes faster still.

## Ways to use it

- **`disql repl`**: type SQL in your terminal.
- **`disql serve`**: a **Postgres-compatible server**. Connect with `psql`, DBeaver, or the Postgres library of any language (Python, Node, Java, Rust...).
- **Slash commands in Discord**: `/sql`, `/call`, `/tables`, `/describe`, and **Apps → Edit row** on any row message.
- **As a Rust library**: `disql::Disql`.
- **By hand in Discord**: post a JSON message in a table's post to insert a row, or delete a message to delete it. DisQL picks it up straight away. Invalid rows get a ❌ reaction.

## Setup

### The easy way

1. **Download** DisQL for your computer from the [Releases page](https://github.com/StacikM/disql/releases):
   Windows, macOS (Apple chip or Intel) or Linux (x64 or ARM). Unpack it.
   - macOS: run `xattr -d com.apple.quarantine disql` once, because the download isn't signed by Apple.
2. **Make a Discord bot**: go to <https://discord.com/developers/applications> → **New Application** → **Bot** tab →
   **Reset Token** (copy it), and turn on **MESSAGE CONTENT INTENT**.
3. **Run `disql`** (or double-click `disql.exe`). The first time, it runs `disql setup`. That:
   - checks your token and the Message Content Intent,
   - gives you the invite link and lets you pick the server,
   - asks who may see the database (roles, users),
   - makes a Postgres password, and writes `disql.toml`.

You can run `disql setup` again any time to change things.

### Building it yourself

You need [Rust](https://rustup.rs). It works on Windows, macOS and Linux.

```bash
git clone https://github.com/StacikM/disql
cd disql
cargo build --release
```

The program is at `target/release/disql` (`disql.exe` on Windows). The first build takes a few minutes, because
it compiles about 300 libraries. Builds after that take seconds.

### Inviting the bot by hand

`disql setup` prints this link with your Application ID filled in:

```
https://discord.com/oauth2/authorize?client_id=YOUR_APPLICATION_ID&scope=bot+applications.commands&permissions=326686059600
```

That asks for: View Channels, Manage Channels, Manage Roles (to hide the database), Send Messages,
Send Messages in Threads, Create Public Threads, Manage Threads, Manage Messages, Read Message History,
Attach Files, Add Reactions.

For faster writes, make more bots and invite them all. One bot is fine for most uses.

### Writing disql.toml by hand

`disql init` writes a blank `disql.toml` with comments. Instead of putting tokens in it, you can set
`DISQL_TOKENS="token1,token2"`. `disql.toml` is in `.gitignore`, so it won't be committed by accident.

### Running

```bash
disql repl                 # type SQL
disql serve                # Postgres server on 127.0.0.1:5432 + Discord bot
disql bot                  # only the Discord bot (slash commands, watching edits)
disql exec "SELECT 1"      # run SQL once and print the result
```

To try DisQL without a bot, add `--offline`: it uses a pretend Discord in memory, and everything is gone when it exits.

```bash
disql --offline repl
```

### Connecting with Postgres tools

```bash
psql -h 127.0.0.1 -p 5432 -U disql
```

```python
import psycopg2
conn = psycopg2.connect(host="127.0.0.1", port=5432, user="disql", password="change-me")
```

Set a password in `[postgres]` in `disql.toml` (or `DISQL_PG_PASSWORD`) before listening on anything except `127.0.0.1`.
Postgres's own catalog tables don't exist, so psql's `\d` doesn't work. Use `SHOW TABLES;` and `SHOW COLUMNS FROM users;`.

## Who can see the data

By default the database is **private**. DisQL sets its category and forums so that `@everyone` can't see them,
and only these can:

- the DisQL bots,
- the roles and users listed under `[access]` in `disql.toml` (`disql setup` asks you),
- server admins and the server owner. Discord doesn't allow hiding channels from them, so only give admin to people you trust.

DisQL puts these permissions back every time it starts, so a changed list takes effect on the next start, and
permissions someone changed by hand get reset. To manage the permissions yourself, set `private = false`; DisQL then
leaves them alone.

Slash commands (`/sql` etc.) need the **Manage Server** permission by default. You can change who can use them in
**Server Settings → Integrations → your bot**, or limit them to certain users with `allowed_users` in `disql.toml`.

## SQL

DisQL uses the [GlueSQL](https://github.com/gluesql/gluesql) engine, so you get:

- `CREATE TABLE` / `DROP TABLE` / `ALTER TABLE` (rename table, add/drop/rename column)
- `INSERT`, `UPDATE`, `DELETE`, `SELECT` with `WHERE`, `ORDER BY`, `LIMIT`, `OFFSET`
- `JOIN` (inner/left), `GROUP BY`, `HAVING`, `COUNT/SUM/AVG/MIN/MAX`, subqueries, `CASE`, lots of functions
- `PRIMARY KEY`, `UNIQUE`, `NOT NULL`, `DEFAULT`, foreign keys (`REFERENCES`)
- Types: `BOOLEAN`, `INT8/16/32`, `INT` (64-bit), `INT128`, `UINT8..UINT128`, `FLOAT32`, `FLOAT`, `DECIMAL`, `TEXT`, `BYTEA`,
  `DATE`, `TIME`, `TIMESTAMP`, `INTERVAL`, `UUID`, `INET`, `POINT`, `MAP`, `LIST`
- Schemaless tables (`CREATE TABLE docs;` then `INSERT INTO docs VALUES ('{"any": "json"}')`)
- `CREATE FUNCTION` (saved on Discord too)
- `BEGIN` / `COMMIT` / `ROLLBACK`

Not knowing which type to use? `INT` for whole numbers, `FLOAT` for decimals, `TEXT` for text, `BOOLEAN` for true/false,
`TIMESTAMP` for dates and times.

### Triggers

Triggers run after rows change, whether the change came from SQL or from someone posting/deleting messages in Discord.

```sql
-- Post in #signups when a user is added. {new.col}, {old.col}, {table} and {event} get filled in.
CREATE TRIGGER welcome AFTER INSERT ON users NOTIFY signups 'New user: {new.name}';

-- Run SQL. :new.col and :old.col become the row's values.
CREATE TRIGGER audit AFTER UPDATE OR DELETE ON users
    DO INSERT INTO audit_log VALUES (:old.id, :event);

SHOW TRIGGERS;
DROP TRIGGER welcome;
```

### Stored procedures

A stored procedure is a saved list of SQL statements you run by name, with parameters. It's like a function for your database.

```sql
CREATE PROCEDURE add_user(id, name) AS $$
    INSERT INTO users VALUES (:id, :name, NULL);
    SELECT * FROM users WHERE id = :id;
$$;

CALL add_user(3, 'carol');   -- or /call in Discord
SHOW PROCEDURES;
DROP PROCEDURE add_user;
```

## Using it as a Rust library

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

    // Transactions: give each user/connection its own session.
    let mut session = db.session();
    session.execute("BEGIN; UPDATE notes SET text = 'hi' WHERE id = 1; COMMIT").await?;

    db.close().await
}
```

Use `disql::mock::MockRemote::new()` instead of `DiscordRemote` for tests.

## Good to know

- **Writes are slow-ish, reads are fast.** Every write is a Discord request, and Discord limits how many you can make
  (roughly 5 messages per 5 seconds per post, 50 requests per second per bot). DisQL spreads writes over posts and bots
  to go faster. Reads come from memory and are instant.
- **One DisQL instance per database.** A second one refuses to start while the first is running, because they would
  overwrite each other. Use `disql serve` and connect many clients to it instead. If DisQL crashed, wait 90 seconds or start with `--force`.
- **Startup reads everything.** Discord gives 100 messages per request, so a table with 100,000 rows takes about 1,000 requests to load.
- **People can only edit their own messages in Discord**, not the bot's. To change a row the bot wrote, use
  **Apps → Edit row** on the message, `/sql UPDATE ...`, or delete the message and post a new one.
- **Changes made in Discord while DisQL is off** (posted or deleted messages) are picked up at the next start.
  Edits made while it's off are too, because DisQL reads every message when it starts.
- **Limits:** 50 channels per category (DisQL makes `DisQL: main 2` etc. when one fills up), 500 channels per server,
  2000 characters per message (longer rows go into an attached `row.json`).
- Indexes (`CREATE INDEX`) are saved but not needed: queries already run in memory.
- Using Discord as storage is against the spirit of Discord's Terms of Service. It's a fun project, so use a test
  server and don't store anything important or private in it.

## License

Source-available. You can use it and change it for yourself, but you can't sell it or re-upload it elsewhere. See [LICENSE](LICENSE).
