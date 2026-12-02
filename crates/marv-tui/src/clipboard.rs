//! Copy text to the system clipboard. Ports `src/clipboard.ts` (tests: `tests/clipboard.test.ts`).
//!
//! Terminals have no portable clipboard API, so try the platform's clipboard tool first
//! (wl-copy / xclip / xsel / pbcopy / clip), each reading the text on stdin with stdout and stderr
//! ignored so the tool can't write over the TUI. The fallback is OSC 52, an escape code that asks
//! the terminal itself to set the clipboard; it also works over ssh, but not every terminal
//! supports it (GNOME Console doesn't).
//!
//! OSC 52 is the one escape sequence Marv writes with content in it. It's safe: the payload is
//! base64, so nothing in the copied text can end the sequence early. (We chose this over the
//! `arboard` crate: no X/Wayland libraries linked into the static binary, and it works over ssh.)
//!
//! marv-rs #175: [`read_image`] reads an image off the clipboard for ctrl+v (a terminal's paste is text only):
//! `wl-paste`, `xclip`, or on macOS `pngpaste` or `osascript`. The bytes are checked and decoded by
//! `marv_session::images`, not here.

use std::io::Write;
use std::process::Stdio;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Clipboard commands to try, in order, each reading the text on stdin.
/// `platform` is `std::env::consts::OS`; `env` is looked up for `WAYLAND_DISPLAY` and `DISPLAY`.
pub fn clipboard_commands(platform: &str, env: &dyn Fn(&str) -> Option<String>) -> Vec<Vec<&'static str>> {
    match platform {
        "macos" | "darwin" => return vec![vec!["pbcopy"]],
        "windows" | "win32" => return vec![vec!["clip"]],
        _ => {}
    }
    let set = |name: &str| env(name).is_some_and(|v| !v.is_empty());
    let mut commands = Vec::new();
    if set("WAYLAND_DISPLAY") {
        commands.push(vec!["wl-copy"]);
    }
    if set("DISPLAY") {
        commands.push(vec!["xclip", "-selection", "clipboard"]);
        commands.push(vec!["xsel", "--clipboard", "--input"]);
    }
    commands
}

/// Commands that print the clipboard's image as PNG on stdout (and fail when it holds none), in order. `osascript`
/// prints it as `«data PNGf…»` hex instead ([`from_osascript`]).
pub fn image_commands(platform: &str, env: &dyn Fn(&str) -> Option<String>) -> Vec<Vec<&'static str>> {
    match platform {
        "macos" | "darwin" => {
            return vec![vec!["pngpaste", "-"], vec!["osascript", "-e", "the clipboard as «class PNGf»"]];
        }
        "windows" | "win32" => return Vec::new(),
        _ => {}
    }
    let set = |name: &str| env(name).is_some_and(|v| !v.is_empty());
    let mut commands = Vec::new();
    if set("WAYLAND_DISPLAY") {
        commands.push(vec!["wl-paste", "--no-newline", "--type", "image/png"]);
    }
    if set("DISPLAY") {
        commands.push(vec!["xclip", "-selection", "clipboard", "-t", "image/png", "-o"]);
    }
    commands
}

/// `osascript`'s `«data PNGf89504E47…»` as bytes.
pub fn from_osascript(out: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(out).ok()?.trim();
    let hex = text.strip_prefix("«data PNGf")?.strip_suffix('»')?;
    (hex.len() % 2 == 0).then_some(())?;
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect()
}

/// How long a clipboard tool may take before Marv gives up on it.
const IMAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The clipboard's image (PNG bytes), or what to tell the person. Blocking: call it off the UI thread.
pub fn read_image() -> Result<Vec<u8>, String> {
    let env = |name: &str| std::env::var(name).ok();
    let commands = image_commands(std::env::consts::OS, &env);
    if commands.is_empty() {
        return Err("Marv can't read the clipboard here (no display). Use /image <path> instead.".into());
    }
    let mut tried = Vec::new();
    for command in commands {
        let child = std::process::Command::new(command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(child) = child else { continue };
        tried.push(command[0]);
        let (tx, rx) = std::sync::mpsc::channel();
        let pid = child.id();
        std::thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
        });
        let output = match rx.recv_timeout(IMAGE_TIMEOUT) {
            Ok(Ok(output)) => output,
            Ok(Err(_)) => continue,
            Err(_) => {
                // Stuck (a clipboard owner that never answers): stopped, and the next tool tried.
                let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
                continue;
            }
        };
        if !output.status.success() || output.stdout.is_empty() {
            continue;
        }
        let bytes = if command[0] == "osascript" { from_osascript(&output.stdout) } else { Some(output.stdout) };
        if let Some(bytes) = bytes {
            return Ok(bytes);
        }
    }
    Err(match tried.is_empty() {
        true => "Marv can't read images off the clipboard: install wl-clipboard (Wayland) or xclip (X11), or pngpaste on macOS. Or use /image <path>.".into(),
        false => "There's no image on the clipboard. (Paste text with your terminal's paste, usually ctrl+shift+v.)".into(),
    })
}

/// `ESC ] 52 ; c ; <base64> BEL`: asks the terminal to set the clipboard.
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", STANDARD.encode(text))
}

/// How the text was copied: a command name, or "osc52" as a best effort.
pub async fn copy_to_clipboard(text: &str) -> String {
    let env = |name: &str| std::env::var(name).ok();
    for command in clipboard_commands(std::env::consts::OS, &env) {
        // stdout/stderr ignored so the tool can't write over the TUI.
        let child = Command::new(command[0])
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        // Not installed: try the next one.
        let Ok(mut child) = child else { continue };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes()).await;
            // Dropping stdin closes it, so the tool sees the end of the text.
        }
        if child.wait().await.is_ok_and(|status| status.success()) {
            return command[0].to_string();
        }
    }
    let mut out = std::io::stdout();
    let _ = out.write_all(osc52(text).as_bytes());
    let _ = out.flush();
    "osc52".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }

    #[test]
    fn uses_pbcopy_on_macos() {
        assert_eq!(clipboard_commands("macos", &env_of(&[])), vec![vec!["pbcopy"]]);
    }

    #[test]
    fn prefers_wl_copy_on_wayland_then_the_x11_tools() {
        assert_eq!(
            clipboard_commands("linux", &env_of(&[("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":0")])),
            vec![vec!["wl-copy"], vec!["xclip", "-selection", "clipboard"], vec!["xsel", "--clipboard", "--input"]]
        );
    }

    #[test]
    fn has_nothing_to_run_without_a_display() {
        // e.g. over ssh
        assert!(clipboard_commands("linux", &env_of(&[])).is_empty());
    }

    #[test]
    fn the_clipboards_image_is_read_with_the_platforms_tool() {
        let env = env_of(&[("WAYLAND_DISPLAY", "wayland-1"), ("DISPLAY", ":0")]);
        assert_eq!(
            image_commands("linux", &env),
            vec![
                vec!["wl-paste", "--no-newline", "--type", "image/png"],
                vec!["xclip", "-selection", "clipboard", "-t", "image/png", "-o"]
            ]
        );
        assert_eq!(image_commands("macos", &env)[0], vec!["pngpaste", "-"]);
        assert!(image_commands("linux", &env_of(&[])).is_empty());
        assert_eq!(from_osascript("«data PNGf89504E47»\n".as_bytes()), Some(vec![0x89, 0x50, 0x4e, 0x47]));
        assert_eq!(from_osascript(b"some text"), None);
        assert_eq!(from_osascript("«data PNGf8»".as_bytes()), None);
    }

    #[test]
    fn osc52_base64_encodes_the_text_into_the_escape_sequence() {
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
        // Nothing in the text can end the sequence early.
        assert!(!osc52("\x07\x1b\\").contains("\x07\x1b"));
    }
}
