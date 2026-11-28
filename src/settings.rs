//! `disql settings`: change `disql.toml` from a menu instead of editing it by hand.
//! Comments and layout in the file are kept.

use crate::{
    config::{Config, EXAMPLE},
    error::{DisqlError, Result},
};
use dialoguer::{Confirm, Input, MultiSelect, Password, Select, theme::ColorfulTheme};
use serenity::all::{GuildId, Http};
use std::path::Path;
use toml_edit::{DocumentMut, Item, Table, value};

fn theme() -> ColorfulTheme {
    ColorfulTheme::default()
}

fn io(e: dialoguer::Error) -> DisqlError {
    DisqlError::Config(format!("settings: {e}"))
}

fn ask<T>(f: impl FnOnce() -> dialoguer::Result<T>) -> Result<T> {
    tokio::task::block_in_place(f).map_err(io)
}

/// The table at `section` (or the top level for `""`), created if it's missing.
fn table<'a>(doc: &'a mut DocumentMut, section: &str) -> &'a mut Table {
    if section.is_empty() {
        return doc.as_table_mut();
    }
    if !doc.contains_table(section) {
        doc.insert(section, Item::Table(Table::new()));
    }
    doc[section].as_table_mut().expect("is a table")
}

fn set(doc: &mut DocumentMut, section: &str, key: &str, v: impl Into<toml_edit::Value>) {
    let t = table(doc, section);
    // Keep any comment above the line.
    match t.get_mut(key).and_then(|i| i.as_value_mut()) {
        Some(existing) => {
            let decor = existing.decor().clone();
            *existing = v.into();
            *existing.decor_mut() = decor;
        }
        None => {
            t.insert(key, value(v));
        }
    }
}

fn id_list(ids: &[u64]) -> toml_edit::Value {
    let mut a = toml_edit::Array::new();
    for id in ids {
        a.push(*id as i64);
    }
    toml_edit::Value::Array(a)
}

fn parse_ids(text: &str) -> std::result::Result<Vec<u64>, &'static str> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<u64>()
                .map_err(|_| "only numbers, separated by commas")
        })
        .collect()
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

fn ids_text(ids: &[u64]) -> String {
    if ids.is_empty() {
        "none".into()
    } else {
        ids.iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn input_text(prompt: &str, current: &str, allow_empty: bool) -> Result<String> {
    ask(|| {
        Input::with_theme(&theme())
            .with_prompt(prompt)
            .with_initial_text(current)
            .allow_empty(allow_empty)
            .interact_text()
    })
}

fn input_number(prompt: &str, current: u64, min: u64) -> Result<u64> {
    ask(|| {
        Input::with_theme(&theme())
            .with_prompt(prompt)
            .default(current)
            .validate_with(move |n: &u64| {
                if *n >= min {
                    Ok(())
                } else {
                    Err(format!("at least {min}"))
                }
            })
            .interact_text()
    })
}

/// The interactive settings menu.
pub async fn run(path: &Path) -> Result<()> {
    let text = if path.exists() {
        std::fs::read_to_string(path)
            .map_err(|e| DisqlError::Config(format!("can't read {}: {e}", path.display())))?
    } else {
        println!(
            "{} doesn't exist yet; starting from the defaults. (`disql setup` asks you step by step instead.)",
            path.display()
        );
        EXAMPLE.to_owned()
    };
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|e| DisqlError::Config(format!("{}: {e}", path.display())))?;
    let original = doc.to_string();

    loop {
        // Read the current values the same way DisQL does (defaults filled in).
        let c: Config = toml::from_str(&doc.to_string())
            .map_err(|e| DisqlError::Config(format!("settings: {e}")))?;
        let pw = if c.postgres.password.is_empty() {
            "none".to_string()
        } else {
            "set".to_string()
        };
        let items: Vec<(String, &str)> = vec![
            (format!("Server ID ............ {}", c.guild_id), "guild"),
            (format!("Database name ........ {}", c.database), "database"),
            (
                format!(
                    "Bot token ............ {}",
                    if c.token.is_empty() { "not set" } else { "set" }
                ),
                "token",
            ),
            (
                format!("Hide the database .... {}", on_off(c.access.private)),
                "private",
            ),
            (
                format!("Roles that can see it  {}", ids_text(&c.access.roles)),
                "roles",
            ),
            (
                format!("Users that can see it  {}", ids_text(&c.access.users)),
                "users",
            ),
            (
                format!("Automatic backups .... {}", on_off(c.backups.enabled)),
                "backups",
            ),
            (
                format!("  every .............. {} hours", c.backups.every_hours),
                "backup_every",
            ),
            (
                format!("  keep ............... {}", c.backups.keep),
                "backup_keep",
            ),
            (
                format!(
                    "  folder ............. {}",
                    if c.backups.folder.is_empty() {
                        "(no files)".into()
                    } else {
                        c.backups.folder.clone()
                    }
                ),
                "backup_folder",
            ),
            (
                format!("  post on Discord .... {}", on_off(c.backups.discord)),
                "backup_discord",
            ),
            (
                format!("Postgres address ..... {}", c.postgres.listen),
                "pg_listen",
            ),
            (
                format!("Postgres user ........ {}", c.postgres.user),
                "pg_user",
            ),
            (format!("Postgres password .... {pw}"), "pg_password"),
            (
                format!(
                    "Slash commands ....... {}",
                    on_off(c.discord_commands.enabled)
                ),
                "slash",
            ),
            (
                format!(
                    "  only these users ... {}",
                    ids_text(&c.discord_commands.allowed_users)
                ),
                "slash_users",
            ),
            (
                format!("Update check ......... {}", on_off(c.check_updates)),
                "updates",
            ),
            (
                format!("Rows per page ........ {}", c.page_size),
                "page_size",
            ),
            (
                format!("Pages written at once  {}", c.write_pages),
                "write_pages",
            ),
            ("💾 Save and exit".into(), "save"),
            ("✖ Exit without saving".into(), "quit"),
        ];
        let labels: Vec<&str> = items.iter().map(|(l, _)| l.as_str()).collect();
        let pick = ask(|| {
            Select::with_theme(&theme())
                .with_prompt("DisQL settings (pick one to change)")
                .items(&labels)
                .default(0)
                .max_length(24)
                .interact()
        })?;
        match items[pick].1 {
            "guild" => {
                let id = input_number(
                    "Server ID (right click the server → Copy Server ID)",
                    c.guild_id,
                    1,
                )?;
                set(&mut doc, "", "guild_id", id as i64);
            }
            "database" => {
                let name = input_text("Database name", &c.database, false)?;
                set(&mut doc, "", "database", name.trim());
            }
            "token" => {
                let token = ask(|| {
                    Password::with_theme(&theme())
                        .with_prompt("New bot token (hidden)")
                        .interact()
                })?;
                let token = token.trim().trim_start_matches("Bot ").to_owned();
                match Http::new(&token).get_current_user().await {
                    Ok(me) => {
                        println!("  ✔ Logged in as {}", me.name);
                        set(&mut doc, "", "token", token);
                        doc.as_table_mut().remove("tokens");
                    }
                    Err(e) => println!("  ✘ That token didn't work ({e}). Nothing changed."),
                }
            }
            "private" => set(&mut doc, "access", "private", !c.access.private),
            "roles" => {
                // With a working token, pick roles by name; otherwise type their IDs.
                let roles =
                    match (!c.token.is_empty() && c.guild_id != 0).then(|| Http::new(&c.token)) {
                        Some(http) => http.get_guild_roles(GuildId::new(c.guild_id)).await.ok(),
                        None => None,
                    };
                let picked = match roles {
                    Some(all) => {
                        let pickable: Vec<_> = all
                            .iter()
                            .filter(|r| r.id.get() != c.guild_id && !r.managed)
                            .collect();
                        let names: Vec<String> = pickable.iter().map(|r| r.name.clone()).collect();
                        let ticked: Vec<bool> = pickable
                            .iter()
                            .map(|r| c.access.roles.contains(&r.id.get()))
                            .collect();
                        let chosen = ask(|| {
                            MultiSelect::with_theme(&theme())
                                .with_prompt("Roles that can see the database (Space to tick, Enter to confirm)")
                                .items(&names)
                                .defaults(&ticked)
                                .interact()
                        })?;
                        chosen.into_iter().map(|i| pickable[i].id.get()).collect()
                    }
                    None => parse_ids(&input_text(
                        "Role IDs, comma separated",
                        &ids_text(&c.access.roles).replace("none", ""),
                        true,
                    )?)
                    .map_err(|e| DisqlError::Config(e.into()))?,
                };
                set(&mut doc, "access", "roles", id_list(&picked));
            }
            "users" => {
                let text = input_text(
                    "User IDs that can see the database, comma separated",
                    &ids_text(&c.access.users).replace("none", ""),
                    true,
                )?;
                match parse_ids(&text) {
                    Ok(ids) => set(&mut doc, "access", "users", id_list(&ids)),
                    Err(e) => println!("  ✘ {e}"),
                }
            }
            "backups" => set(&mut doc, "backups", "enabled", !c.backups.enabled),
            "backup_every" => {
                let n = input_number("Hours between backups", c.backups.every_hours, 1)?;
                set(&mut doc, "backups", "every_hours", n as i64);
            }
            "backup_keep" => {
                let n = input_number("Backups to keep", c.backups.keep as u64, 1)?;
                set(&mut doc, "backups", "keep", n as i64);
            }
            "backup_folder" => {
                let f = input_text(
                    "Backup folder (empty = don't save files)",
                    &c.backups.folder,
                    true,
                )?;
                set(&mut doc, "backups", "folder", f.trim());
            }
            "backup_discord" => set(&mut doc, "backups", "discord", !c.backups.discord),
            "pg_listen" => {
                let a = input_text(
                    "Postgres address (127.0.0.1:5432 = only this computer)",
                    &c.postgres.listen,
                    false,
                )?;
                set(&mut doc, "postgres", "listen", a.trim());
            }
            "pg_user" => {
                let u = input_text("Postgres user name", &c.postgres.user, false)?;
                set(&mut doc, "postgres", "user", u.trim());
            }
            "pg_password" => {
                let choice = ask(|| {
                    Select::with_theme(&theme())
                        .with_prompt("Postgres password")
                        .items([
                            "Make a new random one",
                            "Type my own",
                            "No password (only safe on 127.0.0.1)",
                            "Show the current one",
                            "Back",
                        ])
                        .default(0)
                        .interact()
                })?;
                match choice {
                    0 => {
                        let pw = crate::setup::random_password();
                        println!("  New password: {pw}");
                        set(&mut doc, "postgres", "password", pw);
                    }
                    1 => {
                        let pw = ask(|| {
                            Password::with_theme(&theme())
                                .with_prompt("Password")
                                .with_confirmation("Again", "They don't match")
                                .interact()
                        })?;
                        set(&mut doc, "postgres", "password", pw);
                    }
                    2 => set(&mut doc, "postgres", "password", ""),
                    3 => println!(
                        "  Password: {}",
                        if c.postgres.password.is_empty() {
                            "(none)"
                        } else {
                            &c.postgres.password
                        }
                    ),
                    _ => {}
                }
            }
            "slash" => set(
                &mut doc,
                "discord_commands",
                "enabled",
                !c.discord_commands.enabled,
            ),
            "slash_users" => {
                let text = input_text(
                    "User IDs allowed to use slash commands (empty = anyone with Manage Server)",
                    &ids_text(&c.discord_commands.allowed_users).replace("none", ""),
                    true,
                )?;
                match parse_ids(&text) {
                    Ok(ids) => set(&mut doc, "discord_commands", "allowed_users", id_list(&ids)),
                    Err(e) => println!("  ✘ {e}"),
                }
            }
            "updates" => set(&mut doc, "", "check_updates", !c.check_updates),
            "page_size" => {
                let n = input_number("Rows per page", c.page_size as u64, 1)?;
                set(&mut doc, "", "page_size", n as i64);
            }
            "write_pages" => {
                let n = input_number("Pages written at once", c.write_pages as u64, 1)?;
                set(&mut doc, "", "write_pages", n as i64);
            }
            "save" => {
                if doc.to_string() == original && path.exists() {
                    println!("Nothing changed.");
                } else {
                    std::fs::write(path, doc.to_string()).map_err(|e| {
                        DisqlError::Config(format!("can't write {}: {e}", path.display()))
                    })?;
                    println!(
                        "✔ Saved {}. Restart DisQL for the changes to take effect.",
                        path.display()
                    );
                }
                return Ok(());
            }
            _ => {
                if doc.to_string() != original {
                    let sure = ask(|| {
                        Confirm::with_theme(&theme())
                            .with_prompt("Throw away your changes?")
                            .default(false)
                            .interact()
                    })?;
                    if !sure {
                        continue;
                    }
                }
                println!("Nothing saved.");
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_keep_comments() {
        let mut doc: DocumentMut = EXAMPLE.parse().unwrap();
        set(&mut doc, "backups", "keep", 3);
        set(&mut doc, "", "guild_id", 42);
        set(&mut doc, "access", "roles", id_list(&[1, 2]));
        let text = doc.to_string();
        assert!(text.contains("# How many backups to keep"));
        let c: Config = toml::from_str(&text).unwrap();
        assert_eq!(
            (c.backups.keep, c.guild_id, c.access.roles),
            (3, 42, vec![1, 2])
        );
    }
}
