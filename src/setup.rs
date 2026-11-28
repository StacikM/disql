//! `disql setup`: asks a few questions, checks everything with Discord, and writes `disql.toml`.

use crate::error::{DisqlError, Result};
use dialoguer::{Confirm, Input, MultiSelect, Password, Select, theme::ColorfulTheme};
use serenity::all::{ApplicationFlags, GuildId, Http};
use std::path::Path;

/// Permissions the bot needs (see README.md for the list). Includes Manage Roles, which is
/// needed to hide the database's channels.
pub const BOT_PERMISSIONS: u64 = 326_686_059_600;

pub fn invite_url(application_id: u64) -> String {
    format!(
        "https://discord.com/oauth2/authorize?client_id={application_id}&scope=bot+applications.commands&permissions={BOT_PERMISSIONS}"
    )
}

fn theme() -> ColorfulTheme {
    ColorfulTheme::default()
}

fn io(e: dialoguer::Error) -> DisqlError {
    DisqlError::Config(format!("setup cancelled: {e}"))
}

/// Runs a blocking prompt without stalling the async runtime.
fn ask<T>(f: impl FnOnce() -> dialoguer::Result<T>) -> Result<T> {
    tokio::task::block_in_place(f).map_err(io)
}

fn wait_for_enter(msg: &str) -> Result<()> {
    ask(|| {
        Input::<String>::with_theme(&theme())
            .with_prompt(msg)
            .allow_empty(true)
            .interact_text()
    })?;
    Ok(())
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_owned()).to_string()
}

fn ids(list: &[u64]) -> String {
    list.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn random_password() -> String {
    const CHARS: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    (0..24)
        .map(|_| CHARS[rand::random_range(0..CHARS.len())] as char)
        .collect()
}

/// Asks for a token until one works. Returns the client and the bot's name.
async fn ask_token(prompt: &str) -> Result<(String, Http, String)> {
    loop {
        let token = ask(|| {
            Password::with_theme(&theme())
                .with_prompt(prompt)
                .interact()
        })?;
        let token = token.trim().trim_start_matches("Bot ").to_owned();
        let http = Http::new(&token);
        match http.get_current_user().await {
            Ok(me) => {
                println!("  ✔ Logged in as {}", me.name);
                return Ok((token, http, me.name.clone()));
            }
            Err(e) => println!(
                "  ✘ That token didn't work ({e}). Copy it again from the Bot tab and try once more."
            ),
        }
    }
}

/// The interactive setup. Returns `true` if the user wants to start DisQL straight away.
pub async fn run(path: &Path) -> Result<bool> {
    println!();
    println!("  DisQL setup");
    println!("  ───────────");
    println!("  This takes about 2 minutes. You'll need a Discord bot. If you don't have one yet:");
    println!(
        "   1. Open https://discord.com/developers/applications and click \"New Application\""
    );
    println!("   2. Open the \"Bot\" tab and click \"Reset Token\", then copy the token");
    println!("   3. On the same tab, turn on \"MESSAGE CONTENT INTENT\" and save");
    println!();

    if path.exists() {
        let replace = ask(|| {
            Confirm::with_theme(&theme())
                .with_prompt(format!("{} already exists. Replace it?", path.display()))
                .default(false)
                .interact()
        })?;
        if !replace {
            println!("Nothing changed.");
            return Ok(false);
        }
    }

    // 1. Token.
    let (token, http, _) = ask_token("Paste your bot token (it stays hidden)").await?;
    let app = http
        .get_current_application_info()
        .await
        .map_err(|e| DisqlError::Discord(e.to_string()))?;
    let app_id = app.id.get();

    // 2. Message content intent.
    loop {
        let app = http
            .get_current_application_info()
            .await
            .map_err(|e| DisqlError::Discord(e.to_string()))?;
        let flags = app.flags.unwrap_or(ApplicationFlags::empty());
        if flags.intersects(
            ApplicationFlags::GATEWAY_MESSAGE_CONTENT
                | ApplicationFlags::GATEWAY_MESSAGE_CONTENT_LIMITED,
        ) {
            println!("  ✔ Message Content Intent is on");
            break;
        }
        println!("  ✘ \"MESSAGE CONTENT INTENT\" is off. DisQL needs it to read rows.");
        println!(
            "    Turn it on here, then click Save: https://discord.com/developers/applications/{app_id}/bot"
        );
        wait_for_enter("Press Enter when it's on")?;
    }

    // 3. Server.
    let invite = invite_url(app_id);
    let guild = loop {
        let guilds = http
            .get_guilds(None, Some(200))
            .await
            .map_err(|e| DisqlError::Discord(e.to_string()))?;
        if guilds.is_empty() {
            println!("  The bot isn't in any server yet. Open this link to invite it:");
            println!("    {invite}");
            println!("  Tip: use a server just for DisQL.");
            wait_for_enter("Press Enter after inviting it")?;
            continue;
        }
        let names: Vec<String> = guilds
            .iter()
            .map(|g| format!("{} ({})", g.name, g.id))
            .collect();
        let pick = ask(|| {
            Select::with_theme(&theme())
                .with_prompt("Which server should hold the database?")
                .items(&names)
                .default(0)
                .interact()
        })?;
        break (guilds[pick].id, guilds[pick].name.clone());
    };
    let (guild_id, guild_name) = guild;
    println!("  ✔ Using server \"{guild_name}\"");
    println!(
        "    (If you invited the bot before, re-invite it with this link so it has every permission it needs:"
    );
    println!("     {invite} )");

    // 4. Database name.
    let database: String = ask(|| {
        Input::with_theme(&theme())
            .with_prompt("Database name")
            .default("main".to_string())
            .validate_with(|s: &String| {
                if s.trim().is_empty() || s.chars().count() > 80 {
                    Err("1 to 80 characters")
                } else {
                    Ok(())
                }
            })
            .interact_text()
    })?;

    // 5. Who can see it.
    let private = ask(|| {
        Confirm::with_theme(&theme())
            .with_prompt("Hide the database from everyone else on the server? (recommended)")
            .default(true)
            .interact()
    })?;
    let mut roles = Vec::new();
    let mut users = Vec::new();
    if private {
        let all_roles = http
            .get_guild_roles(guild_id)
            .await
            .map_err(|e| DisqlError::Discord(e.to_string()))?;
        let pickable: Vec<_> = all_roles
            .iter()
            .filter(|r| r.id.get() != guild_id.get() && !r.managed)
            .collect();
        if !pickable.is_empty() {
            let names: Vec<String> = pickable.iter().map(|r| r.name.clone()).collect();
            let picked = ask(|| {
                MultiSelect::with_theme(&theme())
                    .with_prompt("Which roles may see the database? (Space to tick, Enter to confirm. None = only you, admins and the bots)")
                    .items(&names)
                    .interact()
            })?;
            roles = picked.into_iter().map(|i| pickable[i].id.get()).collect();
        }
        if let Some(team) = &app.team {
            // The app belongs to a Developer Team. Its `owner` is then a fake "team123..." user,
            // so offer the team's real members instead (the team owner ticked to start with).
            let members: Vec<_> = team
                .members
                .iter()
                .filter(|m| m.membership_state == serenity::all::MembershipState::Accepted)
                .collect();
            if !members.is_empty() {
                let names: Vec<String> = members.iter().map(|m| m.user.name.clone()).collect();
                let ticked: Vec<bool> = members
                    .iter()
                    .map(|m| m.user.id == team.owner_user_id)
                    .collect();
                let picked = ask(|| {
                    MultiSelect::with_theme(&theme())
                        .with_prompt(format!(
                            "Which members of the \"{}\" team may see it? (Space to tick, Enter to confirm)",
                            team.name
                        ))
                        .items(&names)
                        .defaults(&ticked)
                        .interact()
                })?;
                users.extend(picked.into_iter().map(|i| members[i].user.id.get()));
            }
        } else if let Some(owner) = &app.owner {
            let me = ask(|| {
                Confirm::with_theme(&theme())
                    .with_prompt(format!(
                        "Let {} (the bot's owner, probably you) see it?",
                        owner.name
                    ))
                    .default(true)
                    .interact()
            })?;
            if me {
                users.push(owner.id.get());
            }
        }
        let extra: String = ask(|| {
            Input::with_theme(&theme())
                .with_prompt("Other user IDs who may see it (comma separated, or leave empty)")
                .allow_empty(true)
                .validate_with(|s: &String| {
                    if s.split(',')
                        .map(str::trim)
                        .filter(|x| !x.is_empty())
                        .all(|x| x.parse::<u64>().is_ok())
                    {
                        Ok(())
                    } else {
                        Err("only numbers (right click a user → Copy User ID)")
                    }
                })
                .interact_text()
        })?;
        users.extend(
            extra
                .split(',')
                .filter_map(|x| x.trim().parse::<u64>().ok()),
        );
        users.sort();
        users.dedup();
        println!(
            "  Server admins can still see it: Discord doesn't allow hiding channels from them."
        );
    }

    // 6. More bots.
    let mut tokens = vec![token];
    let more = ask(|| {
        Confirm::with_theme(&theme())
            .with_prompt("Add more bot tokens for faster writes? (most people don't need this)")
            .default(false)
            .interact()
    })?;
    if more {
        loop {
            let (t, h, name) = ask_token("Paste another bot token").await?;
            if h.get_guild(GuildId::new(guild_id.get())).await.is_err() {
                println!(
                    "  ✘ {name} isn't in \"{guild_name}\". Invite it first (same link, with its own application ID)."
                );
            } else if tokens.contains(&t) {
                println!("  That token is already added.");
            } else {
                tokens.push(t);
                println!("  ✔ Added {name}");
            }
            let again = ask(|| {
                Confirm::with_theme(&theme())
                    .with_prompt("Add another one?")
                    .default(false)
                    .interact()
            })?;
            if !again {
                break;
            }
        }
    }

    // 7. Postgres.
    let pg_password = random_password();

    // 8. Where to keep tokens.
    let store = ask(|| {
        Select::with_theme(&theme())
            .with_prompt("Where should the token(s) be kept?")
            .items([
                "In disql.toml (easiest; don't share or upload that file)",
                "Not saved: I'll set the DISQL_TOKENS environment variable myself",
            ])
            .default(0)
            .interact()
    })?;
    let tokens_line = if store == 0 {
        format!(
            "tokens = [{}]",
            tokens
                .iter()
                .map(|t| toml_str(t))
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        "tokens = []  # set DISQL_TOKENS instead".to_owned()
    };

    let file = format!(
        r#"# DisQL settings, made by `disql setup`. Run it again any time to change them.

# Server: {guild_name}
guild_id = {guild_id}

# The database's category on the server is called "DisQL: <database>".
database = {database}

# Bot tokens: keep these secret! More tokens = faster writes.
{tokens_line}

# Rows per page (forum post), and how many pages per table take new rows at once.
page_size = 500
write_pages = 4

# Look for a newer DisQL on startup. It only prints a note; run `disql update` to install it.
check_updates = true

[access]
# Hide the database from everyone except the bots and these roles/users.
private = {private}
roles = [{roles}]
users = [{users}]

[postgres]
# `disql serve` listens here for Postgres clients (psql, DBeaver, any Postgres library).
listen = "127.0.0.1:5432"
user = "disql"
password = {pg_password}

[discord_commands]
# /sql, /call, /tables, /describe and "Edit row". Only people with Manage Server can use them,
# unless you change that in Server Settings → Integrations.
enabled = true
# If not empty, only these user IDs can use them.
allowed_users = []
"#,
        database = toml_str(database.trim()),
        roles = ids(&roles),
        users = ids(&users),
        pg_password = toml_str(&pg_password),
    );
    std::fs::write(path, file)
        .map_err(|e| DisqlError::Config(format!("can't write {}: {e}", path.display())))?;

    println!();
    println!("  ✔ Saved {}", path.display());
    if store == 1 {
        println!("  Before starting, set your token(s):");
        println!("    Windows (PowerShell):  $env:DISQL_TOKENS = \"your-token\"");
        println!("    macOS / Linux:         export DISQL_TOKENS=\"your-token\"");
    }
    println!();
    println!("  What's next:");
    println!("    disql repl     type SQL");
    println!("    disql serve    Postgres server (user: disql, password: {pg_password})");
    println!("    disql bot      just the Discord bot and its slash commands");
    println!();

    if store == 1 {
        return Ok(false);
    }
    ask(|| {
        Confirm::with_theme(&theme())
            .with_prompt("Start DisQL now?")
            .default(true)
            .interact()
    })
}
