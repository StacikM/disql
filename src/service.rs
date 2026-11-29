//! `disql service`: run `disql serve` in the background, starting with the computer.
//!
//! - Linux: a systemd service (`/etc/systemd/system/disql.service`)
//! - macOS: a LaunchDaemon (`/Library/LaunchDaemons/com.ctk.disql.plist`)
//! - Windows: a Windows service called `DisQL`
//!
//! Installing copies the program to a fixed place (`/usr/local/bin/disql`, or
//! `C:\Program Files\DisQL\disql.exe`), so moving or deleting the download doesn't break the service.
//! It needs sudo / administrator rights.

use crate::error::{DisqlError, Result};
use std::path::{Path, PathBuf};

pub const LINUX_UNIT: &str = "/etc/systemd/system/disql.service";
pub const MAC_LABEL: &str = "com.ctk.disql";
pub const MAC_PLIST: &str = "/Library/LaunchDaemons/com.ctk.disql.plist";
pub const WINDOWS_NAME: &str = "DisQL";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    Status,
    Logs,
}

fn err(e: impl std::fmt::Display) -> DisqlError {
    DisqlError::Command(format!("service: {e}"))
}

/// Where the installed copy of the program goes.
pub fn installed_exe() -> PathBuf {
    if cfg!(windows) {
        let base = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        base.join("DisQL").join("disql.exe")
    } else {
        PathBuf::from("/usr/local/bin/disql")
    }
}

/// The log file used where the system has no log of its own (macOS and Windows).
pub fn log_file(config: &Path) -> PathBuf {
    config.parent().unwrap_or(Path::new(".")).join("disql.log")
}

/// The systemd unit file.
pub fn systemd_unit(exe: &Path, config: &Path, user: &str) -> String {
    let dir = config.parent().unwrap_or(Path::new("/"));
    format!(
        "[Unit]
Description=DisQL (SQL database on Discord)
Documentation=https://github.com/StacikM/disql
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User={user}
WorkingDirectory={dir}
ExecStart={exe} --config {config} serve
Restart=on-failure
RestartSec=10
# DisQL releases its lock when asked to stop, so it can start again straight away.
KillSignal=SIGTERM
TimeoutStopSec=60

[Install]
WantedBy=multi-user.target
",
        dir = quote_systemd(&dir.display().to_string()),
        exe = quote_systemd(&exe.display().to_string()),
        config = quote_systemd(&config.display().to_string()),
    )
}

fn quote_systemd(s: &str) -> String {
    if s.contains(' ') {
        format!("\"{s}\"")
    } else {
        s.to_owned()
    }
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The macOS LaunchDaemon file.
pub fn launchd_plist(exe: &Path, config: &Path, user: &str) -> String {
    let dir = config.parent().unwrap_or(Path::new("/"));
    let log = log_file(config);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{MAC_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>--config</string>
        <string>{config}</string>
        <string>serve</string>
    </array>
    <key>WorkingDirectory</key>
    <string>{dir}</string>
    <key>UserName</key>
    <string>{user}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        exe = xml(&exe.display().to_string()),
        config = xml(&config.display().to_string()),
        dir = xml(&dir.display().to_string()),
        user = xml(user),
        log = xml(&log.display().to_string()),
    )
}

/// Copies the running program to `to` (replacing an older copy, even while it runs).
fn copy_self(to: &Path) -> Result<()> {
    let me = std::env::current_exe().map_err(err)?;
    if me.canonicalize().ok() == to.canonicalize().ok() {
        return Ok(());
    }
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| err(format!("can't create {}: {e}", dir.display())))?;
    }
    let tmp = to.with_extension("new");
    std::fs::copy(&me, &tmp)
        .map_err(|e| err(format!("can't copy the program to {}: {e}", to.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(err)?;
    }
    std::fs::rename(&tmp, to).map_err(|e| err(format!("can't replace {}: {e}", to.display())))?;
    Ok(())
}

/// Runs a system command, showing it first. Fails if the command does.
#[cfg(unix)]
fn sh(cmd: &str, args: &[&str]) -> Result<()> {
    println!("  $ {cmd} {}", args.join(" "));
    let status = std::process::Command::new(cmd)
        .args(args)
        .status()
        .map_err(|e| err(format!("couldn't run {cmd}: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(err(format!("`{cmd} {}` failed", args.join(" "))))
    }
}

#[cfg(unix)]
fn is_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
        .unwrap_or(false)
}

/// The user the service runs as: whoever ran `sudo`, so files stay theirs.
#[cfg(unix)]
fn service_user() -> String {
    std::env::var("SUDO_USER")
        .ok()
        .filter(|u| !u.is_empty())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "root".into())
}

fn need_admin() -> DisqlError {
    if cfg!(windows) {
        err(
            "this needs administrator rights: open a terminal with \"Run as administrator\" and try again",
        )
    } else {
        err("this needs root: run it again with sudo (for example `sudo ./disql service install`)")
    }
}

/// Does `action`. `config` is the config file the service should use (made absolute).
pub fn run(action: Action, config: &Path) -> Result<()> {
    let config = if action == Action::Install {
        config.canonicalize().map_err(|_| {
            err(format!(
                "{} doesn't exist yet. Run `disql setup` first",
                config.display()
            ))
        })?
    } else {
        config.canonicalize().unwrap_or_else(|_| config.to_owned())
    };
    platform::run(action, &config)
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    pub fn run(action: Action, config: &Path) -> Result<()> {
        let needs_root = !matches!(action, Action::Status | Action::Logs);
        if needs_root && !is_root() {
            return Err(need_admin());
        }
        match action {
            Action::Install => {
                let exe = installed_exe();
                copy_self(&exe)?;
                println!("  Copied the program to {}", exe.display());
                let unit = systemd_unit(&exe, config, &service_user());
                std::fs::write(LINUX_UNIT, unit)
                    .map_err(|e| err(format!("can't write {LINUX_UNIT}: {e}")))?;
                println!("  Wrote {LINUX_UNIT}");
                sh("systemctl", &["daemon-reload"])?;
                sh("systemctl", &["enable", "--now", "disql"])?;
                println!();
                println!("✔ DisQL now runs in the background and starts with the computer.");
                println!("  Logs:    disql service logs     (or journalctl -u disql -f)");
                println!("  Status:  disql service status");
                println!("  Updates: sudo disql update, then sudo disql service restart");
                Ok(())
            }
            Action::Uninstall => {
                let _ = sh("systemctl", &["disable", "--now", "disql"]);
                if Path::new(LINUX_UNIT).exists() {
                    std::fs::remove_file(LINUX_UNIT).map_err(err)?;
                }
                sh("systemctl", &["daemon-reload"])?;
                println!(
                    "✔ Removed the service. {} is still there; delete it if you don't need it.",
                    installed_exe().display()
                );
                Ok(())
            }
            Action::Start => sh("systemctl", &["start", "disql"]),
            Action::Stop => sh("systemctl", &["stop", "disql"]),
            Action::Restart => sh("systemctl", &["restart", "disql"]),
            Action::Status => sh("systemctl", &["status", "disql", "--no-pager"]),
            Action::Logs => sh("journalctl", &["-u", "disql", "-n", "100", "-f"]),
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    pub fn run(action: Action, config: &Path) -> Result<()> {
        let needs_root = !matches!(action, Action::Status | Action::Logs);
        if needs_root && !is_root() {
            return Err(need_admin());
        }
        let target = format!("system/{MAC_LABEL}");
        match action {
            Action::Install => {
                let exe = installed_exe();
                copy_self(&exe)?;
                println!("  Copied the program to {}", exe.display());
                let _ = std::process::Command::new("launchctl")
                    .args(["bootout", &target])
                    .status();
                std::fs::write(MAC_PLIST, launchd_plist(&exe, config, &service_user()))
                    .map_err(|e| err(format!("can't write {MAC_PLIST}: {e}")))?;
                println!("  Wrote {MAC_PLIST}");
                sh("launchctl", &["bootstrap", "system", MAC_PLIST])?;
                println!();
                println!("✔ DisQL now runs in the background and starts with the computer.");
                println!(
                    "  Logs:    disql service logs     ({})",
                    log_file(config).display()
                );
                println!("  Status:  disql service status");
                println!("  Updates: sudo disql update, then sudo disql service restart");
                Ok(())
            }
            Action::Uninstall => {
                let _ = sh("launchctl", &["bootout", &target]);
                if Path::new(MAC_PLIST).exists() {
                    std::fs::remove_file(MAC_PLIST).map_err(err)?;
                }
                println!(
                    "✔ Removed the service. {} is still there; delete it if you don't need it.",
                    installed_exe().display()
                );
                Ok(())
            }
            Action::Start => sh("launchctl", &["kickstart", &target]),
            Action::Stop => sh("launchctl", &["kill", "SIGTERM", &target]),
            Action::Restart => sh("launchctl", &["kickstart", "-k", &target]),
            Action::Status => sh("launchctl", &["print", &target]),
            Action::Logs => sh(
                "tail",
                &["-n", "100", "-f", &log_file(config).display().to_string()],
            ),
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{ffi::OsString, time::Duration};
    use windows_service::{
        service::{
            ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl,
            ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType,
            ServiceState, ServiceType,
        },
        service_manager::{ServiceManager, ServiceManagerAccess},
    };

    fn manager(access: ServiceManagerAccess) -> Result<ServiceManager> {
        ServiceManager::local_computer(None::<&str>, access).map_err(|_| need_admin())
    }

    fn wait_for(service: &windows_service::service::Service, state: ServiceState) {
        for _ in 0..60 {
            if service
                .query_status()
                .map(|s| s.current_state == state)
                .unwrap_or(true)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    pub fn run(action: Action, config: &Path) -> Result<()> {
        match action {
            Action::Install => {
                let manager =
                    manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
                let exe = installed_exe();
                // An old copy might be running: stop it first.
                if let Ok(old) = manager.open_service(
                    WINDOWS_NAME,
                    ServiceAccess::STOP | ServiceAccess::QUERY_STATUS,
                ) {
                    let _ = old.stop();
                    wait_for(&old, ServiceState::Stopped);
                }
                copy_self(&exe)?;
                println!("  Copied the program to {}", exe.display());
                let info = ServiceInfo {
                    name: OsString::from(WINDOWS_NAME),
                    display_name: OsString::from("DisQL (SQL database on Discord)"),
                    service_type: ServiceType::OWN_PROCESS,
                    start_type: ServiceStartType::AutoStart,
                    error_control: ServiceErrorControl::Normal,
                    executable_path: exe.clone(),
                    launch_arguments: vec![
                        OsString::from("--config"),
                        config.as_os_str().to_owned(),
                        OsString::from("--log-file"),
                        log_file(config).into_os_string(),
                        OsString::from("service"),
                        OsString::from("run"),
                    ],
                    dependencies: vec![],
                    account_name: None, // LocalSystem
                    account_password: None,
                };
                let access = ServiceAccess::CHANGE_CONFIG
                    | ServiceAccess::START
                    | ServiceAccess::QUERY_STATUS;
                let service = match manager.open_service(WINDOWS_NAME, access) {
                    Ok(s) => {
                        s.change_config(&info).map_err(err)?;
                        s
                    }
                    Err(_) => manager.create_service(&info, access).map_err(err)?,
                };
                let _ = service.set_description(
                    "A SQL database stored on a Discord server. https://github.com/StacikM/disql",
                );
                // Restart after a crash: after 10 s, then 30 s, then 60 s.
                let restart = |secs| ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(secs),
                };
                let _ = service.update_failure_actions(ServiceFailureActions {
                    reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(3600)),
                    reboot_msg: None,
                    command: None,
                    actions: Some(vec![restart(10), restart(30), restart(60)]),
                });
                service.start::<&str>(&[]).map_err(err)?;
                println!();
                println!(
                    "✔ DisQL now runs in the background as the \"DisQL\" Windows service and starts with the computer."
                );
                println!(
                    "  Logs:    disql service logs     ({})",
                    log_file(config).display()
                );
                println!("  Status:  disql service status   (or the Services app)");
                Ok(())
            }
            Action::Uninstall => {
                let manager = manager(ServiceManagerAccess::CONNECT)?;
                let service = manager
                    .open_service(WINDOWS_NAME, ServiceAccess::STOP | ServiceAccess::DELETE | ServiceAccess::QUERY_STATUS)
                    .map_err(|_| err("the DisQL service isn't installed (or this terminal isn't running as administrator)"))?;
                let _ = service.stop();
                wait_for(&service, ServiceState::Stopped);
                service.delete().map_err(err)?;
                println!(
                    "✔ Removed the service. {} is still there; delete it if you don't need it.",
                    installed_exe().display()
                );
                Ok(())
            }
            Action::Start | Action::Stop | Action::Restart | Action::Status => {
                let manager = manager(ServiceManagerAccess::CONNECT)?;
                let access = match action {
                    Action::Status => ServiceAccess::QUERY_STATUS,
                    _ => ServiceAccess::START | ServiceAccess::STOP | ServiceAccess::QUERY_STATUS,
                };
                let service = manager
                    .open_service(WINDOWS_NAME, access)
                    .map_err(|_| err("can't open the DisQL service: is it installed, and is this terminal running as administrator?"))?;
                if matches!(action, Action::Stop | Action::Restart) {
                    let _ = service.stop();
                    wait_for(&service, ServiceState::Stopped);
                }
                if matches!(action, Action::Start | Action::Restart) {
                    service.start::<&str>(&[]).map_err(err)?;
                }
                let state = service.query_status().map_err(err)?.current_state;
                println!("DisQL service: {state:?}");
                Ok(())
            }
            Action::Logs => {
                let log = log_file(config);
                let text = std::fs::read_to_string(&log)
                    .map_err(|e| err(format!("can't read {}: {e}", log.display())))?;
                let lines: Vec<&str> = text.lines().collect();
                for line in &lines[lines.len().saturating_sub(100)..] {
                    println!("{line}");
                }
                Ok(())
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    use super::*;
    pub fn run(_action: Action, _config: &Path) -> Result<()> {
        Err(err(
            "background services aren't supported on this system; use Docker or your own init system",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_service_files() {
        let unit = systemd_unit(
            Path::new("/usr/local/bin/disql"),
            Path::new("/home/stacik/my db/disql.toml"),
            "stacik",
        );
        assert!(unit.contains(
            "ExecStart=/usr/local/bin/disql --config \"/home/stacik/my db/disql.toml\" serve"
        ));
        assert!(unit.contains("User=stacik"));
        assert!(unit.contains("WorkingDirectory=\"/home/stacik/my db\""));
        assert!(unit.contains("WantedBy=multi-user.target"));

        let plist = launchd_plist(
            Path::new("/usr/local/bin/disql"),
            Path::new("/Users/s/a&b/disql.toml"),
            "s",
        );
        assert!(plist.contains("<string>com.ctk.disql</string>"));
        assert!(plist.contains("<string>/Users/s/a&amp;b/disql.toml</string>"));
        // The log path is joined with the system's separator (`\` when the test runs on Windows).
        let log = log_file(Path::new("/Users/s/a&b/disql.toml"));
        assert!(plist.contains(&format!(
            "<string>{}</string>",
            xml(&log.display().to_string())
        )));
        assert!(log.display().to_string().contains("a&b"));
    }
}
