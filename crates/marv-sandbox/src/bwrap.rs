//! The bubblewrap (bwrap) argument builder: the same Linux kernel features containers use (namespaces), without a
//! container runtime.
//!
//! Ports `sandboxArgs`, `runMounts`, `resolveExtra` and `sandboxAvailable` from Marv's `src/sandbox.ts`, plus two
//! marv-rs additions: protected paths mounted read-only (`docs/SECURITY.md`) and the mesh plug at
//! [`MESH_SOCKET`] (`docs/MESH.md`).
//!
//! Inside it:
//! - the whole system is visible but read-only; `/run` is an empty folder (it holds the host's sockets: the user's
//!   D-Bus let `systemd-run --user` start programs outside the sandbox, plus the GPG/SSH agents, keyring, display and
//!   docker; a read-only mount doesn't stop a `connect()`). Only `PATH` folders under `/run` (NixOS, fnm) and, with
//!   network, the DNS config `/etc/resolv.conf` leads to are shown again, read-only, each judged and bound by where it
//!   really leads, never by its name (`run_shown`, marv-rs);
//! - the home folder is a stand-in (see [`crate::home`]). So is the user's home from the password database when `HOME`
//!   names another folder or none (`Plan::other_home`, marv-rs): hiding only what `HOME` named left the real home
//!   readable whenever Marv was started with `HOME` changed or unset;
//! - the project is the only writable place (plus a private, RAM-backed `/tmp`), with protected paths read-only;
//! - when the project is the home folder or a parent of it (Marv started in `~`), the stand-in can't hide the home
//!   without hiding the project, so the project is shown **read-only** instead, and on top of it every hidden
//!   top-level entry of the home (`~/.<anything>`: Marv's config, credentials, agent and tool state, the sockets they
//!   keep) is an empty tmpfs or `/dev/null`, the toolchain folders are shown again read-only, [`HOME_MASKS`] are
//!   masked once more, and every Unix socket or FIFO a bounded scan finds in the visible part of the home is
//!   `/dev/null` (a read-only mount doesn't stop a `connect()` or a write into a FIFO). See `home_masks`;
//! - Marv's config folder (`MARV_CONFIG_DIR`) is an empty tmpfs wherever it is, except inside the stand-in home,
//!   which hides it already;
//! - bun's download cache is a throwaway one in that `/tmp` (`BUN_INSTALL_CACHE_DIR=/tmp/bun-cache`; its own tmpfs
//!   per command even where `/tmp` is the chat's persistent scratch folder): a shared or
//!   host cache would let one sandboxed command (an install's lifecycle scripts) plant packages for another context;
//! - no network unless the call asked (`--unshare-net`); known limit: with network the sandbox shares the host's
//!   network namespace, so abstract Unix sockets (X11's) are reachable, which is why such calls always ask;
//! - a cleared environment (no API keys), its own PID namespace (killing it kills everything it started),
//!   `--new-session` (it can't inject keystrokes into our terminal), `--die-with-parent`.
//!
//! Order matters: later mounts sit on top of earlier ones.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::SandboxError;
use crate::backend::{SandboxBackend, SandboxCommand};
use crate::home::{HOME_SHOWN, TOOLCHAINS, contains, secret_dir_name, secret_name};
use crate::protected::SKIPPED_DIRS;

pub use crate::fs::{EntryKind, FileKind, FsProbe, RealFs};
pub use crate::plan::{Bind, Plan};

/// One bwrap invocation's mounts: the [`Plan`], under the name it had before there was a second backend.
pub type SandboxOptions = Plan;

/// bun's download cache inside the sandbox (`BUN_INSTALL_CACHE_DIR`, `Plan::env`): always a per-command tmpfs.
const BUN_CACHE_DIR: &str = "/tmp/bun-cache";

/// Where the mesh plug's socket appears inside the sandbox: the one thing in the otherwise empty `/run`.
pub const MESH_SOCKET: &str = "/run/marv/mesh.sock";

/// How deep below the home folder the socket scan of a home-folder project looks, and how many entries it reads at
/// most (breadth first, so the shallow ones are seen first). The home's hidden entries, where services keep their
/// sockets, are masked whole without a scan; this is for the visible folders.
pub const SOCKET_SCAN_DEPTH: usize = 6;
pub const SOCKET_SCAN_LIMIT: usize = 20_000;

/// `/run`, `/run/user` or a user's whole folder (`/run/user/<uid>`): where the host's sockets are.
fn is_socket_root(dir: &Path) -> bool {
    let parts: Vec<&std::ffi::OsStr> = dir.components().map(|c| c.as_os_str()).collect();
    // ["/", "run"], ["/", "run", "user"], ["/", "run", "user", "<uid>"]
    parts.get(1).is_some_and(|p| *p == "run")
        && (parts.len() == 2 || (parts.get(2).is_some_and(|p| *p == "user") && parts.len() <= 4))
}

/// What the sandbox shows again in its empty `/run`, as (what is bound, where): PATH folders under it (NixOS, fnm)
/// and, with network, the DNS config `/etc/resolv.conf` leads to. Each is judged by where it really leads, and that
/// real path is what's bound (at the PATH folder's own path, where the command looks for it), never the symlink:
/// bwrap follows a symlinked source, so a PATH folder `/run/x` leading to `/run/user/<uid>` once passed a test on its
/// name alone and bound the user's sockets (marv-rs). A PATH folder is refused when it isn't a folder, or leads to:
/// - a socket root ([`is_socket_root`]) or anything holding one (`/`);
/// - outside `/run`, anything the sandbox doesn't already show as it is: `/tmp`, `/dev`, `/proc`, a home folder (the
///   plan's or the other one) or a folder holding one, or a folder in a home that isn't inside a toolchain shown again
///   ([`Plan::toolchains`]), where the home's agent sockets and secrets are;
/// - inside or around Marv's runtime or config folders.
///
/// So NixOS's `/run/current-system/sw/bin` (into `/nix/store`) and `/run/wrappers/bin` still show, and so does fnm's
/// `/run/user/<uid>/fnm_multishells/…`: it leads into `~/.local/share/fnm`, a toolchain folder (it shows only because
/// that folder is one, not because it's under `/run`).
///
/// The DNS config is shown only when it's a file under `/run` outside Marv's folders.
fn run_shown(opts: &SandboxOptions, fs: &dyn FsProbe) -> Vec<(PathBuf, PathBuf)> {
    let real = |p: &Path| fs.realpath(p).unwrap_or_else(|_| p.to_path_buf());
    let homes: Vec<PathBuf> = std::iter::once(opts.real_home(fs)).chain(opts.other_home_hidden(fs)).collect();
    let toolchains: Vec<PathBuf> = opts.toolchains(fs).iter().map(|t| real(t)).collect();
    let marvs: Vec<PathBuf> = opts.hidden_dirs(fs).into_iter().chain(opts.config_dir_hidden(fs)).collect();
    let near_marvs = |target: &Path| marvs.iter().any(|m| target.starts_with(m) || m.starts_with(target));
    let shown_target = |target: &Path| {
        if !target.is_absolute() || near_marvs(target) {
            return false;
        }
        if target.starts_with("/run") {
            return !is_socket_root(target);
        }
        let hidden = ["/tmp", "/dev", "/proc"].iter().any(|d| target.starts_with(d))
            || homes.iter().any(|h| contains(target, h))
            || target == Path::new("/");
        let in_home = homes.iter().any(|h| target.starts_with(h));
        !hidden && (!in_home || toolchains.iter().any(|t| target.starts_with(t)))
    };
    let mut shown: Vec<(PathBuf, PathBuf)> = Vec::new();
    for dir in opts.path.split(':').map(Path::new) {
        if !dir.starts_with("/run/") || is_socket_root(dir) || shown.iter().any(|(_, d)| d == dir) {
            continue;
        }
        let Ok(target) = fs.realpath(dir) else { continue };
        if fs.entry_kind(&target) == Some(EntryKind::Dir) && shown_target(&target) {
            shown.push((target, dir.to_path_buf()));
        }
    }
    if opts.network
        && let Ok(dns) = fs.realpath(Path::new("/etc/resolv.conf"))
        && dns.starts_with("/run/")
        && fs.entry_kind(&dns) == Some(EntryKind::File)
        && !near_marvs(&dns)
        && !shown.iter().any(|(_, d)| *d == dns)
    {
        shown.push((dns.clone(), dns));
    }
    shown
}

/// What the sandbox keeps of `/run`: an empty tmpfs, then [`run_shown`] read-only on top.
fn run_mounts(shown: &[(PathBuf, PathBuf)]) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["--tmpfs".into(), "/run".into()];
    for (source, dest) in shown {
        args.extend(["--ro-bind".into(), source.clone().into_os_string(), dest.clone().into_os_string()]);
    }
    args
}

/// bwrap's arguments (everything before `-- command`).
pub fn sandbox_args(opts: &SandboxOptions, fs: &dyn FsProbe) -> Result<Vec<OsString>, SandboxError> {
    let root = opts.root.as_os_str();
    let home = opts.home.as_os_str();
    let real_home = opts.real_home(fs);
    let real_root = opts.real_root(fs);
    // The project is the home folder or a parent of it (marv-rs): mounting it writable would put the whole real home
    // back over the stand-in, so it's read-only, with what's private in the home masked on top (`home_masks`). At /
    // the first mount already shows it read-only, and binding / again would cover /tmp, /run and the stand-in home:
    // the home stays a stand-in then.
    let home_project = opts.home_project(fs);
    let bind_root = real_root != Path::new("/");
    let home_shown = home_project && bind_root;
    let read_only = opts.project_read_only(fs);
    let mut args: Vec<OsString> = Vec::new();
    let mut push = |items: &[&std::ffi::OsStr]| args.extend(items.iter().map(|s| s.to_os_string()));
    push(&[
        "--ro-bind".as_ref(),
        "/".as_ref(),
        "/".as_ref(),
        "--dev".as_ref(),
        "/dev".as_ref(),
        "--proc".as_ref(),
        "/proc".as_ref(),
    ]);
    // /tmp: the session's scratch folder when it has one (first, while its real path is still shown), else empty.
    match &opts.scratch {
        Some(scratch) => push(&[
            "--bind".as_ref(),
            scratch.as_os_str(),
            "/tmp".as_ref(),
            // bun's download cache stays a per-command tmpfs: a cache that outlived the command would let one
            // command plant packages for the next, and it would grow without bound.
            "--tmpfs".as_ref(),
            BUN_CACHE_DIR.as_ref(),
        ]),
        None => push(&["--tmpfs".as_ref(), "/tmp".as_ref()]),
    }
    // The other home (`Plan::other_home`: the account's when `HOME` names another folder) first, so a home inside
    // it still gets its stand-in; its toolchains are shown again with the home's below.
    if let Some(other) = opts.other_home_hidden(fs) {
        args.extend(["--tmpfs".into(), other.into_os_string()]);
    }
    let mut push = |items: &[&std::ffi::OsStr]| args.extend(items.iter().map(|s| s.to_os_string()));
    push(&["--tmpfs".as_ref(), home]);
    let run_shown = run_shown(opts, fs);
    args.extend(run_mounts(&run_shown));
    // The mesh plug (marv-rs): after the empty /run, which would hide it otherwise. A read-only bind wouldn't stop
    // connect() anyway, and the plug only speaks the switchboard's protocol (docs/MESH.md).
    if let Some(plug) = opts.mesh_bind() {
        args.extend(["--bind".into(), plug.source.into_os_string(), plug.dest.into_os_string()]);
    }
    for bind in &opts.binds {
        let flag = if bind.writable { "--bind" } else { "--ro-bind" };
        args.extend([flag.into(), bind.source.clone().into_os_string(), bind.dest.clone().into_os_string()]);
    }
    let mounts: Vec<PathBuf> = opts.toolchains(fs);
    for full in &mounts {
        args.extend(["--ro-bind".into(), full.clone().into_os_string(), full.clone().into_os_string()]);
    }
    // Bind the resolved path (what was checked), at the path the caller gave. A folder around the project goes
    // first: mounted after it, it would cover the project and silently turn it read-only.
    let extras = opts.read_only_extras(fs)?;
    for extra in extras.iter().filter(|e| e.around_project) {
        args.extend(["--ro-bind".into(), extra.real.clone().into_os_string(), extra.given.clone().into_os_string()]);
    }
    if bind_root {
        args.extend([if read_only { "--ro-bind" } else { "--bind" }.into(), root.to_os_string(), root.to_os_string()]);
    }
    for extra in extras.iter().filter(|e| !e.around_project) {
        args.extend(["--ro-bind".into(), extra.real.clone().into_os_string(), extra.given.clone().into_os_string()]);
    }
    for extra in opts.writable_extras(fs)? {
        args.extend(["--bind".into(), extra.real.into_os_string(), extra.given.into_os_string()]);
    }
    // After the writable folders, which would cover them: what stays read-only inside one (a `.git`'s config and hooks).
    for path in &opts.read_only_on_top {
        args.extend(["--ro-bind".into(), path.clone().into_os_string(), path.clone().into_os_string()]);
    }
    if !read_only {
        // Protected paths (marv-rs): read-only on top of the writable project.
        for path in &opts.protected {
            args.extend(["--ro-bind".into(), path.clone().into_os_string(), path.clone().into_os_string()]);
        }
        // A read-only project can't get the empty mount point bwrap creates, and nothing in it can create a .git.
        for path in &opts.placeholders {
            args.extend(["--tmpfs".into(), path.clone().into_os_string(), "--remount-ro".into(), path.clone().into_os_string()]);
        }
    }
    // Marv's runtime folder, empty wherever it is (`runtime::runtime_paths`): a socket a command could see is one it
    // could connect to (a read-only mount doesn't stop connect()), and a plug's socket carries that plug's identity
    // and wires. After the project, toolchain and PATH mounts, so none of them shows it again. The relay and mesh
    // binds have their own destinations under /run/marv, which this never covers. Under /run it's already gone unless
    // something is mounted again over the empty /run around it: the project (a drive under /run/media) or a PATH
    // folder kept there. Otherwise a mount would only make bwrap create its mount point in that empty /run.
    let shown_again = |real: &Path| {
        real.starts_with(&opts.root)
            || opts.read_only.iter().chain(&opts.writable).any(|d| real.starts_with(d))
            || run_shown.iter().any(|(_, dest)| real.starts_with(dest))
    };
    for real in opts.hidden_dirs(fs) {
        if !real.starts_with("/run") || shown_again(&real) {
            args.extend(["--tmpfs".into(), real.into_os_string()]);
        }
    }
    // Marv's config folder (marv-rs): its config.json holds the API key and the session-start hooks, which run outside
    // the sandbox. Inside the stand-in home it's gone already (a tmpfs there would only hide ~/.marv/skills, mounted
    // above); elsewhere `/` shows it, and in a home-folder project the project does. Never one that holds the
    // project: that would hide the project.
    let mut config_hidden = None;
    if let Some(real) = opts.config_dir_hidden(fs)
        && (home_shown || !real.starts_with(&real_home))
    {
        args.extend(["--tmpfs".into(), real.clone().into_os_string()]);
        // Personal skills and installed plugins (#313), read-only, so their scripts can run.
        for shown in ["skills", "plugins"] {
            let dir = real.join(shown);
            if !home_shown && fs.entry_kind(&dir) == Some(EntryKind::Dir) {
                args.extend(["--ro-bind".into(), dir.clone().into_os_string(), dir.into_os_string()]);
            }
        }
        config_hidden = Some(real);
    }
    if home_shown {
        args.extend(home_masks(opts, &real_home, config_hidden.as_deref(), fs)?);
    }
    // Last, on top of every other mount, so the empty file hides the real one and no later mount shows it again.
    for mask in opts.credentials(&mounts, fs) {
        args.extend(["--ro-bind".into(), "/dev/null".into(), mask.into_os_string()]);
    }
    if !opts.network {
        args.push("--unshare-net".into());
    }
    let flags: [&std::ffi::OsStr; 4] =
        ["--unshare-pid".as_ref(), "--die-with-parent".as_ref(), "--new-session".as_ref(), "--clearenv".as_ref()];
    args.extend(flags.iter().map(|s| s.to_os_string()));
    // The private /tmp is the temporary folder; `bun install`'s cache is a throwaway one in it (see above).
    for (key, value) in opts.env("/tmp", &Bwrap) {
        args.extend(["--setenv".into(), key.into(), value.into()]);
    }
    args.extend(["--chdir".into(), root.to_os_string()]);
    Ok(args)
}

/// What hides `path` (by what it is, not following a symlink): a folder becomes an empty tmpfs, anything else
/// (a file, a socket, a FIFO) `/dev/null`. A symlink hides what it leads to, if that's inside the home and not the
/// home itself or a parent of it (outside the home, it's what any sandbox shows; a link to the home only leads back
/// to what's masked anyway). Nothing for a path that doesn't exist.
fn mask(path: &Path, real_home: &Path, fs: &dyn FsProbe) -> Option<(Vec<OsString>, PathBuf)> {
    let (path, kind) = match fs.entry_kind(path)? {
        EntryKind::Symlink => {
            let target = fs.realpath(path).ok()?;
            if !target.starts_with(real_home) || contains(&target, real_home) {
                return None;
            }
            let kind = fs.entry_kind(&target)?;
            (target, kind)
        }
        kind => (path.to_path_buf(), kind),
    };
    let args = match kind {
        EntryKind::Dir => vec!["--tmpfs".into(), path.clone().into_os_string()],
        EntryKind::Symlink => return None, // realpath leads to no symlink
        _ => vec!["--ro-bind".into(), "/dev/null".into(), path.clone().into_os_string()],
    };
    Some((args, path))
}

/// The masks over a home folder the project shows (read-only), in this order:
/// 1. every hidden top-level entry (`~/.<anything>`) but the toolchains named whole in [`TOOLCHAINS`] (`.bun`,
///    `.cargo`, `.gitconfig`…): Marv's config, credentials (`.ssh`, `.gnupg`, cloud CLI folders), agent state
///    (`.claude`), and `.config`, `.local`, `.cache` where tools keep their sockets (Herdr's `.config/herdr`). This is
///    what the stand-in home hides in any other project. If the home can't be listed, the command doesn't run;
/// 2. the toolchain folders inside those (`.local/bin`, `.config/git`, `.marv/skills`…) and the desktop's settings
///    ([`HOME_SHOWN`]: `.config`, `.local/share`, `.local/state`), shown again read-only;
/// 3. [`HOME_MASKS`], wherever step 2 (or a future toolchain) would show one again;
/// 4. every Unix socket and FIFO in the visible part of the home, found by a breadth-first scan of at most
///    [`SOCKET_SCAN_LIMIT`] entries, [`SOCKET_SCAN_DEPTH`] levels deep, not following symlinks and skipping
///    `node_modules`, `target` and `.git/objects`: `/dev/null` on top of each. A read-only mount doesn't stop a
///    `connect()` on a socket or a write into a FIFO, and a service listening there may do anything its client asks.
///    The settings shown again are scanned too (the toolchains aren't): a file in them named like a secret
///    ([`secret_name`]) is `/dev/null` as well, and an app's web storage folder ([`secret_dir_name`]) an empty tmpfs.
///
/// The credential masks ([`CREDENTIALS`]) still come after all of these.
fn home_masks(
    opts: &SandboxOptions,
    real_home: &Path,
    config_hidden: Option<&Path>,
    fs: &dyn FsProbe,
) -> Result<Vec<OsString>, SandboxError> {
    let entries = fs.entries(real_home).map_err(|e| {
        SandboxError::Mount(format!(
            "Can't list the home folder {} to hide what's private in it ({e}), so no command runs there in the sandbox. Start Marv in a project folder.",
            real_home.display()
        ))
    })?;
    let mut args: Vec<OsString> = Vec::new();
    let mut masked: Vec<PathBuf> = config_hidden.map(Path::to_path_buf).into_iter().collect();
    // 1. Hidden top-level entries.
    for (name, _) in &entries {
        let text = name.to_string_lossy();
        if !text.starts_with('.') || TOOLCHAINS.contains(&&*text) {
            continue;
        }
        if let Some((more, path)) = mask(&real_home.join(name), real_home, fs)
            && !masked.contains(&path)
        {
            args.extend(more);
            masked.push(path);
        }
    }
    // 2. Toolchains and the desktop's settings (`HOME_SHOWN`) under them, shown again (bwrap makes their mount points
    // in the tmpfs); one inside another shown again (`.config/git` in `.config`) needs no mount of its own.
    let mut shown_again: Vec<PathBuf> = Vec::new();
    for full in HOME_SHOWN.iter().chain(TOOLCHAINS).map(|dir| real_home.join(dir)) {
        if fs.exists(&full)
            && masked.iter().any(|m| full.starts_with(m) && (full != *m || HOME_SHOWN.iter().any(|h| real_home.join(h) == full)))
            && !shown_again.iter().any(|s| full.starts_with(s))
        {
            shown_again.push(full);
        }
    }
    for full in &shown_again {
        args.extend(["--ro-bind".into(), full.clone().into_os_string(), full.clone().into_os_string()]);
    }
    // The deepest rule over a path decides (a folder masked and shown again is shown: that mount comes later): under
    // `.config` (shown again) but in `.config/chromium` (masked) is hidden.
    let visible = |path: &Path, masked: &[PathBuf]| {
        let depth = |rules: &[PathBuf]| rules.iter().filter(|r| path.starts_with(r)).map(|r| r.components().count()).max();
        match (depth(masked), depth(&shown_again)) {
            (None, _) => true,
            (Some(hidden), shown) => shown.is_some_and(|shown| shown >= hidden),
        }
    };
    // 3. The named ones, wherever a toolchain shows them again.
    for path in opts.home_masks(fs) {
        if visible(&path, &masked)
            && let Some((more, path)) = mask(&path, real_home, fs)
        {
            args.extend(more);
            masked.push(path);
        }
    }
    // 4. Sockets and FIFOs in what's still visible, and secret-named files in the settings shown again.
    let mut queue: std::collections::VecDeque<(PathBuf, usize)> = std::collections::VecDeque::new();
    let mut seen = 0usize;
    let mut channels: Vec<PathBuf> = Vec::new();
    let mut stores: Vec<PathBuf> = Vec::new();
    let settings: Vec<PathBuf> = HOME_SHOWN
        .iter()
        .map(|dir| real_home.join(dir))
        .filter(|full| shown_again.contains(full) && fs.entry_kind(full) == Some(EntryKind::Dir))
        .collect();
    // Toolchains are shown as in any project's sandbox, unscanned (mise's installs alone are tens of thousands of files).
    let toolchains: Vec<PathBuf> = TOOLCHAINS.iter().map(|dir| real_home.join(dir)).collect();
    let mut visit =
        |dir: &Path, depth: usize, list: &[(OsString, EntryKind)], queue: &mut std::collections::VecDeque<(PathBuf, usize)>| {
            for (name, kind) in list {
                let path = dir.join(name);
                // The toolchains left whole at the top (`.cargo`, `.rustup`) are shown as in any project's sandbox, unscanned.
                let skipped = SKIPPED_DIRS.iter().any(|s| *s != ".git" && name == *s)
                    || toolchains.contains(&path)
                    || (name == "objects" && dir.file_name().is_some_and(|n| n == ".git"))
                    || (depth == 1 && name.to_string_lossy().starts_with('.'));
                // Inside the desktop's settings shown again, a file named like a secret is hidden too.
                let secret = *kind == EntryKind::File
                    && settings.iter().any(|s| path.starts_with(s))
                    && secret_name(&name.to_string_lossy());
                let in_settings = settings.iter().any(|s| path.starts_with(s));
                match kind {
                    EntryKind::Channel if visible(&path, &masked) => channels.push(path),
                    EntryKind::File if secret && visible(&path, &masked) => channels.push(path),
                    EntryKind::Dir if in_settings && secret_dir_name(&name.to_string_lossy()) && visible(&path, &masked) => {
                        stores.push(path)
                    }
                    EntryKind::Dir if depth < SOCKET_SCAN_DEPTH && !skipped && visible(&path, &masked) => {
                        queue.push_back((path, depth + 1))
                    }
                    _ => {}
                }
            }
        };
    visit(real_home, 1, &entries, &mut queue);
    // The top level's hidden entries aren't scanned, but the settings shown again in them are.
    for dir in &settings {
        queue.push_back((dir.clone(), dir.strip_prefix(real_home).map_or(1, |rel| rel.components().count())));
    }
    while let Some((dir, depth)) = queue.pop_front() {
        if opts.hidden.iter().any(|h| dir.starts_with(h)) {
            continue;
        }
        let Ok(list) = fs.entries(&dir) else { continue };
        seen += list.len();
        visit(&dir, depth, &list, &mut queue);
        if seen >= SOCKET_SCAN_LIMIT {
            break;
        }
    }
    for path in stores {
        args.extend(["--tmpfs".into(), path.into_os_string()]);
    }
    for path in channels {
        args.extend(["--ro-bind".into(), "/dev/null".into(), path.into_os_string()]);
    }
    Ok(args)
}

/// Whether bwrap is installed and allowed to create namespaces here (checked once per process).
pub fn sandbox_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "--unshare-net", "--unshare-pid", "--", "true"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// The bubblewrap backend: Linux namespaces, the mounts of [`sandbox_args`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Bwrap;

impl SandboxBackend for Bwrap {
    fn name(&self) -> &'static str {
        "bubblewrap"
    }

    fn available(&self) -> bool {
        sandbox_available()
    }

    /// `bwrap <args> -- inner…`, spawned with `PATH` only: bwrap clears the command's environment and sets the plan's
    /// (`--clearenv`, `--setenv`).
    fn command(&self, plan: &Plan, inner: &[OsString], fs: &dyn FsProbe) -> Result<SandboxCommand, SandboxError> {
        let mut argv: Vec<OsString> = vec!["bwrap".into()];
        argv.extend(sandbox_args(plan, fs)?);
        argv.push("--".into());
        argv.extend(inner.iter().cloned());
        Ok(SandboxCommand {
            argv,
            env: vec![("PATH".into(), plan.path.clone().into())],
            // A read-only project gets no placeholder mounts (`sandbox_args`), but removing an empty folder that isn't
            // there is harmless, and one that is was bwrap's.
            leftovers: plan.placeholders.clone(),
            stdin: None,
        })
    }

    /// #328: `--args 0` before the `--`, and the `--setenv` pairs written to bwrap's stdin, which it reads before it
    /// starts the command (it inherits the emptied pipe as its stdin, like the null one it has otherwise). `--setenv`
    /// in the argv would show the person's secrets to every local user (`/proc/<pid>/cmdline`), and bwrap's own
    /// environment is cleared for the command (`--clearenv`). All the arguments are absolute paths or flags, so the
    /// first `--` is the separator.
    fn add_private_env(&self, command: &mut SandboxCommand, env: &crate::backend::PrivateEnv) {
        let at = command.argv.iter().position(|a| a == "--").unwrap_or(command.argv.len());
        command.argv.splice(at..at, ["--args".into(), "0".into()]);
        let mut input = command.stdin.take().map(|i| i.0).unwrap_or_default();
        for (key, value) in &env.0 {
            for part in ["--setenv", key, value] {
                input.extend_from_slice(part.as_bytes());
                input.push(0);
            }
        }
        command.stdin = Some(crate::backend::PrivateInput(input));
    }

    /// A bind's destination: bwrap mounts it there.
    fn guest_path(&self, bind: &Bind) -> PathBuf {
        bind.dest.clone()
    }

    fn hides(&self, dir: &Path, home: &Path) -> bool {
        crate::hidden_in_sandbox(dir, home)
    }

    /// SIGKILL to bwrap, and to its PID namespace's first process first: everything the command started goes with
    /// that one (`--unshare-pid`), at any moment after the spawn ([`end_sandbox`]).
    fn kill(&self, pid: u32) {
        end_sandbox(pid, nix::sys::signal::Signal::SIGKILL);
    }

    /// The same, with SIGTERM for bwrap itself. The command never got a gentler signal than SIGKILL here: bwrap's end
    /// reached its PID namespace as `--die-with-parent`'s SIGKILL.
    fn terminate(&self, pid: u32) {
        end_sandbox(pid, nix::sys::signal::Signal::SIGTERM);
    }

    /// bwrap leaves a placeholder's empty mount point; `remove_dir` only removes it while it's empty.
    fn after(&self, command: &SandboxCommand) {
        for path in &command.leftovers {
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// Ends bwrap (`pid`, an unreaped child of Marv's) with `signal`, and its sandbox with it, whenever it comes (#182).
///
/// The sandbox lives as long as its PID namespace's first process, bwrap's child: when that one dies, the kernel
/// SIGKILLs everything else in the namespace (`--unshare-pid`). It ties itself to bwrap (`--die-with-parent`, i.e.
/// `PR_SET_PDEATHSIG`) only late in its set-up (bwrap 0.12: in its init, after the mounts, `setsid` and the fork of the
/// command), so a signal that ended bwrap in the first few ms orphaned it, and the command ran to its end. A group kill
/// doesn't close that window (the child has left bwrap's group with `--new-session` by then), nor does waiting for
/// `--info-fd` (bwrap writes it before the child even starts setting up). So the child is killed itself:
/// 1. bwrap is stopped (SIGSTOP) and its stop seen without reaping it (`waitid(WSTOPPED | WNOWAIT)`): stopped, it can't
///    start another child or reap one, so the pids of its children stay theirs;
/// 2. each child of bwrap's gets SIGKILL, which even a namespace's first process gets when it's sent from outside;
/// 3. bwrap gets `signal`, and SIGCONT so that a SIGTERM isn't left pending on a stopped process.
///
/// Where bwrap's stop can't be seen (it has exited already, or isn't Marv's child), only `signal` is sent.
fn end_sandbox(pid: u32, signal: nix::sys::signal::Signal) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Ok(raw) = i32::try_from(pid)
        && raw > 1
        && stop_child(nix::unistd::Pid::from_raw(raw))
    {
        for child in children(raw) {
            crate::backend::send(child, nix::sys::signal::Signal::SIGKILL);
        }
        // Still stopped, so not reapable: the signal reaches bwrap and nothing else.
        crate::backend::send(pid, signal);
        // SIGKILL ends a stopped process as it is. A SIGTERM is fatal at once too where bwrap doesn't handle it (0.12
        // doesn't), and then a watcher may have reaped bwrap already: SIGCONT only while it's still our stopped child.
        // That one can't end until continued (a fatal signal would have ended its stop), so the pid is still bwrap's.
        if signal != nix::sys::signal::Signal::SIGKILL
            && matches!(child_state(nix::unistd::Pid::from_raw(raw)), Ok(nix::sys::wait::WaitStatus::Stopped(..)))
        {
            crate::backend::send(pid, nix::sys::signal::Signal::SIGCONT);
        }
        return;
    }
    crate::backend::send(pid, signal);
}

/// What `pid`, a child of ours, is doing now (running, stopped, exited), seen without reaping it or waiting.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn child_state(pid: nix::unistd::Pid) -> nix::Result<nix::sys::wait::WaitStatus> {
    use nix::sys::wait::{Id, WaitPidFlag, waitid};
    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WSTOPPED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG;
    loop {
        match waitid(Id::Pid(pid), flags) {
            Err(nix::errno::Errno::EINTR) => continue,
            other => return other,
        }
    }
}

/// Stops `pid`, a running child of this process, and waits (up to a second) until it has stopped: true once it has,
/// false if it isn't a running child of ours (exited, reaped, someone else's) or didn't stop in time (then it's
/// continued again).
///
/// The wait is a short poll on the caller's thread, often an async worker (bash's kill, a drop, a process's stop):
/// the stop is seen within microseconds, and only a bwrap stuck in uninterruptible sleep holds the thread longer, a
/// second at most.
///
/// Between the first check and the SIGSTOP, bwrap could exit and be reaped by a task waiting on it (a process's
/// watcher), and only then could its pid be another process's: Linux hands pids out in turn, so that would take the
/// whole pid range wrapping round within microseconds. Every signal to a child that another task may reap has that
/// window (it's the one [`crate::backend::send`] always had). A pidfd would close it, but nix doesn't offer one (it would
/// take a new dependency or `unsafe`), and the kernels without `pidfd_open` (before 5.3) would still need this path.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn stop_child(pid: nix::unistd::Pid) -> bool {
    use nix::sys::signal::{Signal, kill};
    use nix::sys::wait::WaitStatus;
    let state = || child_state(pid);
    // Only a child of ours that hasn't exited: a pid that isn't ours could be anyone's.
    match state() {
        Ok(WaitStatus::StillAlive | WaitStatus::Stopped(..)) => {}
        _ => return false,
    }
    if kill(pid, Signal::SIGSTOP).is_err() {
        return false;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        match state() {
            Ok(WaitStatus::Stopped(..)) => return true,
            Ok(WaitStatus::StillAlive) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            _ => {
                let _ = kill(pid, Signal::SIGCONT);
                return false;
            }
        }
    }
}

/// The children of `pid`: `/proc/<pid>/task/*/children`, or where the kernel doesn't offer that file, every process
/// whose parent `/proc/*/stat` names it.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn children(pid: i32) -> Vec<u32> {
    let mut found = Vec::new();
    let mut listed = false;
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        for task in tasks.flatten() {
            if let Ok(text) = std::fs::read_to_string(task.path().join("children")) {
                listed = true;
                found.extend(text.split_whitespace().filter_map(|p| p.parse::<u32>().ok()));
            }
        }
    }
    if !listed && let Ok(procs) = std::fs::read_dir("/proc") {
        for entry in procs.flatten() {
            let Some(child) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
            if parent_in_stat(&stat) == Some(pid) {
                found.push(child);
            }
        }
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// The parent pid in a `/proc/<pid>/stat` line: the field after the state, after the command name's closing `)` (a
/// name may hold spaces and parentheses itself).
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn parent_in_stat(stat: &str) -> Option<i32> {
    stat.get(stat.rfind(')')? + 1..)?.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fs::Fake;

    #[test]
    fn the_parent_is_read_after_the_command_name() {
        assert_eq!(parent_in_stat("4242 (bwrap) S 17 4242 17 0 -1"), Some(17));
        assert_eq!(parent_in_stat("4243 (a) b (c) R 4242 1 1"), Some(4242));
        assert_eq!(parent_in_stat("4244 (cut"), None);
    }

    /// bwrap stopped, its children found and SIGKILLed, and bwrap continued: with `sh` standing in for bwrap and a
    /// child that ignores SIGTERM, the child goes and `sh` (ignoring it too) ends once it has, not left stopped.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn ending_a_sandbox_kills_the_programs_children_first() {
        use std::os::unix::process::ExitStatusExt;
        let mut parent = std::process::Command::new("sh")
            .args(["-c", "trap '' TERM HUP; sleep 600 & echo $!; wait"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(parent.stdout.take().unwrap()), &mut line).unwrap();
        let child: u32 = line.trim().parse().unwrap();
        assert!(children(parent.id() as i32).contains(&child));
        end_sandbox(parent.id(), nix::sys::signal::Signal::SIGTERM);
        // A regression must fail fast and leave nothing behind, not hang on `sh` (it ignores SIGTERM) or its sleep.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = parent.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > deadline {
                crate::backend::send(child, nix::sys::signal::Signal::SIGKILL);
                let _ = parent.kill();
                let _ = parent.wait();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let status = status.expect("the stand-in for bwrap didn't end: its child wasn't killed, or it was left stopped");
        assert!(status.code().is_some() || status.signal().is_some(), "{status:?}");
        let gone = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            std::fs::read_to_string(format!("/proc/{child}/stat"))
                .map_or(true, |s| parent_in_stat(&s) != Some(parent.id() as i32))
        });
        assert!(gone, "the child outlived the end of its sandbox");
    }

    fn base() -> SandboxOptions {
        SandboxOptions { root: "/home/me/proj".into(), home: "/home/me".into(), path: "/usr/bin".into(), ..Default::default() }
    }
    fn default_fs() -> Fake {
        Fake::new(|p| p.ends_with(".bun"))
    }
    fn joined(opts: &SandboxOptions, fs: &dyn FsProbe) -> String {
        strings(opts, fs).join(" ")
    }
    fn strings(opts: &SandboxOptions, fs: &dyn FsProbe) -> Vec<String> {
        sandbox_args(opts, fs).unwrap().into_iter().map(|s| s.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn tmp_is_the_sessions_scratch_folder_when_it_has_one_else_an_empty_tmpfs() {
        let fs = default_fs();
        let plain = joined(&base(), &fs);
        assert!(plain.contains("--tmpfs /tmp "), "{plain}");
        let opts = SandboxOptions { scratch: Some("/home/me/.marv/sessions/p/s.swap/tmp".into()), ..base() };
        let args = joined(&opts, &fs);
        assert!(args.contains("--bind /home/me/.marv/sessions/p/s.swap/tmp /tmp "), "{args}");
        assert!(!args.contains("--tmpfs /tmp "), "{args}");
        // Before the hidden folders, so the real path is still there to bind; the TMPDIR is /tmp either way.
        assert!(args.find("--bind /home/me/.marv/sessions").unwrap() < args.find("--tmpfs /home/me ").unwrap(), "{args}");
        assert!(args.contains("--setenv TMPDIR /tmp"), "{args}");
        // bun's cache is not kept with it.
        assert!(args.contains("--tmpfs /tmp/bun-cache "), "{args}");
        assert!(args.find("--bind /home/me/.marv/sessions").unwrap() < args.find("--tmpfs /tmp/bun-cache").unwrap(), "{args}");
        assert!(!plain.contains("--tmpfs /tmp/bun-cache"), "{plain}");
    }

    #[test]
    fn marvs_runtime_folder_is_an_empty_tmpfs_after_the_project_and_toolchains() {
        // Under the project (which is mounted writable) and under a folder outside the hidden ones: hidden all the same.
        let fs = Fake::new(|p| p.ends_with(".bun") || p.contains("marv"));
        let opts = SandboxOptions {
            hidden: vec!["/home/me/proj/xdg/marv".into(), "/var/tmp/xdg/marv".into(), "/run/user/1000/marv".into()],
            ..base()
        };
        let args = joined(&opts, &fs);
        let project = args.find("--bind /home/me/proj /home/me/proj").unwrap();
        let toolchain = args.find("--ro-bind /home/me/.bun").unwrap();
        let hidden = args.find("--tmpfs /home/me/proj/xdg/marv").expect("hidden in the project");
        assert!(hidden > project && hidden > toolchain, "{args}");
        assert!(args.contains("--tmpfs /var/tmp/xdg/marv"), "{args}");
        assert!(!args.contains("--tmpfs /run/user/1000/marv"), "already hidden by the empty /run: {args}");
        // Under /run only where the project (a drive under /run/media) or a kept PATH folder shows it again.
        let media = SandboxOptions {
            root: "/run/media/me/usb/proj".into(),
            hidden: vec!["/run/media/me/usb/proj/xdg/marv".into(), "/run/user/1000/marv".into()],
            ..base()
        };
        let args = joined(&media, &fs);
        assert!(args.contains("--tmpfs /run/media/me/usb/proj/xdg/marv"), "{args}");
        assert!(!args.contains("--tmpfs /run/user/1000/marv"), "{args}");
        // A folder that doesn't exist yet gets nothing (bwrap can't create a mount point on the read-only root).
        let none = joined(&SandboxOptions { hidden: vec!["/run/user/1000/marv".into()], ..base() }, &default_fs());
        assert!(!none.contains("/run/user/1000/marv"), "{none}");
    }

    #[test]
    fn read_only_system_hidden_home_writable_project_no_network_clean_env() {
        let args = joined(&base(), &default_fs());
        assert!(args.contains("--ro-bind / /"));
        assert!(args.contains("--tmpfs /home/me")); // home hidden…
        assert!(args.contains("--ro-bind /home/me/.bun /home/me/.bun")); // …except toolchains, read-only
        assert!(!args.contains(".cargo")); // only the ones that exist
        assert!(args.contains("--bind /home/me/proj /home/me/proj"));
        assert!(args.contains("--unshare-net"));
        assert!(args.contains("--clearenv"));
        assert!(args.contains("--chdir /home/me/proj"));
    }

    /// #328: the person's secrets go to bwrap's stdin (`--args 0`), never into its argv, where any local user reads
    /// them; `Debug` shows neither.
    #[test]
    fn private_env_goes_through_stdin_never_the_argv() {
        let mut command = Bwrap.command(&base(), &["bash".into(), "-c".into(), "x -- y".into()], &default_fs()).unwrap();
        let env = crate::backend::PrivateEnv(vec![("MARV_SECRET_FLY_TOKEN".into(), "fly-guard-0123456789".into())]);
        Bwrap.add_private_env(&mut command, &env);
        let argv: Vec<String> = command.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(!argv.iter().any(|a| a.contains("fly-guard")), "{argv:?}");
        let sep = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(&argv[sep - 2..sep], ["--args", "0"]);
        assert_eq!(&argv[sep + 1..], ["bash", "-c", "x -- y"]);
        let stdin = command.stdin.as_ref().unwrap();
        assert_eq!(stdin.0, b"--setenv\0MARV_SECRET_FLY_TOKEN\0fly-guard-0123456789\0");
        let shown = format!("{command:?} {env:?}");
        assert!(!shown.contains("fly-guard") && shown.contains("MARV_SECRET_FLY_TOKEN"), "{shown}");
    }

    #[test]
    fn run_is_empty_with_path_folders_and_dns_shown_again() {
        let mut fs = Fake::new(|p| p.starts_with("/run/") || p.ends_with(".bun"));
        fs.links.insert("/etc/resolv.conf".into(), "/run/systemd/resolve/stub-resolv.conf".into());
        fs.kinds.insert("/run/systemd/resolve/stub-resolv.conf".into(), FileKind::File);
        let path = "/run/current-system/sw/bin:/usr/bin:/run/user/1000/fnm_multishells/42/bin:/run/user/1000";
        let offline = joined(&SandboxOptions { path: path.into(), ..base() }, &fs);
        assert!(offline.contains("--tmpfs /run"));
        assert!(offline.contains("--ro-bind /run/current-system/sw/bin /run/current-system/sw/bin"));
        assert!(offline.contains("--ro-bind /run/user/1000/fnm_multishells/42/bin /run/user/1000/fnm_multishells/42/bin"));
        assert!(!offline.contains("--ro-bind /run/user/1000 ")); // a user's whole folder: the sockets again
        assert!(!offline.contains("resolv")); // no network, no DNS
        let online = joined(&SandboxOptions { path: path.into(), network: true, ..base() }, &fs);
        assert!(online.contains("--ro-bind /run/systemd/resolve/stub-resolv.conf /run/systemd/resolve/stub-resolv.conf"));
        // The empty /run comes first: mounted after them, it would hide what it's meant to let through.
        assert!(online.find("--tmpfs /run").unwrap() < online.find("--ro-bind /run/systemd").unwrap());
    }

    /// A PATH folder (or the DNS config) is judged by where it really leads, and that is what's bound: a link to a
    /// user's socket folder, through a chain or not, or into the hidden home, shows nothing; a link to an ordinary
    /// folder under `/run` or to the Nix store is bound by its real path at the PATH folder's own path.
    #[test]
    fn run_folders_are_judged_and_bound_by_where_they_lead() {
        let mut fs =
            Fake::new(|p| p.starts_with("/run/") || p.starts_with("/nix/") || p.starts_with("/home/me") || p == "/tmp/x");
        for (link, target) in [
            ("/run/x", "/run/user/1000"),
            ("/run/chain", "/run/hop"),
            ("/run/hop", "/run/user"),
            ("/run/up", "/"),
            ("/run/home", "/home/me/.gnupg"),
            ("/run/whole-home", "/home"),
            ("/run/tmp", "/tmp/x"),
            ("/run/marv-link", "/run/user/1000/marv/p"),
            ("/run/sock", "/run/docker.sock"),
            ("/run/bin", "/run/tools/bin"),
            ("/run/current-system/sw/bin", "/nix/store/abc-system-path/bin"),
            ("/run/mise", "/home/me/.local/share/mise/installs/node/bin"),
        ] {
            fs.links.insert(link.into(), target.into());
        }
        fs.kinds.insert("/run/docker.sock".into(), FileKind::File);
        let refused =
            ["/run/x", "/run/chain", "/run/up", "/run/home", "/run/whole-home", "/run/tmp", "/run/marv-link", "/run/sock"];
        let shown = ["/run/bin", "/run/current-system/sw/bin", "/run/mise"];
        let path = refused.iter().chain(&shown).copied().collect::<Vec<_>>().join(":");
        let opts = SandboxOptions { path, hidden: vec!["/run/user/1000/marv".into()], ..base() };
        let args = joined(&opts, &fs);
        for dir in refused {
            assert!(!args.contains(&format!(" {dir} ")), "{dir}: {args}");
        }
        for target in ["/run/user", "/home/me/.gnupg", "/tmp/x", "/run/docker.sock"] {
            assert!(!args.contains(&format!("--ro-bind {target} ")), "{target}: {args}");
        }
        assert!(args.contains("--ro-bind /run/tools/bin /run/bin"), "{args}");
        assert!(args.contains("--ro-bind /nix/store/abc-system-path/bin /run/current-system/sw/bin"), "{args}");
        assert!(args.contains("--ro-bind /home/me/.local/share/mise/installs/node/bin /run/mise"), "a toolchain: {args}");
        // The DNS config: by where it leads, and only a file under /run.
        for (target, file, ok) in
            [("/run/user/1000", false, false), ("/run/resolv/x.conf", true, true), ("/home/me/r.conf", true, false)]
        {
            let mut fs = Fake::new(|p| p.starts_with("/run/") || p.starts_with("/home/me"));
            fs.links.insert("/etc/resolv.conf".into(), target.into());
            if file {
                fs.kinds.insert(target.into(), FileKind::File);
            }
            let args = joined(&SandboxOptions { network: true, ..base() }, &fs);
            assert_eq!(args.contains(&format!("--ro-bind {target} {target}")), ok, "{target}: {args}");
        }
    }

    #[test]
    fn project_read_only_and_placeholders() {
        let ro = joined(
            &SandboxOptions { project_read_only: true, placeholders: vec!["/home/me/proj/.git".into()], ..base() },
            &default_fs(),
        );
        assert!(ro.contains("--ro-bind /home/me/proj /home/me/proj"));
        assert!(!ro.contains("--bind /home/me/proj /home/me/proj"));
        assert!(!ro.contains("--tmpfs /home/me/proj/.git")); // bwrap can't create them in a read-only project
        let rw = joined(&SandboxOptions { placeholders: vec!["/home/me/proj/.git".into()], ..base() }, &default_fs());
        assert!(rw.contains("--tmpfs /home/me/proj/.git --remount-ro /home/me/proj/.git"));
    }

    #[test]
    fn personal_skills_and_mise_are_mounted_the_rest_of_marv_is_not() {
        let args = joined(&base(), &Fake::new(|p| p.ends_with(".marv/skills") || p.ends_with(".local/share/mise")));
        assert!(args.contains("--ro-bind /home/me/.marv/skills /home/me/.marv/skills"));
        assert!(args.contains("--ro-bind /home/me/.local/share/mise /home/me/.local/share/mise"));
        assert!(!args.contains("/home/me/.marv /home/me/.marv"));
    }

    #[test]
    fn network_per_command_and_a_throwaway_bun_cache() {
        for network in [false, true] {
            let args = strings(&SandboxOptions { network, ..base() }, &default_fs());
            assert_eq!(args.contains(&"--unshare-net".to_string()), !network);
            assert!(args.join(" ").contains("--setenv BUN_INSTALL_CACHE_DIR /tmp/bun-cache"));
        }
    }

    #[test]
    fn credential_files_are_masked_last() {
        let secrets = ["/home/me/.cargo/credentials", "/home/me/.cargo/credentials.toml", "/home/me/.config/git/credentials"];
        let mut fs = Fake::new(move |p| p.ends_with(".cargo") || p.ends_with(".config/git") || secrets.contains(&p));
        for s in secrets {
            fs.kinds.insert(s.into(), FileKind::File);
        }
        let args = strings(&base(), &fs);
        let joined = args.join(" ");
        let project = args.iter().position(|a| a == "/home/me/proj").unwrap();
        for secret in secrets {
            assert!(joined.contains(&format!("--ro-bind /dev/null {secret}")));
            assert!(args.iter().rposition(|a| a == secret).unwrap() > project);
        }
        // Ones that don't exist aren't mounted (bwrap would have to create them).
        assert!(!self::joined(&base(), &Fake::new(|p| p.ends_with(".cargo"))).contains("/dev/null"));
    }

    #[test]
    fn symlinked_credentials_mask_the_target_where_a_toolchain_shows_it() {
        let exists = |p: &str| p.ends_with(".cargo") || p.ends_with(".config/git");
        // Pointing inside a mounted toolchain folder: the target is masked.
        let mut fs = Fake::new(exists);
        fs.kinds.insert("/home/me/.cargo/credentials".into(), FileKind::Symlink);
        fs.kinds.insert("/home/me/.cargo/credentials.toml".into(), FileKind::File);
        fs.links.insert("/home/me/.cargo/credentials".into(), "/home/me/.cargo/credentials.toml".into());
        let args = joined(&base(), &fs);
        assert!(args.contains("--ro-bind /dev/null /home/me/.cargo/credentials.toml"));
        assert!(!args.contains("/dev/null /home/me/.cargo/credentials "));
        // Into a toolchain folder that is itself a symlink: masked where the sandbox mounts it.
        let mut fs = Fake::new(exists);
        fs.kinds.insert("/home/me/.config/git/credentials".into(), FileKind::Symlink);
        fs.kinds.insert("/home/me/dotfiles/git/secret".into(), FileKind::File);
        fs.links.insert("/home/me/.config/git".into(), "/home/me/dotfiles/git".into());
        fs.links.insert("/home/me/.config/git/credentials".into(), "/home/me/dotfiles/git/secret".into());
        assert!(joined(&base(), &fs).contains("--ro-bind /dev/null /home/me/.config/git/secret"));
        // Pointing outside the mounted folders: skipped.
        let mut fs = Fake::new(exists);
        fs.kinds.insert("/home/me/.cargo/credentials.toml".into(), FileKind::Symlink);
        fs.kinds.insert("/home/me/dotfiles/cargo/credentials.toml".into(), FileKind::File);
        fs.links.insert("/home/me/.cargo/credentials.toml".into(), "/home/me/dotfiles/cargo/credentials.toml".into());
        assert!(!joined(&base(), &fs).contains("/dev/null"));
        // Dangling: skipped.
        let mut fs = Fake::new(exists);
        fs.kinds.insert("/home/me/.cargo/credentials".into(), FileKind::Symlink);
        fs.dangling = true;
        assert!(!joined(&base(), &fs).contains("/dev/null"));
    }

    #[test]
    fn extra_read_only_folders() {
        let fs = default_fs();
        // Mounted after the root, read-only.
        let args = joined(&SandboxOptions { read_only: vec!["/srv/repo/.git".into()], ..base() }, &fs);
        assert!(args.find("--bind /home/me/proj").unwrap() < args.find("--ro-bind /srv/repo/.git /srv/repo/.git").unwrap());
        // Around the project: before it, so the project stays writable.
        let args = joined(&SandboxOptions { root: "/srv/tree/pkg".into(), read_only: vec!["/srv/tree".into()], ..base() }, &fs);
        assert!(args.find("--ro-bind /srv/tree /srv/tree").unwrap() < args.find("--bind /srv/tree/pkg").unwrap());
        // The home folder, a parent of it, /, or the project itself: refused.
        for bad in ["/home/me", "/home", "/", "/home/me/proj"] {
            assert!(sandbox_args(&SandboxOptions { read_only: vec![bad.into()], ..base() }, &fs).is_err(), "{bad}");
        }
        assert!(sandbox_args(&SandboxOptions { read_only: vec!["relative".into()], ..base() }, &fs).is_err());
    }

    #[test]
    fn binds_go_after_the_empty_run_read_only_unless_writable() {
        let opts = SandboxOptions {
            binds: vec![
                Bind { source: "/opt/marv".into(), dest: "/run/marv-bin".into(), writable: false },
                Bind { source: "/run/user/1000/marv/1-ab/p1".into(), dest: "/run/marv".into(), writable: true },
            ],
            ..base()
        };
        let args = joined(&opts, &default_fs());
        let run = args.find("--tmpfs /run").unwrap();
        assert!(run < args.find("--ro-bind /opt/marv /run/marv-bin").unwrap());
        assert!(run < args.find("--bind /run/user/1000/marv/1-ab/p1 /run/marv").unwrap());
        assert!(!args.contains("--ro-bind /run/user/1000/marv/1-ab/p1"));
    }

    #[test]
    fn protected_paths_are_read_only_on_top_of_the_project_and_the_mesh_plug_is_in_run() {
        let opts = SandboxOptions {
            protected: vec!["/home/me/proj/.envrc".into()],
            mesh_socket: Some("/run/user/1000/marv/mesh-1.sock".into()),
            ..base()
        };
        let args = joined(&opts, &default_fs());
        assert!(args.find("--bind /home/me/proj").unwrap() < args.find("--ro-bind /home/me/proj/.envrc").unwrap());
        assert!(
            args.find("--tmpfs /run").unwrap()
                < args.find(&format!("--bind /run/user/1000/marv/mesh-1.sock {MESH_SOCKET}")).unwrap()
        );
    }

    use EntryKind::{Channel, Dir, File as F, Symlink as L};

    /// A home folder with Marv's config, credentials, agent state, sockets in hidden and visible folders, toolchains.
    fn a_home() -> Fake {
        let mut fs = Fake::listed(&[
            (
                "/home/me",
                &[
                    (".bashrc", F),
                    (".cargo", Dir),
                    (".claude", Dir),
                    (".config", Dir),
                    (".gitconfig", F),
                    (".local", Dir),
                    (".marv", Dir),
                    (".ssh", Dir),
                    (".agent.sock", Channel),
                    (".dots", L),
                    ("Projects", Dir),
                    ("notes.txt", F),
                ],
            ),
            ("/home/me/.config", &[("herdr", Dir), ("git", Dir)]),
            ("/home/me/.config/herdr", &[("herdr.sock", Channel)]),
            ("/home/me/.local", &[("share", Dir), ("bin", Dir)]),
            ("/home/me/.local/share", &[("mise", Dir), ("keyrings", Dir)]),
            ("/home/me/.marv", &[("config.json", F), ("skills", Dir)]),
            ("/home/me/Projects", &[("run.sock", Channel), ("app", Dir), ("dotfiles", Dir)]),
            ("/home/me/Projects/app", &[("node_modules", Dir), ("pipe", Channel)]),
            ("/home/me/Projects/app/node_modules", &[("x.sock", Channel)]),
            ("/home/me/Projects/dotfiles", &[("secret", Dir)]),
        ]);
        fs.links.insert("/home/me/.dots".into(), "/home/me/Projects/dotfiles/secret".into());
        fs
    }
    fn at_home() -> SandboxOptions {
        SandboxOptions {
            root: "/home/me".into(),
            home: "/home/me".into(),
            path: "/usr/bin".into(),
            config_dir: Some("/home/me/.marv".into()),
            ..Default::default()
        }
    }
    /// Where `needle` last appears in the joined args.
    fn last(args: &str, needle: &str) -> usize {
        args.rfind(needle).unwrap_or_else(|| panic!("{needle} missing from {args}"))
    }

    #[test]
    fn a_home_folder_project_is_read_only_and_its_private_parts_are_masked_after_it() {
        let fs = a_home();
        let opts =
            SandboxOptions { protected: vec!["/home/me/.envrc".into()], placeholders: vec!["/home/me/.git".into()], ..at_home() };
        let args = joined(&opts, &fs);
        let project = last(&args, "--ro-bind /home/me /home/me");
        assert_eq!(args.matches("--tmpfs /home/me/.marv ").count(), 1, "the config folder once: {args}");
        assert!(!args.contains("--bind /home/me /home/me"), "never writable: {args}");
        // Every hidden top-level entry, after the read-only home.
        for mask in [
            "--tmpfs /home/me/.marv",
            "--tmpfs /home/me/.ssh",
            "--tmpfs /home/me/.claude",
            "--tmpfs /home/me/.config",
            "--tmpfs /home/me/.local",
            "--ro-bind /dev/null /home/me/.bashrc",
            "--ro-bind /dev/null /home/me/.agent.sock",
            // A hidden symlink hides what it leads to.
            "--tmpfs /home/me/Projects/dotfiles/secret",
            // Sockets and FIFOs in the visible part.
            "--ro-bind /dev/null /home/me/Projects/run.sock",
            "--ro-bind /dev/null /home/me/Projects/app/pipe",
        ] {
            assert!(last(&args, mask) > project, "{mask} must come after the home: {args}");
        }
        // Toolchains: left whole, or shown again after their hidden parent; the desktop's settings too, with the
        // toolchains inside them (`.local/share/mise`, `.config/git`) shown by those.
        assert!(!args.contains("--tmpfs /home/me/.cargo") && !args.contains("/dev/null /home/me/.gitconfig"), "{args}");
        for (parent, toolchain) in
            [(".local", ".local/share"), (".local", ".local/bin"), (".config", ".config"), (".marv", ".marv/skills")]
        {
            let shown = last(&args, &format!("--ro-bind /home/me/{toolchain} /home/me/{toolchain}"));
            assert!(shown > last(&args, &format!("--tmpfs /home/me/{parent} ")), "{toolchain}: {args}");
        }
        // Not node_modules (skipped), and nothing protected on top of a read-only project.
        assert!(!args.contains("x.sock") && !args.contains(".envrc") && !args.contains(".git "), "{args}");
    }

    #[test]
    fn a_home_folder_project_shows_the_desktops_settings_without_their_secrets() {
        let mut fs = a_home();
        fs.dirs.insert(
            "/home/me/.config".into(),
            vec![
                ("herdr".into(), Dir),
                ("git".into(), Dir),
                ("hypr".into(), Dir),
                ("chromium".into(), Dir),
                ("gh".into(), Dir),
                ("Code".into(), Dir),
            ],
        );
        fs.dirs.insert("/home/me/.config/hypr".into(), vec![("looknfeel.lua".into(), F), ("ipc.sock".into(), Channel)]);
        fs.dirs.insert("/home/me/.config/chromium".into(), vec![("Default".into(), Dir), ("SingletonSocket".into(), Channel)]);
        fs.dirs.insert("/home/me/.config/Code".into(), vec![("Local Storage".into(), Dir), ("settings.json".into(), F)]);
        fs.dirs.insert("/home/me/.local/share".into(), vec![("mise".into(), Dir), ("keyrings".into(), Dir), ("app".into(), Dir)]);
        fs.dirs.insert(
            "/home/me/.local/share/app".into(),
            vec![("settings.json".into(), F), ("auth.json".into(), F), ("api_token".into(), F), ("id.pem".into(), F)],
        );
        fs.dirs.insert("/home/me/.local/share/mise".into(), vec![("tool.sock".into(), Channel)]);
        let args = joined(&at_home(), &fs);
        let shown = last(&args, "--ro-bind /home/me/.config /home/me/.config");
        assert!(shown > last(&args, "--tmpfs /home/me/.config "), "{args}");
        assert!(last(&args, "--ro-bind /home/me/.local/share /home/me/.local/share") > last(&args, "--tmpfs /home/me/.local "));
        // What's private in them is hidden again, after they're shown.
        for mask in [
            "--tmpfs /home/me/.config/chromium",
            "--tmpfs /home/me/.config/gh",
            "--tmpfs /home/me/.config/herdr",
            "--tmpfs /home/me/.local/share/keyrings",
            "--ro-bind /dev/null /home/me/.config/hypr/ipc.sock",
            "--ro-bind /dev/null /home/me/.local/share/app/auth.json",
            "--ro-bind /dev/null /home/me/.local/share/app/api_token",
            "--ro-bind /dev/null /home/me/.local/share/app/id.pem",
            "--tmpfs /home/me/.config/Code/Local Storage",
        ] {
            assert!(last(&args, mask) > shown, "{mask} must come after the settings: {args}");
        }
        // Ordinary settings stay readable; inside a masked folder nothing more is mounted; toolchains aren't scanned.
        assert!(!args.contains("looknfeel.lua") && !args.contains("settings.json"), "{args}");
        assert!(!args.contains("SingletonSocket") && !args.contains("tool.sock"), "{args}");
        // Never in any other project: the stand-in home shows only the toolchains.
        let args = joined(&SandboxOptions { root: "/home/me/Projects/app".into(), ..at_home() }, &fs);
        assert!(!args.contains("--ro-bind /home/me/.config /home/me/.config"), "{args}");
    }

    #[test]
    fn a_parent_of_the_home_is_read_only_too_and_the_root_keeps_the_stand_in() {
        let fs = a_home();
        let args = joined(&SandboxOptions { root: "/home".into(), ..at_home() }, &fs);
        let project = last(&args, "--ro-bind /home /home");
        assert!(!args.contains("--bind /home /home"));
        assert!(last(&args, "--tmpfs /home/me/.config") > project, "{args}");
        assert!(last(&args, "--ro-bind /dev/null /home/me/Projects/run.sock") > project, "{args}");
        // At / the first mount shows the project read-only already; binding / again would cover /tmp, /run and
        // the stand-in home.
        let args = strings(&SandboxOptions { root: "/".into(), ..at_home() }, &fs);
        assert_eq!(args.windows(3).filter(|w| w[1] == "/" && w[2] == "/").count(), 1, "{args:?}");
        assert!(!args.iter().any(|a| a == "--bind"), "{args:?}");
        assert!(args.join(" ").contains("--tmpfs /home/me"));
    }

    #[test]
    fn a_home_that_cant_be_listed_runs_nothing() {
        let mut fs = a_home();
        fs.unlistable = true;
        assert!(sandbox_args(&at_home(), &fs).is_err());
        // Elsewhere the home isn't listed at all.
        assert!(sandbox_args(&SandboxOptions { root: "/home/me/Projects/app".into(), ..at_home() }, &fs).is_ok());
    }

    #[test]
    fn a_subfolder_project_is_unchanged() {
        let fs = a_home();
        let args = joined(&SandboxOptions { root: "/home/me/Projects/app".into(), ..at_home() }, &fs);
        assert!(args.contains("--bind /home/me/Projects/app /home/me/Projects/app"), "{args}");
        // The stand-in hides the config folder already (a tmpfs on it would hide ~/.marv/skills).
        assert!(!args.contains("--tmpfs /home/me/.marv") && !args.contains("--tmpfs /home/me/.ssh"), "{args}");
        assert!(!args.contains("/dev/null /home/me/Projects/run.sock"), "{args}");
    }

    /// `HOME` names another folder: the account's home is hidden too, before the stand-in and the project, with its
    /// toolchains shown again and its credential files masked. Never `/`, the home itself, or a folder in the project.
    #[test]
    fn the_accounts_home_is_hidden_when_home_names_another_folder() {
        let mut fs = Fake::new(|p| p.ends_with(".bun") || p.ends_with(".cargo") || p.starts_with("/home/me"));
        fs.kinds.insert("/home/me/.cargo/credentials.toml".into(), FileKind::File);
        let opts = SandboxOptions {
            root: "/home/me/proj".into(),
            home: "/srv/fake".into(),
            other_home: Some("/home/me".into()),
            ..base()
        };
        let args = joined(&opts, &fs);
        let hidden = last(&args, "--tmpfs /home/me ");
        assert!(hidden < last(&args, "--tmpfs /srv/fake"), "before the stand-in: {args}");
        assert!(hidden < last(&args, "--bind /home/me/proj /home/me/proj"), "the project is mounted over it: {args}");
        assert!(last(&args, "--ro-bind /home/me/.cargo /home/me/.cargo") > hidden, "{args}");
        assert!(last(&args, "--ro-bind /dev/null /home/me/.cargo/credentials.toml") > hidden, "{args}");
        assert!(args.contains("--setenv HOME /srv/fake"), "{args}");
        // The same folder by another path, `/`, or a folder inside the project: nothing more.
        fs.links.insert("/srv/fake".into(), "/home/me".into());
        let same = joined(&SandboxOptions { home: "/srv/fake".into(), ..opts.clone() }, &fs);
        assert!(!same.contains("--tmpfs /home/me "), "{same}");
        fs.links.clear();
        for other in ["/", "/home/me/proj", "/home/me/proj/sub"] {
            let args = joined(&SandboxOptions { other_home: Some(other.into()), ..opts.clone() }, &fs);
            assert_eq!(
                args.matches("--tmpfs ").count(),
                joined(&SandboxOptions { other_home: None, ..opts.clone() }, &fs).matches("--tmpfs ").count(),
                "{other}: {args}"
            );
        }
        // A project of `/` mounts nothing after it, so the other home is hidden there too.
        let at_root = joined(&SandboxOptions { root: "/".into(), ..opts }, &fs);
        assert!(at_root.contains("--tmpfs /home/me "), "{at_root}");
    }

    #[test]
    fn a_config_folder_outside_the_home_is_hidden_with_its_skills_shown() {
        let fs = Fake::listed(&[
            ("/srv/marv-config", &[("config.json", F), ("skills", Dir), ("plugins", Dir), ("plugins.json", F)]),
            ("/home/me", &[]),
        ]);
        let args = joined(&SandboxOptions { config_dir: Some("/srv/marv-config".into()), ..base() }, &fs);
        let hidden = last(&args, "--tmpfs /srv/marv-config");
        assert!(hidden > last(&args, "--bind /home/me/proj"), "{args}");
        assert!(last(&args, "--ro-bind /srv/marv-config/skills /srv/marv-config/skills") > hidden, "{args}");
        // #313: installed plugins too, read-only; never plugins.json.
        assert!(last(&args, "--ro-bind /srv/marv-config/plugins /srv/marv-config/plugins") > hidden, "{args}");
        assert!(!args.contains("plugins.json"), "{args}");
        // Never one that holds the project.
        let args = joined(&SandboxOptions { config_dir: Some("/home/me".into()), ..base() }, &fs);
        assert_eq!(args.matches("--tmpfs /home/me ").count(), 1, "only the stand-in: {args}");
    }
}
