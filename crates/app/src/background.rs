//! Running in the background: starting at login, and finding the app that is already running.
//!
//! The app keeps running when its window is closed (see `gui/tray.rs`), so contacts can reach
//! this device and shared folders stay in step. Opening SwarmShare again, from the launcher or
//! at login, then only shows the window of the one already running: a device has one app.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result};
use tracing::{debug, warn};

/// The argument the login item starts the app with: no window until asked.
pub const BACKGROUND_ARG: &str = "--background";

const PORT_FILE: &str = "app.port";
const SHOW: &[u8] = b"show\n";
const OK: &[u8] = b"ok\n";

/// Listens for another launch asking this app to show its window, and calls `show` for each.
///
/// Only a local, fixed request is accepted: anything else on the port is ignored.
pub fn listen(data_dir: &Path, show: impl Fn() + Send + 'static) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    std::fs::write(data_dir.join(PORT_FILE), port.to_string())?;
    std::thread::Builder::new()
        .name("show-window".into())
        .spawn(move || {
            for conn in listener.incoming().flatten() {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                let mut line = Vec::new();
                let mut reader = BufReader::new((&conn).take(16));
                if reader.read_until(b'\n', &mut line).is_ok() && line == SHOW {
                    show();
                    let _ = (&conn).write_all(OK);
                }
            }
        })?;
    Ok(())
}

/// Asks the app that is already running to show its window. False if none answers.
pub fn show_running(data_dir: &Path) -> bool {
    let ask = || -> Result<bool> {
        let port: u16 = std::fs::read_to_string(data_dir.join(PORT_FILE))?
            .trim()
            .parse()?;
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let mut conn = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        conn.set_read_timeout(Some(Duration::from_secs(3)))?;
        conn.write_all(SHOW)?;
        let mut reply = Vec::new();
        BufReader::new(conn.take(16)).read_until(b'\n', &mut reply)?;
        Ok(reply == OK)
    };
    ask().unwrap_or_else(|e| {
        debug!("no running app answered: {e:#}");
        false
    })
}

/// Starts the app (in the background) when the user logs in, or stops doing so.
pub fn set_start_at_login(on: bool) -> Result<()> {
    let exe = std::env::current_exe().context("finding the app")?;
    let r = if on {
        login::add(&exe)
    } else {
        login::remove()
    };
    match &r {
        Ok(()) => debug!("start at login: {on}"),
        Err(e) => warn!("start at login: {e:#}"),
    }
    r
}

#[cfg(target_os = "macos")]
mod login {
    use std::path::PathBuf;

    use super::*;

    const LABEL: &str = "ai.onebusiness.swarmshare";

    fn plist() -> Result<PathBuf> {
        let home = dirs::home_dir().context("no home folder")?;
        Ok(home.join(format!("Library/LaunchAgents/{LABEL}.plist")))
    }

    fn xml(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    /// A launch agent: launchd starts it at login, in the user's session, and never again
    /// until the next login (no KeepAlive: Quit means quit).
    pub fn add(exe: &Path) -> Result<()> {
        write(&plist()?, exe)
    }

    fn write(path: &Path, exe: &Path) -> Result<()> {
        let exe = exe.to_str().context("the app's path isn't valid text")?;
        let text = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>{BACKGROUND_ARG}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
            xml(exe)
        );
        if std::fs::read_to_string(path).is_ok_and(|old| old == text) {
            return Ok(());
        }
        std::fs::create_dir_all(path.parent().expect("has a parent"))?;
        std::fs::write(path, text).with_context(|| path.display().to_string())
    }

    pub fn remove() -> Result<()> {
        match std::fs::remove_file(plist()?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    #[test]
    fn the_launch_agent_is_a_valid_property_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("LaunchAgents/agent.plist");
        write(&path, Path::new("/Users/a&b/Apps/<swarm> share")).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("<string>/Users/a&amp;b/Apps/&lt;swarm&gt; share</string>"));
        let lint = std::process::Command::new("plutil")
            .arg("-lint")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            lint.status.success(),
            "{}",
            String::from_utf8_lossy(&lint.stdout)
        );
    }
}

#[cfg(windows)]
mod login {
    use super::*;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW,
    };

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const NAME: &str = "SwarmShare";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// The per-user Run key: no admin rights needed, and Task Manager's Startup tab lists it.
    pub fn add(exe: &Path) -> Result<()> {
        let value = wide(&format!("\"{}\" {BACKGROUND_ARG}", exe.display()));
        // SAFETY: valid NUL-terminated strings and a buffer of the length given.
        let r = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN).as_ptr(),
                wide(NAME).as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        };
        anyhow::ensure!(
            r == 0,
            "couldn't add SwarmShare to the programs started at login ({r})"
        );
        Ok(())
    }

    pub fn remove() -> Result<()> {
        // SAFETY: valid NUL-terminated strings.
        let r = unsafe {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(RUN).as_ptr(), wide(NAME).as_ptr())
        };
        // 2: it wasn't there.
        anyhow::ensure!(
            r == 0 || r == 2,
            "couldn't remove SwarmShare from the programs started at login ({r})"
        );
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod login {
    use std::path::PathBuf;

    use super::*;

    fn entry() -> Result<PathBuf> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
            .context("no home folder")?;
        Ok(config.join("autostart/swarmshare.desktop"))
    }

    /// Quoted for a desktop entry's Exec key.
    fn quote(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            if matches!(c, '"' | '`' | '$' | '\\') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
        out
    }

    /// An XDG autostart entry, which desktops (GNOME, KDE, Xfce, …) start at login.
    pub fn add(exe: &Path) -> Result<()> {
        let path = entry()?;
        let exe = exe.to_str().context("the app's path isn't valid text")?;
        let text = format!(
            "[Desktop Entry]\nType=Application\nName=SwarmShare\nComment=Keeps SwarmShare running for your contacts and shared folders\nExec={} {BACKGROUND_ARG}\nIcon=swarmshare\nTerminal=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n",
            quote(exe)
        );
        if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
            return Ok(());
        }
        std::fs::create_dir_all(path.parent().expect("has a parent"))?;
        std::fs::write(&path, text).with_context(|| path.display().to_string())
    }

    pub fn remove() -> Result<()> {
        match std::fs::remove_file(entry()?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    #[cfg(test)]
    #[test]
    fn exec_paths_are_quoted() {
        assert_eq!(
            quote("/opt/my apps/swarm$share"),
            "\"/opt/my apps/swarm\\$share\""
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_launch_finds_the_running_app() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!show_running(dir.path()), "nothing is running yet");
        let (tx, rx) = std::sync::mpsc::channel();
        listen(dir.path(), move || tx.send(()).unwrap()).unwrap();
        assert!(show_running(dir.path()));
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Anything else is ignored.
        let port: u16 = std::fs::read_to_string(dir.path().join(PORT_FILE))
            .unwrap()
            .parse()
            .unwrap();
        let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        c.write_all(b"quit\n").unwrap();
        drop(c);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }
}
