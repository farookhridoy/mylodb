//! Running scheduled jobs while MyLoDB is closed: the system's own scheduler starts `MyLoDB --run-due-jobs` every few minutes. On
//! macOS that is a LaunchAgent in the user's Library, on Windows a task in the Task Scheduler, on Linux a systemd
//! timer of the user. Nothing needs administrator rights.

use std::path::{Path, PathBuf};

pub const RUN_ARG: &str = "--run-due-jobs";
/// How often the system starts the check. A job runs up to this long after its time.
pub const EVERY_MINUTES: u32 = 5;
const LABEL: &str = "dev.mylodb.app.jobs";
const TASK: &str = "MyLoDB Scheduled Jobs";
const UNIT: &str = "mylodb-jobs";

#[derive(Debug, Clone, serde::Serialize)]
pub struct Status {
    pub supported: bool,
    pub enabled: bool,
    pub every_minutes: u32,
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The LaunchAgent that starts the check at login and then every few minutes.
pub fn plist(exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>{RUN_ARG}</string>
    </array>
    <key>StartInterval</key><integer>{}</integer>
    <key>RunAtLoad</key><true/>
    <key>ProcessType</key><string>Background</string>
</dict>
</plist>
"#,
        xml(&exe.to_string_lossy()),
        EVERY_MINUTES * 60
    )
}

/// The arguments for `schtasks` that create the task.
pub fn task_args(exe: &Path) -> Vec<String> {
    ["/Create", "/F", "/SC", "MINUTE", "/MO", &EVERY_MINUTES.to_string(), "/TN", TASK, "/TR", &format!("\"{}\" {RUN_ARG}", exe.display())].iter().map(|s| s.to_string()).collect()
}

/// A word of a systemd command line: quoted, with the characters systemd would expand doubled.
fn systemd_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$"))
}

/// The systemd user service that runs the check once.
pub fn service_unit(exe: &Path) -> String {
    format!("[Unit]\nDescription=MyLoDB scheduled jobs\n\n[Service]\nType=oneshot\nExecStart={} {RUN_ARG}\n", systemd_quote(&exe.to_string_lossy()))
}

/// The systemd timer that starts the service every few minutes.
pub fn timer_unit() -> String {
    format!("[Unit]\nDescription=Check for due MyLoDB jobs\n\n[Timer]\nOnCalendar=*:0/{EVERY_MINUTES}\n\n[Install]\nWantedBy=timers.target\n")
}

fn unit_dir() -> Result<PathBuf, String> {
    // systemd ignores a relative XDG_CONFIG_HOME, and so do we
    if let Some(d) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|d| d.is_absolute()) {
        return Ok(d.join("systemd/user"));
    }
    let home = std::env::var_os("HOME").ok_or("no home folder")?;
    Ok(PathBuf::from(home).join(".config/systemd/user"))
}

/// Whether systemd runs this computer (some distributions use another init system).
fn has_systemd() -> bool {
    cfg!(target_os = "linux") && Path::new("/run/systemd/system").exists()
}

/// The program to start later. An AppImage runs from a folder that is gone once it closes, so its own file is what counts.
fn program() -> Result<PathBuf, String> {
    if cfg!(target_os = "linux") {
        if let Some(image) = std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| p.is_file()) { return Ok(image); }
    }
    std::env::current_exe().map_err(|e| e.to_string())
}

/// A copy opened straight from the disk image (or moved aside by macOS) will not be there later.
pub fn stable_location(exe: &Path) -> Result<(), String> {
    let p = exe.to_string_lossy();
    if p.starts_with("/Volumes/") || p.contains("/AppTranslocation/") {
        return Err("Move MyLoDB to the Applications folder first: this copy is running from a temporary place.".into());
    }
    Ok(())
}

fn agent_path() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or("no home folder")?;
    Ok(PathBuf::from(home).join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let mut command = std::process::Command::new(program);
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // no console window
    }
    let out = command.output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() { return Ok(()); }
    let text = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr }).trim().to_string();
    Err(format!("{program}: {text}"))
}

pub fn status() -> Status {
    let enabled = if cfg!(target_os = "macos") {
        agent_path().map(|p| p.exists()).unwrap_or(false)
    } else if cfg!(windows) {
        run("schtasks", &["/Query", "/TN", TASK]).is_ok()
    } else {
        has_systemd() && run("systemctl", &["--user", "--quiet", "is-enabled", &format!("{UNIT}.timer")]).is_ok()
    };
    Status { supported: cfg!(any(target_os = "macos", windows)) || has_systemd(), enabled, every_minutes: EVERY_MINUTES }
}

fn user_domain() -> Result<String, String> {
    let out = std::process::Command::new("id").arg("-u").output().map_err(|e| e.to_string())?;
    Ok(format!("gui/{}", String::from_utf8_lossy(&out.stdout).trim()))
}

/// Write the two units and start the timer, or stop it and remove them.
fn set_systemd(enabled: bool, exe: &Path) -> Result<(), String> {
    let dir = unit_dir()?;
    let (service, timer) = (dir.join(format!("{UNIT}.service")), dir.join(format!("{UNIT}.timer")));
    let name = format!("{UNIT}.timer");
    let remove = || {
        let _ = run("systemctl", &["--user", "disable", "--now", &name]);
        for f in [&service, &timer] {
            match std::fs::remove_file(f) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {e}", f.display())),
                _ => {}
            }
        }
        run("systemctl", &["--user", "daemon-reload"])
    };
    if !enabled { return remove(); }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let start = || {
        std::fs::write(&service, service_unit(exe)).map_err(|e| e.to_string())?;
        std::fs::write(&timer, timer_unit()).map_err(|e| e.to_string())?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", "--now", &name])
    };
    start().inspect_err(|_| { let _ = remove(); })
}

pub fn set(enabled: bool) -> Result<Status, String> {
    let exe = program()?;
    if cfg!(target_os = "macos") {
        let path = agent_path()?;
        let domain = user_domain()?;
        // unload what is there first, so that a changed file takes effect; it is fine if nothing was loaded
        let _ = run("launchctl", &["bootout", &format!("{domain}/{LABEL}")]);
        if enabled {
            stable_location(&exe)?;
            if let Some(dir) = path.parent() { std::fs::create_dir_all(dir).map_err(|e| e.to_string())?; }
            std::fs::write(&path, plist(&exe)).map_err(|e| e.to_string())?;
            if let Err(e) = run("launchctl", &["bootstrap", &domain, &path.to_string_lossy()]) {
                let _ = std::fs::remove_file(&path);
                return Err(e);
            }
        } else if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
    } else if cfg!(windows) {
        if enabled {
            stable_location(&exe)?;
            let args = task_args(&exe);
            run("schtasks", &args.iter().map(String::as_str).collect::<Vec<_>>())?;
        } else if status().enabled {
            run("schtasks", &["/Delete", "/F", "/TN", TASK])?;
        }
    } else if has_systemd() {
        set_systemd(enabled, &exe)?;
    } else {
        return Err("Running jobs while MyLoDB is closed needs systemd, which this computer does not use.".into());
    }
    Ok(status())
}

/// After the app moved (an install in another folder), point the existing macOS agent or systemd service at this copy.
pub fn repair() {
    if !cfg!(any(target_os = "macos", target_os = "linux")) { return; }
    let Ok(exe) = program() else { return };
    let (path, want) = if cfg!(target_os = "macos") {
        (agent_path(), plist(&exe))
    } else {
        (unit_dir().map(|d| d.join(format!("{UNIT}.service"))), service_unit(&exe))
    };
    let Ok(path) = path else { return };
    // a development build must not take over the installed app's agent
    if cfg!(debug_assertions) || stable_location(&exe).is_err() { return; }
    if std::fs::read_to_string(&path).is_ok_and(|have| have != want) {
        let _ = set(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_runs_this_program_with_the_argument() {
        let p = plist(Path::new("/Applications/My & Co/MyLoDB.app/Contents/MacOS/mylodb-desktop"));
        assert!(p.contains("<string>/Applications/My &amp; Co/MyLoDB.app/Contents/MacOS/mylodb-desktop</string>"));
        assert!(p.contains("<string>--run-due-jobs</string>") && p.contains("<integer>300</integer>"));
    }

    #[test]
    fn the_windows_task_quotes_the_path() {
        let a = task_args(Path::new("C:\\Program Files\\MyLoDB\\mylodb.exe"));
        assert_eq!(a.last().unwrap(), "\"C:\\Program Files\\MyLoDB\\mylodb.exe\" --run-due-jobs");
        assert!(a.windows(2).any(|w| w == ["/MO", "5"]));
    }

    #[test]
    fn the_systemd_service_quotes_the_path() {
        let s = service_unit(Path::new("/home/a b/50%/$x/My\"LoDB.AppImage"));
        assert!(s.contains("ExecStart=\"/home/a b/50%%/$$x/My\\\"LoDB.AppImage\" --run-due-jobs\n"), "{s}");
        assert!(timer_unit().contains("OnCalendar=*:0/5\n"));
    }

    #[test]
    fn temporary_copies_are_refused() {
        assert!(stable_location(Path::new("/Volumes/MyLoDB/MyLoDB.app/Contents/MacOS/x")).is_err());
        assert!(stable_location(Path::new("/private/var/folders/a/AppTranslocation/b/d/MyLoDB.app/x")).is_err());
        assert!(stable_location(Path::new("/Applications/MyLoDB.app/Contents/MacOS/x")).is_ok());
    }
}
