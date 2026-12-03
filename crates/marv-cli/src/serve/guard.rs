//! `marv serve`'s door checks (#315): who may talk to the session server. Every request passes all of them before
//! any route runs; each has a guard test (`tests/serve.rs`, and the unit tests below).
//!
//! - **Where it listens.** Loopback (127.0.0.1, ::1, `localhost`) unless `--allow-remote`: whoever reaches the port
//!   and has the token runs commands as you, so reaching it from another machine is an explicit choice.
//! - **The token.** 32 random bytes from the OS, hex, in `serve-token` in Marv's config folder (`MARV_CONFIG_DIR`),
//!   written 0600 in a 0700 folder. Every request carries it as `Authorization: Bearer <token>`; compared in constant
//!   time. Kept across restarts so a paired client keeps working; a file anyone else can read is replaced. Delete the
//!   file to make a new one.
//! - **Host.** On loopback the `Host` header must name loopback (`127.0.0.1`, `localhost`, `[::1]`, with this port if
//!   it has one): a web page can't reach the server through a name it controls that resolves to 127.0.0.1 (DNS
//!   rebinding). With `--allow-remote` any name may point at the machine, so only the token guards it.
//! - **Origin.** A browser names the page that sent a request in `Origin`. Unless that page is in `--allow-origin`,
//!   such a request is refused, so a page the person has open can't drive their sessions even if it learns the token.
//!   Requests without `Origin` (curl, an app, Marv OS) pass this check.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// The token file's name in the config folder.
pub const TOKEN_FILE: &str = "serve-token";
/// Random bytes in a token (64 hex digits).
const TOKEN_BYTES: usize = 32;

/// What `--host` refused, said to the person.
pub fn bind_refusal(host: &str, allow_remote: bool) -> Option<String> {
    if allow_remote || is_loopback_name(host) {
        return None;
    }
    Some(format!(
        "marv serve listens only on this machine (127.0.0.1) unless you add --allow-remote: anyone who can reach \
         {host} and has the token can run commands as you."
    ))
}

/// The address to bind for `--host` (`localhost` is 127.0.0.1, so a name never resolves somewhere else).
pub fn bind_ip(host: &str) -> Result<IpAddr, String> {
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(IpAddr::from([127, 0, 0, 1]));
    }
    host.trim_start_matches('[').trim_end_matches(']').parse().map_err(|_| format!("--host {host}: not an IP address"))
}

fn is_loopback_name(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || bind_ip(host).is_ok_and(|ip| ip.is_loopback())
}

/// The `Host` header check: on loopback it must name loopback, and this port when it names one.
pub fn host_allowed(header: Option<&str>, port: u16, remote: bool) -> bool {
    if remote {
        return true;
    }
    let Some(host) = header else { return false };
    let host = host.trim();
    // `[::1]:4096`, `[::1]`, `localhost:4096`, `127.0.0.1`.
    let (name, given_port) = match host.rsplit_once(':') {
        Some((name, p)) if !name.is_empty() && (!name.contains(':') || name.ends_with(']')) => (name, Some(p)),
        _ => (host, None),
    };
    if given_port.is_some_and(|p| p.parse::<u16>() != Ok(port)) {
        return false;
    }
    let name = name.trim_start_matches('[').trim_end_matches(']');
    name.eq_ignore_ascii_case("localhost") || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The `Origin` header check: absent (not a browser), or one of `--allow-origin`'s.
pub fn origin_allowed(header: Option<&str>, allowed: &[String]) -> bool {
    match header {
        None => true,
        Some(origin) => allowed.iter().any(|a| a.trim_end_matches('/').eq_ignore_ascii_case(origin.trim())),
    }
}

/// Whether `Authorization` carries `token` as a bearer token. Constant time in the token's length.
pub fn token_matches(header: Option<&str>, token: &str) -> bool {
    let Some(given) = header.and_then(|h| h.strip_prefix("Bearer ")).map(str::trim) else { return false };
    let (a, b) = (given.as_bytes(), token.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The token file's path in `config_dir`.
pub fn token_path(config_dir: &Path) -> PathBuf {
    config_dir.join(TOKEN_FILE)
}

/// The server's token: the one in the file when it's well-formed and only its owner can read it, else a new one
/// written there privately.
pub async fn load_or_create_token(config_dir: &Path) -> std::io::Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let path = token_path(config_dir);
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.is_file()
        && meta.permissions().mode() & 0o077 == 0
        && let Ok(text) = std::fs::read_to_string(&path)
    {
        let text = text.trim();
        if text.len() == TOKEN_BYTES * 2 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(text.to_string());
        }
    }
    let token = new_token()?;
    marv_fs::write_private(&path, &format!("{token}\n")).await?;
    Ok(token)
}

fn new_token() -> std::io::Result<String> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; TOKEN_BYTES];
    ring::rand::SystemRandom::new().fill(&mut bytes).map_err(|_| std::io::Error::other("the OS random number generator"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_binds_without_the_flag() {
        for host in ["127.0.0.1", "::1", "[::1]", "localhost", "127.0.0.2"] {
            assert_eq!(bind_refusal(host, false), None, "{host}");
        }
        for host in ["0.0.0.0", "::", "192.168.1.5", "example.com"] {
            assert!(bind_refusal(host, false).is_some(), "{host} must be refused");
            assert_eq!(bind_refusal(host, true), None, "{host} with --allow-remote");
        }
        assert_eq!(bind_ip("localhost").unwrap(), IpAddr::from([127, 0, 0, 1]));
        assert!(bind_ip("example.com").is_err(), "a name could resolve anywhere");
    }

    #[test]
    fn the_host_must_name_loopback_and_this_port() {
        for ok in ["127.0.0.1:4096", "localhost:4096", "LOCALHOST", "[::1]:4096", "[::1]", "127.0.0.1"] {
            assert!(host_allowed(Some(ok), 4096, false), "{ok}");
        }
        for bad in ["evil.example:4096", "evil.example", "127.0.0.1:80", "localhost:4097", "0.0.0.0:4096", ""] {
            assert!(!host_allowed(Some(bad), 4096, false), "{bad}");
        }
        assert!(!host_allowed(None, 4096, false), "no Host at all");
        assert!(host_allowed(Some("evil.example"), 4096, true), "remote: the token guards it");
    }

    #[test]
    fn a_browser_origin_must_be_listed() {
        assert!(origin_allowed(None, &[]));
        assert!(!origin_allowed(Some("https://evil.example"), &[]));
        assert!(!origin_allowed(Some("null"), &[]));
        let allowed = vec!["http://localhost:5173/".to_string()];
        assert!(origin_allowed(Some("http://localhost:5173"), &allowed));
        assert!(!origin_allowed(Some("http://localhost:5174"), &allowed));
    }

    #[test]
    fn the_token_must_match_exactly() {
        assert!(token_matches(Some("Bearer abc"), "abc"));
        for bad in [None, Some("abc"), Some("Bearer ab"), Some("Bearer abcd"), Some("Basic abc"), Some("Bearer ")] {
            assert!(!token_matches(bad, "abc"), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn the_token_file_is_private_and_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let first = load_or_create_token(dir.path()).await.unwrap();
        assert_eq!(first.len(), 64);
        let mode = std::fs::metadata(token_path(dir.path())).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(load_or_create_token(dir.path()).await.unwrap(), first, "kept across restarts");
        // One others can read is replaced.
        std::fs::set_permissions(token_path(dir.path()), std::fs::Permissions::from_mode(0o644)).unwrap();
        let second = load_or_create_token(dir.path()).await.unwrap();
        assert_ne!(second, first);
        let mode = std::fs::metadata(token_path(dir.path())).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
