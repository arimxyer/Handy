//! The Linux PRIMARY selection (the text last highlighted, pasted with
//! middle-click). Shift+Insert reads it instead of the clipboard in many
//! terminals (kitty, Ghostty, Alacritty, foot, xterm, VTE/GNOME Terminal),
//! while GUI apps read the clipboard. Writing the transcript to both lets one
//! Shift+Insert paste it everywhere.
//!
//! Wayland uses wl-clipboard when it is installed (the same tool Handy uses for
//! the clipboard there); everything else goes through arboard.

use log::{debug, warn};
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::utils::is_wayland;
use arboard::{ClearExtLinux, Clipboard, GetExtLinux, LinuxClipboardKind, SetExtLinux};

/// A frozen selection owner must not hang the paste: wl-paste waits for it.
const READ_TIMEOUT: Duration = Duration::from_millis(500);

/// arboard serves X11 selections from a background context that lives as
/// long as a `Clipboard` does, so keep one for the life of the process.
static ARBOARD: Mutex<Option<Clipboard>> = Mutex::new(None);

fn with_arboard<T>(
    f: impl FnOnce(&mut Clipboard) -> Result<T, arboard::Error>,
) -> Result<T, String> {
    let mut guard = ARBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(Clipboard::new().map_err(|e| format!("Failed to open clipboard: {e}"))?);
    }
    f(guard.as_mut().expect("initialized above")).map_err(|e| e.to_string())
}

fn use_wl_clipboard() -> bool {
    is_wayland() && which("wl-copy") && which("wl-paste")
}

fn which(tool: &str) -> bool {
    Command::new("which")
        .arg(tool)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The current PRIMARY text, or `None` when it is empty, not text, or unreadable.
pub fn read() -> Option<String> {
    let text = if use_wl_clipboard() {
        read_via_wl_paste()
    } else {
        with_arboard(|c| c.get().clipboard(LinuxClipboardKind::Primary).text())
            .map_err(|e| debug!("No primary selection to save: {e}"))
            .ok()
    };
    text.filter(|t| !t.is_empty())
}

fn read_via_wl_paste() -> Option<String> {
    let mut child = Command::new("wl-paste")
        .args(["--primary", "--no-newline", "--type", "text"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| warn!("Failed to run wl-paste: {e}"))
        .ok()?;
    read_child_output(&mut child, READ_TIMEOUT)
}

/// Drain while the child runs: waiting first deadlocks once stdout fills.
/// Nonblocking reads keep a frozen owner (or an inherited pipe) bounded too.
fn read_child_output(child: &mut Child, timeout: Duration) -> Option<String> {
    let result = (|| {
        let mut stdout = child.stdout.take()?;
        let fd = stdout.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return None;
        }
        let deadline = Instant::now() + timeout;
        let mut output = Vec::new();
        let mut buffer = [0; 8192];
        let mut eof = false;
        loop {
            if Instant::now() >= deadline {
                warn!("wl-paste --primary did not answer in time; not saving the selection");
                return None;
            }
            if !eof {
                match stdout.read(&mut buffer) {
                    Ok(0) => eof = true,
                    Ok(n) => {
                        output.extend_from_slice(&buffer[..n]);
                        continue;
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => return None,
                }
            }
            match child.try_wait() {
                Ok(Some(status)) if !status.success() => return None,
                Ok(Some(_)) if eof => return String::from_utf8(output).ok(),
                Ok(_) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => return None,
            }
        }
    })();
    // Reap on every failure, including read/setup errors and timeouts.
    if result.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Puts `text` on PRIMARY.
pub fn write(text: &str) -> Result<(), String> {
    if use_wl_clipboard() {
        // Stdio::null: wl-copy forks a server that would keep piped fds open.
        let status = Command::new("wl-copy")
            .args(["--primary", "--"])
            .arg(text)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("Failed to execute wl-copy: {e}"))?;
        return if status.success() {
            Ok(())
        } else {
            Err(
                "wl-copy --primary failed (does the compositor support the primary selection?)"
                    .into(),
            )
        };
    }
    with_arboard(|c| c.set().clipboard(LinuxClipboardKind::Primary).text(text))
}

/// Puts back what [`read`] saved, or empties PRIMARY if there was nothing.
pub fn restore(saved: Option<String>) {
    let result = match saved {
        Some(text) => write(&text),
        None => clear(),
    };
    if let Err(e) = result {
        warn!("Failed to restore the primary selection: {e}");
    }
}

fn clear() -> Result<(), String> {
    if use_wl_clipboard() {
        let status = Command::new("wl-copy")
            .args(["--primary", "--clear"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("Failed to execute wl-copy: {e}"))?;
        return if status.success() {
            Ok(())
        } else {
            Err("wl-copy --primary --clear failed".into())
        };
    }
    with_arboard(|c| c.clear_with().clipboard(LinuxClipboardKind::Primary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_more_than_a_pipe_capacity_without_truncation() {
        let mut child = Command::new("sh")
            .args(["-c", "head -c 1048576 /dev/zero | tr '\\000' x"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let text = read_child_output(&mut child, Duration::from_secs(2)).unwrap();
        assert_eq!(text, "x".repeat(1048576));
    }

    #[test]
    fn timeout_kills_and_reaps_the_selection_process() {
        let mut child = Command::new("sh")
            .args(["-c", "exec sleep 30"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        assert_eq!(read_child_output(&mut child, Duration::ZERO), None);
        assert!(child.try_wait().unwrap().is_some());
    }
}
