use clap::{Parser, Subcommand};
use disql::{
    Disql, Options, Remote, Session,
    config::{self, Config},
    discord::{self, DiscordRemote},
    mock::MockRemote,
};
use rustyline::{CompletionType, Editor, error::ReadlineError, history::DefaultHistory};

mod term;
use std::{path::PathBuf, sync::Arc};
use term::render;
use tracing::{error, info, warn};

/// DisQL: a SQL database that stores its data on a Discord server.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Settings file.
    #[arg(short, long, global = true, default_value = "disql.toml")]
    config: PathBuf,

    /// Start even if another DisQL instance seems to be using the database
    /// (use this if DisQL crashed less than 90 seconds ago).
    #[arg(long, global = true)]
    force: bool,

    /// Don't connect to Discord: use a pretend server in memory (data is lost on exit).
    #[arg(long, global = true)]
    offline: bool,

    /// What to do. With nothing: `setup` if there's no disql.toml yet, otherwise `repl`.
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Answer a few questions and get a working disql.toml (the easy way).
    Setup,
    /// Write a blank disql.toml to fill in by hand.
    Init,
    /// Type SQL and see the results (also runs the Discord bot in the background).
    Repl,
    /// Run SQL and print the results.
    Exec {
        /// The SQL. Separate statements with `;`.
        sql: String,
    },
    /// Run the Postgres server, the Discord bot and slash commands.
    Serve {
        /// Where to listen (overrides disql.toml).
        #[arg(long)]
        listen: Option<String>,
    },
    /// Run only the Discord bot (slash commands, watching for edits). No Postgres server.
    Bot,
    /// Change settings in disql.toml from a menu.
    Settings,
    /// Save the whole database to a file: `.sql` (rebuilds everything) or `.json`.
    Export {
        /// Where to save it. Default: disql-<database>-<date>.sql
        file: Option<PathBuf>,
    },
    /// Load data from a .sql, .sql.gz, .json or SQLite (.db/.sqlite) file.
    Import {
        file: PathBuf,
        /// Table to put JSON data in (default: the file's name).
        #[arg(long)]
        table: Option<String>,
        /// Add rows to tables that already exist.
        #[arg(long)]
        append: bool,
    },
    /// Make a backup right now (to the backup folder and/or Discord, see [backups] in disql.toml).
    Backup,
    /// Update DisQL to the newest release from GitHub.
    Update {
        /// Only check; don't download anything.
        #[arg(long)]
        check: bool,
        /// Don't ask before installing.
        #[arg(short, long)]
        yes: bool,
    },
}

#[tokio::main]
async fn main() {
    let mut cli = Cli::parse();
    // Started with no command (e.g. double-clicked): set up first if needed, then open the REPL.
    let double_clicked = cli.command.is_none();
    if double_clicked {
        if !cli.offline && !cli.config.exists() {
            match disql::setup::run(&cli.config).await {
                Ok(true) => {}
                Ok(false) => return pause_and_exit(double_clicked, 0),
                Err(e) => {
                    eprintln!("{}", term::error(&e.to_string()));
                    return pause_and_exit(double_clicked, 1);
                }
            }
        }
        cli.command = Some(Cmd::Repl);
    }
    let quiet_by_default = matches!(
        cli.command,
        Some(Cmd::Exec { .. } | Cmd::Repl | Cmd::Export { .. } | Cmd::Import { .. } | Cmd::Backup)
    );
    let filter = tracing_subscriber::EnvFilter::try_from_env("DISQL_LOG").unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(if quiet_by_default {
            "warn,disql=warn"
        } else {
            "warn,disql=info"
        })
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    if let Err(e) = run(cli).await {
        eprintln!("{}", term::error(&e.to_string()));
        pause_and_exit(double_clicked, 1);
    }
}

/// When the program was double-clicked, keep the window open so the message can be read.
fn pause_and_exit(double_clicked: bool, code: i32) {
    if double_clicked && code != 0 {
        eprintln!("Press Enter to close.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    std::process::exit(code);
}

async fn run(cli: Cli) -> disql::Result<()> {
    let mut command = cli.command.unwrap_or(Cmd::Repl);
    if let Cmd::Setup = command {
        if !disql::setup::run(&cli.config).await? {
            return Ok(());
        }
        command = Cmd::Repl;
    }
    if let Cmd::Init = command {
        if cli.config.exists() {
            println!(
                "{} already exists, not overwriting it.",
                cli.config.display()
            );
        } else {
            std::fs::write(&cli.config, config::EXAMPLE)
                .map_err(|e| disql::DisqlError::Config(e.to_string()))?;
            println!(
                "Wrote {}. Fill in guild_id and token, then run `disql repl`.",
                cli.config.display()
            );
        }
        return Ok(());
    }

    if let Cmd::Update { check, yes } = command {
        return update(check, yes).await;
    }
    if let Cmd::Settings = command {
        return disql::settings::run(&cli.config).await;
    }

    let config = Config::load(&cli.config)?;

    // Quietly look for a newer version while everything else starts.
    let wants_check = matches!(command, Cmd::Repl | Cmd::Serve { .. } | Cmd::Bot);
    if wants_check && config.check_updates && std::env::var_os("DISQL_NO_UPDATE_CHECK").is_none() {
        tokio::spawn(async {
            if let Some(note) = disql::update::check_quietly().await {
                eprintln!("\n  {}\n", term::warning(&format!("⬆ {note}")));
            }
        });
    }

    let long_running = matches!(command, Cmd::Repl | Cmd::Serve { .. } | Cmd::Bot);
    let options = Options {
        sync: config.sync_config(),
        force: cli.force,
        // Exporting only reads, so it works even while `disql serve` runs.
        read_only: matches!(command, Cmd::Export { .. }),
        ..Default::default()
    };

    // Connect to Discord (or the pretend server).
    let (remote, discord): (Arc<dyn Remote>, Option<Arc<DiscordRemote>>) = if cli.offline {
        eprintln!(
            "{}",
            term::warning(
                "Offline mode: using a pretend Discord server in memory. Nothing is saved."
            )
        );
        (Arc::new(MockRemote::new()), None)
    } else {
        let d = Arc::new(DiscordRemote::connect(&config).await?);
        (d.clone(), Some(d))
    };

    eprintln!(
        "{}",
        term::dim(&format!("Loading database `{}`...", config.database))
    );
    let (db, report) = Disql::open(remote, options).await?;
    eprintln!(
        "Loaded {} table(s), {} row(s).{}",
        report.tables,
        report.rows,
        if report.recovered_transactions > 0 {
            format!(
                " Finished {} interrupted transaction(s).",
                report.recovered_transactions
            )
        } else {
            String::new()
        }
    );
    for w in &report.warnings {
        warn!("{} (thread {}, message {:?})", w.text, w.thread, w.message);
    }

    // The gateway bot: watches people's edits and answers slash commands.
    if let Some(d) = discord.as_ref().filter(|_| long_running) {
        let (db, d, config) = (db.clone(), d.clone(), config.clone());
        tokio::spawn(async move {
            if let Err(e) = discord::run_bot(db, d, &config).await {
                error!("Discord bot stopped: {e}");
            }
        });
    }

    // Automatic backups while DisQL runs.
    if long_running && discord.is_some() {
        disql::backup::spawn_scheduler(db.clone(), config.backups.clone(), config.database.clone());
    }

    let result = match command {
        Cmd::Init | Cmd::Setup | Cmd::Update { .. } | Cmd::Settings => unreachable!(),
        Cmd::Export { file } => {
            let data = db.export_data().await;
            let file = file.unwrap_or_else(|| {
                let stamp = gluesql_core::chrono::Utc::now().format("%Y-%m-%d_%H-%M");
                PathBuf::from(format!(
                    "disql-{}-{stamp}.sql",
                    disql::sync::channel_name(&config.database)
                ))
            });
            let is_json = file
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"));
            let text = if is_json {
                serde_json::to_string_pretty(&disql::export::to_json(&data, &config.database))
                    .map_err(|e| disql::DisqlError::Config(e.to_string()))?
            } else {
                disql::export::to_sql(&data, &config.database)
            };
            std::fs::write(&file, text).map_err(|e| {
                disql::DisqlError::Config(format!("can't write {}: {e}", file.display()))
            })?;
            println!(
                "{}",
                term::success(&format!(
                    "Exported {} to {}",
                    disql::export::summary(&data),
                    file.display()
                ))
            );
            // Read-only: nothing to write back, and no lock to release.
            return Ok(());
        }
        Cmd::Import {
            file,
            table,
            append,
        } => {
            let opts = disql::import::ImportOptions { table, append };
            let mut session = db.session();
            let started = std::time::Instant::now();
            eprintln!("{}", term::dim(&format!("Importing {}...", file.display())));
            match disql::import::import_file(&mut session, &file, &opts).await {
                Ok(report) => {
                    println!(
                        "{}",
                        term::success(&format!(
                            "Imported {} ({:.1}s)",
                            report.summary(),
                            started.elapsed().as_secs_f64()
                        ))
                    );
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        Cmd::Backup => {
            match disql::backup::backup_now(&db, &config.backups, &config.database).await {
                Ok(what) => {
                    println!("{}", term::success(&format!("Made a {what}")));
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        Cmd::Exec { sql } => {
            let r = db.execute(&sql).await;
            match r {
                Ok(outputs) => {
                    for o in outputs {
                        println!("{}\n", render(&o));
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        Cmd::Repl => repl(&db).await,
        Cmd::Serve { listen } => {
            let pg = config.postgres.clone();
            let http = config.http.clone();
            let listen = listen.unwrap_or(pg.listen.clone());
            let postgres = async {
                if pg.enabled {
                    disql::pg::serve(db.clone(), &listen, &pg.user, &pg.password).await
                } else {
                    std::future::pending().await
                }
            };
            let api = async {
                if http.enabled {
                    disql::http::serve(db.clone(), &http).await
                } else {
                    std::future::pending().await
                }
            };
            if !pg.enabled && !http.enabled {
                warn!(
                    "both the Postgres server and the HTTP API are off; only the Discord bot is running"
                );
            }
            println!(
                "{}",
                term::success("DisQL is running. Press Ctrl+C to stop.")
            );
            if pg.enabled {
                println!("  Postgres: {listen}  (user `{}`)", pg.user);
            }
            if http.enabled {
                println!(
                    "  HTTP API: http://{}  ({} key(s))",
                    http.listen,
                    http.keys.len()
                );
            }
            tokio::select! {
                r = postgres => r,
                r = api => r,
                _ = tokio::signal::ctrl_c() => { info!("stopping..."); Ok(()) }
            }
        }
        Cmd::Bot => {
            if discord.is_none() {
                return Err(disql::DisqlError::Config(
                    "`bot` needs Discord; don't use --offline".into(),
                ));
            }
            info!("bot running. Press Ctrl+C to stop.");
            let _ = tokio::signal::ctrl_c().await;
            Ok(())
        }
    };

    if let Err(e) = db.close().await {
        warn!("while closing: {e}");
    }
    result
}

async fn update(check_only: bool, yes: bool) -> disql::Result<()> {
    use disql::update;
    println!(
        "You have DisQL {}. Checking GitHub for a newer one...",
        update::CURRENT
    );
    let release = update::latest_release(std::time::Duration::from_secs(20)).await?;
    if !update::is_newer(release.version(), update::CURRENT) {
        println!(
            "You're up to date (the newest release is {}).",
            release.tag_name
        );
        return Ok(());
    }
    println!("{} is out: {}", release.tag_name, release.html_url);
    if check_only {
        println!("Run `disql update` to install it.");
        return Ok(());
    }
    if !yes {
        let go = tokio::task::block_in_place(|| {
            dialoguer::Confirm::new()
                .with_prompt(format!("Update to {}?", release.tag_name))
                .default(true)
                .interact()
        })
        .map_err(|e| disql::DisqlError::Config(e.to_string()))?;
        if !go {
            println!("Not updating.");
            return Ok(());
        }
    }
    let program = update::fetch_program(&release).await?;
    update::install(&program)?;
    println!(
        "Updated to {}. Restart DisQL (and `disql serve` / `disql bot` if they're running) to use it.",
        release.tag_name
    );
    Ok(())
}

const REPL_HELP: &str = "\
Type SQL ending with `;` (it can span several lines). Some things to try:

  CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
  INSERT INTO users VALUES (1, 'alice', 30), (2, 'bob', 25);
  SELECT * FROM users WHERE age > 26;
  BEGIN; UPDATE users SET age = age + 1; COMMIT;
  SHOW TABLES;  SHOW COLUMNS FROM users;

DisQL extras:
  CREATE TRIGGER hi AFTER INSERT ON users NOTIFY general 'new user {new.name}';
  CREATE PROCEDURE add_user(id, name) AS $$ INSERT INTO users VALUES (:id, :name, NULL) $$;
  CALL add_user(3, 'carol');
  SHOW TRIGGERS;  SHOW PROCEDURES;

Commands: .tables  .help  .quit";

async fn repl(db: &Disql) -> disql::Result<()> {
    println!("{}", term::banner());
    println!(
        "  {}\n",
        term::dim("Type .help for help, Tab to complete, .quit to leave.")
    );
    let colors = term::colors_enabled();
    let names = Arc::new(std::sync::Mutex::new(term::Names::default()));
    let config = rustyline::Config::builder()
        .completion_type(CompletionType::List)
        .auto_add_history(false)
        .build();
    let mut editor: Editor<term::ReplHelper, DefaultHistory> =
        Editor::with_config(config).map_err(|e| disql::DisqlError::Config(e.to_string()))?;
    editor.set_helper(Some(term::ReplHelper {
        colors,
        names: names.clone(),
    }));
    let mut session: Session = db.session();
    refresh_names(&session, &names).await;
    let mut buffer = String::new();
    loop {
        let prompt = match (buffer.is_empty(), session.in_transaction()) {
            (true, false) => "disql> ",
            (true, true) => "disql*> ",
            (false, _) => "   ...> ",
        };
        let line = tokio::task::block_in_place(|| editor.readline(prompt));
        let line = match line {
            Ok(l) => l,
            Err(ReadlineError::Interrupted) => {
                buffer.clear();
                continue;
            }
            Err(ReadlineError::Eof) => break,
            Err(e) => return Err(disql::DisqlError::Config(e.to_string())),
        };
        let trimmed = line.trim();
        if buffer.is_empty() {
            match trimmed {
                "" => continue,
                ".quit" | ".exit" | "exit" | "quit" => break,
                ".help" | "help" => {
                    println!("{REPL_HELP}");
                    continue;
                }
                ".tables" => {
                    for t in db.table_names().await {
                        println!("{t}");
                    }
                    continue;
                }
                _ => {}
            }
        }
        let _ = editor.add_history_entry(&line);
        buffer.push_str(&line);
        buffer.push('\n');
        if !ends_statement(&buffer) {
            continue;
        }
        let sql = std::mem::take(&mut buffer);
        let started = std::time::Instant::now();
        match session.execute(&sql).await {
            Ok(outputs) => {
                for o in &outputs {
                    println!("{}", render(o));
                }
                println!(
                    "{}\n",
                    term::dim(&format!("({:.2}s)", started.elapsed().as_secs_f64()))
                );
            }
            Err(e) => println!("{}\n", term::error(&e.to_string())),
        }
        refresh_names(&session, &names).await;
    }
    if session.in_transaction() {
        println!("{}", term::warning("Rolling back the open transaction."));
    }
    Ok(())
}

/// Updates the table and column names used for tab completion.
async fn refresh_names(session: &Session, names: &std::sync::Mutex<term::Names>) {
    let columns = session.column_types().await;
    let mut tables: Vec<String> = columns.keys().cloned().collect();
    tables.sort();
    let mut cols: Vec<String> = columns.values().flatten().map(|(c, _)| c.clone()).collect();
    cols.sort();
    cols.dedup();
    *names.lock().unwrap() = term::Names {
        tables,
        columns: cols,
    };
}

/// Whether the text ends with a `;` that isn't inside quotes or `$$`.
fn ends_statement(sql: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut dollar = false;
    let mut last = None;
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match (quote, dollar) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, true) if c == '$' && chars.get(i + 1) == Some(&'$') => {
                dollar = false;
                i += 1;
            }
            (None, true) => {}
            (None, false) if c == '\'' || c == '"' => quote = Some(c),
            (None, false) if c == '$' && chars.get(i + 1) == Some(&'$') => {
                dollar = true;
                i += 1;
            }
            (None, false) if c == '-' && chars.get(i + 1) == Some(&'-') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            _ => {}
        }
        if !c.is_whitespace() {
            last = Some(c);
        }
        i += 1;
    }
    quote.is_none() && !dollar && last == Some(';')
}
