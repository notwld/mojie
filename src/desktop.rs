//! Applying the wallpaper on KDE Plasma and Hyprland, now and at every login.

use crate::sys;
use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type Res<T> = Result<T, String>;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Desktop {
    Kde,
    Hyprland,
    Other,
}

const PLASMA_PLUGIN: &str = "luisbocanegra.smart.video.wallpaper.reborn";

pub fn detect() -> Desktop {
    let var = |k| std::env::var(k).unwrap_or_default();
    let names = var("XDG_CURRENT_DESKTOP").to_uppercase();
    let has = |n: &str| names.split(':').any(|x| x == n);
    match () {
        _ if has("HYPRLAND") => Desktop::Hyprland,
        _ if has("KDE") => Desktop::Kde,
        _ if !var("HYPRLAND_INSTANCE_SIGNATURE").is_empty() => Desktop::Hyprland,
        _ if !var("KDE_FULL_SESSION").is_empty() => Desktop::Kde,
        _ => Desktop::Other,
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map_or_else(|| home().join(".config"), PathBuf::from)
}

fn pid_file() -> PathBuf {
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default().replace('/', "_");
    PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_else(|| "/tmp".into()))
        .join(format!("mojie-{display}.pid"))
}

/// Remembers this process as the running player.
pub fn write_pid() {
    let _ = fs::write(pid_file(), std::process::id().to_string());
}

/// Stops the running player, if there is one.
pub fn stop_player() -> bool {
    let Some(pid) = fs::read_to_string(pid_file()).ok().and_then(|p| p.trim().parse::<i32>().ok()) else {
        return false;
    };
    let _ = fs::remove_file(pid_file());
    // The number may have been reused by another program.
    let name = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    name.trim() == "mojie" && sys::terminate(pid)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Quotes an argument for the Exec line of a .desktop file.
fn desktop_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '`' | '$' => out.extend(['\\', '\\', c]),
            '\\' => out.push_str(r"\\\\"),
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out + "\""
}

/// Starts the player in the background and sets it up for the next login.
pub fn apply(clip: &Path, desktop: Desktop, layer: &str) -> Res<()> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let clip = fs::canonicalize(clip).map_err(|e| e.to_string())?;
    let text = |p: &Path| p.to_str().map(str::to_owned).ok_or("file names must be valid UTF-8");
    let args = [text(&exe)?, "play".into(), "--layer".into(), layer.into(), text(&clip)?];

    stop_player();
    let log_path = pid_file().with_extension("log");
    let log = fs::File::create(&log_path).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(&exe);
    cmd.args(&args[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            sys::new_session();
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot start the player: {e}"))?;
    std::thread::sleep(std::time::Duration::from_millis(600));
    if let Ok(Some(_)) = child.try_wait() {
        let why = fs::read_to_string(&log_path).unwrap_or_default();
        return Err(why.trim().trim_start_matches("error: ").to_string());
    }
    // The player only writes there if something is worth knowing.
    print!("{}", fs::read_to_string(&log_path).unwrap_or_default());
    println!("Wallpaper is running.");

    match desktop {
        Desktop::Kde => {
            let path = autostart_entry();
            let exec: Vec<String> = args.iter().map(|a| desktop_quote(a)).collect();
            let entry = format!(
                "[Desktop Entry]\nType=Application\nName=mojie\nComment=Live wallpaper\nExec={}\nOnlyShowIn=KDE;\n",
                exec.join(" ")
            );
            write_file(&path, &entry)?;
            println!("It will start at login ({}).", path.display());
            Ok(())
        }
        Desktop::Hyprland => hyprland_autostart(&args),
        Desktop::Other => {
            let line: Vec<String> = args.iter().map(|a| shell_quote(a)).collect();
            println!("To start it at login, run this from your desktop's startup file:\n  {}", line.join(" "));
            Ok(())
        }
    }
}

fn write_file(path: &Path, text: &str) -> Res<()> {
    fs::create_dir_all(path.parent().unwrap())
        .and_then(|_| fs::write(path, text))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

fn autostart_entry() -> PathBuf {
    config_dir().join("autostart/mojie.desktop")
}

fn hyprland_launcher() -> PathBuf {
    config_dir().join("hypr/mojie.sh")
}

/// The Hyprland config is edited only once: it runs a small script, and later runs
/// just update that script.
fn hyprland_autostart(args: &[String]) -> Res<()> {
    let launcher = hyprland_launcher();
    let line: Vec<String> = args.iter().map(|a| shell_quote(a)).collect();
    write_file(&launcher, &format!("#!/bin/sh\n# Written by mojie\nexec {}\n", line.join(" ")))?;
    let path = launcher.to_str().ok_or("file names must be valid UTF-8")?;
    // The script is gone after `mojie stop`, so check before running it.
    let run = format!("[ ! -f {0} ] || sh {0}", shell_quote(path));
    let dir = launcher.parent().unwrap();
    let (config, note, line) = if dir.join("hyprland.lua").is_file() {
        // Newer versions of Hyprland; takes priority over hyprland.conf.
        let text = run.replace('\\', "\\\\").replace('"', "\\\"");
        ("hyprland.lua", "--", format!("hl.on(\"hyprland.start\", function () hl.exec_cmd(\"{text}\") end)"))
    } else {
        ("hyprland.conf", "#", format!("exec-once = {run}"))
    };
    let config = dir.join(config);
    let text = fs::read_to_string(&config).unwrap_or_default();
    if text.contains("/mojie.sh") {
        println!("It will start at login.");
        return Ok(());
    }
    let last = text.lines().rfind(|l| !l.trim().is_empty() && !l.trim().starts_with(note));
    if last.is_none_or(|l| l.starts_with("return")) {
        println!("To start it at login, add this to your Hyprland config:\n  {line}");
        return Ok(());
    }
    let backup = PathBuf::from(format!("{}.mojie.bak", config.display()));
    fs::copy(&config, &backup).map_err(|e| format!("cannot back up {}: {e}", config.display()))?;
    fs::OpenOptions::new()
        .append(true)
        .open(&config)
        .and_then(|mut f| write!(f, "\n{note} Live wallpaper (added by mojie)\n{line}\n"))
        .map_err(|e| format!("cannot edit {}: {e}", config.display()))?;
    println!("It will start at login: added a line to {} (backup: {}).", config.display(), backup.display());
    Ok(())
}

/// Stops the player and keeps it from starting at login. Tells whether it was running, and
/// whether it was set up for login.
pub fn forget_player() -> (bool, bool) {
    let running = stop_player();
    let auto = [autostart_entry(), hyprland_launcher()].map(|p| fs::remove_file(p).is_ok());
    (running, auto.contains(&true))
}

/// Stops the wallpaper for good.
pub fn stop() {
    let (running, auto) = forget_player();
    println!("{}", if running { "Wallpaper stopped." } else { "No wallpaper was running." });
    if auto {
        println!("It will not start at login any more.");
    }
}

// ------------------------------------------------------------ Plasma video plugin

pub fn plasma_plugin_installed() -> bool {
    let var = |k, default: &str| std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or(default.into());
    let user = var("XDG_DATA_HOME", &home().join(".local/share").to_string_lossy());
    let system = var("XDG_DATA_DIRS", "/usr/local/share:/usr/share");
    std::iter::once(&user[..])
        .chain(system.split(':'))
        .any(|d| Path::new(d).join("plasma/wallpapers").join(PLASMA_PLUGIN).is_dir())
}

/// A JSON / JavaScript string literal.
fn quoted(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if (c as u32) < 32 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out + "\""
}

fn file_url(path: &str) -> String {
    let keep = |b: u8| b.is_ascii_alphanumeric() || b"/-._~".contains(&b);
    let body: String =
        path.bytes().map(|b| if keep(b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    format!("file://{body}")
}

/// Shows an .mp4 through Plasma's own wallpaper system.
pub fn apply_plasma_video(video: &Path) -> Res<()> {
    let video = fs::canonicalize(video).map_err(|e| e.to_string())?;
    let list = format!(
        "[{{\"filename\":{},\"enabled\":true,\"duration\":0,\"customDuration\":0,\"playbackRate\":0.0,\
         \"alternativePlaybackRate\":0.0,\"loop\":false}}]",
        quoted(&file_url(&video.to_string_lossy()))
    );
    let script = format!(
        "for (const d of desktops()) {{ d.wallpaperPlugin = \"{PLASMA_PLUGIN}\"; \
         d.currentConfigGroup = [\"Wallpaper\", \"{PLASMA_PLUGIN}\", \"General\"]; \
         d.writeConfig(\"VideoUrls\", {}); d.reloadConfig(); }}",
        quoted(&list)
    );
    let out = Command::new("busctl")
        .args(["--user", "call", "org.kde.plasmashell", "/PlasmaShell", "org.kde.PlasmaShell", "evaluateScript", "s"])
        .arg(script)
        .output()
        .map_err(|e| format!("cannot talk to Plasma: {e}"))?;
    let reply = String::from_utf8_lossy(&out.stdout).to_lowercase();
    if !out.status.success() || reply.contains("error") {
        return Err(format!("Plasma refused the wallpaper: {}{reply}", String::from_utf8_lossy(&out.stderr)));
    }
    println!("Wallpaper applied in Plasma.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("a'b c"), r"'a'\''b c'");
        assert_eq!(desktop_quote("/a b/100%$x"), r#""/a b/100%%\\$x""#);
        assert_eq!(file_url("/a b/ü.mp4"), "file:///a%20b/%C3%BC.mp4");
        assert_eq!(quoted("a\"\\\n"), r#""a\"\\\u000a""#);
    }
}
