//! Automatic backups: every so often, write the whole database as a `.sql` file to a folder
//! and post a compressed copy in the `_disql/backups` post on Discord.
//!
//! Restore one with `disql import <file>` (`.sql` and `.sql.gz` both work).

use crate::{Disql, error::Result, export};
use serde::Deserialize;
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tracing::{info, warn};

/// Discord's upload limit for bots is 10 MB; stay a little under it.
const DISCORD_MAX_UPLOAD: usize = 9_800_000;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
    /// Make backups automatically while DisQL runs.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Hours between backups.
    #[serde(default = "default_every")]
    pub every_hours: u64,
    /// How many backups to keep (in the folder and on Discord each). Older ones are deleted.
    #[serde(default = "default_keep")]
    pub keep: usize,
    /// Folder for backup files. Empty = don't save files.
    #[serde(default = "default_folder")]
    pub folder: String,
    /// Also post each backup in the `_disql/backups` post on Discord.
    #[serde(default = "yes")]
    pub discord: bool,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            every_hours: default_every(),
            keep: default_keep(),
            folder: default_folder(),
            discord: true,
        }
    }
}

fn yes() -> bool {
    true
}
fn default_every() -> u64 {
    24
}
fn default_keep() -> usize {
    7
}
fn default_folder() -> String {
    "backups".into()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The start of backup file names for a database: `disql-main-`.
fn prefix(database: &str) -> String {
    format!("disql-{}-", crate::sync::channel_name(database))
}

/// Backup files in the folder, oldest first.
fn local_backups(folder: &Path, database: &str) -> Vec<PathBuf> {
    let prefix = prefix(database);
    let mut files: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy())
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".sql"))
        })
        .collect();
    files.sort(); // names contain the date and time, so this is oldest first
    files
}

/// When the newest backup (file or Discord) was made, in Unix milliseconds.
async fn last_backup_ms(db: &Disql, cfg: &BackupConfig, database: &str) -> Option<u64> {
    let local = if cfg.folder.is_empty() {
        None
    } else {
        local_backups(Path::new(&cfg.folder), database)
            .last()
            .and_then(|p| p.metadata().ok()?.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
    };
    let discord = if cfg.discord {
        db.last_discord_backup_ms().await
    } else {
        None
    };
    local.max(discord)
}

/// Makes a backup right now. Returns a short description of what was done.
pub async fn backup_now(db: &Disql, cfg: &BackupConfig, database: &str) -> Result<String> {
    let data = db.export_data().await;
    let sql = export::to_sql(&data, database);
    let stamp = gluesql_core::chrono::Utc::now()
        .format("%Y-%m-%d_%H-%M-%S")
        .to_string();
    let name = format!("{}{stamp}.sql", prefix(database));
    let mut done = Vec::new();

    if !cfg.folder.is_empty() {
        let folder = Path::new(&cfg.folder);
        std::fs::create_dir_all(folder).map_err(|e| {
            crate::DisqlError::Config(format!(
                "can't create backup folder {}: {e}",
                folder.display()
            ))
        })?;
        let path = folder.join(&name);
        std::fs::write(&path, &sql).map_err(|e| {
            crate::DisqlError::Config(format!("can't write {}: {e}", path.display()))
        })?;
        let files = local_backups(folder, database);
        for old in files
            .iter()
            .take(files.len().saturating_sub(cfg.keep.max(1)))
        {
            let _ = std::fs::remove_file(old);
        }
        done.push(format!("saved {}", path.display()));
    }

    if cfg.discord {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        gz.write_all(sql.as_bytes())
            .map_err(|e| crate::DisqlError::Config(e.to_string()))?;
        let mut bytes = gz
            .finish()
            .map_err(|e| crate::DisqlError::Config(e.to_string()))?;
        // With encryption on, the copy on Discord is encrypted too (the file on disk stays plain).
        let mut file_name = format!("{name}.gz");
        if let Some(sealed) = db.cipher().await.seal_bytes(&bytes) {
            bytes = sealed;
            file_name.push_str(".enc");
        }
        if bytes.len() > DISCORD_MAX_UPLOAD {
            warn!(
                "the backup is {:.1} MB compressed, over Discord's 10 MB upload limit, so it wasn't posted",
                bytes.len() as f64 / 1e6
            );
        } else {
            let text = format!(
                "🗄️ **Backup of `{database}`**: {} · <t:{}:f>\nTo restore: download the file, then run `disql import <file>` on an empty database.",
                export::summary(&data),
                now_ms() / 1000
            );
            db.post_backup(&text, &file_name, bytes, cfg.keep).await?;
            done.push("posted it on Discord".into());
        }
    }

    if done.is_empty() {
        return Ok("nothing to do: both `folder` and `discord` are off in [backups]".into());
    }
    Ok(format!(
        "backup of {}: {}",
        export::summary(&data),
        done.join(" and ")
    ))
}

/// Runs in the background, making a backup whenever one is due. Stops when the program ends.
pub fn spawn_scheduler(db: Disql, cfg: BackupConfig, database: String) {
    if !cfg.enabled || (cfg.folder.is_empty() && !cfg.discord) {
        return;
    }
    let every = Duration::from_secs(cfg.every_hours.max(1) * 3600);
    tokio::spawn(async move {
        // Let startup finish first.
        tokio::time::sleep(Duration::from_secs(30)).await;
        loop {
            let last = last_backup_ms(&db, &cfg, &database).await.unwrap_or(0);
            let due = last + every.as_millis() as u64;
            let now = now_ms();
            if now >= due {
                match backup_now(&db, &cfg, &database).await {
                    Ok(what) => info!("automatic {what}"),
                    Err(e) => warn!("automatic backup failed: {e}"),
                }
                tokio::time::sleep(every).await;
            } else {
                // Check again at least hourly, in case the clock or files changed.
                tokio::time::sleep(Duration::from_millis(due - now).min(Duration::from_secs(3600)))
                    .await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, mock::MockRemote};
    use std::sync::Arc;

    #[tokio::test]
    async fn backs_up_to_a_folder_and_discord_and_keeps_only_the_newest() {
        let remote = MockRemote::new();
        let opts = Options {
            force: true,
            ..Default::default()
        };
        let (db, _) = Disql::open(Arc::new(remote.clone()), opts).await.unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1), (2)")
            .await
            .unwrap();

        let folder = std::env::temp_dir().join(format!("disql-backup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let cfg = BackupConfig {
            folder: folder.to_string_lossy().into_owned(),
            keep: 2,
            ..Default::default()
        };
        for _ in 0..3 {
            let what = backup_now(&db, &cfg, "main").await.unwrap();
            assert!(what.contains("1 table, 2 rows"), "{what}");
            tokio::time::sleep(Duration::from_millis(1100)).await; // names have seconds in them
        }
        assert_eq!(
            local_backups(&folder, "main").len(),
            2,
            "only the newest 2 files are kept"
        );
        let text = std::fs::read_to_string(local_backups(&folder, "main").pop().unwrap()).unwrap();
        assert!(text.contains("INSERT INTO \"t\""));

        {
            let server = remote.server.lock().unwrap();
            assert_eq!(server.files.len(), 3);
            let posts = &server
                .meta
                .values()
                .find(|t| t.title == "backups")
                .unwrap()
                .messages;
            assert_eq!(
                posts.len(),
                2,
                "only the newest 2 posts are kept on Discord"
            );
        }
        assert!(last_backup_ms(&db, &cfg, "main").await.is_some());
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
