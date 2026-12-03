//! Finding a Chromium and starting it headless inside the sandbox (#320), with its DevTools port reached through the
//! relay (`crate::relay`), as a background process's ports are.
//!
//! - **Which browser**: `MARV_BROWSER` (a path) if set, else the first of [`BROWSER_NAMES`] on the sandbox's `PATH`.
//!   Nothing is downloaded: without one the tool says what to install ([`NOT_FOUND`]). One installed under the home
//!   folder (hidden in the sandbox) gets its folder mounted read-only.
//! - **The sandbox**: the session's, as for a background process: the project read-only, no network unless the page
//!   needs it ([`Launch::network`]: a site other than Marv's own processes, asked first), an empty home. The
//!   browser's own folder (a throwaway profile, downloads, screenshots) is mounted writable at [`BROWSER_DIR`]; it
//!   lives in the session's tool-output folder, so nothing lands in the project.
//! - **Reaching the page's servers**: without network, each running process's forwarded port is relayed into the
//!   browser's sandbox (the relay's reverse mode, as for a bash command), so `localhost:5173` there is the dev server.
//! - **Reaching the browser**: Chromium listens on a port it picks inside its sandbox (`--remote-debugging-port=0`,
//!   written to `DevToolsActivePort` in its profile); the relay's forward mode listens on a Unix socket in a folder of
//!   Marv's runtime folder, and Marv connects there with the port line, then speaks WebSocket. Marv never opens a TCP
//!   port for it. (With network the sandbox shares the host's loopback, so the port is reachable there too while the
//!   browser runs: like a networked `process`.)
//! - Chromium's own sandbox is off (`--no-sandbox`): it needs user namespaces bubblewrap doesn't hand on, and the
//!   whole browser already runs in Marv's sandbox.
//! - Dropping a [`Running`] kills the whole sandbox (`Prepared`'s drop and the child's `kill_on_drop`) and removes the
//!   profile.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use marv_sandbox::{Bind, CommandMounts, Prepared, Sandbox};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::cdp::Cdp;
use crate::relay::{RelayForward, RelaySpec, SOCKET_DIR, SOCKET_NAME};
use crate::types::ProcessForward;

/// Executable names tried on `PATH`, in order.
pub const BROWSER_NAMES: &[&str] =
    &["chromium", "chromium-browser", "google-chrome", "google-chrome-stable", "chrome-headless-shell", "chrome"];
/// Where the browser's folder is inside its sandbox.
pub const BROWSER_DIR: &str = "/run/marv-browser";
/// Where the folder of its DevTools socket is inside its sandbox.
pub const CDP_SOCKET_DIR: &str = "/run/marv-cdp";
/// The viewport (CSS pixels): a laptop screen, under the 1568 px images are scaled to.
pub const VIEWPORT: (u32, u32) = (1280, 800);
const START_WAIT: Duration = Duration::from_secs(20);
/// Said when there's no browser to run.
pub const NOT_FOUND: &str = "No Chromium or Chrome was found on PATH (looked for chromium, chromium-browser, google-chrome, google-chrome-stable, chrome-headless-shell, chrome). The browser tool needs one installed, e.g. `sudo apt install chromium` / `sudo pacman -S chromium` / `sudo dnf install chromium`, or set MARV_BROWSER to the path of a Chrome or chrome-headless-shell binary. Marv doesn't download one.";

/// The browser to run: `MARV_BROWSER`, else the first of [`BROWSER_NAMES`] on `path` (a `PATH` value). Resolved
/// through symlinks (a snap or a wrapper script still works if it's an ELF or a script bash can run).
pub fn find_browser(path: &str, configured: Option<&str>) -> Option<PathBuf> {
    if let Some(exe) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let exe = PathBuf::from(exe);
        return exe.is_absolute().then(|| std::fs::canonicalize(&exe).ok()).flatten().filter(|p| p.is_file());
    }
    BROWSER_NAMES.iter().find_map(|name| {
        std::env::split_paths(path).map(|dir| dir.join(name)).find(|p| p.is_file()).and_then(|p| std::fs::canonicalize(p).ok())
    })
}

/// Chromium's command line in the sandbox.
pub fn browser_argv(exe: &Path) -> Vec<String> {
    let (w, h) = VIEWPORT;
    let mut argv = vec![exe.to_string_lossy().into_owned()];
    argv.extend(
        [
            "--headless=new",
            "--no-sandbox",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-sync",
            "--disable-component-update",
            "--disable-default-apps",
            "--metrics-recording-only",
            "--password-store=basic",
            "--use-mock-keychain",
            "--mute-audio",
            "--hide-scrollbars",
            "--remote-debugging-address=127.0.0.1",
            "--remote-debugging-port=0",
        ]
        .map(String::from),
    );
    argv.push(format!("--window-size={w},{h}"));
    argv.push(format!("--user-data-dir={BROWSER_DIR}/profile"));
    argv.push("about:blank".into());
    argv
}

/// What one browser start needs.
#[derive(Debug, Clone)]
pub struct Launch {
    pub exe: PathBuf,
    pub root: PathBuf,
    /// The browser's folder on the host (profile, downloads, screenshots).
    pub folder: PathBuf,
    /// A short folder for the DevTools socket (a Unix socket's path has a length limit).
    pub socket_dir: PathBuf,
    /// Share the host's network (a site other than Marv's own processes).
    pub network: bool,
    /// The processes' forwarded ports, relayed in when there's no network.
    pub forwards: Vec<ProcessForward>,
}

/// A running browser: its sandbox, the DevTools connection, and what the tool keeps between calls.
pub struct Running {
    pub cdp: Cdp,
    pub network: bool,
    /// The ports relayed in at the start (without network).
    pub ports: Vec<u16>,
    pub folder: PathBuf,
    /// The refs the last snapshot handed out (backend node ids).
    pub refs: Mutex<Vec<i64>>,
    /// Screenshots taken, for their file names.
    pub shots: std::sync::atomic::AtomicU32,
    child: Option<tokio::process::Child>,
    /// Kills the sandbox when dropped (bwrap's PID namespace takes everything in it).
    _sandboxed: Option<Prepared>,
    socket_dir: PathBuf,
}

impl Running {
    /// A browser that isn't Marv's to stop (the tests' fake one).
    pub fn attached(cdp: Cdp, folder: PathBuf, network: bool, ports: Vec<u16>) -> Self {
        Self {
            cdp,
            network,
            ports,
            folder,
            refs: Mutex::default(),
            shots: Default::default(),
            child: None,
            _sandboxed: None,
            socket_dir: PathBuf::new(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
        }
        // `_sandboxed` drops after this: the backend kills the whole sandbox, then cleans up its mount points.
        if !self.socket_dir.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.socket_dir);
        }
        let _ = std::fs::remove_dir_all(self.folder.join("profile"));
    }
}

fn mkdir_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Starts the browser and connects to it. The error says what went wrong in words the model can pass on.
pub async fn start(sandbox: &Sandbox, launch: Launch) -> Result<Running, String> {
    let Launch { exe, root, folder, socket_dir, network, forwards } = launch;
    // A fresh profile every start: no cookies, logins or history from the last one.
    let _ = std::fs::remove_dir_all(folder.join("profile"));
    for dir in [folder.join("profile"), folder.join("downloads"), folder.join("screenshots"), socket_dir.clone()] {
        mkdir_private(&dir).map_err(|e| format!("Couldn't make the browser's folder {}: {e}", dir.display()))?;
    }
    let backend = sandbox.backend();
    let relay = crate::relay::exe_bind().ok_or("Couldn't find Marv's own binary for the relay.")?;
    let socket = Bind { source: socket_dir.clone(), dest: CDP_SOCKET_DIR.into(), writable: true };
    let data = Bind { source: folder.clone(), dest: BROWSER_DIR.into(), writable: true };
    let mut binds = vec![relay.clone(), socket.clone(), data];
    // Under the home folder (hidden in the sandbox): its install folder, read-only.
    if exe.starts_with(&sandbox.home)
        && let Some(dir) = exe.parent()
    {
        binds.push(Bind { source: dir.to_path_buf(), dest: dir.to_path_buf(), writable: false });
    }
    let mut connect = Vec::new();
    let mut ports = Vec::new();
    if !network {
        for forward in &forwards {
            let bind = Bind { source: forward.dir.clone(), dest: format!("{SOCKET_DIR}/{}", forward.id).into(), writable: false };
            let path = backend.guest_path(&bind).join(SOCKET_NAME).to_string_lossy().into_owned();
            connect.push(RelayForward { port: forward.port, socket: path });
            ports.push(forward.port);
            if !binds.iter().any(|b| b.dest == bind.dest) {
                binds.push(bind);
            }
        }
    }
    let spec = RelaySpec {
        listen: Some(backend.guest_path(&socket).join(SOCKET_NAME).to_string_lossy().into_owned()),
        connect,
        argv: browser_argv(&exe),
    };
    let inner: Vec<OsString> = crate::relay::sandbox_argv_at(&backend.guest_path(&relay), &spec);
    let mounts = CommandMounts { network, project_read_only: true, binds, ..CommandMounts::default() };
    let mut sandboxed =
        sandbox.prepare(&root, &mounts, &inner).map_err(|e| format!("The browser's sandbox failed to start: {e}"))?;
    let mut child = tokio::process::Command::from(sandboxed.to_command(&root))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Couldn't start the browser: {e}"))?;
    sandboxed.spawned(child.id());
    // Its last output, for the error when it doesn't come up.
    let errors: Arc<Mutex<Vec<u8>>> = Arc::default();
    if let Some(mut stderr) = child.stderr.take() {
        let errors = errors.clone();
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let mut kept = errors.lock().unwrap_or_else(|e| e.into_inner());
                kept.extend_from_slice(&chunk[..n]);
                let over = kept.len().saturating_sub(4096);
                kept.drain(..over);
            }
        });
    }
    let tail = |errors: &Arc<Mutex<Vec<u8>>>| {
        let kept = errors.lock().unwrap_or_else(|e| e.into_inner());
        let text = String::from_utf8_lossy(&kept);
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        marv_core::printable(&lines[lines.len().saturating_sub(5)..].join("\n"))
    };
    // On a failed start: the child and the sandbox are killed as they drop; the folders go here.
    let cleanup = || {
        let _ = std::fs::remove_dir_all(&socket_dir);
        let _ = std::fs::remove_dir_all(folder.join("profile"));
    };
    let active = folder.join("profile").join("DevToolsActivePort");
    let deadline = tokio::time::Instant::now() + START_WAIT;
    let (port, path) = loop {
        if let Ok(text) = std::fs::read_to_string(&active)
            && let mut lines = text.lines()
            && let (Some(port), Some(path)) = (lines.next().and_then(|p| p.trim().parse::<u16>().ok()), lines.next())
        {
            break (port, path.trim().to_string());
        }
        if let Ok(Some(status)) = child.try_wait() {
            cleanup();
            return Err(format!("The browser exited at the start ({status}). Its last output:\n{}", tail(&errors)));
        }
        if tokio::time::Instant::now() > deadline {
            cleanup();
            return Err(format!(
                "The browser didn't start within {} s. Its last output:\n{}",
                START_WAIT.as_secs(),
                tail(&errors)
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let connected = async {
        let mut stream = tokio::net::UnixStream::connect(socket_dir.join(SOCKET_NAME))
            .await
            .map_err(|e| format!("Couldn't reach the browser's relay: {e}"))?;
        stream.write_all(format!("{port}\n").as_bytes()).await.map_err(|e| format!("Couldn't reach the browser: {e}"))?;
        Cdp::connect(stream, &format!("127.0.0.1:{port}"), &path).await
    };
    let cdp = match connected.await {
        Ok(cdp) => cdp,
        Err(e) => {
            cleanup();
            return Err(e);
        }
    };
    let running = Running {
        cdp,
        network,
        ports,
        folder: folder.clone(),
        refs: Mutex::default(),
        shots: Default::default(),
        child: Some(child),
        _sandboxed: Some(sandboxed),
        socket_dir: socket_dir.clone(),
    };
    // A failure here drops `running`, which kills and cleans up.
    super::page::prepare(&running, &format!("{BROWSER_DIR}/downloads")).await?;
    Ok(running)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn the_browser_is_found_on_path_in_order_or_where_marv_browser_says() {
        let dir = TempDir::new("browser-find");
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("google-chrome"), "").unwrap();
        std::fs::write(b.join("chromium"), "").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap().into_string().unwrap();
        // chromium comes first in the list, wherever it is on PATH.
        assert_eq!(find_browser(&path, None), Some(b.join("chromium")));
        assert_eq!(find_browser(&path, Some(a.join("google-chrome").to_str().unwrap())), Some(a.join("google-chrome")));
        assert_eq!(find_browser(&path, Some("relative/chrome")), None);
        assert_eq!(find_browser(&path, Some(dir.path().join("missing").to_str().unwrap())), None);
        assert_eq!(find_browser(dir.path().to_str().unwrap(), None), None);
    }

    #[test]
    fn chromium_runs_headless_with_a_fresh_profile_and_a_port_it_picks() {
        let argv = browser_argv(Path::new("/usr/bin/chromium"));
        assert_eq!(argv[0], "/usr/bin/chromium");
        for flag in ["--headless=new", "--remote-debugging-port=0", "--user-data-dir=/run/marv-browser/profile", "--no-sandbox"] {
            assert!(argv.iter().any(|a| a == flag), "{flag}");
        }
        assert_eq!(argv.last().unwrap(), "about:blank");
    }
}
