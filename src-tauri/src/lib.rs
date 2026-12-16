mod commands;
mod diagnostics;
pub mod env_manager;
mod events;
pub mod path_access;
mod protocol;
// windows_ps compiles on all platforms so its pure-logic tests run on
// non-Windows CI; it is only *invoked* from `#[cfg(target_os = "windows")]`
// code paths.
mod windows_ps;

use crate::events::emit_to_frontend;
use crate::path_access::{PathAccessManager, PathCapability};
use commands::{
    BypassModeMap, ImageAttachment, ManagedProcess, ProcessManager, SessionInfo, StartSessionParams,
    StdinManager,
};
// protocol module kept for ControlRequest (send_control_request) and tests
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::process::Stdio;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Mutex as TokioMutex;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
fn claude_needs_cmd_wrapper(bin: &str) -> bool {
    bin.ends_with(".cmd")
        || bin.ends_with(".bat")
        || (!bin.contains('\\') && !bin.contains('/') && !bin.contains('.'))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r#"'\''"#))
}

/// Strip ANSI escape sequences from a string (terminal color/cursor codes).
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    while let Some(&ch) = chars.peek() {
                        chars.next();
                        if ('\x40'..='\x7e').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('(' | ')') => {
                    chars.next();
                    chars.next();
                }
                _ => {
                    chars.next();
                }
            }
        } else if c < '\x20' && c != '\n' && c != '\r' && c != '\t' {
            // skip control chars
        } else {
            out.push(c);
        }
    }
    out
}

/// Manages active file watchers
#[derive(Default)]
struct WatcherManager {
    watchers: Arc<TokioMutex<HashMap<String, notify::RecommendedWatcher>>>,
}

/// Shared app data directory name — all editions (TOKENICODE / TCAlpha) use the same
/// directory so they share a single CLI installation and settings.
const APP_DATA_DIR_NAME: &str = "com.tinyzhuang.tokenicode";

/// GCS bucket for Claude Code releases.
const CLI_GCS_BASE: &str = "https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases";

/// Self-hosted mirror for China users.
const CLI_MIRROR_BASE: &str = "https://herear.cn:8443/releases/claude-code";

/// Path to the CLI download directory under the app's local data dir.
pub(crate) fn cli_download_dir() -> Option<std::path::PathBuf> {
    dirs::data_local_dir().map(|d| d.join(APP_DATA_DIR_NAME).join("cli"))
}

/// Path to the local Git installation directory (Windows only).
#[cfg(target_os = "windows")]
fn git_download_dir() -> Result<std::path::PathBuf, String> {
    dirs::data_local_dir()
        .map(|d| d.join(APP_DATA_DIR_NAME).join("git"))
        .ok_or_else(|| "Cannot determine app data directory".to_string())
}

/// Check if app-local PortableGit bash.exe exists (Windows only).
#[cfg(target_os = "windows")]
fn get_local_git_bash() -> Option<String> {
    let git_dir = git_download_dir().ok()?;
    let bash = git_dir.join("bin").join("bash.exe");
    if bash.exists() {
        Some(bash.to_string_lossy().to_string())
    } else {
        None
    }
}

// is_valid_executable moved to commands/cli_resolver.rs

/// On Windows, find git-bash (bash.exe) to satisfy Claude Code's requirement.
/// Returns the path to bash.exe if found.
#[cfg(target_os = "windows")]
pub(crate) fn find_git_bash() -> Option<String> {
    // 1. Check app-local PortableGit first (auto-installed by TOKENICODE)
    if let Some(local) = get_local_git_bash() {
        return Some(local);
    }
    // 2. Check standard installation paths (all common drive letters)
    let mut candidates = vec![
        r"C:\Program Files\Git\bin\bash.exe".to_string(),
        r"C:\Program Files (x86)\Git\bin\bash.exe".to_string(),
    ];
    // Also check non-C drives (D:, E:, F:, etc.) where Git may be installed
    for drive in b'D'..=b'F' {
        candidates.push(format!(
            r"{}:\Program Files\Git\bin\bash.exe",
            drive as char
        ));
    }
    for c in &candidates {
        if std::path::Path::new(c).exists() {
            return Some(c.to_string());
        }
    }
    // Check user-level scoop/chocolatey installs
    if let Some(home) = dirs::home_dir() {
        let scoop = home.join(r"scoop\apps\git\current\bin\bash.exe");
        if scoop.exists() {
            return Some(scoop.to_string_lossy().to_string());
        }
    }
    // Try `where bash` as last resort
    if let Ok(output) = std::process::Command::new("cmd")
        .args(["/C", "where", "bash"])
        .creation_flags(0x08000000)
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(path) = stdout.lines().next() {
                let path = path.trim().to_string();
                if !path.is_empty()
                    && commands::cli_resolver::is_valid_executable(std::path::Path::new(&path))
                {
                    return Some(path);
                }
            }
        }
    }
    None
}

fn find_claude_binary() -> Option<String> {
    commands::cli_resolver::find_binary()
}

/// Return all valid CLI binaries in priority order, for fallback iteration.
fn find_claude_binary_ordered() -> Vec<String> {
    commands::cli_resolver::resolve_ordered()
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

/// On macOS/Linux, GUI apps inherit a minimal launchd PATH and miss version
/// managers (nvm, volta, fnm) that are set up in login-shell config files.
/// This function spawns a login shell once, captures its PATH, and caches it
/// for the lifetime of the process via OnceLock.
#[cfg(not(target_os = "windows"))]
pub(crate) fn login_shell_extra_path() -> &'static str {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
        let output = std::process::Command::new(&shell)
            .args(["-l", "-c", "echo $PATH"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output();
        match output {
            Ok(o) if o.status.success() => {
                let p = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !p.is_empty() {
                    log::debug!(
                        "login shell PATH captured ({} entries)",
                        p.split(':').count()
                    );
                }
                p
            }
            _ => {
                log::warn!("login shell PATH capture failed");
                String::new()
            }
        }
    })
}

/// Capture proxy-related environment variables from the user's login shell.
/// GUI apps launched from Finder/Dock don't inherit shell env vars (including
/// proxy settings), which causes API requests to fail in regions that require
/// a proxy to reach Anthropic's API.
#[cfg(not(target_os = "windows"))]
fn login_shell_proxy_env() -> &'static HashMap<String, String> {
    static CACHE: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
        // Print proxy-related vars in key=value format, one per line.
        // Must use -ic (interactive) instead of -l (login) because proxy vars
        // are typically set in .zshrc/.bashrc which are only sourced for
        // interactive shells, not non-interactive login shells.
        let script = r#"for v in https_proxy http_proxy all_proxy no_proxy HTTPS_PROXY HTTP_PROXY ALL_PROXY NO_PROXY; do eval "val=\$$v"; if [ -n "$val" ]; then echo "$v=$val"; fi; done"#;
        let output = std::process::Command::new(&shell)
            .args(["-ic", script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output();
        let mut map = HashMap::new();
        if let Ok(o) = output {
            if o.status.success() {
                let text = String::from_utf8_lossy(&o.stdout);
                for line in text.lines() {
                    if let Some((k, v)) = line.split_once('=') {
                        let k = k.trim();
                        let v = v.trim();
                        if !k.is_empty() && !v.is_empty() {
                            map.insert(k.to_string(), v.to_string());
                        }
                    }
                }
            }
        }
        if !map.is_empty() {
            log::info!("login shell proxy env captured: {:?}", map.keys().collect::<Vec<_>>());
        }
        map
    })
}

/// Read macOS system proxy settings from `scutil --proxy`.
/// Re-reads every call so proxy changes are picked up immediately.
#[cfg(target_os = "macos")]
fn system_proxy_url() -> Option<String> {
    let output = std::process::Command::new("scutil")
        .arg("--proxy")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let get_val = |key: &str| -> Option<String> {
        text.lines()
            .find(|l| l.trim().starts_with(&format!("{} :", key)))
            .and_then(|l| l.split(':').nth(1))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let is_enabled = |key: &str| get_val(key).map_or(false, |v| v == "1");

    // Prefer HTTPS > SOCKS > HTTP
    if is_enabled("HTTPSEnable") {
        if let (Some(host), Some(port)) = (get_val("HTTPSProxy"), get_val("HTTPSPort")) {
            let url = format!("http://{}:{}", host, port);
            log::info!("system proxy detected (HTTPS): {}", url);
            return Some(url);
        }
    }
    if is_enabled("SOCKSEnable") {
        if let (Some(host), Some(port)) = (get_val("SOCKSProxy"), get_val("SOCKSPort")) {
            let url = format!("socks5://{}:{}", host, port);
            log::info!("system proxy detected (SOCKS): {}", url);
            return Some(url);
        }
    }
    if is_enabled("HTTPEnable") {
        if let (Some(host), Some(port)) = (get_val("HTTPProxy"), get_val("HTTPPort")) {
            let url = format!("http://{}:{}", host, port);
            log::info!("system proxy detected (HTTP): {}", url);
            return Some(url);
        }
    }
    None
}

/// Probe common local proxy ports and return the first reachable one.
/// Re-probes every call (fast: ~100ms worst case) so proxy tools started after
/// TOKENICODE are still detected. Covers Clash, Surge, common SOCKS.
fn probe_local_proxy() -> Option<String> {
    let ports: &[(u16, &str)] = &[
        (7890, "http"),   // Clash default
        (7897, "http"),   // Clash Verge default
        (6152, "http"),   // Surge HTTP
        (1080, "socks5"), // Common SOCKS
    ];
    for &(port, scheme) in ports {
        let addr: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
        if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(80)).is_ok()
        {
            let url = format!("{}://127.0.0.1:{}", scheme, port);
            log::info!("auto-detected local proxy: {}", url);
            return Some(url);
        }
    }
    None
}

/// Resolve the best proxy URL from environment variables, system proxy, and login shell.
/// Returns Some(url) if a proxy is configured, None otherwise.
fn resolve_proxy_url() -> Option<String> {
    // 1. Check current process env vars (set by VPN/Clash when running)
    let from_env = std::env::var("https_proxy")
        .ok()
        .or_else(|| std::env::var("HTTPS_PROXY").ok())
        .or_else(|| std::env::var("all_proxy").ok())
        .or_else(|| std::env::var("ALL_PROXY").ok())
        .or_else(|| std::env::var("http_proxy").ok())
        .or_else(|| std::env::var("HTTP_PROXY").ok());
    if let Some(url) = from_env {
        if !url.is_empty() {
            return Some(url);
        }
    }
    // 2. macOS system proxy (System Settings > Network > Proxy)
    #[cfg(target_os = "macos")]
    {
        if let Some(url) = system_proxy_url() {
            return Some(url);
        }
    }
    // 3. macOS/Linux GUI apps don't inherit shell env; check login shell
    #[cfg(not(target_os = "windows"))]
    {
        let proxy_env = login_shell_proxy_env();
        let url = proxy_env
            .get("https_proxy")
            .or_else(|| proxy_env.get("HTTPS_PROXY"))
            .or_else(|| proxy_env.get("all_proxy"))
            .or_else(|| proxy_env.get("ALL_PROXY"))
            .or_else(|| proxy_env.get("http_proxy"))
            .or_else(|| proxy_env.get("HTTP_PROXY"));
        if let Some(u) = url {
            if !u.is_empty() {
                return Some(u.clone());
            }
        }
    }
    // 4. Probe common local proxy ports (Clash 7890, Surge 6152, SOCKS 1080)
    if let Some(url) = probe_local_proxy() {
        return Some(url);
    }
    None
}

/// Check if a proxy endpoint is actually reachable (TCP connect with 1s timeout).
async fn is_proxy_reachable(proxy_url: &str) -> bool {
    // Parse host:port from proxy URL like "http://127.0.0.1:7890"
    let addr = proxy_url
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_start_matches("socks5://")
        .trim_start_matches("socks5h://")
        .trim_end_matches('/');
    match tokio::time::timeout(
        std::time::Duration::from_secs(1),
        tokio::net::TcpStream::connect(addr),
    )
    .await
    {
        Ok(Ok(_)) => true,
        _ => false,
    }
}

/// Build a reqwest Client with smart proxy handling.
///
/// Logic: if a proxy URL is found in env/login-shell, probe the proxy port first.
/// If reachable → use proxy; if not (VPN off) → bypass and connect directly.
/// This makes the app "just work" regardless of VPN state.
async fn build_smart_http_client(
    connect_timeout: std::time::Duration,
    request_timeout: std::time::Duration,
) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .no_proxy(); // Disable automatic env proxy reading — we manage it ourselves

    if let Some(proxy_url) = resolve_proxy_url() {
        if is_proxy_reachable(&proxy_url).await {
            if let Ok(proxy) = reqwest::Proxy::all(&proxy_url) {
                log::info!("Smart proxy: using proxy {}", proxy_url);
                builder = builder.proxy(proxy);
            }
        } else {
            log::warn!(
                "Smart proxy: proxy {} unreachable, connecting directly",
                proxy_url
            );
        }
    }

    builder.build().unwrap_or_else(|_| {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap_or_default()
    })
}

/// Truncate excessively large string values inside a JSON structure.
/// Used to prevent Tauri IPC / WebView freezes when Claude CLI returns
/// huge tool results (e.g. 24MB PDF text content).
fn truncate_large_content(value: &mut Value, max_bytes: usize) {
    match value {
        Value::String(s) => {
            if s.len() > max_bytes {
                // Truncate at a safe UTF-8 boundary
                let mut end = max_bytes;
                while end > 0 && !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
                s.push_str(
                    "\n\n... [content truncated for display, full content available to Claude]",
                );
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                truncate_large_content(item, max_bytes);
            }
        }
        Value::Object(map) => {
            for (_k, v) in map.iter_mut() {
                truncate_large_content(v, max_bytes);
            }
        }
        _ => {}
    }
}

/// Build an enriched PATH that includes common binary locations
pub(crate) fn build_enriched_path() -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    let mut paths = vec![];

    #[cfg(target_os = "windows")]
    let separator = ";";
    #[cfg(not(target_os = "windows"))]
    let separator = ":";

    // Highest priority: local npm-global/bin (where CLI is installed via local npm)
    if let Some(npm_bin) = get_npm_global_bin() {
        paths.push(npm_bin.to_string_lossy().to_string());
    }

    // Local Node.js bin (for running npm-installed CLI)
    if let Some(node_bin) = get_local_node_bin() {
        paths.push(node_bin.to_string_lossy().to_string());
    }

    // App-local CLI download directory
    if let Some(cli_dir) = cli_download_dir() {
        paths.push(cli_dir.to_string_lossy().to_string());
    }

    // App-local Git (PortableGit) bin directory (Windows only)
    #[cfg(target_os = "windows")]
    {
        if let Ok(git_dir) = git_download_dir() {
            let git_bin = git_dir.join("bin");
            if git_bin.exists() {
                paths.push(git_bin.to_string_lossy().to_string());
            }
            // Also add cmd/ for git.exe
            let git_cmd = git_dir.join("cmd");
            if git_cmd.exists() {
                paths.push(git_cmd.to_string_lossy().to_string());
            }
            // Also add usr/bin/ for cygpath.exe (required by Claude CLI for path conversion)
            let git_usr_bin = git_dir.join("usr").join("bin");
            if git_usr_bin.exists() {
                paths.push(git_usr_bin.to_string_lossy().to_string());
            }
        }

        // Also check system-installed Git (not just app-local PortableGit)
        // to find usr/bin/cygpath.exe which Claude CLI needs for path conversion.
        if let Some(git_bash_path) = find_git_bash() {
            // git_bash_path is like "D:\Program Files\Git\bin\bash.exe"
            // We need the parent's parent to get the Git root, then add usr/bin
            let bash_path = std::path::Path::new(&git_bash_path);
            if let Some(git_root) = bash_path.parent().and_then(|p| p.parent()) {
                let usr_bin = git_root.join("usr").join("bin");
                if usr_bin.exists() {
                    let usr_bin_str = usr_bin.to_string_lossy().to_string();
                    if !paths.contains(&usr_bin_str) {
                        paths.push(usr_bin_str);
                    }
                }
                // Also ensure Git bin/ and cmd/ are in PATH
                for sub in &["bin", "cmd"] {
                    let dir = git_root.join(sub);
                    if dir.exists() {
                        let dir_str = dir.to_string_lossy().to_string();
                        if !paths.contains(&dir_str) {
                            paths.push(dir_str);
                        }
                    }
                }
            }
        }
    }

    if let Some(home) = dirs::home_dir() {
        #[cfg(target_os = "windows")]
        {
            if let Some(app_data) = dirs::data_dir() {
                paths.push(app_data.join("npm").to_string_lossy().to_string());
            }
            if let Some(local_app) = dirs::data_local_dir() {
                paths.push(
                    local_app
                        .join("Programs")
                        .join("claude-code")
                        .to_string_lossy()
                        .to_string(),
                );
            }
            paths.push(
                home.join("scoop")
                    .join("shims")
                    .to_string_lossy()
                    .to_string(),
            );
            paths.push(
                home.join(".cargo")
                    .join("bin")
                    .to_string_lossy()
                    .to_string(),
            );
            paths.push(
                home.join(".volta")
                    .join("bin")
                    .to_string_lossy()
                    .to_string(),
            );

            // nvm-windows: version dirs inside %NVM_HOME% (or %APPDATA%\nvm)
            let nvm_home = std::env::var("NVM_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|_| dirs::config_dir().map(|d| d.join("nvm")).ok_or(()))
                .ok();
            if let Some(ref nvm_dir) = nvm_home {
                if nvm_dir.is_dir() {
                    if let Ok(entries) = std::fs::read_dir(nvm_dir) {
                        let mut version_dirs: Vec<std::path::PathBuf> = entries
                            .flatten()
                            .filter(|e| {
                                e.path().is_dir()
                                    && e.file_name().to_string_lossy().starts_with('v')
                            })
                            .map(|e| e.path())
                            .collect();
                        version_dirs.sort();
                        if let Some(latest) = version_dirs.last() {
                            paths.push(latest.to_string_lossy().to_string());
                        }
                    }
                }
            }
            // nvm-windows symlink (typically C:\Program Files\nodejs)
            if let Ok(symlink) = std::env::var("NVM_SYMLINK") {
                paths.push(symlink);
            }

            // fnm on Windows
            paths.push(
                home.join(".fnm")
                    .join("aliases")
                    .join("default")
                    .to_string_lossy()
                    .to_string(),
            );

            // Standard Node.js install path
            if let Ok(pf) = std::env::var("ProgramFiles") {
                let node_path = format!("{}\\nodejs", pf);
                paths.push(node_path);
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            paths.push(home.join(".cargo/bin").to_string_lossy().to_string());
            paths.push(home.join(".local/bin").to_string_lossy().to_string());
            paths.push(home.join(".npm-global/bin").to_string_lossy().to_string());

            // volta (version manager) — shims live here
            paths.push(home.join(".volta/bin").to_string_lossy().to_string());

            // fnm (version manager) — default alias symlink
            paths.push(
                home.join(".fnm/aliases/default/bin")
                    .to_string_lossy()
                    .to_string(),
            );

            // nvm: find the latest installed Node.js version
            let nvm_dir = std::env::var("NVM_DIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| home.join(".nvm"));
            let nvm_versions = nvm_dir.join("versions/node");
            if nvm_versions.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&nvm_versions) {
                    let mut version_dirs: Vec<std::path::PathBuf> = entries
                        .flatten()
                        .filter(|e| e.path().is_dir())
                        .map(|e| e.path())
                        .collect();
                    version_dirs.sort_by(|a, b| {
                        let parse_ver = |p: &std::path::Path| -> (u32, u32, u32) {
                            let name = p.file_name().unwrap_or_default().to_string_lossy();
                            let s = name.strip_prefix('v').unwrap_or(&name);
                            let parts: Vec<u32> =
                                s.split('.').filter_map(|x| x.parse().ok()).collect();
                            (
                                parts.first().copied().unwrap_or(0),
                                parts.get(1).copied().unwrap_or(0),
                                parts.get(2).copied().unwrap_or(0),
                            )
                        };
                        parse_ver(a).cmp(&parse_ver(b))
                    });
                    if let Some(latest) = version_dirs.last() {
                        paths.push(latest.join("bin").to_string_lossy().to_string());
                    }
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        paths.push("/opt/homebrew/bin".to_string());
        paths.push("/usr/local/bin".to_string());
    }

    // Merge login shell PATH (macOS/Linux) to catch version managers we missed
    #[cfg(not(target_os = "windows"))]
    {
        let shell_path = login_shell_extra_path();
        if !shell_path.is_empty() {
            let existing: std::collections::HashSet<String> = paths.iter().cloned().collect();
            let extra: Vec<String> = shell_path
                .split(':')
                .filter(|p| !p.is_empty() && !existing.contains(*p))
                .map(|p| p.to_string())
                .collect();
            paths.extend(extra);
        }
    }

    let mut result = paths.join(separator);
    if !current.is_empty() {
        result.push_str(separator);
        result.push_str(&current);
    }
    result
}

// --- Credential storage (TK-303) ---

/// Directory for TOKENICODE app data (may be wiped by NSIS installer on Windows)
fn app_data_dir() -> Result<std::path::PathBuf, String> {
    dirs::data_local_dir()
        .map(|d| d.join(APP_DATA_DIR_NAME))
        .ok_or_else(|| "Cannot determine app data directory".to_string())
}

/// Safe directory in user's home — survives Windows NSIS updates.
/// Uses ~/.tokenicode/ which already stores tracked_sessions.txt.
fn safe_data_dir() -> Result<std::path::PathBuf, String> {
    dirs::home_dir()
        .map(|d| d.join(".tokenicode"))
        .ok_or_else(|| "Cannot determine home directory".to_string())
}

// ================================================================
// Provider system — multi-provider API config stored as plaintext JSON
// ================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelMapping {
    tier: String,
    provider_model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiProvider {
    id: String,
    name: String,
    base_url: String,
    api_format: String,
    api_key: Option<String>,
    model_mappings: Vec<ModelMapping>,
    extra_env: Option<HashMap<String, String>>,
    proxy_url: Option<String>,
    preset: Option<String>,
    created_at: u64,
    updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProvidersFile {
    version: u32,
    active_provider_id: Option<String>,
    providers: Vec<ApiProvider>,
}

const PARTIAL_MESSAGES_OVERRIDE_ENV: &str = "TOKENICODE_INCLUDE_PARTIAL_MESSAGES";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProviderRuntimeCapabilities {
    is_native_anthropic: bool,
    supports_partial_messages: bool,
    supports_thinking_effort: bool,
}

impl ProviderRuntimeCapabilities {
    fn native_anthropic() -> Self {
        Self {
            is_native_anthropic: true,
            supports_partial_messages: true,
            supports_thinking_effort: true,
        }
    }
}

type ProviderEnvResolution = (
    HashMap<String, String>,
    Vec<String>,
    Vec<String>,
    ProviderRuntimeCapabilities,
);

impl Default for ProvidersFile {
    fn default() -> Self {
        Self {
            version: 1,
            active_provider_id: None,
            providers: vec![],
        }
    }
}

fn providers_path() -> Result<std::path::PathBuf, String> {
    Ok(safe_data_dir()?.join("providers.json"))
}

#[tauri::command]
fn load_providers() -> Result<ProvidersFile, String> {
    let path = providers_path()?;
    if !path.exists() {
        return Ok(ProvidersFile::default());
    }
    let data =
        std::fs::read_to_string(&path).map_err(|e| format!("Cannot read providers: {}", e))?;
    serde_json::from_str(&data).map_err(|e| format!("Cannot parse providers: {}", e))
}

#[tauri::command]
fn save_providers(data: ProvidersFile) -> Result<(), String> {
    let path = providers_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Cannot create dir: {}", e))?;
    }
    let json =
        serde_json::to_string_pretty(&data).map_err(|e| format!("Serialize error: {}", e))?;
    std::fs::write(&path, json).map_err(|e| format!("Write error: {}", e))?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StepResult {
    ok: bool,
    message: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct ConnectionTestResult {
    connectivity: StepResult,
    auth: StepResult,
    model: StepResult,
}

#[tauri::command]
async fn test_provider_connection(
    base_url: String,
    api_format: String,
    api_key: String,
    model: String,
    proxy_url: Option<String>,
) -> Result<ConnectionTestResult, String> {
    // If provider has a proxy configured, build a client that uses it.
    // Otherwise fall back to the smart proxy detection.
    let client = if let Some(ref purl) = proxy_url {
        if !purl.is_empty() {
            if let Ok(proxy) = reqwest::Proxy::all(purl) {
                if is_proxy_reachable(purl).await {
                    log::info!("test_provider_connection: using provider proxy {}", purl);
                    reqwest::Client::builder()
                        .connect_timeout(std::time::Duration::from_secs(10))
                        .timeout(std::time::Duration::from_secs(30))
                        .no_proxy()
                        .proxy(proxy)
                        .build()
                        .unwrap_or_default()
                } else {
                    log::warn!(
                        "test_provider_connection: provider proxy {} unreachable, direct",
                        purl
                    );
                    build_smart_http_client(
                        std::time::Duration::from_secs(10),
                        std::time::Duration::from_secs(30),
                    )
                    .await
                }
            } else {
                build_smart_http_client(
                    std::time::Duration::from_secs(10),
                    std::time::Duration::from_secs(30),
                )
                .await
            }
        } else {
            build_smart_http_client(
                std::time::Duration::from_secs(10),
                std::time::Duration::from_secs(30),
            )
            .await
        }
    } else {
        build_smart_http_client(
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(30),
        )
        .await
    };

    let base = base_url.trim_end_matches('/');
    let skipped = StepResult {
        ok: false,
        message: "Skipped".to_string(),
    };

    // Step 1: Connectivity — HEAD request to base URL without auth
    let connectivity_url = if api_format == "openai" {
        format!("{}/chat/completions", base)
    } else {
        format!("{}/v1/messages", base)
    };
    let conn_result = client
        .head(&connectivity_url)
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await;
    let connectivity = match conn_result {
        Ok(_resp) => StepResult {
            ok: true,
            message: "Reachable".to_string(),
        },
        Err(e) => {
            return Ok(ConnectionTestResult {
                connectivity: StepResult {
                    ok: false,
                    message: format!("Unreachable: {}", e),
                },
                auth: skipped.clone(),
                model: skipped,
            });
        }
    };

    // Steps 2+3: Auth + Model — single request with the REAL model name.
    // Previously used a dummy "test-auth-probe" model for auth, then the real model
    // for model validation. But some providers (e.g. MiMo) tie model access to API
    // key permissions and return 403 for unknown models, causing false auth failures.
    // Now we send one request and derive both auth and model status from it.
    let test_body = serde_json::json!({
        "model": model,
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let mut test_req = client
        .post(&connectivity_url)
        .header("Content-Type", "application/json")
        .json(&test_body)
        .timeout(std::time::Duration::from_secs(15));
    if api_format == "openai" {
        test_req = test_req.header("Authorization", format!("Bearer {}", api_key));
    } else {
        test_req = test_req
            .header("x-api-key", &api_key)
            .header("anthropic-version", "2023-06-01");
    }
    let test_resp = test_req.send().await;
    let (auth, model_step) = match test_resp {
        Ok(resp) => {
            let status = resp.status().as_u16();
            if status == 401 {
                // Definitely auth failure
                let text = resp.text().await.unwrap_or_default();
                (
                    StepResult {
                        ok: false,
                        message: format!(
                            "HTTP {} — {}",
                            status,
                            text.chars().take(200).collect::<String>()
                        ),
                    },
                    skipped,
                )
            } else if status == 403 {
                // 403 is ambiguous: could be auth failure OR model access restriction.
                // Read body to disambiguate.
                let text = resp.text().await.unwrap_or_default();
                let text_lower = text.to_lowercase();
                let is_auth_error = text_lower.contains("invalid")
                    && (text_lower.contains("api key")
                        || text_lower.contains("api_key")
                        || text_lower.contains("token")
                        || text_lower.contains("credentials"));
                if is_auth_error {
                    (
                        StepResult {
                            ok: false,
                            message: format!(
                                "HTTP 403 — {}",
                                text.chars().take(200).collect::<String>()
                            ),
                        },
                        skipped,
                    )
                } else {
                    // 403 but not clearly auth — treat as auth OK + model issue
                    (
                        StepResult {
                            ok: true,
                            message: "Authenticated (HTTP 403 — access restricted)".to_string(),
                        },
                        StepResult {
                            ok: false,
                            message: format!(
                                "HTTP 403 — {}",
                                text.chars().take(200).collect::<String>()
                            ),
                        },
                    )
                }
            } else if status >= 200 && status < 300 {
                (
                    StepResult {
                        ok: true,
                        message: format!("Authenticated (HTTP {})", status),
                    },
                    StepResult {
                        ok: true,
                        message: format!("Model OK (HTTP {})", status),
                    },
                )
            } else {
                // 400, 404, 429, 500, etc. — auth is OK (server processed the request)
                let text = resp.text().await.unwrap_or_default();
                let text_lower = text.to_lowercase();
                let is_model_error = (status == 404)
                    || (text_lower.contains("model")
                        && (text_lower.contains("not found")
                            || text_lower.contains("not_found")
                            || text_lower.contains("does not exist")
                            || text_lower.contains("invalid model")
                            || text_lower.contains("invalid_model")));
                let model_result = if is_model_error {
                    StepResult {
                        ok: false,
                        message: format!(
                            "HTTP {} — {}",
                            status,
                            text.chars().take(200).collect::<String>()
                        ),
                    }
                } else {
                    StepResult {
                        ok: true,
                        message: format!("Model accepted (HTTP {})", status),
                    }
                };
                (
                    StepResult {
                        ok: true,
                        message: format!("Authenticated (HTTP {})", status),
                    },
                    model_result,
                )
            }
        }
        Err(e) => (
            StepResult {
                ok: false,
                message: format!("Request failed: {}", e),
            },
            skipped,
        ),
    };

    Ok(ConnectionTestResult {
        connectivity,
        auth,
        model: model_step,
    })
}

/// Resolve provider env vars and CLI args from a provider_id.
/// Returns (extra_env, keys_to_remove, extra_args, runtime capabilities).
/// Phase 5 / C8 (v3 §4.3) originally treated every non-native provider as
/// degraded. That avoided compatibility errors, but also disabled the partial
/// text/thinking stream for providers that do support Anthropic-compatible
/// partial messages. Keep risky native-only env vars native-only, but default
/// Anthropic-format API providers to the same partial-message stream path as
/// native Claude. Providers can opt out with TOKENICODE_INCLUDE_PARTIAL_MESSAGES=false.
fn resolve_provider_env(provider_id: Option<&str>) -> Result<ProviderEnvResolution, String> {
    let Some(pid) = provider_id else {
        // No provider → assume native Anthropic (Claude Desktop / CCswitch).
        return Ok((
            HashMap::new(),
            vec![],
            vec![],
            ProviderRuntimeCapabilities::native_anthropic(),
        ));
    };

    let providers_file = load_providers()?;
    let provider = providers_file
        .providers
        .iter()
        .find(|p| p.id == pid)
        .ok_or_else(|| format!("Provider '{}' not found", pid))?;

    let mut env = HashMap::new();

    // Set base URL
    if !provider.base_url.is_empty() {
        env.insert("ANTHROPIC_BASE_URL".to_string(), provider.base_url.clone());
    }

    // Set API key (plaintext, no encryption).
    // Only set ANTHROPIC_API_KEY — do NOT set ANTHROPIC_AUTH_TOKEN.
    // AUTH_TOKEN triggers OAuth/Bearer auth in the CLI, which third-party
    // providers don't support. API_KEY uses the correct x-api-key header.
    if let Some(ref key) = provider.api_key {
        if !key.is_empty() {
            env.insert("ANTHROPIC_API_KEY".to_string(), key.clone());
        }
    }

    // Merge extra_env (empty string = delete from child process env)
    let mut keys_to_remove = Vec::new();
    if let Some(ref extra) = provider.extra_env {
        for (k, v) in extra {
            // App-private capability override; do not leak it to Claude CLI.
            if k == PARTIAL_MESSAGES_OVERRIDE_ENV {
                continue;
            }
            if v.is_empty() {
                keys_to_remove.push(k.clone());
            } else {
                env.insert(k.clone(), v.clone());
            }
        }
    }

    // Inject provider-level proxy URL into CLI subprocess env.
    // This takes highest priority — if set, it overrides all other proxy sources.
    if let Some(ref proxy_url) = provider.proxy_url {
        if !proxy_url.is_empty() {
            for key in &["https_proxy", "http_proxy", "HTTPS_PROXY", "HTTP_PROXY"] {
                env.insert(key.to_string(), proxy_url.clone());
            }
            if proxy_url.starts_with("socks") {
                env.insert("all_proxy".to_string(), proxy_url.clone());
                env.insert("ALL_PROXY".to_string(), proxy_url.clone());
            }
        }
    }

    // Auto-disable experimental betas for non-Anthropic providers (#69).
    // Beta flags (cache_control.scope, structured-outputs, eager_input_streaming)
    // are only supported by Anthropic's native API. Bedrock, Vertex, and all
    // third-party proxies (including those that route through Bedrock internally)
    // will return 400 errors if these flags are present.
    // Only keep betas enabled when the base URL is explicitly Anthropic's native API.
    let base_lower = provider.base_url.to_lowercase();
    let is_native_anthropic = base_lower.is_empty() || base_lower.contains("api.anthropic.com");
    let provider_capabilities = resolve_provider_capabilities(provider, is_native_anthropic);
    if !is_native_anthropic {
        env.entry("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS".to_string())
            .or_insert_with(|| "1".to_string());
    }

    // HOT-FIX (v0.10.5): strip inherited OAuth / host-managed env vars when
    // using a third-party provider, WITHOUT the v0.10.3 side effects.
    //
    // Background: the parent process (Her/TOKENICODE) inherits CCswitch's
    // ANTHROPIC_AUTH_TOKEN and Claude Desktop's CLAUDE_CODE_OAUTH_TOKEN /
    // CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST from its own environment.
    // tokio::process::Command inherits parent env by default, so the CLI
    // child sees those too. With an OAuth token present the CLI goes into
    // Bearer-auth mode and sends `Authorization: Bearer <token>` to the
    // third-party provider, which rejects with 401/429. Need to wipe them.
    //
    // What v0.10.3 got wrong (and we do NOT repeat):
    //   • `env.insert(<name>, "")` — a defined-but-empty AUTH_TOKEN is read
    //     by the CLI as "OAuth path with stale token" and triggers an
    //     oauth_token_refresh control_request which we can only deny →
    //     deadlock, CLI waits forever, user sees "send → spinner forever".
    //   • `--setting-sources project,local` — skips user settings.json and
    //     thus loses workspace trust / agents / MCP, which somehow causes
    //     the CLI to produce 429-triggering requests to third-party
    //     endpoints (same key works fine via curl).
    //
    // So: only env_remove, no empty insert, no setting-sources arg.
    let extra_args: Vec<String> = if !is_native_anthropic {
        keys_to_remove.extend([
            "ANTHROPIC_AUTH_TOKEN".to_string(),
            "ANTHROPIC_MODEL".to_string(),
            "ANTHROPIC_DEFAULT_HAIKU_MODEL".to_string(),
            "ANTHROPIC_DEFAULT_SONNET_MODEL".to_string(),
            "ANTHROPIC_DEFAULT_OPUS_MODEL".to_string(),
            "CLAUDE_CODE_OAUTH_TOKEN".to_string(),
            "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST".to_string(),
            "CLAUDE_CODE_ENTRYPOINT".to_string(),
        ]);
        for k in &keys_to_remove {
            env.remove(k);
        }
        vec![]
    } else {
        vec![]
    };

    Ok((env, keys_to_remove, extra_args, provider_capabilities))
}

fn resolve_provider_capabilities(
    provider: &ApiProvider,
    is_native_anthropic: bool,
) -> ProviderRuntimeCapabilities {
    if is_native_anthropic {
        return ProviderRuntimeCapabilities::native_anthropic();
    }

    let supports_partial_messages = provider_partial_messages_override(provider)
        .unwrap_or_else(|| provider.api_format.eq_ignore_ascii_case("anthropic"));
    let supports_thinking_effort = provider.api_format.eq_ignore_ascii_case("anthropic");

    ProviderRuntimeCapabilities {
        is_native_anthropic: false,
        supports_partial_messages,
        supports_thinking_effort,
    }
}

fn provider_partial_messages_override(provider: &ApiProvider) -> Option<bool> {
    provider
        .extra_env
        .as_ref()
        .and_then(|extra| extra.get(PARTIAL_MESSAGES_OVERRIDE_ENV))
        .and_then(|value| parse_bool_override(value))
}

fn parse_bool_override(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn redacted_env_for_log(env: &HashMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .map(|(key, value)| {
            let key_upper = key.to_ascii_uppercase();
            let should_redact = key_upper.contains("KEY")
                || key_upper.contains("TOKEN")
                || key_upper.contains("AUTH")
                || key_upper.contains("SECRET")
                || key_upper.contains("PASSWORD")
                || key_upper.contains("PROXY");
            (
                key.clone(),
                if should_redact {
                    "[REDACTED]".to_string()
                } else {
                    value.clone()
                },
            )
        })
        .collect()
}

/// Normalize a UI model id to the CLI-expected model name.
///
/// The frontend already maps its `-1m` UI ids to the CLI's `[1m]` form
/// (see api-provider.ts CLI_MODEL_MAP) before the id reaches Rust, so standard
/// and 1M Opus variants both pass through unchanged. Kept as a seam in case
/// future models need backend-side rewriting.
fn normalize_cli_model_id(model: &str) -> String {
    model.to_string()
}

#[cfg(test)]
mod provider_capability_tests {
    use super::{
        normalize_cli_model_id, parse_bool_override, redacted_env_for_log,
        resolve_provider_capabilities, ApiProvider, ModelMapping,
        PARTIAL_MESSAGES_OVERRIDE_ENV,
    };
    use std::collections::HashMap;

    fn provider(
        base_url: &str,
        preset: Option<&str>,
        api_format: &str,
        extra_env: Option<HashMap<String, String>>,
    ) -> ApiProvider {
        ApiProvider {
            id: "p1".to_string(),
            name: "Provider".to_string(),
            base_url: base_url.to_string(),
            api_format: api_format.to_string(),
            api_key: Some("key".to_string()),
            model_mappings: vec![ModelMapping {
                tier: "sonnet".to_string(),
                provider_model: "model".to_string(),
            }],
            extra_env,
            proxy_url: None,
            preset: preset.map(str::to_string),
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn native_anthropic_always_supports_partial_messages() {
        let p = provider("https://api.anthropic.com", None, "anthropic", None);
        let caps = resolve_provider_capabilities(&p, true);
        assert!(caps.is_native_anthropic);
        assert!(caps.supports_partial_messages);
        assert!(caps.supports_thinking_effort);
    }

    #[test]
    fn normalize_cli_model_id_passes_models_through_unchanged() {
        // Standard Opus passes through; the 1M form already arrives in `[1m]`
        // shape from the frontend, so it is also untouched.
        assert_eq!(
            normalize_cli_model_id("claude-opus-4-8"),
            "claude-opus-4-8"
        );
        assert_eq!(
            normalize_cli_model_id("claude-opus-4-8[1m]"),
            "claude-opus-4-8[1m]"
        );
        assert_eq!(normalize_cli_model_id("glm-5"), "glm-5");
    }

    #[test]
    fn anthropic_format_providers_default_to_partial_messages() {
        let p = provider(
            "https://dashscope.aliyuncs.com/apps/anthropic",
            Some("qwen"),
            "anthropic",
            None,
        );
        let caps = resolve_provider_capabilities(&p, false);
        assert!(!caps.is_native_anthropic);
        assert!(caps.supports_partial_messages);
        assert!(caps.supports_thinking_effort);
    }

    #[test]
    fn openai_format_providers_do_not_get_claude_partial_messages() {
        let p = provider("https://example.com/v1", None, "openai", None);
        let caps = resolve_provider_capabilities(&p, false);
        assert!(!caps.supports_partial_messages);
        assert!(!caps.supports_thinking_effort);
    }

    #[test]
    fn explicit_partial_messages_override_wins_for_non_native_provider() {
        let mut extra = HashMap::new();
        extra.insert(
            PARTIAL_MESSAGES_OVERRIDE_ENV.to_string(),
            "false".to_string(),
        );
        let p = provider(
            "https://openrouter.ai/api",
            Some("openrouter"),
            "anthropic",
            Some(extra),
        );
        let caps = resolve_provider_capabilities(&p, false);
        assert!(!caps.supports_partial_messages);
        assert!(caps.supports_thinking_effort);

        let mut extra = HashMap::new();
        extra.insert(
            PARTIAL_MESSAGES_OVERRIDE_ENV.to_string(),
            "true".to_string(),
        );
        let p = provider(
            "https://unknown.example.com",
            None,
            "anthropic",
            Some(extra),
        );
        let caps = resolve_provider_capabilities(&p, false);
        assert!(caps.supports_partial_messages);
        assert!(caps.supports_thinking_effort);
    }

    #[test]
    fn bool_override_parser_accepts_common_values() {
        assert_eq!(parse_bool_override("1"), Some(true));
        assert_eq!(parse_bool_override("on"), Some(true));
        assert_eq!(parse_bool_override("false"), Some(false));
        assert_eq!(parse_bool_override("OFF"), Some(false));
        assert_eq!(parse_bool_override("maybe"), None);
    }

    #[test]
    fn env_log_redacts_secrets_but_keeps_routing_context() {
        let env = HashMap::from([
            ("ANTHROPIC_API_KEY".to_string(), "sk-real".to_string()),
            (
                "ANTHROPIC_BASE_URL".to_string(),
                "https://api.example.com".to_string(),
            ),
            (
                "https_proxy".to_string(),
                "http://user:pass@127.0.0.1:7890".to_string(),
            ),
        ]);
        let redacted = redacted_env_for_log(&env);
        assert_eq!(
            redacted.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            redacted.get("https_proxy").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            redacted.get("ANTHROPIC_BASE_URL").map(String::as_str),
            Some("https://api.example.com")
        );
    }
}

/// Find the JSONL file for a given session UUID by scanning ~/.claude/projects/*/.
/// Returns the path if found, None otherwise.
/// Validates that session_id looks like a UUID to prevent path traversal.
fn find_session_jsonl(session_id: &str) -> Option<std::path::PathBuf> {
    // Reject non-UUID session IDs to prevent path traversal (e.g. "../../../etc/passwd")
    if uuid::Uuid::parse_str(session_id).is_err() {
        log::warn!(
            "[TOKENICODE] find_session_jsonl: rejecting non-UUID session_id: {}",
            session_id
        );
        return None;
    }

    let home = dirs::home_dir()?;
    let claude_projects = home.join(".claude").join("projects");
    if !claude_projects.exists() {
        return None;
    }

    let target_filename = format!("{}.jsonl", session_id);
    if let Ok(entries) = std::fs::read_dir(&claude_projects) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                let candidate = entry.path().join(&target_filename);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Strip thinking and redacted_thinking blocks from a session's JSONL file.
/// This is used before resuming a session with a different model, because the
/// new model cannot verify the old model's cryptographic thinking signatures
/// and will reject the request with a 400 error.
///
/// Returns Ok(blocks_stripped) on success, or Err with a description on failure.
/// The caller should NOT block the session resume on failure — let the auto-retry
/// path handle it as a safety net.
fn strip_thinking_blocks_from_session(session_id: &str) -> Result<usize, String> {
    use std::io::{BufRead, Write};

    let jsonl_path = find_session_jsonl(session_id)
        .ok_or_else(|| format!("Session JSONL not found for id: {}", session_id))?;

    log::info!(
        "[TOKENICODE] strip_thinking_blocks: processing {:?}",
        jsonl_path
    );

    // Read all lines
    let file =
        std::fs::File::open(&jsonl_path).map_err(|e| format!("Failed to open JSONL: {}", e))?;
    let reader = std::io::BufReader::new(file);
    let lines: Vec<String> = reader
        .lines()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Failed to read JSONL: {}", e))?;

    let mut total_stripped = 0usize;
    let mut modified_lines = Vec::with_capacity(lines.len());

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            modified_lines.push(line);
            continue;
        }

        match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(mut json_line) => {
                // Look for assistant messages with content arrays.
                // Format: {"type":"assistant","message":{"role":"assistant","content":[...]}}
                // Thinking blocks only appear at this level — tool_result content arrays
                // contain tool output, not model thinking.
                if let Some(stripped) = strip_thinking_from_value(&mut json_line) {
                    total_stripped += stripped;
                }
                modified_lines.push(serde_json::to_string(&json_line).unwrap_or(line));
            }
            Err(_) => {
                // Not valid JSON — keep the line as-is
                modified_lines.push(line);
            }
        }
    }

    if total_stripped > 0 {
        // Backup the original file before overwriting
        let backup_path = jsonl_path.with_extension("jsonl.bak");
        if let Err(e) = std::fs::copy(&jsonl_path, &backup_path) {
            log::warn!(
                "[TOKENICODE] strip_thinking_blocks: backup failed ({}) — proceeding anyway",
                e
            );
        }

        // Write the cleaned JSONL via temp file + platform-specific replace.
        let tmp_path = jsonl_path.with_extension("jsonl.tmp");
        let mut tmp_file = std::fs::File::create(&tmp_path)
            .map_err(|e| format!("Failed to create temp file: {}", e))?;
        for line in &modified_lines {
            writeln!(tmp_file, "{}", line)
                .map_err(|e| format!("Failed to write temp file: {}", e))?;
        }
        tmp_file
            .flush()
            .map_err(|e| format!("Failed to flush temp file: {}", e))?;
        // Drop the file handle before rename — on Windows, an open handle
        // can prevent rename from succeeding.
        drop(tmp_file);

        // On Unix, rename() atomically replaces the target — no data loss window.
        // On Windows, rename() cannot overwrite an existing file, so we use a
        // two-step approach with rollback from backup on failure.
        #[cfg(not(target_os = "windows"))]
        {
            std::fs::rename(&tmp_path, &jsonl_path)
                .map_err(|e| format!("Failed to rename temp file: {}", e))?;
        }
        #[cfg(target_os = "windows")]
        {
            let replace_result = (|| -> std::io::Result<()> {
                // Try std::fs::rename first — works if target doesn't exist
                if std::fs::rename(&tmp_path, &jsonl_path).is_ok() {
                    return Ok(());
                }
                // Fallback: backup old file, rename new, rollback on failure
                let win_backup = jsonl_path.with_extension("jsonl.wbak");
                let _ = std::fs::remove_file(&win_backup);
                std::fs::rename(&jsonl_path, &win_backup)?;
                if let Err(e) = std::fs::rename(&tmp_path, &jsonl_path) {
                    // Rollback: restore original file
                    let _ = std::fs::rename(&win_backup, &jsonl_path);
                    return Err(e);
                }
                let _ = std::fs::remove_file(&win_backup);
                Ok(())
            })();
            replace_result.map_err(|e| format!("Failed to replace JSONL on Windows: {}", e))?;
        }

        log::info!(
            "[TOKENICODE] strip_thinking_blocks: stripped {} thinking blocks from {:?}",
            total_stripped, jsonl_path
        );
    } else {
        log::debug!(
            "[TOKENICODE] strip_thinking_blocks: no thinking blocks found in {:?}",
            jsonl_path
        );
    }

    Ok(total_stripped)
}

/// Strip thinking/redacted_thinking content blocks from a JSON value's message.content array.
/// Returns the number of blocks stripped, or None if nothing was modified.
fn strip_thinking_from_value(value: &mut serde_json::Value) -> Option<usize> {
    let mut stripped = 0usize;

    // Look for message.content array (assistant messages)
    if let Some(message) = value.get_mut("message") {
        if let Some(content) = message.get_mut("content") {
            if let Some(arr) = content.as_array_mut() {
                let before_len = arr.len();
                arr.retain(|item| {
                    item.get("type")
                        .and_then(|t| t.as_str())
                        .map_or(true, |t| t != "thinking" && t != "redacted_thinking")
                });
                stripped += before_len - arr.len();
            }
        }
    }

    if stripped > 0 {
        Some(stripped)
    } else {
        None
    }
}

/// Phase 4 §5.4 (S10): write a per-session MCP config scratch file so the
/// CLI's `--strict-mcp-config` doesn't strip the user's configured servers.
///
/// Reads `~/.claude.json`, extracts the `mcpServers` object, and writes
/// `{"mcpServers": {...}}` into `~/.tokenicode/mcp-session-<stdin_id>.json`.
/// Returns `None` when there are no servers to carry over (or on I/O error).
fn build_mcp_scratch_config(stdin_id: &str) -> Option<std::path::PathBuf> {
    let home = dirs::home_dir()?;
    let claude_json = home.join(".claude.json");
    let raw = std::fs::read_to_string(&claude_json).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;

    // Tolerate the double-nested mcpServers.mcpServers shape the frontend
    // already auto-fixes; prefer the outer layer when present.
    let mut servers = value
        .get("mcpServers")
        .cloned()
        .unwrap_or(serde_json::Value::Object(Default::default()));
    if let Some(inner) = servers.get("mcpServers").cloned() {
        if inner.is_object() {
            servers = inner;
        }
    }

    // No servers → skip --mcp-config entirely (CLI starts faster).
    match &servers {
        serde_json::Value::Object(m) if m.is_empty() => return None,
        serde_json::Value::Object(_) => {}
        _ => return None,
    }

    let dir = home.join(".tokenicode");
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let path = dir.join(format!(
        "mcp-session-{}.json",
        safe_stdin_for_path(stdin_id)
    ));
    let payload = serde_json::json!({ "mcpServers": servers });
    std::fs::write(&path, serde_json::to_string_pretty(&payload).ok()?).ok()?;
    Some(path)
}

fn safe_stdin_for_path(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Remove the per-session MCP scratch file written by `build_mcp_scratch_config`.
/// Called after the CLI process exits so `~/.tokenicode/` doesn't accumulate
/// stale files across sessions.
fn cleanup_mcp_scratch_config(stdin_id: &str) {
    if let Some(home) = dirs::home_dir() {
        let path = home.join(".tokenicode").join(format!(
            "mcp-session-{}.json",
            safe_stdin_for_path(stdin_id)
        ));
        let _ = std::fs::remove_file(&path);
    }
}

#[tauri::command]
async fn start_claude_session(
    app: AppHandle,
    state: State<'_, ProcessManager>,
    stdin_mgr: State<'_, StdinManager>,
    bypass_modes: State<'_, BypassModeMap>,
    path_access: State<'_, PathAccessManager>,
    params: StartSessionParams,
) -> Result<SessionInfo, String> {
    // Phase 3 §3.1: register the per-session cwd as a fixed path-access root
    // so all file commands running in this working directory are allowed.
    path_access
        .register_cwd(std::path::Path::new(&params.cwd))
        .await;
    let session_id = params
        .session_id
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    // Clean up any existing process with the same session_id
    stdin_mgr.remove(&session_id).await;
    state.remove(&session_id).await;
    bypass_modes.remove(&session_id).await;

    log::info!(
        "[TOKENICODE] start_claude_session: id={} cwd={} model={:?} provider={:?} resume={} mode={:?} thinking={:?} prompt_len={} images={}",
        session_id,
        params.cwd,
        params.model,
        params.provider_id,
        params.resume_session_id.is_some(),
        params.permission_mode,
        params.thinking_level,
        params.prompt.len(),
        params.images.as_ref().map_or(0, |v| v.len())
    );

    // Use persistent stream-json input mode instead of per-message -p mode.
    // This keeps the CLI process alive so slash commands (/rewind, /compact, /cost, etc.) work.
    let mut args = vec![
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        "--replay-user-messages".to_string(),
        // Skip global MCP servers from ~/.claude.json to avoid slow cold start.
        // MCP servers (chrome-devtools, codex, gemini, pencil etc.) add 20-30s startup
        // overhead as each must initialize before the CLI accepts input.
        // Phase 4 §5.4 (S10): pair with a per-session scratch config so the
        // user's configured servers remain available (see below).
        "--strict-mcp-config".to_string(),
    ];

    // Phase 4 §5.4 (S10): build a per-session MCP scratch config file.
    // The CLI is spawned with --strict-mcp-config to exclude global MCP
    // servers from ~/.claude.json (they'd slow cold start by 20-30 seconds).
    // BUT users also need their explicitly-configured MCP servers available
    // inside the session. Solution: write the mcpServers block from
    // ~/.claude.json into a scratch file at ~/.tokenicode/mcp-session-<id>.json
    // and pass it via --mcp-config. Cleaned up on process exit.
    let mcp_scratch_path = build_mcp_scratch_config(&session_id);
    if let Some(ref scratch) = mcp_scratch_path {
        args.push("--mcp-config".to_string());
        args.push(scratch.to_string_lossy().to_string());
        log::debug!(
            "[TOKENICODE] MCP scratch config for {}: {:?}",
            session_id, scratch
        );
    }

    // Model switch: strip thinking blocks from the session JSONL before resuming.
    // When switching models, the old model's cryptographic thinking signatures in the
    // JSONL cause the new model to reject the request (400 error). Stripping them
    // preserves the conversation text while removing the invalid signatures.
    // This is best-effort: failure is logged but does NOT block the resume attempt.
    // The auto-retry path in useStreamProcessor.ts will catch any remaining errors.
    if params.model_switch.unwrap_or(false) {
        if let Some(ref resume_id) = params.resume_session_id {
            match strip_thinking_blocks_from_session(resume_id) {
                Ok(n) => log::info!("[TOKENICODE] model_switch: stripped {} thinking blocks before resume", n),
                Err(e) => log::warn!("[TOKENICODE] model_switch: thinking-block strip failed ({}), attempting resume anyway", e),
            }
        }
    }

    // Resume an existing CLI session if requested
    if let Some(ref resume_id) = params.resume_session_id {
        args.push("--resume".to_string());
        args.push(resume_id.clone());
    }

    if let Some(ref model) = params.model {
        args.push("--model".to_string());
        args.push(normalize_cli_model_id(model));
    }

    if let Some(ref tools) = params.allowed_tools {
        for tool in tools {
            args.push("--allowedTools".to_string());
            args.push(tool.clone());
        }
    }

    // Permission mode: all modes use --permission-prompt-tool stdio so the CLI
    // routes user interactions (AskUserQuestion, ExitPlanMode) via control_request.
    // In bypassPermissions mode the CLI auto-approves tool permissions internally
    // (zero overhead) but still sends control_requests for user interactions.
    let permission_mode = params.permission_mode.as_deref().unwrap_or("default");
    args.push("--permission-mode".to_string());
    args.push(permission_mode.to_string());
    args.push("--permission-prompt-tool".to_string());
    args.push("stdio".to_string());

    // Extended thinking + effort level
    let thinking_level = params.thinking_level.as_deref().unwrap_or("high");
    if thinking_level == "off" {
        // Explicitly disable thinking — CLI defaults to enabled, so we must pass false
        args.push("--settings".to_string());
        args.push(r#"{"alwaysThinkingEnabled":false}"#.to_string());
    } else {
        args.push("--settings".to_string());
        args.push(r#"{"alwaysThinkingEnabled":true}"#.to_string());
    }

    // Resolve claude binary — it may not be on the default PATH
    let claude_bin = find_claude_binary().unwrap_or_else(|| {
        #[cfg(target_os = "windows")]
        {
            "claude.cmd".to_string()
        }
        #[cfg(not(target_os = "windows"))]
        {
            "claude".to_string()
        }
    });

    // Build an enriched PATH for the child process
    let enriched_path = build_enriched_path();

    // Resolve provider environment variables from provider_id.
    // ProviderRuntimeCapabilities keeps native-only env vars separate from
    // partial-message streaming support. Some Anthropic-compatible providers
    // support partial text/thinking deltas even though they are not the native
    // api.anthropic.com endpoint.
    let (mut resolved_env, inherited_keys_to_remove, provider_extra_args, provider_caps) =
        resolve_provider_env(params.provider_id.as_deref())?;

    // Append provider-specific CLI args (e.g. --setting-sources project,local)
    args.extend(provider_extra_args);

    // Keep partial text/thinking deltas for known-compatible providers; degrade
    // explicitly for unknown providers that may reject the partial-message path.
    if !provider_caps.supports_partial_messages {
        if let Some(idx) = args.iter().position(|a| a == "--include-partial-messages") {
            args.remove(idx);
        }
        log::info!(
            "[TOKENICODE] partial streaming disabled for provider {:?} (unsupported/unknown capability)",
            params.provider_id
        );
    } else if !provider_caps.is_native_anthropic {
        log::debug!(
            "[TOKENICODE] partial streaming enabled for provider {:?}",
            params.provider_id
        );
    }

    // Apply effort level for non-off thinking levels.
    // Native Claude keeps the existing env path. Anthropic-format API
    // providers use the CLI's public --effort flag so the setting can reach
    // provider-routed sessions without enabling native-only env side effects.
    if thinking_level != "off" && provider_caps.is_native_anthropic {
        resolved_env.insert(
            "CLAUDE_CODE_EFFORT_LEVEL".to_string(),
            thinking_level.to_string(),
        );
    } else if thinking_level != "off" && provider_caps.supports_thinking_effort {
        args.push("--effort".to_string());
        args.push(thinking_level.to_string());
    }

    // Raise the per-turn output token cap from the CLI default (32K) to 64K.
    // NEW-N (v3 §4.3): CLAUDE_CODE_MAX_OUTPUT_TOKENS=64000 confuses some
    // third-party providers (their underlying models cap lower and they
    // reject the request with 400). Keep this Anthropic-native only; users
    // on third-party providers can still override via provider extra_env.
    if provider_caps.is_native_anthropic {
        resolved_env
            .entry("CLAUDE_CODE_MAX_OUTPUT_TOKENS".to_string())
            .or_insert_with(|| "64000".to_string());
    }

    // Enable CLI-managed file checkpoints for rewind functionality.
    // C8: SDK file checkpointing is an Anthropic-specific CLI feature — it
    // requires --replay-user-messages which third-party providers don't
    // reliably support.
    if provider_caps.is_native_anthropic {
        resolved_env.insert(
            "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING".to_string(),
            "1".to_string(),
        );
    }

    // For models with a 1M context window (explicit Opus 1M variants such as
    // `claude-opus-4-8[1m]` / `claude-opus-4-6[1m]`, MiMo v2 Pro, etc.), override
    // the auto-compact threshold so Claude Code doesn't compact prematurely. The
    // CLI's internal model map may only know ~200K for some of these models; this
    // env var directly sets the compact window. Standard 200K variants (e.g.
    // `claude-opus-4-8`) deliberately do not match.
    if let Some(model_name) = params.model.as_deref() {
        let m = model_name.to_lowercase();
        let is_1m_model = m.contains("mimo")
            || m.contains("[1m]")
            || m.ends_with("-1m");
        if is_1m_model {
            resolved_env.insert(
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW".to_string(),
                "1000000".to_string(),
            );
            log::debug!(
                "[TOKENICODE] Set CLAUDE_CODE_AUTO_COMPACT_WINDOW=1000000 for model {}",
                model_name
            );
        }
    }

    // On Windows, disable MSYS2/Git Bash automatic path conversion.
    // Without this, MSYS2 converts Windows paths (e.g. F:\秀\input\file.xlsx)
    // to Unix-style paths (/f/秀/input/file.xlsx), which breaks file operations
    // especially with non-ASCII (Chinese) characters in paths.
    #[cfg(target_os = "windows")]
    {
        resolved_env
            .entry("MSYS_NO_PATHCONV".to_string())
            .or_insert_with(|| "1".to_string());
        resolved_env
            .entry("MSYS2_ARG_CONV_EXCL".to_string())
            .or_insert_with(|| "*".to_string());
    }

    // On Windows, auto-detect git-bash and inject CLAUDE_CODE_GIT_BASH_PATH
    // so Claude Code CLI can find bash.exe without user manual configuration.
    #[cfg(target_os = "windows")]
    {
        if !resolved_env.contains_key("CLAUDE_CODE_GIT_BASH_PATH") {
            if let Some(bash_path) = find_git_bash() {
                resolved_env.insert("CLAUDE_CODE_GIT_BASH_PATH".to_string(), bash_path);
            } else {
                // git-bash is a hard requirement for Claude Code on Windows.
                // Fail fast with a clear error instead of spawning and getting a silent exit.
                return Err("Claude Code requires Git Bash on Windows.\n\
                     Please reinstall Claude Code via Settings to auto-install Git,\n\
                     or install Git for Windows manually: https://git-scm.com/downloads/win"
                    .to_string());
            }
        }
    }

    // Auto-detect and inject proxy env vars into CLI subprocess.
    // GUI apps launched from Finder/Dock don't inherit shell proxy settings.
    // Detection order: login shell > macOS system proxy > local port probing.
    #[cfg(not(target_os = "windows"))]
    {
        let proxy_env = login_shell_proxy_env();
        for (k, v) in proxy_env {
            if !resolved_env.contains_key(k) && std::env::var(k).is_err() {
                resolved_env.insert(k.clone(), v.clone());
            }
        }
    }

    // If still no proxy env vars, try system proxy + port probing
    {
        let has_proxy = resolved_env.keys().any(|k| {
            let kl = k.to_lowercase();
            kl == "https_proxy" || kl == "http_proxy" || kl == "all_proxy"
        });
        if !has_proxy {
            // resolve_proxy_url checks: process env > system proxy > login shell > port probing
            if let Some(url) = resolve_proxy_url() {
                for key in &["https_proxy", "http_proxy", "HTTPS_PROXY", "HTTP_PROXY"] {
                    resolved_env.insert(key.to_string(), url.clone());
                }
                if url.starts_with("socks") {
                    resolved_env.insert("all_proxy".to_string(), url.clone());
                    resolved_env.insert("ALL_PROXY".to_string(), url.clone());
                }
            }
        }
    }

    // On Windows, .cmd/.bat files must be launched via cmd /C
    #[cfg(target_os = "windows")]
    let mut child = {
        // Helper: build and spawn a Command for the given binary
        let spawn_win = |bin: &str| {
            let needs_cmd = bin.ends_with(".cmd")
                || bin.ends_with(".bat")
                || (!bin.contains('\\') && !bin.contains('/') && !bin.contains('.'));
            let mut cmd = if needs_cmd {
                let mut c = Command::new("cmd");
                c.arg("/C").arg(bin);
                c
            } else {
                Command::new(bin)
            };
            cmd.args(&args)
                .current_dir(&params.cwd)
                .env("PATH", &enriched_path)
                .env_remove("CLAUDECODE");
            for key in &inherited_keys_to_remove {
                cmd.env_remove(key);
            }
            for (key, value) in &resolved_env {
                cmd.env(key, value);
            }
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .creation_flags(0x08000000)
                .spawn()
        };

        match spawn_win(&claude_bin) {
            Ok(c) => c,
            Err(e) if e.raw_os_error() == Some(193) => {
                // Error 193: not a valid Win32 application — binary is corrupt.
                // Delete the exact file that failed (covers both ~/.claude/local/
                // and npm-global paths) and fall back to the next candidate.
                log::warn!("error 193 on '{}', cleaning up and retrying...", claude_bin);
                remove_corrupt_claude_exe(&claude_bin);
                let alt_bin = find_claude_binary().unwrap_or_else(|| "claude.cmd".to_string());
                if alt_bin == claude_bin {
                    return Err(format!(
                        "Failed to spawn claude (tried '{}'): {}",
                        claude_bin, e
                    ));
                }
                log::info!("Retrying with alternative: {}", alt_bin);
                spawn_win(&alt_bin).map_err(|e2| {
                    format!(
                        "Failed to spawn claude (tried '{}' then '{}'): {}",
                        claude_bin, alt_bin, e2
                    )
                })?
            }
            Err(e) => {
                return Err(format!(
                    "Failed to spawn claude (tried '{}'): {}",
                    claude_bin, e
                ));
            }
        }
    };
    #[cfg(not(target_os = "windows"))]
    let mut child = {
        let spawn_unix = |bin: &str| -> std::io::Result<tokio::process::Child> {
            let mut cmd = Command::new(bin);
            cmd.args(&args)
                .current_dir(&params.cwd)
                .env("PATH", &enriched_path)
                // Clear CLAUDECODE env var so the CLI doesn't refuse to start
                // when TOKENICODE itself is launched from within a Claude Code session.
                .env_remove("CLAUDECODE");
            // Clear inherited ANTHROPIC_* env vars that conflict with our overrides
            for key in &inherited_keys_to_remove {
                cmd.env_remove(key);
            }
            // Inject custom API provider env vars
            for (key, value) in &resolved_env {
                cmd.env(key, value);
            }
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        };

        match spawn_unix(&claude_bin) {
            Ok(c) => c,
            Err(e) if e.raw_os_error() == Some(13) => {
                // EACCES
                // Permission denied — attempt to fix execute permission and retry.
                log::warn!(
                    "EACCES on '{}', attempting chmod +x and retrying...",
                    claude_bin
                );
                let path = std::path::Path::new(&claude_bin);
                let fixed = (|| -> Result<(), std::io::Error> {
                    use std::os::unix::fs::PermissionsExt;
                    let metadata = std::fs::metadata(path)?;
                    let mut perms = metadata.permissions();
                    perms.set_mode(perms.mode() | 0o755);
                    std::fs::set_permissions(path, perms)?;
                    Ok(())
                })();
                if let Err(chmod_err) = fixed {
                    log::error!("chmod +x failed: {}", chmod_err);
                    return Err(format!(
                        "Failed to spawn claude (tried '{}', permission denied, chmod fix also failed: {}): {}",
                        claude_bin, chmod_err, e
                    ));
                }
                log::info!("chmod +x succeeded, retrying spawn...");
                spawn_unix(&claude_bin).map_err(|e2| {
                    format!(
                        "Failed to spawn claude (tried '{}', retried after chmod +x): {}",
                        claude_bin, e2
                    )
                })?
            }
            Err(e) if e.raw_os_error() == Some(88) || e.raw_os_error() == Some(8) => {
                // ENOEXEC (88 on macOS, 8 on Linux) — Malformed binary.
                // Delete the corrupt binary and try to find an alternative.
                log::warn!(
                    "ENOEXEC on '{}' (malformed binary), cleaning up and retrying...",
                    claude_bin
                );
                if let Some(cli_dir) = cli_download_dir() {
                    let suspect = cli_dir.join("claude");
                    if suspect.exists() {
                        let _ = std::fs::remove_file(&suspect);
                        log::warn!("Removed corrupt binary: {:?}", suspect);
                    }
                }
                let alt_bin = find_claude_binary().unwrap_or_else(|| "claude".to_string());
                if alt_bin == claude_bin {
                    return Err(format!(
                        "Failed to spawn claude (tried '{}', binary is malformed/corrupt — \
                         please reinstall CLI from Settings): {}",
                        claude_bin, e
                    ));
                }
                log::info!("Retrying with alternative: {}", alt_bin);
                spawn_unix(&alt_bin).map_err(|e2| {
                    format!(
                        "Failed to spawn claude (tried '{}' then '{}'): {}",
                        claude_bin, alt_bin, e2
                    )
                })?
            }
            Err(e) => {
                return Err(format!(
                    "Failed to spawn claude (tried '{}'): {}",
                    claude_bin, e
                ));
            }
        }
    };

    let pid = child.id().unwrap_or(0);
    log::info!(
        "[TOKENICODE] CLI spawned: pid={}, bin={}, permission_mode={}",
        pid, claude_bin, permission_mode
    );
    log::info!("[TOKENICODE] args: {:?}", &args);
    log::debug!("[TOKENICODE] PATH: {}", &enriched_path);
    log::info!(
        "[TOKENICODE] resolved_env: {:?}",
        redacted_env_for_log(&resolved_env)
    );
    log::info!("[TOKENICODE] cwd: {}", &params.cwd);

    // Capture stdin and store in StdinManager for sending follow-up messages
    let stdin = child.stdin.take().ok_or("Failed to capture stdin")?;
    stdin_mgr.insert(session_id.clone(), stdin).await;

    let stdout = child.stdout.take().ok_or("Failed to capture stdout")?;
    let stderr = child.stderr.take().ok_or("Failed to capture stderr")?;

    let sid = session_id.clone();

    // ── Spawn child waiter task — owns the child process ──
    //
    // The waiter task's sole purpose is to **own the child process** and
    // provide a kill channel for kill_session. It does NOT emit process_exit
    // or do any cleanup — those responsibilities belong to the stdout reader,
    // because stdout EOF is naturally time-ordered after all stream messages
    // have been drained, whereas child.wait() can return BEFORE the stdout
    // reader has finished processing the last buffered lines (race!).
    //
    //   1. child.wait() returns naturally → child exited on its own.
    //      stdout will close, stdout_reader will hit EOF, THAT emits
    //      process_exit. The waiter simply ends, silent.
    //   2. kill_rx fires → kill_session was called. We start_kill the child,
    //      wait for reap, then end silently. stdout reader will see EOF.
    let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let waiter_sid = sid.clone();
        tokio::spawn(async move {
            let mut child = child;
            tokio::select! {
                status = child.wait() => {
                    log::info!(
                        "[TOKENICODE] child naturally exited for {}: code={:?} (stdout reader will emit process_exit)",
                        waiter_sid,
                        status.as_ref().ok().and_then(|s| s.code())
                    );
                }
                _ = kill_rx => {
                    log::info!("[TOKENICODE] kill signal received for {} — killing child", waiter_sid);
                    if let Err(e) = child.start_kill() {
                        log::error!("[TOKENICODE] start_kill failed for {}: {}", waiter_sid, e);
                    }
                    // Wait for child to actually die, then stdout reader will
                    // see EOF and do the ProcessExit + cleanup.
                    let _ = child.wait().await;
                }
            }
        });
    }

    let exit_notify = Arc::new(tokio::sync::Notify::new());

    state
        .insert(
            sid.clone(),
            ManagedProcess {
                session_id: sid.clone(),
                pid,
                kill_tx: Some(kill_tx),
                exit_notify: exit_notify.clone(),
            },
        )
        .await;

    // Spawn stdout reader — streams NDJSON to frontend, intercepts control_request
    let app_clone = app.clone();
    let sid_clone = sid.clone();
    let stdin_clone = stdin_mgr.inner().clone();
    let exit_notify_clone = exit_notify.clone();
    let state_clone = state.inner().clone();
    let stdin_mgr_clone = stdin_mgr.inner().clone();
    let bypass_modes_clone = bypass_modes.inner().clone();
    let bypass_flag = bypass_modes
        .register(&sid, permission_mode == "bypassPermissions")
        .await;
    let bypass_flag_for_reader = bypass_flag.clone();
    tokio::spawn(async move {
        let stream_event = format!("claude:stream:{}", sid_clone);
        // Use a large buffer (1MB) to efficiently read large NDJSON lines from Claude CLI.
        // Default 8KB buffer causes thousands of syscalls for large outputs (e.g. 24.8MB PDF),
        // which stalls on Windows pipes. 1MB buffer reduces syscalls by ~125x.
        let reader = BufReader::with_capacity(1024 * 1024, stdout);
        let mut lines = reader.lines();
        let mut line_count: u64 = 0;
        let mut emit_fail_count: u32 = 0;
        let spawn_time = std::time::Instant::now();
        loop {
            let line = match lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => break, // normal EOF
                Err(e) => {
                    log::error!(
                        "[TOKENICODE:CRITICAL] stdout read error after {} lines: {}",
                        line_count, e
                    );
                    break;
                }
            };
            line_count += 1;
            // Log first 10 lines with timing to diagnose startup delay
            if line_count <= 10 {
                let elapsed = spawn_time.elapsed().as_millis();
                // CRITICAL: must clamp to char boundary, otherwise slicing
                // through a multi-byte UTF-8 char (e.g. Chinese punctuation
                // at byte 149-152) panics the entire stdout reader task,
                // killing the stream pipeline while CLI is still alive.
                let end = if line.len() > 150 {
                    let mut i = 150;
                    while i > 0 && !line.is_char_boundary(i) {
                        i -= 1;
                    }
                    i
                } else {
                    line.len()
                };
                let preview = &line[..end];
                log::info!(
                    "[TOKENICODE:stdout] #{} @{}ms type={}",
                    line_count,
                    elapsed,
                    serde_json::from_str::<Value>(&line)
                        .ok()
                        .and_then(|v| v.get("type").and_then(|t| t.as_str().map(String::from)))
                        .unwrap_or_else(|| "?".into()),
                );
                // 预览是对话内容，只在 debug 构建里落盘
                log::debug!("[TOKENICODE:stdout] #{} preview={}", line_count, preview);
            }
            // Parse every line as a JSON Value first (avoids serde enum pitfalls)
            let json = match serde_json::from_str::<Value>(&line) {
                Ok(v) => v,
                Err(_) => continue, // skip non-JSON lines
            };

            // Intercept control_request messages for SDK control protocol routing.
            // All modes use --permission-prompt-tool stdio. In bypass mode, we
            // auto-approve tool permissions here (zero frontend overhead) but route
            // user interactions (AskUserQuestion) to the frontend.
            if let Some("control_request") = json.get("type").and_then(|v| v.as_str()) {
                let request_id = json
                    .get("request_id")
                    .or_else(|| json.get("requestId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();

                if let Some(request) = json.get("request") {
                    let subtype = request
                        .get("subtype")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();

                    // Bypass mode: auto-approve everything except user interactions.
                    if bypass_flag_for_reader.load(std::sync::atomic::Ordering::Relaxed) {
                        let tool_name = request
                            .get("tool_name")
                            .or_else(|| request.get("toolName"))
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        if tool_name != "AskUserQuestion" {
                            let mut allow = serde_json::json!({ "behavior": "allow" });
                            if subtype == "can_use_tool" {
                                allow["updatedInput"] = request
                                    .get("input")
                                    .cloned()
                                    .unwrap_or(Value::Object(serde_json::Map::new()));
                                if let Some(id) = request
                                    .get("tool_use_id")
                                    .or_else(|| request.get("toolUseId"))
                                    .and_then(|v| v.as_str())
                                {
                                    allow["toolUseID"] = Value::String(id.to_string());
                                }
                            }
                            let resp = serde_json::json!({
                                "type": "control_response",
                                "response": { "subtype": "success", "request_id": request_id, "response": allow }
                            });
                            let _ = stdin_clone.send(&sid_clone, &resp.to_string()).await;
                            continue;
                        }
                        // AskUserQuestion: fall through to frontend routing
                    }

                    match subtype {
                        "can_use_tool" => {
                            let tool_name = request
                                .get("tool_name")
                                .or_else(|| request.get("toolName"))
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string();
                            let input = request.get("input").cloned().unwrap_or(Value::Null);
                            let description = request
                                .get("description")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                            let tool_use_id = request
                                .get("tool_use_id")
                                .or_else(|| request.get("toolUseId"))
                                .and_then(|v| v.as_str())
                                .map(String::from);
                            // P0-1 (#39): forward parent_tool_use_id and agent_id so the
                            // frontend can compute sub-agent depth. Without these, every
                            // sub-agent permission freezes the main input because
                            // resolveAgentId falls back to "main agent" depth 0.
                            let parent_tool_use_id = request
                                .get("parent_tool_use_id")
                                .or_else(|| request.get("parentToolUseId"))
                                .and_then(|v| v.as_str())
                                .map(String::from);
                            let agent_id = request
                                .get("agent_id")
                                .or_else(|| request.get("agentId"))
                                .and_then(|v| v.as_str())
                                .map(String::from);

                            log::info!(
                                "[TOKENICODE] permission request: tool={} request_id={} parent_tool_use_id={:?} agent_id={:?}",
                                tool_name, request_id, parent_tool_use_id, agent_id
                            );

                            // Emit as a special stream message (reuses the working stream channel)
                            let perm_payload = serde_json::json!({
                                "type": "tokenicode_permission_request",
                                "request_id": request_id,
                                "tool_name": tool_name,
                                "input": input,
                                "description": description,
                                "tool_use_id": tool_use_id,
                                "parent_tool_use_id": parent_tool_use_id,
                                "agent_id": agent_id,
                            });
                            let _ = emit_to_frontend(&app_clone, &stream_event, perm_payload);
                            continue; // Don't forward to stream as normal msg
                        }
                        "hook_callback" => {
                            // Auto-allow hook callbacks (TOKENICODE doesn't manage hooks)
                            let auto_resp = serde_json::json!({
                                "type": "control_response",
                                "response": {
                                    "subtype": "success",
                                    "request_id": request_id,
                                    "response": { "behavior": "allow" }
                                }
                            });
                            let _ = stdin_clone.send(&sid_clone, &auto_resp.to_string()).await;
                            continue;
                        }
                        "oauth_token_refresh" => {
                            // Deny oauth_token_refresh — allowing it makes CLI refresh to
                            // an Anthropic OAuth token that overrides the provider's API key.
                            log::warn!("[TOKENICODE] oauth_token_refresh: denying to prevent OAuth override (request_id={})", request_id);
                            let deny_resp = serde_json::json!({
                                "type": "control_response",
                                "response": {
                                    "subtype": "success",
                                    "request_id": request_id,
                                    "response": { "behavior": "deny" }
                                }
                            });
                            let _ = stdin_clone.send(&sid_clone, &deny_resp.to_string()).await;
                            continue;
                        }
                        other => {
                            // Unknown control request subtype — deny by default (P0-4 fix)
                            log::warn!("[TOKENICODE] control_request/{}: denying unknown subtype (request_id={})", other, request_id);
                            let deny_resp = serde_json::json!({
                                "type": "control_response",
                                "response": {
                                    "subtype": "success",
                                    "request_id": request_id,
                                    "response": { "behavior": "deny", "message": format!("Unknown permission type '{}' denied by TOKENICODE", other) }
                                }
                            });
                            let _ = stdin_clone.send(&sid_clone, &deny_resp.to_string()).await;
                            continue;
                        }
                    }
                } else {
                    log::warn!(
                        "[TOKENICODE] control_request missing 'request' field: {}",
                        &line[..line.len().min(200)]
                    );
                    // Auto-allow to avoid blocking CLI
                    let auto_resp = serde_json::json!({
                        "type": "control_response",
                        "response": {
                            "subtype": "success",
                            "request_id": request_id,
                            "response": { "behavior": "allow" }
                        }
                    });
                    let _ = stdin_clone.send(&sid_clone, &auto_resp.to_string()).await;
                    continue;
                }
            }

            // Normal message — forward to frontend stream.
            // For very large messages (e.g. PDF content, large file reads), truncate the
            // content before sending through Tauri IPC to avoid freezing the WebView.
            // Claude CLI already has the full content internally; the frontend only needs
            // a preview for display purposes.
            let json_to_emit = {
                let serialized_len = line.len();
                const MAX_IPC_BYTES: usize = 2 * 1024 * 1024; // 2MB threshold
                if serialized_len > MAX_IPC_BYTES {
                    let mut truncated = json.clone();
                    // Truncate content in tool_result blocks and message content
                    if let Some(content) = truncated.get_mut("content") {
                        truncate_large_content(content, MAX_IPC_BYTES / 2);
                    }
                    if let Some(msg) = truncated.get_mut("message") {
                        if let Some(content) = msg.get_mut("content") {
                            truncate_large_content(content, MAX_IPC_BYTES / 2);
                        }
                    }
                    truncated
                } else {
                    json
                }
            };
            if let Err(e) = emit_to_frontend(&app_clone, &stream_event, json_to_emit) {
                emit_fail_count += 1;
                // Log every 10 failures to avoid flooding stderr when the
                // WebView is unresponsive for a sustained period.
                if emit_fail_count == 1 || emit_fail_count % 10 == 0 {
                    log::warn!(
                        "[TOKENICODE] emit_to_frontend failed (#{emit_fail_count}): {e} — continuing (watchdog will recover user session if needed)"
                    );
                }
                // DO NOT break. Previously we broke after 10 failures, but
                // that caused permanent silent disconnection: subsequent
                // events would never reach the WebView, and the frontend
                // session would stay stuck in 'running' forever. Keep
                // trying — WebView usually recovers quickly, and the
                // frontend watchdog (App.tsx) handles user-facing recovery
                // if the stall persists.
            } else {
                if emit_fail_count > 0 {
                    log::info!(
                        "[TOKENICODE] emit_to_frontend recovered after {} failures",
                        emit_fail_count
                    );
                }
                emit_fail_count = 0;
            }
        }
        // stdout EOF means the child's write end is closed (child exited,
        // naturally or via kill). This is ALWAYS the authoritative signal
        // for process_exit because it guarantees all buffered stream
        // messages have been drained and emitted before the exit event.
        // The child waiter task only provides a kill proxy; it does NOT
        // emit process_exit, to avoid racing with stdout drain.
        log::info!(
            "[TOKENICODE] stdout reader reached EOF for {} after {} lines",
            sid_clone, line_count
        );
        // Emit process_exit on the stream channel (primary detection)
        let _ = emit_to_frontend(
            &app_clone,
            &stream_event,
            serde_json::json!({"type": "process_exit"}),
        );
        // Also emit on the dedicated exit channel (backup detection via onSessionExit)
        let _ = emit_to_frontend(
            &app_clone,
            &format!("claude:exit:{}", sid_clone),
            serde_json::json!(null),
        );
        // Notify frontend that session list may have changed
        let _ = emit_to_frontend(&app_clone, "sessions:changed", serde_json::json!(null));

        // C2 fix: Clean up manager entries for naturally exited process.
        // drop_entry does NOT send kill signal (unlike remove), so it's safe
        // for already-dead processes.
        state_clone.drop_entry(&sid_clone).await;
        stdin_mgr_clone.drop_entry(&sid_clone).await;
        bypass_modes_clone
            .drop_if_current(&sid_clone, &bypass_flag_for_reader)
            .await;

        // Phase 4 §5.4 (S10): remove the per-session MCP scratch config.
        cleanup_mcp_scratch_config(&sid_clone);

        // Signal kill_session that the process has fully exited
        exit_notify_clone.notify_one();
    });

    // Spawn stderr reader
    let app_clone2 = app.clone();
    let sid_clone2 = sid.clone();
    tokio::spawn(async move {
        let reader = BufReader::with_capacity(256 * 1024, stderr);
        let mut lines = reader.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = emit_to_frontend(
                &app_clone2,
                &format!("claude:stderr:{}", sid_clone2),
                serde_json::json!(line),
            );
        }
    });

    // Send the first message via stdin as NDJSON (skip if prompt is empty — pre-warm mode)
    if !params.prompt.is_empty() {
        let first_msg = serde_json::json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": build_user_content(&params.prompt, params.images.as_deref())
            }
        });
        stdin_mgr.send(&sid, &first_msg.to_string()).await?;
    }

    Ok(SessionInfo {
        stdin_id: sid,
        cli_session_id: params.resume_session_id.clone(),
        pid,
        cli_path: claude_bin.clone(),
    })
}

#[tauri::command]
async fn send_stdin(
    stdin_mgr: State<'_, StdinManager>,
    session_id: String,
    message: String,
    images: Option<Vec<ImageAttachment>>,
) -> Result<(), String> {
    // Wrap user text in stream-json NDJSON format
    let json_msg = serde_json::json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": build_user_content(&message, images.as_deref())
        }
    });
    stdin_mgr.send(&session_id, &json_msg.to_string()).await
}

/// 单张内联图片上限（Anthropic API 限制 5MB）。超限或读不到的图片跳过，正文里的路径仍在，
/// 交给 CLI 自己 Read。
const MAX_INLINE_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// API 支持内联的图片类型；svg / bmp / ico 不在列表里，仍只给路径。
fn is_inline_image_media_type(media_type: &str) -> bool {
    matches!(
        media_type,
        "image/jpeg" | "image/png" | "image/gif" | "image/webp"
    )
}

/// 构造 stream-json user message 的 `content`（#105）。
///
/// 没有可内联的图片时返回纯字符串，与旧行为完全一致；有图片时返回
/// `[{type:text}, {type:image, source:{base64}}...]`，让模型直接看到图片，
/// 不依赖 CLI 的 Read 工具（第三方 API / 协议转换层下 Read 常常返不回图片块）。
fn build_user_content(text: &str, images: Option<&[ImageAttachment]>) -> Value {
    use base64::Engine as _;
    let images = match images {
        Some(list) if !list.is_empty() => list,
        _ => return Value::String(text.to_string()),
    };
    let mut blocks: Vec<Value> = Vec::new();
    if !text.trim().is_empty() {
        blocks.push(serde_json::json!({ "type": "text", "text": text }));
    }
    let text_block_count = blocks.len();
    for img in images {
        if !is_inline_image_media_type(&img.media_type) {
            continue;
        }
        let path = std::path::Path::new(&img.path);
        let size = match std::fs::metadata(path) {
            Ok(m) => m.len(),
            Err(_) => continue,
        };
        if size == 0 || size > MAX_INLINE_IMAGE_BYTES {
            log::warn!(
                "[send_stdin] skip inline image {} ({} bytes, limit {})",
                img.path, size, MAX_INLINE_IMAGE_BYTES
            );
            continue;
        }
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(_) => continue,
        };
        blocks.push(serde_json::json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": img.media_type,
                "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
            }
        }));
    }
    if blocks.len() == text_block_count {
        // 没有一张图片成功内联，退回纯字符串
        return Value::String(text.to_string());
    }
    Value::Array(blocks)
}

#[cfg(test)]
mod user_content_tests {
    use super::{build_user_content, ImageAttachment};

    fn tmp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tokenicode-user-content-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn plain_string_without_images() {
        assert_eq!(build_user_content("hi", None), serde_json::json!("hi"));
        assert_eq!(build_user_content("hi", Some(&[])), serde_json::json!("hi"));
    }

    #[test]
    fn inlines_png_as_base64_block() {
        let p = tmp_file("a.png", b"\x89PNG fake");
        let imgs = [ImageAttachment { path: p.to_string_lossy().into(), media_type: "image/png".into() }];
        let v = build_user_content("look", Some(&imgs));
        let arr = v.as_array().expect("array content");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["type"], "text");
        assert_eq!(arr[1]["type"], "image");
        assert_eq!(arr[1]["source"]["media_type"], "image/png");
        assert!(arr[1]["source"]["data"].as_str().unwrap().len() > 0);
    }

    #[test]
    fn skips_unsupported_or_missing_images() {
        let svg = tmp_file("a.svg", b"<svg/>");
        let imgs = [
            ImageAttachment { path: svg.to_string_lossy().into(), media_type: "image/svg+xml".into() },
            ImageAttachment { path: "/definitely/missing.png".into(), media_type: "image/png".into() },
        ];
        assert_eq!(build_user_content("look", Some(&imgs)), serde_json::json!("look"));
    }

    #[test]
    fn omits_empty_text_block() {
        let p = tmp_file("b.jpg", b"jpegdata");
        let imgs = [ImageAttachment { path: p.to_string_lossy().into(), media_type: "image/jpeg".into() }];
        let v = build_user_content("   ", Some(&imgs));
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["type"], "image");
    }
}

#[tauri::command]
async fn send_raw_stdin(
    stdin_mgr: State<'_, StdinManager>,
    session_id: String,
    message: String,
) -> Result<(), String> {
    stdin_mgr.send(&session_id, &message).await
}

/// Respond to a structured permission request from the SDK control protocol.
/// Called by the frontend when the user approves or denies a tool use.
///
/// IMPORTANT: The SDK always sends `updatedInput` with the original tool input when allowing.
/// CLI internally relies on this field. For deny, only `message` is included.
/// Format mirrors exactly what the SDK constructs (from reverse-engineered source).
#[tauri::command]
async fn respond_permission(
    stdin_mgr: State<'_, StdinManager>,
    session_id: String,
    request_id: String,
    allow: bool,
    message: Option<String>,
    tool_use_id: Option<String>,
    updated_input: Option<Value>,
) -> Result<(), String> {
    let mut inner = serde_json::Map::new();
    if allow {
        inner.insert("behavior".into(), Value::String("allow".into()));
        // SDK always includes updatedInput with the original tool input on allow
        inner.insert(
            "updatedInput".into(),
            updated_input.unwrap_or(Value::Object(serde_json::Map::new())),
        );
    } else {
        inner.insert("behavior".into(), Value::String("deny".into()));
        inner.insert(
            "message".into(),
            Value::String(message.unwrap_or_else(|| "User denied this operation".into())),
        );
    }
    if let Some(ref tuid) = tool_use_id {
        inner.insert("toolUseID".into(), Value::String(tuid.clone()));
    }

    log::info!(
        "[TOKENICODE] permission response: session={} request_id={} allow={} tool_use_id={:?}",
        session_id, request_id, allow, tool_use_id
    );
    let resp = serde_json::json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": inner,
        }
    });
    let json_str = resp.to_string();
    stdin_mgr.send(&session_id, &json_str).await
}

/// Send a runtime control request to the CLI (set_permission_mode, set_model, interrupt).
#[tauri::command]
async fn send_control_request(
    stdin_mgr: State<'_, StdinManager>,
    bypass_modes: State<'_, BypassModeMap>,
    session_id: String,
    subtype: String,
    payload: Value,
) -> Result<(), String> {
    use protocol::ControlRequest;
    let next_bypass_mode = match subtype.as_str() {
        "set_permission_mode" => Some(
            payload
                .get("mode")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'mode' in payload")?
                == "bypassPermissions",
        ),
        _ => None,
    };
    let req = match subtype.as_str() {
        "interrupt" => ControlRequest::interrupt(),
        "set_permission_mode" => {
            let mode = payload
                .get("mode")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'mode' in payload")?
                .to_string();
            ControlRequest::set_permission_mode(mode)
        }
        "set_model" => {
            let model = payload
                .get("model")
                .and_then(|v| v.as_str())
                .map(normalize_cli_model_id);
            ControlRequest::set_model(model)
        }
        "rewind_files" => {
            let user_message_id = payload
                .get("user_message_id")
                .and_then(|v| v.as_str())
                .ok_or("Missing 'user_message_id' in payload")?
                .to_string();
            ControlRequest::rewind_files(user_message_id)
        }
        other => return Err(format!("Unknown control request subtype: {}", other)),
    };
    let json_str = serde_json::to_string(&req)
        .map_err(|e| format!("Failed to serialize control request: {}", e))?;
    log::info!(
        "[TOKENICODE] control_request: session={} subtype={}",
        session_id, subtype
    );
    stdin_mgr.send(&session_id, &json_str).await?;
    if let Some(is_bypass) = next_bypass_mode {
        bypass_modes.set_bypass(&session_id, is_bypass).await;
    }
    Ok(())
}

#[tauri::command]
async fn kill_session(
    state: State<'_, ProcessManager>,
    stdin_mgr: State<'_, StdinManager>,
    bypass_modes: State<'_, BypassModeMap>,
    session_id: String,
) -> Result<(), String> {
    log::info!("[TOKENICODE] kill_session: {}", session_id);
    stdin_mgr.remove(&session_id).await;
    bypass_modes.remove(&session_id).await;
    if let Some(notify) = state.remove(&session_id).await {
        // Wait for the stdout reader to confirm process exit before returning.
        // Without this, the frontend can send a new message before the old process
        // has fully cleaned up, causing SESSION_ALREADY_ACTIVE errors.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified()).await;
    }
    Ok(())
}

/// TK-329: List all active stdinIds from ProcessManager.
/// Frontend uses this after refresh to detect and clean up orphaned backend processes.
#[tauri::command]
async fn list_active_processes(state: State<'_, ProcessManager>) -> Result<Vec<String>, String> {
    Ok(state.active_ids().await)
}

/// Path to the file tracking TOKENICODE-managed session IDs
fn tracked_sessions_path() -> std::path::PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    home.join(".tokenicode").join("tracked_sessions.txt")
}

/// Load the set of tracked session IDs.
/// If the tracking file is missing or empty, rebuild from ~/.claude/projects/
/// to recover from index loss (e.g., after update, disk issue, new machine).
fn load_tracked_sessions() -> std::collections::HashSet<String> {
    use std::io::BufRead;
    let path = tracked_sessions_path();
    let mut set = std::collections::HashSet::new();
    if let Ok(file) = std::fs::File::open(&path) {
        for line in std::io::BufReader::new(file).lines().flatten() {
            let trimmed = line.trim().to_string();
            if !trimmed.is_empty() {
                set.insert(trimmed);
            }
        }
    }

    // Fallback: if tracking file is missing/empty, rebuild from disk.
    // Use session_names.json (tokenicode_session_names.json) as a filter to avoid
    // importing Claude Code CLI or Her sessions. Only if session_names is also
    // missing do we fall back to importing all sessions (better than losing data).
    if set.is_empty() {
        if let Some(home) = dirs::home_dir() {
            let claude_projects = home.join(".claude").join("projects");
            if !claude_projects.exists() {
                return set;
            }

            // Load session_names as ownership filter (only sessions this app touched)
            let names_filter: Option<std::collections::HashSet<String>> =
                session_names_path().ok().and_then(|p| {
                    std::fs::read_to_string(&p).ok().and_then(|content| {
                        serde_json::from_str::<serde_json::Value>(&content)
                            .ok()
                            .map(|v| {
                                v.as_object()
                                    .map(|obj| obj.keys().cloned().collect())
                                    .unwrap_or_default()
                            })
                    })
                });

            if let Ok(entries) = std::fs::read_dir(&claude_projects) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        if let Ok(files) = std::fs::read_dir(entry.path()) {
                            for file in files.flatten() {
                                let p = file.path();
                                if p.extension().map_or(false, |e| e == "jsonl") {
                                    if let Some(stem) = p.file_stem() {
                                        let id = stem.to_string_lossy().to_string();
                                        if id.starts_with("desk_") {
                                            continue;
                                        }
                                        if let Some(ref filter) = names_filter {
                                            if filter.contains(&id) {
                                                set.insert(id);
                                            }
                                        } else {
                                            set.insert(id);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !set.is_empty() {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                use std::io::Write;
                if let Ok(mut f) = std::fs::File::create(&path) {
                    for id in &set {
                        let _ = writeln!(f, "{}", id);
                    }
                }
                let mode = if names_filter.is_some() {
                    "filtered by session_names"
                } else {
                    "all (no filter)"
                };
                log::info!(
                    "[TOKENICODE] Rebuilt tracked_sessions.txt: {} sessions ({})",
                    set.len(),
                    mode
                );
            }
        }
    }

    set
}

/// Register a CLI session ID as managed by TOKENICODE
#[tauri::command]
async fn track_session(session_id: String) -> Result<(), String> {
    // Defense-in-depth: never persist desk-generated temporary IDs
    if session_id.starts_with("desk_") {
        return Ok(());
    }
    let path = tracked_sessions_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create .tokenicode dir: {}", e))?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("Failed to open tracked sessions: {}", e))?;
    writeln!(file, "{}", session_id).map_err(|e| format!("Failed to write session ID: {}", e))?;
    Ok(())
}

/// One-time cleanup: remove desk_* entries and duplicates from tracked_sessions.txt.
/// Uses atomic write (write to temp file, then rename) to prevent truncation on crash.
fn cleanup_tracked_sessions() {
    let path = tracked_sessions_path();
    if !path.exists() {
        return;
    }
    use std::io::{BufRead, Write};
    let lines: Vec<String> = match std::fs::File::open(&path) {
        Ok(f) => std::io::BufReader::new(f).lines().flatten().collect(),
        Err(_) => return,
    };
    let mut seen = std::collections::HashSet::new();
    let clean: Vec<&String> = lines
        .iter()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("desk_") && seen.insert(t.to_string())
        })
        .collect();
    if clean.len() < lines.len() {
        // Atomic write: temp file + rename to prevent truncation
        let tmp = path.with_extension("txt.tmp");
        if let Ok(mut f) = std::fs::File::create(&tmp) {
            for line in &clean {
                let _ = writeln!(f, "{}", line.trim());
            }
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Delete a session: remove from tracking file and delete the .jsonl file
#[tauri::command]
async fn delete_session(session_id: String, session_path: String) -> Result<(), String> {
    // Remove from tracking file
    let track_path = tracked_sessions_path();
    if track_path.exists() {
        use std::io::BufRead;
        let contents: Vec<String> = {
            let file = std::fs::File::open(&track_path)
                .map_err(|e| format!("Failed to read tracked sessions: {}", e))?;
            std::io::BufReader::new(file)
                .lines()
                .flatten()
                .filter(|line| line.trim() != session_id)
                .collect()
        };
        // Atomic write: temp file + rename to prevent truncation on crash
        let tmp = track_path.with_extension("txt.tmp");
        std::fs::write(&tmp, contents.join("\n") + "\n")
            .map_err(|e| format!("Failed to write tracked sessions: {}", e))?;
        std::fs::rename(&tmp, &track_path)
            .map_err(|e| format!("Failed to rename tracked sessions: {}", e))?;
    }
    // Delete the .jsonl file — validate path is under ~/.claude/projects/ (P0-1 fix)
    if !session_path.is_empty() {
        let target = std::path::Path::new(&session_path);
        if target.exists() {
            let canonical = target
                .canonicalize()
                .map_err(|e| format!("Failed to canonicalize path: {}", e))?;
            let home = dirs::home_dir().ok_or("Cannot find home dir")?;
            let allowed_dir = home.join(".claude").join("projects");
            if !canonical.starts_with(&allowed_dir) {
                return Err(format!(
                    "Refusing to delete file outside ~/.claude/projects/: {:?}",
                    canonical
                ));
            }
            std::fs::remove_file(&canonical)
                .map_err(|e| format!("Failed to delete session file: {}", e))?;
        }
    }
    Ok(())
}

#[tauri::command]
async fn list_sessions() -> Result<Vec<Value>, String> {
    let home = dirs::home_dir().ok_or("Cannot find home dir")?;
    let claude_dir = home.join(".claude").join("projects");

    if !claude_dir.exists() {
        return Ok(vec![]);
    }

    // Only show sessions tracked by TOKENICODE
    let tracked = load_tracked_sessions();

    let mut sessions = vec![];
    if let Ok(entries) = std::fs::read_dir(&claude_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                if let Ok(files) = std::fs::read_dir(entry.path()) {
                    for file in files.flatten() {
                        let path = file.path();
                        if path.extension().map_or(false, |e| e == "jsonl") {
                            if let Some(name) = path.file_stem() {
                                let id = name.to_string_lossy().to_string();

                                // Skip sessions not created by TOKENICODE
                                if !tracked.contains(&id) {
                                    continue;
                                }

                                // Get file metadata for timestamp
                                let modified = std::fs::metadata(&path)
                                    .and_then(|m| m.modified())
                                    .ok()
                                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);

                                // Read first few lines to extract preview and cwd
                                let (preview, cwd) = extract_session_info(&path);

                                // Use cwd from JSONL if available (authoritative),
                                // otherwise fall back to decoding the directory name.
                                let project_dir = entry.file_name().to_string_lossy().to_string();
                                let project_name = if cwd.is_empty() {
                                    decode_project_name(&project_dir)
                                } else {
                                    cwd
                                };

                                sessions.push(serde_json::json!({
                                    "id": id,
                                    "path": path.to_string_lossy(),
                                    "project": project_name,
                                    "projectDir": project_dir,
                                    "modifiedAt": modified,
                                    "preview": preview,
                                }));
                            }
                        }
                    }
                }
            }
        }
    }

    // Sort by modified time, newest first
    sessions.sort_by(|a, b| {
        let ta = a["modifiedAt"].as_u64().unwrap_or(0);
        let tb = b["modifiedAt"].as_u64().unwrap_or(0);
        tb.cmp(&ta)
    });

    Ok(sessions)
}

/// Search across tracked session JSONL files for a query string.
/// Returns matching sessions with snippets, sorted by match_count descending (max 50).
#[tauri::command]
async fn search_sessions(query: String) -> Result<Vec<Value>, String> {
    if query.len() < 2 {
        return Ok(vec![]);
    }

    let home = dirs::home_dir().ok_or("Cannot find home dir")?;
    let claude_dir = home.join(".claude").join("projects");

    if !claude_dir.exists() {
        return Ok(vec![]);
    }

    let tracked = load_tracked_sessions();
    let query_lower = query.to_lowercase();

    let mut results: Vec<Value> = Vec::new();

    if let Ok(entries) = std::fs::read_dir(&claude_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                if let Ok(files) = std::fs::read_dir(entry.path()) {
                    for file in files.flatten() {
                        let path = file.path();
                        if path.extension().map_or(false, |e| e == "jsonl") {
                            if let Some(name) = path.file_stem() {
                                let id = name.to_string_lossy().to_string();
                                if !tracked.contains(&id) {
                                    continue;
                                }
                                if let Some(result) = search_session_file(&path, &query_lower) {
                                    results.push(result);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Sort by match_count descending
    results.sort_by(|a, b| {
        let ca = a["match_count"].as_u64().unwrap_or(0);
        let cb = b["match_count"].as_u64().unwrap_or(0);
        cb.cmp(&ca)
    });

    results.truncate(50);
    Ok(results)
}

/// Search a single session JSONL file for the query string.
/// Returns a JSON value with session_id, snippet, match_count, and match_role if any matches found.
fn search_session_file(path: &std::path::Path, query_lower: &str) -> Option<serde_json::Value> {
    use std::io::BufRead;

    let file = std::fs::File::open(path).ok()?;
    let reader = std::io::BufReader::new(file);

    let session_id = path.file_stem()?.to_string_lossy().to_string();

    let mut match_count: u64 = 0;
    let mut first_snippet = String::new();
    let mut first_role = String::new();
    let mut snippets_collected: usize = 0;

    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };

        // Quick rejection: skip lines where the query doesn't appear at all
        let line_lower = line.to_lowercase();
        if !line_lower.contains(query_lower) {
            continue;
        }

        // Skip lines that aren't user or assistant messages (raw string check before JSON parse)
        if !line.contains("\"type\":\"user\"")
            && !line.contains("\"type\":\"human\"")
            && !line.contains("\"type\":\"assistant\"")
            && !line.contains("\"type\": \"user\"")
            && !line.contains("\"type\": \"human\"")
            && !line.contains("\"type\": \"assistant\"")
            && !line.contains("\"role\":\"user\"")
            && !line.contains("\"role\":\"assistant\"")
            && !line.contains("\"role\": \"user\"")
            && !line.contains("\"role\": \"assistant\"")
        {
            continue;
        }

        let obj: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        // Determine role
        let role = if obj["type"].as_str() == Some("human")
            || obj["type"].as_str() == Some("user")
            || obj["message"]["role"].as_str() == Some("user")
        {
            "user"
        } else if obj["type"].as_str() == Some("assistant")
            || obj["message"]["role"].as_str() == Some("assistant")
        {
            "assistant"
        } else {
            continue;
        };

        // Skip meta and sidechain messages
        if obj["isMeta"].as_bool() == Some(true) || obj["isSidechain"].as_bool() == Some(true) {
            continue;
        }

        // Extract text from content blocks
        let content_arr = obj["content"]
            .as_array()
            .or_else(|| obj["message"]["content"].as_array());

        let mut text_parts: Vec<String> = Vec::new();
        if let Some(blocks) = content_arr {
            for block in blocks {
                let block_type = block["type"].as_str().unwrap_or("");
                if block_type == "tool_result"
                    || block_type == "tool_use"
                    || block_type == "thinking"
                    || block_type == "image"
                {
                    continue;
                }
                if block_type == "text" {
                    if let Some(text) = block["text"].as_str() {
                        text_parts.push(text.to_string());
                    }
                }
            }
        }

        let full_text = text_parts.join(" ");
        let full_text_lower = full_text.to_lowercase();

        if !full_text_lower.contains(query_lower) {
            continue;
        }

        match_count += 1;

        if snippets_collected < 3 {
            // Extract snippet using char indices for Unicode safety
            let chars: Vec<char> = full_text_lower.chars().collect();
            if let Some(char_pos) = chars
                .windows(query_lower.chars().count())
                .position(|w| w.iter().collect::<String>() == query_lower)
            {
                let original_chars: Vec<char> = full_text.chars().collect();
                let total_chars = original_chars.len();
                let start = if char_pos > 75 { char_pos - 75 } else { 0 };
                let end = std::cmp::min(total_chars, char_pos + query_lower.chars().count() + 75);

                let mut snippet: String = original_chars[start..end].iter().collect();
                if start > 0 {
                    snippet = format!("...{}", snippet);
                }
                if end < total_chars {
                    snippet = format!("{}...", snippet);
                }

                if snippets_collected == 0 {
                    first_snippet = snippet;
                    first_role = role.to_string();
                }
                snippets_collected += 1;
            }
        }
    }

    if match_count > 0 {
        Some(serde_json::json!({
            "session_id": session_id,
            "snippet": first_snippet,
            "match_count": match_count,
            "match_role": first_role,
        }))
    } else {
        None
    }
}

/// Extract preview (first user message) and cwd from a session .jsonl file.
/// Returns (preview, cwd) — cwd may be empty if not found.
fn extract_session_info(path: &std::path::Path) -> (String, String) {
    use std::io::BufRead;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return (String::new(), String::new()),
    };
    let reader = std::io::BufReader::new(file);
    let mut cwd = String::new();
    let mut preview = String::new();

    // Scan up to 100 lines to find cwd and first real user message.
    for line in reader.lines().take(100) {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        let json = match serde_json::from_str::<Value>(&line) {
            Ok(j) => j,
            Err(_) => continue,
        };

        // Extract cwd from the first line that has it
        if cwd.is_empty() {
            if let Some(c) = json["cwd"].as_str() {
                if !c.is_empty() {
                    cwd = c.to_string();
                }
            }
        }

        // Extract preview from first user message
        if preview.is_empty() {
            let is_user = json["type"].as_str() == Some("human")
                || json["type"].as_str() == Some("user")
                || json["role"].as_str() == Some("user")
                || json["message"]["role"].as_str() == Some("user");

            if !is_user {
                continue;
            }

            // Try to extract text from message.content array
            if let Some(content) = json["message"]["content"].as_array() {
                // First pass: look for direct text blocks
                for block in content {
                    if let Some(text) = block["text"].as_str() {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            preview = trimmed.chars().take(120).collect();
                            break;
                        }
                    }
                }
                // Second pass: look for text inside nested content
                if preview.is_empty() {
                    for block in content {
                        if let Some(inner) = block["content"].as_array() {
                            for inner_block in inner {
                                if let Some(text) = inner_block["text"].as_str() {
                                    let trimmed = text.trim();
                                    if !trimmed.is_empty() {
                                        preview = trimmed.chars().take(120).collect();
                                        break;
                                    }
                                }
                            }
                            if !preview.is_empty() {
                                break;
                            }
                        }
                        if let Some(text) = block["content"].as_str() {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                preview = trimmed.chars().take(120).collect();
                                break;
                            }
                        }
                    }
                }
            }
            // Try direct content string
            if preview.is_empty() {
                if let Some(text) = json["message"]["content"].as_str() {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        preview = trimmed.chars().take(120).collect();
                    }
                }
            }
        }

        // Stop early if we have both
        if !cwd.is_empty() && !preview.is_empty() {
            break;
        }
    }
    (preview, cwd)
}

/// Decode project directory name back to readable path.
///
/// Claude CLI encodes paths by replacing `/` with `-`, e.g.:
///   /Users/tinyzhuang/Desktop/ppt-maker → -Users-tinyzhuang-Desktop-ppt-maker
///
/// Simple `.replace('-', '/')` fails when directory names contain hyphens
/// (e.g. "ppt-maker" becomes "ppt/maker").
///
/// Claude CLI encodes project paths by replacing `/`, `.`, and ` ` (space)
/// with `-`. This is lossy: "a-b" could mean "a/b", "a.b", "a b", or literal
/// "a-b". We resolve ambiguity via greedy filesystem probing.
///
/// Strategy: greedily match real filesystem segments from left to right.
/// At each position, try the longest possible segment first.  For each
/// candidate span of dash-separated parts, try joining them with the
/// original `-`, then ` ` (space), then `.` — whichever produces a path
/// that actually exists on disk wins.
fn decode_project_name(encoded: &str) -> String {
    // Detect Windows-style encoded paths: "C-Users-..." (drive letter prefix without leading dash)
    // vs Unix-style: "-Users-..." (leading dash = root /)
    let is_windows_path = encoded.len() >= 2
        && encoded.as_bytes()[0].is_ascii_alphabetic()
        && encoded.as_bytes()[1] == b'-';

    let (trimmed, root, sep) = if is_windows_path {
        // Windows: "C-Users-foo" → root = "C:\", rest = "Users-foo"
        let drive = &encoded[0..1];
        let rest = &encoded[2..]; // skip "C-"
        (rest, format!("{}:\\", drive), "\\")
    } else {
        // Unix: "-Users-foo" → root = "/", rest = "Users-foo"
        let rest = encoded.strip_prefix('-').unwrap_or(encoded);
        (rest, "/".to_string(), "/")
    };

    let parts: Vec<&str> = trimmed.split('-').collect();

    if parts.is_empty() {
        return encoded.to_string();
    }

    let mut decoded_segments: Vec<String> = Vec::new();
    let mut i = 0;

    while i < parts.len() {
        let mut best_len = 1;
        let mut best_segment = parts[i].to_string();

        // Build the parent path for existence checking
        let parent = if decoded_segments.is_empty() {
            root.clone()
        } else {
            format!("{}{}", root, decoded_segments.join(sep))
        };

        // Try combining parts[i..j], longest first.
        // For each candidate length, try multiple join separators.
        let max_j = parts.len().min(i + 10); // limit lookahead
        let mut found = false;
        'outer: for j in (i + 1..=max_j).rev() {
            let slice = &parts[i..j];
            // Separators to try: hyphen (original name), space, dot
            for join_sep in ["-", " ", "."] {
                let candidate = slice.join(join_sep);
                let full_path = format!(
                    "{}{}{}",
                    parent,
                    if parent.ends_with(sep) { "" } else { sep },
                    candidate
                );
                if std::path::Path::new(&full_path).exists() {
                    best_len = j - i;
                    best_segment = candidate;
                    found = true;
                    break 'outer;
                }
            }
        }

        // Handle empty parts from consecutive dashes (e.g. "/." encoded as "--").
        // If we're at an empty part and no filesystem match was found, try
        // prepending a "." to the next segment (hidden dirs like .claude).
        if !found && parts[i].is_empty() {
            // Collect consecutive empty parts (each represents one encoded char)
            let start = i;
            while i < parts.len() && parts[i].is_empty() {
                i += 1;
            }
            let dot_count = i - start; // number of dots/special chars

            if i < parts.len() {
                // Try interpreting as dot-prefixed segment:
                // e.g. empty + "claude-worktrees" → ".claude-worktrees"
                let prefix = ".".repeat(dot_count);
                // Greedy match on the remaining parts after the dots
                let remaining_max = parts.len().min(i + 10);
                let mut dot_found = false;
                for j in (i + 1..=remaining_max).rev() {
                    for join_sep in ["-", " ", "."] {
                        let after = parts[i..j].join(join_sep);
                        let candidate = format!("{}{}", prefix, after);
                        let full_path = format!(
                            "{}{}{}",
                            parent,
                            if parent.ends_with(sep) { "" } else { sep },
                            candidate
                        );
                        if std::path::Path::new(&full_path).exists() {
                            decoded_segments.push(candidate);
                            i = j;
                            dot_found = true;
                            break;
                        }
                    }
                    if dot_found {
                        break;
                    }
                }
                if !dot_found {
                    // Fallback: just use dot + next part as segment
                    let candidate = format!("{}{}", prefix, parts[i]);
                    decoded_segments.push(candidate);
                    i += 1;
                }
            } else {
                // Trailing empty parts — append dots to last segment or ignore
                if let Some(prev) = decoded_segments.last_mut() {
                    prev.push_str(&".".repeat(dot_count));
                }
            }
            continue;
        }

        decoded_segments.push(best_segment);
        i += best_len;
    }

    format!("{}{}", root, decoded_segments.join(sep))
}

#[tauri::command]
async fn load_session(path: String) -> Result<Vec<Value>, String> {
    use std::io::BufRead;
    let file = std::fs::File::open(&path).map_err(|e| format!("Failed to open session: {}", e))?;
    let reader = std::io::BufReader::new(file);
    let mut messages = vec![];
    for line in reader.lines() {
        if let Ok(line) = line {
            if let Ok(json) = serde_json::from_str::<Value>(&line) {
                messages.push(json);
            }
        }
    }
    Ok(messages)
}

#[tauri::command]
async fn open_in_vscode(path: String) -> Result<(), String> {
    let mut cmd = Command::new("code");
    cmd.arg(&path);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x08000000);
    cmd.spawn()
        .map_err(|e| format!("Failed to open VS Code: {}", e))?;
    Ok(())
}

#[tauri::command]
async fn reveal_in_finder(path: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        // Use 'open -R' to reveal (select) the file in Finder
        Command::new("open")
            .args(["-R", &path])
            .spawn()
            .map_err(|e| format!("Failed to reveal in Finder: {}", e))?;
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("explorer");
        cmd.args(["/select,", &path]);
        cmd.creation_flags(0x08000000);
        cmd.spawn()
            .map_err(|e| format!("Failed to reveal in Explorer: {}", e))?;
    }
    #[cfg(target_os = "linux")]
    {
        // xdg-open on the parent directory
        let parent = std::path::Path::new(&path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or(path.clone());
        Command::new("xdg-open")
            .arg(&parent)
            .spawn()
            .map_err(|e| format!("Failed to reveal in file manager: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
async fn open_with_default_app(path: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("Failed to open file: {}", e))?;
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "", &path])
            .creation_flags(0x08000000)
            .spawn()
            .map_err(|e| format!("Failed to open file: {}", e))?;
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("Failed to open file: {}", e))?;
    }
    Ok(())
}

/// Helper: create an NSURL from a file path string (macOS only).
/// Returns a raw pointer to the NSURL object, or null on failure.
#[cfg(target_os = "macos")]
unsafe fn create_nsurl_from_path(path: &str) -> *mut objc::runtime::Object {
    use objc::msg_send;
    use objc::runtime::{Class, Object};
    use objc::sel;
    use objc::sel_impl;

    let nsstring_class = Class::get("NSString").unwrap();
    let path_nsstring: *mut Object = msg_send![nsstring_class, alloc];
    let path_nsstring: *mut Object = msg_send![path_nsstring,
        initWithBytes: path.as_ptr() as *const std::ffi::c_void
        length: path.len()
        encoding: 4u64  // NSUTF8StringEncoding
    ];
    if path_nsstring.is_null() {
        return std::ptr::null_mut();
    }

    let nsurl_class = Class::get("NSURL").unwrap();
    let file_url: *mut Object = msg_send![nsurl_class,
        fileURLWithPath: path_nsstring
        isDirectory: false
    ];
    file_url
}

/// Show the macOS native share sheet for a file at the current mouse position.
#[tauri::command]
async fn share_file(path: String, app: AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        app.run_on_main_thread(move || {
            objc::rc::autoreleasepool(|| {
                unsafe {
                    use objc::msg_send;
                    use objc::runtime::{Class, Object};
                    use objc::sel;
                    use objc::sel_impl;

                    let file_url = create_nsurl_from_path(&path);
                    if file_url.is_null() {
                        return;
                    }

                    // Create NSArray with the URL
                    let nsarray_class = Class::get("NSArray").unwrap();
                    let items: *mut Object = msg_send![nsarray_class,
                        arrayWithObject: file_url
                    ];

                    // Create NSSharingServicePicker
                    let picker_class = Class::get("NSSharingServicePicker").unwrap();
                    let picker: *mut Object = msg_send![picker_class, alloc];
                    let picker: *mut Object = msg_send![picker, initWithItems: items];
                    if picker.is_null() {
                        return;
                    }

                    // Get key window's content view
                    let nsapp_class = Class::get("NSApplication").unwrap();
                    let nsapp: *mut Object = msg_send![nsapp_class, sharedApplication];
                    let key_window: *mut Object = msg_send![nsapp, keyWindow];
                    if key_window.is_null() {
                        return;
                    }

                    let content_view: *mut Object = msg_send![key_window, contentView];
                    if content_view.is_null() {
                        return;
                    }

                    // Get mouse position and convert to view coordinates
                    let nsevent_class = Class::get("NSEvent").unwrap();
                    let mouse_screen: cocoa::foundation::NSPoint =
                        msg_send![nsevent_class, mouseLocation];
                    let mouse_window: cocoa::foundation::NSPoint = msg_send![key_window,
                        convertPointFromScreen: mouse_screen
                    ];
                    let mouse_view: cocoa::foundation::NSPoint = msg_send![content_view,
                        convertPoint: mouse_window fromView: std::ptr::null::<Object>()
                    ];

                    let anchor_rect = cocoa::foundation::NSRect::new(
                        mouse_view,
                        cocoa::foundation::NSSize::new(1.0, 1.0),
                    );

                    let _: () = msg_send![picker,
                        showRelativeToRect: anchor_rect
                        ofView: content_view
                        preferredEdge: 1u64  // NSRectEdge.minY (bottom)
                    ];
                }
            });
        })
        .map_err(|e| format!("Failed to share: {}", e))?;
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        let _ = path;
    }

    Ok(())
}

/// Share a file to WeChat.
///
/// Strategy (macOS):
///   1. Try NSSharingService — works when WeChat registers a share extension.
///   2. Fallback: copy the file to the system pasteboard and open WeChat via
///      its `weixin://` URL scheme so the user can paste.
///   Returns `"fallback"` when using the clipboard path.
///
/// Strategy (Windows):
///   Copy file to clipboard via PowerShell, then open WeChat via `weixin://`.
#[tauri::command]
#[allow(deprecated)]
async fn share_to_wechat(path: String, app: AppHandle) -> Result<String, String> {
    if !std::path::Path::new(&path).exists() {
        return Err("File not found".to_string());
    }

    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = std::sync::mpsc::channel::<String>();

        let path_clone = path.clone();
        app.run_on_main_thread(move || {
            let result = objc::rc::autoreleasepool(|| -> String {
                unsafe {
                    use objc::msg_send;
                    use objc::runtime::{Class, Object};
                    use objc::sel;
                    use objc::sel_impl;

                    let file_url = create_nsurl_from_path(&path_clone);
                    if file_url.is_null() {
                        return "error:Failed to create file URL".to_string();
                    }

                    let nsarray_class = Class::get("NSArray").unwrap();
                    let items: *mut Object = msg_send![nsarray_class,
                        arrayWithObject: file_url
                    ];

                    let service_class = Class::get("NSSharingService").unwrap();
                    let services: *mut Object = msg_send![service_class,
                        sharingServicesForItems: items
                    ];
                    let count: usize = msg_send![services, count];

                    for i in 0..count {
                        let service: *mut Object = msg_send![services, objectAtIndex: i];
                        let title: *mut Object = msg_send![service, title];
                        let utf8: *const std::ffi::c_char = msg_send![title, UTF8String];
                        if utf8.is_null() {
                            continue;
                        }
                        let title_str = std::ffi::CStr::from_ptr(utf8).to_string_lossy();
                        let lower = title_str.to_lowercase();
                        if lower.contains("wechat") || title_str.contains("微信") {
                            let _: () = msg_send![service, performWithItems: items];
                            return "service".to_string();
                        }
                    }

                    // Clipboard fallback
                    let pb_class = Class::get("NSPasteboard").unwrap();
                    let pb: *mut Object = msg_send![pb_class, generalPasteboard];
                    let _: () = msg_send![pb, clearContents];

                    let write_arr: *mut Object = msg_send![nsarray_class,
                        arrayWithObject: file_url
                    ];
                    let ok: bool = msg_send![pb, writeObjects: write_arr];
                    if !ok {
                        return "error:Failed to copy file to clipboard".to_string();
                    }

                    let ws_class = Class::get("NSWorkspace").unwrap();
                    let ws: *mut Object = msg_send![ws_class, sharedWorkspace];

                    let scheme = "weixin://";
                    let nsstring_class = Class::get("NSString").unwrap();
                    let scheme_ns: *mut Object = msg_send![nsstring_class, alloc];
                    let scheme_ns: *mut Object = msg_send![scheme_ns,
                        initWithBytes: scheme.as_ptr() as *const std::ffi::c_void
                        length: scheme.len()
                        encoding: 4u64
                    ];

                    let nsurl_class = Class::get("NSURL").unwrap();
                    let wechat_url: *mut Object = msg_send![nsurl_class,
                        URLWithString: scheme_ns
                    ];

                    if !wechat_url.is_null() {
                        let _: bool = msg_send![ws, openURL: wechat_url];
                    }

                    "fallback".to_string()
                }
            });
            let _ = tx.send(result);
        })
        .map_err(|e| format!("Failed to share to WeChat: {}", e))?;

        match rx.recv() {
            Ok(ref r) if r.starts_with("error:") => {
                return Err(r.strip_prefix("error:").unwrap_or(r).to_string());
            }
            Ok(r) => return Ok(r),
            Err(_) => return Err("Share thread communication failed".to_string()),
        }
    }

    #[cfg(target_os = "windows")]
    {
        let _ = app;
        let ps_script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             $fc = New-Object System.Collections.Specialized.StringCollection; \
             $fc.Add('{}'); \
             [System.Windows.Forms.Clipboard]::SetFileDropList($fc)",
            path.replace('\'', "''")
        );
        let _ = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &ps_script])
            .output();
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", "weixin://"])
            .spawn();

        return Ok("fallback".to_string());
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = app;
        let _ = path;
        return Err("Not supported on this platform".to_string());
    }
}

/// NEW-Q (v3 §4.3): extract a semver triple from raw CLI version output.
/// `claude --version` prints "2.1.92 (Claude Code)" today, but some builds
/// prefix ANSI warnings, deprecation notices, or (on Windows) "Claude Code v"
/// markers before the number. Earlier code used `split_whitespace().next()`
/// which broke on any of those variants; this helper scans for the first
/// `\d+.\d+.\d+` substring so the parse is stable across builds.
fn extract_semver(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut dots = 0;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                if bytes[i] == b'.' {
                    dots += 1;
                    if dots > 2 {
                        break;
                    }
                }
                i += 1;
            }
            let candidate = &raw[start..i];
            // Require at least x.y.z (dots == 2) and digits on both sides of
            // each dot. `2.1.92` passes; `2.1` and `2..` do not.
            if dots == 2 {
                let parts: Vec<&str> = candidate.split('.').collect();
                if parts.len() == 3
                    && parts
                        .iter()
                        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
                {
                    return Some(candidate.to_string());
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod extract_semver_tests {
    use super::extract_semver;

    #[test]
    fn simple_version() {
        assert_eq!(extract_semver("2.1.92"), Some("2.1.92".into()));
    }

    #[test]
    fn with_suffix() {
        assert_eq!(
            extract_semver("2.1.92 (Claude Code)"),
            Some("2.1.92".into())
        );
    }

    #[test]
    fn with_prefix() {
        assert_eq!(extract_semver("Claude Code v2.1.92"), Some("2.1.92".into()));
    }

    #[test]
    fn with_warning_prefix() {
        assert_eq!(
            extract_semver("(node:1) Warning: ...\nclaude 2.1.92"),
            Some("2.1.92".into())
        );
    }

    #[test]
    fn rejects_two_part() {
        assert_eq!(extract_semver("2.1"), None);
    }

    #[test]
    fn empty() {
        assert_eq!(extract_semver(""), None);
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct FileNode {
    name: String,
    path: String,
    is_dir: bool,
    children: Option<Vec<FileNode>>,
}

#[cfg(test)]
mod file_tree_tests {
    use super::{read_dir_recursive, FileNode};

    fn count(nodes: &[FileNode]) -> usize {
        nodes.iter().map(|n| 1 + n.children.as_ref().map_or(0, |c| count(c))).sum()
    }

    fn fixture() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("tokenicode-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in 0..5 {
            let dir = root.join(format!("d{}", d));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..40 {
                std::fs::write(dir.join(format!("f{}.txt", f)), b"x").unwrap();
            }
        }
        std::fs::create_dir_all(root.join("node_modules").join("pkg")).unwrap();
        std::fs::write(root.join("node_modules").join("pkg").join("index.js"), b"x").unwrap();
        root
    }

    #[test]
    fn unlimited_budget_reads_everything_except_ignored() {
        let root = fixture();
        let mut budget = usize::MAX;
        let nodes = read_dir_recursive(&root, 0, 8, &mut budget);
        assert_eq!(count(&nodes), 5 + 5 * 40);
        assert!(nodes.iter().all(|n| n.name != "node_modules"));
    }

    #[test]
    fn budget_caps_total_nodes() {
        let root = fixture();
        let mut budget = 50;
        let nodes = read_dir_recursive(&root, 0, 8, &mut budget);
        assert!(count(&nodes) <= 50, "got {} nodes", count(&nodes));
        assert_eq!(budget, 0);
    }

    fn fresh_dir(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("tokenicode-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn child<'a>(nodes: &'a [FileNode], name: &str) -> &'a FileNode {
        nodes.iter().find(|n| n.name == name).unwrap_or_else(|| panic!("no {}", name))
    }

    #[test]
    fn gitignored_dir_is_listed_but_not_scanned() {
        let root = fresh_dir("gitignore");
        std::fs::write(root.join(".gitignore"), "reference/\nsecret.local\n").unwrap();
        std::fs::write(root.join("secret.local"), b"x").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src").join("main.rs"), b"x").unwrap();
        let big = root.join("reference").join("deep");
        std::fs::create_dir_all(&big).unwrap();
        for f in 0..100 {
            std::fs::write(big.join(format!("f{}.txt", f)), b"x").unwrap();
        }

        let mut budget = 20;
        let nodes = read_dir_recursive(&root, 0, 8, &mut budget);

        assert_eq!(child(&nodes, "reference").children.as_ref().unwrap().len(), 0);
        assert_eq!(child(&nodes, "src").children.as_ref().unwrap().len(), 1);
        // Ignored files are still shown, only ignored directories are skipped.
        child(&nodes, "secret.local");
        child(&nodes, ".gitignore");
        assert!(budget > 0, "ignored dir must not use up the budget");
    }

    #[test]
    fn nested_gitignore_and_reinclude() {
        let root = fresh_dir("gitignore-nested");
        std::fs::write(root.join(".gitignore"), "cache/\n").unwrap();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(pkg.join("cache")).unwrap();
        std::fs::create_dir_all(pkg.join("vendor")).unwrap();
        std::fs::write(pkg.join("cache").join("a"), b"x").unwrap();
        std::fs::write(pkg.join("vendor").join("b"), b"x").unwrap();
        std::fs::write(pkg.join(".gitignore"), "vendor/\n!cache/\n").unwrap();
        std::fs::create_dir_all(root.join("cache")).unwrap();
        std::fs::write(root.join("cache").join("c"), b"x").unwrap();

        let mut budget = usize::MAX;
        let nodes = read_dir_recursive(&root, 0, 8, &mut budget);
        let pkg_children = child(&nodes, "pkg").children.as_ref().unwrap();

        assert_eq!(child(&nodes, "cache").children.as_ref().unwrap().len(), 0);
        assert_eq!(child(pkg_children, "vendor").children.as_ref().unwrap().len(), 0);
        assert_eq!(child(pkg_children, "cache").children.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn subfolder_of_repo_uses_parent_gitignore() {
        let repo = fresh_dir("gitignore-repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".gitignore"), "generated/\n").unwrap();
        let app = repo.join("app");
        std::fs::create_dir_all(app.join("generated")).unwrap();
        std::fs::write(app.join("generated").join("out.js"), b"x").unwrap();

        let mut budget = usize::MAX;
        let nodes = read_dir_recursive(&app, 0, 8, &mut budget);

        assert_eq!(child(&nodes, "generated").children.as_ref().unwrap().len(), 0);
    }
}

// ── Path access (Phase 3 §3.1) ───────────────────────────────────────────
//
// Frontend entry points for recording/clearing per-tab path grants. These
// are called after the user has explicitly authorized a path via the native
// file dialog, OS drag-drop, or a Markdown "authorize" button.

#[tauri::command]
async fn add_path_grant(
    path_access: State<'_, PathAccessManager>,
    tab_id: String,
    path: String,
) -> Result<(), String> {
    path_access
        .add_grant(&tab_id, std::path::Path::new(&path))
        .await;
    Ok(())
}

#[tauri::command]
async fn clear_path_grants(
    path_access: State<'_, PathAccessManager>,
    tab_id: String,
) -> Result<(), String> {
    path_access.clear_grants(&tab_id).await;
    Ok(())
}

/// Decode a `~/.claude/projects/` directory name back to its source path.
/// Used by the frontend to avoid the buggy `.replace('-', '/')` fallback
/// that breaks on names containing hyphens (S16).
#[tauri::command]
async fn decode_project_dir(encoded: String) -> Result<String, String> {
    Ok(decode_project_name(&encoded))
}

#[tauri::command]
async fn read_file_tree(
    path_access: State<'_, PathAccessManager>,
    path: String,
    depth: Option<u32>,
) -> Result<Vec<FileNode>, String> {
    // Register the browsed directory as a fixed root so file operations
    // (preview, read) work even before the first CLI session is started.
    path_access.register_cwd(std::path::Path::new(&path)).await;
    let max_depth = depth.unwrap_or(5);
    let root = std::path::Path::new(&path);
    if !root.exists() {
        return Err("Directory does not exist".to_string());
    }
    let started = std::time::Instant::now();
    let mut budget = FILE_TREE_NODE_BUDGET;
    let nodes = read_dir_recursive(root, 0, max_depth, &mut budget);
    let used = FILE_TREE_NODE_BUDGET - budget;
    let elapsed_ms = started.elapsed().as_millis();
    if budget == 0 {
        log::warn!(
            "[file_tree] 节点预算耗尽: {} 节点 depth={} {}ms path={}",
            used, max_depth, elapsed_ms, path
        );
    } else if elapsed_ms >= 500 || used >= 5_000 {
        log::info!(
            "[file_tree] 扫描 {} 节点 depth={} {}ms path={}",
            used, max_depth, elapsed_ms, path
        );
    } else {
        log::debug!(
            "[file_tree] 扫描 {} 节点 depth={} {}ms path={}",
            used, max_depth, elapsed_ms, path
        );
    }
    Ok(nodes)
}

/// 一次扫描的节点上限。用户把家目录或巨型仓库当项目打开时，深度 8 的递归会把几十万个
/// 节点读进内存，再经 IPC 序列化一份、前端再建一份对象——这是「内存瞬间几十 GB」的来源之一。
/// 超过上限后不再深入子目录（显示为未展开的空目录），已读到的部分照常返回。
const FILE_TREE_NODE_BUDGET: usize = 20_000;

/// 文件树里跳过的目录名：依赖 / 构建产物 / 各类缓存。点文件如 .claude、.github、.vscode 照常显示。
const FILE_TREE_IGNORED_NAMES: &[&str] = &[
    "node_modules", "target", "__pycache__", ".git", ".DS_Store", "Thumbs.db",
    ".venv", "venv", ".env", "dist", "build", ".next", ".nuxt", ".parcel-cache",
    "coverage", ".turbo", ".svelte-kit",
    // 家目录 / 大仓库里常见的巨型缓存目录
    ".cache", ".Trash", "Library", "Pods", "DerivedData", ".gradle", ".pnpm-store",
    ".cargo", ".rustup", ".npm", ".yarn",
];

fn read_dir_recursive(
    dir: &std::path::Path,
    current_depth: u32,
    max_depth: u32,
    budget: &mut usize,
) -> Vec<FileNode> {
    let mut gitignores = ancestor_gitignores(dir);
    read_dir_inner(dir, current_depth, max_depth, budget, &mut gitignores)
}

/// `.gitignore` of a single directory, if it has one with at least one rule.
fn dir_gitignore(dir: &std::path::Path) -> Option<ignore::gitignore::Gitignore> {
    let file = dir.join(".gitignore");
    if !file.is_file() {
        return None;
    }
    let mut builder = ignore::gitignore::GitignoreBuilder::new(dir);
    // A malformed line only drops that line; keep the rules that parsed.
    let _ = builder.add(&file);
    builder.build().ok().filter(|gi| !gi.is_empty())
}

/// `.gitignore` files above `root` up to the repository root, outermost first,
/// so opening a sub-folder of a repo still honors the repo's ignore rules.
/// Empty when `root` is itself the repo root or is not inside a repo.
fn ancestor_gitignores(root: &std::path::Path) -> Vec<ignore::gitignore::Gitignore> {
    if root.join(".git").exists() {
        return vec![];
    }
    let mut found = vec![];
    let mut current = root.parent();
    while let Some(dir) = current {
        if let Some(gi) = dir_gitignore(dir) {
            found.push(gi);
        }
        if dir.join(".git").exists() {
            found.reverse();
            return found;
        }
        current = dir.parent();
    }
    vec![]
}

/// Git semantics: the deepest `.gitignore` with a matching rule decides,
/// including `!pattern` re-includes.
fn is_gitignored(
    gitignores: &[ignore::gitignore::Gitignore],
    path: &std::path::Path,
    is_dir: bool,
) -> bool {
    for gi in gitignores.iter().rev() {
        match gi.matched(path, is_dir) {
            ignore::Match::Ignore(_) => return true,
            ignore::Match::Whitelist(_) => return false,
            ignore::Match::None => {}
        }
    }
    false
}

fn read_dir_inner(
    dir: &std::path::Path,
    current_depth: u32,
    max_depth: u32,
    budget: &mut usize,
    gitignores: &mut Vec<ignore::gitignore::Gitignore>,
) -> Vec<FileNode> {
    let mut nodes = vec![];
    if *budget == 0 {
        return nodes;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return nodes,
    };
    let pushed = match dir_gitignore(dir) {
        Some(gi) => {
            gitignores.push(gi);
            true
        }
        None => false,
    };

    // PATCH C (v0.10.5): snapshot is_dir() + lowercase name BEFORE sort_by.
    //
    // The previous closure called `a.path().is_dir()` inline — a filesystem
    // syscall on every comparison. While the sort runs, the Claude CLI
    // concurrently writes SDK checkpoint / temp files into the workspace,
    // so the same entry can return `true` on one call and `false` on the next.
    // Rust 1.81+'s strict total-order check detects this violation and panics
    // the tokio worker thread, tearing down all async tauri commands (CLI
    // detection, file scan, chat) → "CLI env / file manager disappears after
    // first response" + flood of "Couldn't find callback id" warnings.
    let mut entries_meta: Vec<(std::fs::DirEntry, bool, String)> = entries
        .flatten()
        .map(|e| {
            let is_dir = e.path().is_dir();
            let lower = e.file_name().to_string_lossy().to_lowercase();
            (e, is_dir, lower)
        })
        .collect();
    entries_meta.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));

    for (entry, _, _) in entries_meta {
        if *budget == 0 {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // Skip specific ignored dirs (but show dotfiles like .claude, .github, .vscode)
        if FILE_TREE_IGNORED_NAMES.contains(&name.as_str()) {
            continue;
        }

        let path = entry.path();
        let is_dir = path.is_dir();
        *budget -= 1;
        // A gitignored directory (a vendored reference repo, build output…)
        // is listed but not scanned, so it can't use up the node budget.
        // Gitignored files stay visible: local files such as CLAUDE.local.md
        // or .claude/settings.local.json are usually gitignored.
        let skip_scan = is_dir && is_gitignored(gitignores, &path, true);
        let children = if is_dir && !skip_scan && current_depth < max_depth && *budget > 0 {
            Some(read_dir_inner(&path, current_depth + 1, max_depth, budget, gitignores))
        } else if is_dir {
            Some(vec![]) // Placeholder for unexpanded dirs
        } else {
            None
        };

        nodes.push(FileNode {
            name,
            path: path.to_string_lossy().to_string(),
            is_dir,
            children,
        });
    }
    if pushed {
        gitignores.pop();
    }
    nodes
}

#[tauri::command]
async fn read_file_content(
    path_access: State<'_, PathAccessManager>,
    path: String,
    tab_id: Option<String>,
) -> Result<String, String> {
    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Read,
        )
        .await?;
    // Limit to 1MB to prevent loading huge files
    let metadata = std::fs::metadata(&p).map_err(|e| format!("Cannot read file: {}", e))?;
    if metadata.len() > 1_048_576 {
        return Err("File too large (>1MB)".to_string());
    }
    std::fs::read_to_string(&p).map_err(|e| format!("Cannot read file: {}", e))
}

/// Check if the app has file system access to a given directory.
/// Returns Ok(true) if readable, Ok(false) if not, Err on other failures.
/// Used at startup to detect macOS TCC restrictions.
#[tauri::command]
async fn check_file_access(path: String) -> Result<bool, String> {
    match std::fs::read_dir(&path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Ok(false),
        Err(e) => Err(format!("Cannot check path: {}", e)),
    }
}

/// Read a binary file and return it as a base64-encoded data URL.
/// Used for previewing images, PDFs, and other binary files in the webview.
/// Limit: 50MB to prevent memory issues.
#[tauri::command]
async fn read_file_base64(
    path_access: State<'_, PathAccessManager>,
    path: String,
    tab_id: Option<String>,
) -> Result<String, String> {
    use base64::Engine as _;

    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Read,
        )
        .await?;

    let metadata = std::fs::metadata(&p).map_err(|e| format!("Cannot read file: {}", e))?;
    if metadata.len() > 50_000_000 {
        return Err("File too large (>50MB)".to_string());
    }

    let bytes = std::fs::read(&p).map_err(|e| format!("Cannot read file: {}", e))?;

    // Guess MIME type from extension
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        _ => "application/octet-stream",
    };

    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("data:{};base64,{}", mime, b64))
}

#[tauri::command]
async fn write_file_content(
    path_access: State<'_, PathAccessManager>,
    path: String,
    content: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Write,
        )
        .await?;
    std::fs::write(&p, &content).map_err(|e| format!("Cannot write file: {}", e))
}

#[tauri::command]
async fn copy_file(
    path_access: State<'_, PathAccessManager>,
    src: String,
    dest: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    let s = path_access
        .validate(
            std::path::Path::new(&src),
            tab_id.as_deref(),
            PathCapability::Read,
        )
        .await?;
    let d = path_access
        .validate(
            std::path::Path::new(&dest),
            tab_id.as_deref(),
            PathCapability::Write,
        )
        .await?;
    std::fs::copy(&s, &d)
        .map(|_| ())
        .map_err(|e| format!("Cannot copy file: {}", e))
}

#[tauri::command]
async fn rename_file(
    path_access: State<'_, PathAccessManager>,
    src: String,
    dest: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    let s = path_access
        .validate(
            std::path::Path::new(&src),
            tab_id.as_deref(),
            PathCapability::Write,
        )
        .await?;
    let d = path_access
        .validate(
            std::path::Path::new(&dest),
            tab_id.as_deref(),
            PathCapability::Write,
        )
        .await?;
    std::fs::rename(&s, &d).map_err(|e| format!("Cannot rename file: {}", e))
}

#[tauri::command]
async fn delete_file(
    path_access: State<'_, PathAccessManager>,
    path: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Delete,
        )
        .await?;
    // Move to system trash/recycle bin (recoverable) instead of permanent delete
    trash::delete(&p).map_err(|e| format!("Cannot move to trash: {}", e))
}

#[tauri::command]
async fn create_directory(
    path_access: State<'_, PathAccessManager>,
    path: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Write,
        )
        .await?;
    std::fs::create_dir_all(&p).map_err(|e| format!("Cannot create directory: {}", e))
}

#[tauri::command]
async fn export_session_markdown(
    path: String,
    output_path: String,
    conversation_only: bool,
) -> Result<(), String> {
    use std::io::{BufRead, Write};
    let file = std::fs::File::open(&path).map_err(|e| format!("Failed to open session: {}", e))?;
    let reader = std::io::BufReader::new(file);

    let mut md = String::from("# Claude Code Session\n\n");
    md.push_str(&format!("*Exported from: {}*\n\n---\n\n", path));

    for line in reader.lines() {
        if let Ok(line) = line {
            if let Ok(json) = serde_json::from_str::<Value>(&line) {
                let msg_type = json["type"].as_str().unwrap_or("");
                match msg_type {
                    "user" | "human" => {
                        let mut text_buf = String::new();
                        let content = &json["message"]["content"];
                        if let Some(text) = content.as_str() {
                            text_buf.push_str(text);
                            text_buf.push_str("\n\n");
                        } else if let Some(arr) = content.as_array() {
                            for block in arr {
                                if let Some(text) = block["text"].as_str() {
                                    text_buf.push_str(text);
                                    text_buf.push_str("\n\n");
                                }
                            }
                        }
                        if !conversation_only || !text_buf.trim().is_empty() {
                            md.push_str("## User\n\n");
                            md.push_str(&text_buf);
                        }
                    }
                    "assistant" => {
                        let mut has_text = false;
                        let mut text_buf = String::new();
                        if let Some(content) = json["message"]["content"].as_array() {
                            for block in content {
                                if block["type"].as_str() == Some("text") {
                                    if let Some(text) = block["text"].as_str() {
                                        has_text = true;
                                        text_buf.push_str(text);
                                        text_buf.push_str("\n\n");
                                    }
                                } else if !conversation_only
                                    && block["type"].as_str() == Some("tool_use")
                                {
                                    let name = block["name"].as_str().unwrap_or("Tool");
                                    text_buf.push_str(&format!("**Tool: {}**\n\n", name));
                                    if let Some(input) = block.get("input") {
                                        text_buf.push_str("```json\n");
                                        text_buf.push_str(
                                            &serde_json::to_string_pretty(input)
                                                .unwrap_or_default(),
                                        );
                                        text_buf.push_str("\n```\n\n");
                                    }
                                }
                            }
                        }
                        if !conversation_only || has_text {
                            md.push_str("## Assistant\n\n");
                            md.push_str(&text_buf);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let mut out = std::fs::File::create(&output_path)
        .map_err(|e| format!("Failed to create output: {}", e))?;
    out.write_all(md.as_bytes())
        .map_err(|e| format!("Failed to write: {}", e))?;
    Ok(())
}

#[tauri::command]
async fn export_session_json(path: String, output_path: String) -> Result<(), String> {
    use std::io::{BufRead, Write};
    let file = std::fs::File::open(&path).map_err(|e| format!("Failed to open session: {}", e))?;
    let reader = std::io::BufReader::new(file);
    let mut messages = vec![];
    for line in reader.lines() {
        if let Ok(line) = line {
            if let Ok(json) = serde_json::from_str::<Value>(&line) {
                messages.push(json);
            }
        }
    }
    let json_str = serde_json::to_string_pretty(&messages)
        .map_err(|e| format!("Failed to serialize: {}", e))?;
    let mut out = std::fs::File::create(&output_path)
        .map_err(|e| format!("Failed to create output: {}", e))?;
    out.write_all(json_str.as_bytes())
        .map_err(|e| format!("Failed to write: {}", e))?;
    Ok(())
}

/// List recent projects by scanning ~/.claude/projects/ directory names
#[tauri::command]
async fn list_recent_projects() -> Result<Vec<Value>, String> {
    let home = dirs::home_dir().ok_or("Cannot find home dir")?;
    let projects_dir = home.join(".claude").join("projects");

    if !projects_dir.exists() {
        return Ok(vec![]);
    }

    let mut projects: HashMap<String, u64> = HashMap::new();

    if let Ok(entries) = std::fs::read_dir(&projects_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                let dir_name = entry.file_name().to_string_lossy().to_string();
                // S16 (v3 §4.3): use the filesystem-aware decoder instead of
                // `dir_name.replace('-', "/")` which silently mangles any
                // project whose folder name contains a hyphen (e.g. ppt-maker).
                let actual_path = decode_project_name(&dir_name);

                // Find the most recent session file in this project
                let mut latest: u64 = 0;
                if let Ok(files) = std::fs::read_dir(entry.path()) {
                    for file in files.flatten() {
                        if let Ok(meta) = file.metadata() {
                            if let Ok(modified) = meta.modified() {
                                if let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) {
                                    latest = latest.max(dur.as_millis() as u64);
                                }
                            }
                        }
                    }
                }

                // Only include if the actual directory exists
                if std::path::Path::new(&actual_path).exists() {
                    projects.insert(actual_path.clone(), latest);
                }
            }
        }
    }

    let mut result: Vec<Value> = projects
        .into_iter()
        .map(|(path, ts)| {
            let name = std::path::Path::new(&path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path.clone());
            let short_path = {
                if let Some(home) = dirs::home_dir() {
                    let home_str = home.to_string_lossy().to_string();
                    if path.starts_with(&home_str) {
                        format!("~{}", &path[home_str.len()..])
                    } else {
                        path.clone()
                    }
                } else {
                    path.clone()
                }
            };
            serde_json::json!({
                "name": name,
                "path": path,
                "shortPath": short_path,
                "lastUsed": ts,
            })
        })
        .collect();

    result.sort_by(|a, b| {
        let ta = a["lastUsed"].as_u64().unwrap_or(0);
        let tb = b["lastUsed"].as_u64().unwrap_or(0);
        tb.cmp(&ta)
    });

    // TK-321: Keep only the 4 most recent projects
    result.truncate(4);

    Ok(result)
}

/// Start watching a directory for file changes, emit events to frontend
#[tauri::command]
async fn watch_directory(
    app: AppHandle,
    state: State<'_, WatcherManager>,
    path: String,
) -> Result<(), String> {
    use notify::{Event, EventKind, RecursiveMode, Watcher};

    // Stop existing watcher for this path if any
    {
        let mut watchers = state.watchers.lock().await;
        watchers.remove(&path);
    }

    let app_clone = app.clone();
    let path_clone = path.clone();

    // Directories whose changes are noise for the UI (high-frequency writes by CLI, git, etc.)
    const IGNORED_SEGMENTS: &[&str] = &[
        ".claude",
        ".git",
        "node_modules",
        ".next",
        "target",
        "__pycache__",
        ".venv",
    ];

    let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
        if let Ok(event) = res {
            let kind = match event.kind {
                EventKind::Create(_) => "created",
                EventKind::Modify(_) => "modified",
                EventKind::Remove(_) => "removed",
                _ => return,
            };
            // Filter out paths under ignored directories to prevent UI render storms
            let paths: Vec<String> = event
                .paths
                .iter()
                .filter(|p| {
                    !p.components()
                        .any(|c| IGNORED_SEGMENTS.iter().any(|seg| c.as_os_str() == *seg))
                })
                .map(|p| p.to_string_lossy().to_string())
                .collect();
            if paths.is_empty() {
                return;
            }
            let _ = emit_to_frontend(
                &app_clone,
                "fs:change",
                serde_json::json!({
                    "kind": kind,
                    "paths": paths,
                    "root": path_clone,
                }),
            );
        }
    })
    .map_err(|e| format!("Failed to create watcher: {}", e))?;

    watcher
        .watch(std::path::Path::new(&path), RecursiveMode::Recursive)
        .map_err(|e| format!("Failed to watch: {}", e))?;

    let mut watchers = state.watchers.lock().await;
    watchers.insert(path, watcher);

    Ok(())
}

#[tauri::command]
async fn unwatch_directory(state: State<'_, WatcherManager>, path: String) -> Result<(), String> {
    let mut watchers = state.watchers.lock().await;
    watchers.remove(&path);
    Ok(())
}

/// Get file size in bytes for a given path
#[tauri::command]
async fn get_file_size(
    path_access: State<'_, PathAccessManager>,
    path: String,
    tab_id: Option<String>,
) -> Result<u64, String> {
    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Read,
        )
        .await?;
    let metadata =
        std::fs::metadata(&p).map_err(|e| format!("Cannot read file metadata: {}", e))?;
    Ok(metadata.len())
}

/// Save a file to a temp directory and return its path.
/// Uses a unique suffix to avoid name collisions (e.g. multiple pasted images all named "image.png").
#[tauri::command]
async fn save_temp_file(
    name: String,
    data: Vec<u8>,
    cwd: Option<String>,
) -> Result<String, String> {
    // If a working directory is provided, save inside it so Claude CLI can access the file.
    // Falls back to system temp if cwd is not set.
    let tmp = if let Some(ref dir) = cwd {
        let p = std::path::PathBuf::from(dir)
            .join(".tokenicode")
            .join("tmp");
        if std::fs::create_dir_all(&p).is_ok() {
            // Ensure .tokenicode is gitignored in user's project
            let gitignore = std::path::PathBuf::from(dir)
                .join(".tokenicode")
                .join(".gitignore");
            if !gitignore.exists() {
                let _ = std::fs::write(&gitignore, "*\n");
            }
            p
        } else {
            std::env::temp_dir().join("tokenicode")
        }
    } else {
        std::env::temp_dir().join("tokenicode")
    };
    std::fs::create_dir_all(&tmp).map_err(|e| format!("Failed to create temp dir: {}", e))?;

    // Split name into stem + extension, append timestamp + counter for uniqueness
    let path_buf = std::path::PathBuf::from(&name);
    let stem = path_buf
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let ext = path_buf
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();

    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    let unique_name = format!("{}_{}{}{}", stem, ts, count, ext);
    let path = tmp.join(&unique_name);
    std::fs::write(&path, &data).map_err(|e| format!("Failed to write temp file: {}", e))?;
    Ok(path.to_string_lossy().to_string())
}

// ── Slash Commands & Skills ──────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
struct SlashCommand {
    name: String,
    description: String,
    source: String,
    has_args: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct UnifiedCommand {
    name: String,
    description: String,
    source: String,   // "builtin" | "global" | "project"
    category: String, // "builtin" | "command" | "skill"
    has_args: bool,
    path: Option<String>, // Only for skills, points to SKILL.md
    immediate: bool,      // true = execute immediately (no message sent)
    #[serde(skip_serializing_if = "Option::is_none")]
    execution: Option<String>, // "ui" | "cli" | "session" — how command is executed
}

/// Scan and return all available slash commands (built-in + custom .md files)
#[tauri::command]
async fn list_slash_commands(cwd: Option<String>) -> Result<Vec<SlashCommand>, String> {
    let mut commands: Vec<SlashCommand> = vec![];

    // Built-in commands: (name, description, has_args)
    let builtins: [(&str, &str, bool); 29] = [
        ("/ask", "Ask a question without making changes", false),
        ("/bug", "Report a bug with Claude Code", false),
        ("/clear", "Clear conversation history", false),
        ("/code", "Switch to code mode (default)", false),
        ("/compact", "Compact conversation to reduce context", false),
        ("/config", "Open settings panel", false),
        ("/context", "Manage context files and directories", false),
        ("/cost", "Show session cost and token usage", false),
        ("/doctor", "Check Claude Code health status", false),
        ("/exit", "Close the application", false),
        ("/export", "Export conversation to markdown", true),
        ("/help", "Show available commands", false),
        ("/init", "Initialize project configuration", false),
        ("/mcp", "Manage MCP server connections", false),
        ("/memory", "View or edit MEMORY.md files", false),
        ("/model", "Switch the AI model", false),
        ("/permissions", "View and manage tool permissions", false),
        ("/plan", "Enter plan mode for complex tasks", false),
        ("/rename", "Rename the current session", true),
        ("/resume", "Resume a previous session", true),
        ("/rewind", "Rewind conversation to a previous turn", false),
        ("/stats", "Show session statistics", false),
        ("/status", "Show session status", false),
        ("/statusline", "Configure status line display", false),
        ("/tasks", "View running background tasks", false),
        ("/teleport", "Teleport context to a new session", false),
        ("/theme", "Toggle light/dark/system theme", false),
        ("/todos", "View todo items from the session", false),
        ("/usage", "Show detailed token usage breakdown", false),
    ];
    for (name, desc, has_args) in &builtins {
        commands.push(SlashCommand {
            name: name.to_string(),
            description: desc.to_string(),
            source: "builtin".to_string(),
            has_args: *has_args,
        });
    }

    // Helper: scan a directory for .md command files
    fn scan_commands_dir(dir: &std::path::Path, source: &str) -> Vec<SlashCommand> {
        let mut cmds = vec![];
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return cmds,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map_or(false, |e| e == "md") {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                let name = format!("/{}", stem);

                let content = std::fs::read_to_string(&path).unwrap_or_default();
                let description = content
                    .lines()
                    .next()
                    .map(|line| line.trim_start_matches('#').trim().to_string())
                    .unwrap_or_else(|| stem.clone());
                let has_args = content.contains("$ARGUMENTS");

                cmds.push(SlashCommand {
                    name,
                    description,
                    source: source.to_string(),
                    has_args,
                });
            }
        }
        cmds
    }

    // Global custom commands: ~/.claude/commands/*.md
    if let Some(home) = dirs::home_dir() {
        let global_dir = home.join(".claude").join("commands");
        commands.extend(scan_commands_dir(&global_dir, "global"));
    }

    // Project custom commands: {cwd}/.claude/commands/*.md
    if let Some(ref cwd_path) = cwd {
        let project_dir = std::path::Path::new(cwd_path)
            .join(".claude")
            .join("commands");
        commands.extend(scan_commands_dir(&project_dir, "project"));
    }

    Ok(commands)
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct SkillInfo {
    name: String,
    description: String,
    path: String,
    scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    disable_model_invocation: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_invocable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    argument_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

/// YAML frontmatter fields for SKILL.md files
#[derive(Debug, Deserialize, Default)]
struct SkillFrontmatter {
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "disable-model-invocation")]
    disable_model_invocation: Option<bool>,
    #[serde(default, rename = "user-invocable")]
    user_invocable: Option<bool>,
    #[serde(default, rename = "allowed-tools")]
    allowed_tools: Option<Vec<String>>,
    #[serde(default, rename = "argument-hint")]
    argument_hint: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    version: Option<String>,
}

/// Parse YAML frontmatter from a SKILL.md file content.
/// Returns (parsed frontmatter, body text after frontmatter).
fn parse_skill_frontmatter(content: &str) -> (SkillFrontmatter, &str) {
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        return (SkillFrontmatter::default(), content);
    }
    // Find the closing ---
    let after_open = &trimmed[3..];
    if let Some(close_idx) = after_open.find("\n---") {
        let yaml_str = &after_open[..close_idx];
        let body_start = 3 + close_idx + 4; // "---" + yaml + "\n---"
        let body = trimmed.get(body_start..).unwrap_or("");
        // Skip leading newline in body
        let body = body.strip_prefix('\n').unwrap_or(body);
        match serde_yaml::from_str::<SkillFrontmatter>(yaml_str) {
            Ok(fm) => (fm, body),
            Err(_) => (SkillFrontmatter::default(), content),
        }
    } else {
        (SkillFrontmatter::default(), content)
    }
}

/// Update or insert a single YAML frontmatter field.
/// If value is None, the field is removed. If no frontmatter exists, one is created.
fn update_frontmatter_field(content: &str, field: &str, value: Option<&str>) -> String {
    let trimmed = content.trim_start();
    if trimmed.starts_with("---") {
        let after_open = &trimmed[3..];
        if let Some(close_idx) = after_open.find("\n---") {
            let yaml_section = &after_open[..close_idx];
            let body = &trimmed[3 + close_idx + 4..];

            // Filter out existing field line
            let mut lines: Vec<&str> = yaml_section
                .lines()
                .filter(|line| {
                    let trimmed_line = line.trim();
                    !trimmed_line.starts_with(&format!("{}:", field))
                })
                .collect();

            // Add field if value is provided
            if let Some(val) = value {
                lines.push(&""); // will be replaced
                let new_line = format!("{}: {}", field, val);
                // Replace the empty placeholder
                let last = lines.len() - 1;
                lines.remove(last);
                let owned_lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
                let mut result = String::from("---\n");
                for line in &owned_lines {
                    result.push_str(line);
                    result.push('\n');
                }
                result.push_str(&new_line);
                result.push_str("\n---");
                result.push_str(body);
                return result;
            }

            // Just remove the field
            let owned_lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
            if owned_lines.iter().all(|l| l.trim().is_empty()) {
                // No fields left, remove frontmatter entirely
                let body = body.strip_prefix('\n').unwrap_or(body);
                return body.to_string();
            }
            let mut result = String::from("---\n");
            for line in &owned_lines {
                result.push_str(line);
                result.push('\n');
            }
            result.push_str("---");
            result.push_str(body);
            return result;
        }
    }

    // No existing frontmatter — add one if value is provided
    if let Some(val) = value {
        return format!("---\n{}: {}\n---\n{}", field, val, content);
    }

    content.to_string()
}

/// Scan and return all available skills (global + project)
#[tauri::command]
async fn list_skills(cwd: Option<String>) -> Result<Vec<SkillInfo>, String> {
    let mut skills: Vec<SkillInfo> = vec![];

    // Helper: scan a skills directory for */SKILL.md
    fn scan_skills_dir(dir: &std::path::Path, scope: &str) -> Vec<SkillInfo> {
        let mut found = vec![];
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return found,
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if entry_path.is_dir() {
                let skill_file = entry_path.join("SKILL.md");
                if skill_file.exists() {
                    let name = entry_path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let content = std::fs::read_to_string(&skill_file).unwrap_or_default();
                    let (fm, body) = parse_skill_frontmatter(&content);

                    // Description priority: frontmatter > first non-empty body line > dir name
                    let description = fm
                        .description
                        .clone()
                        .or_else(|| {
                            body.lines()
                                .find(|line| !line.trim().is_empty())
                                .map(|line| line.trim_start_matches('#').trim().to_string())
                        })
                        .unwrap_or_else(|| name.clone());

                    let path = skill_file.to_string_lossy().to_string();

                    found.push(SkillInfo {
                        name,
                        description,
                        path,
                        scope: scope.to_string(),
                        disable_model_invocation: fm.disable_model_invocation,
                        user_invocable: fm.user_invocable,
                        allowed_tools: fm.allowed_tools,
                        argument_hint: fm.argument_hint,
                        model: fm.model,
                        context: fm.context,
                        agent: fm.agent,
                        version: fm.version,
                    });
                }
            }
        }
        found
    }

    // Global skills: ~/.claude/skills/*/SKILL.md
    if let Some(home) = dirs::home_dir() {
        let global_dir = home.join(".claude").join("skills");
        skills.extend(scan_skills_dir(&global_dir, "global"));
    }

    // Project skills: {cwd}/.claude/skills/*/SKILL.md
    if let Some(ref cwd_path) = cwd {
        let project_dir = std::path::Path::new(cwd_path)
            .join(".claude")
            .join("skills");
        skills.extend(scan_skills_dir(&project_dir, "project"));
    }

    Ok(skills)
}

/// Read a skill file and return its content
#[tauri::command]
async fn read_skill(
    path_access: State<'_, PathAccessManager>,
    path: String,
    tab_id: Option<String>,
) -> Result<String, String> {
    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Read,
        )
        .await?;
    std::fs::read_to_string(&p).map_err(|e| format!("Cannot read skill file: {}", e))
}

/// Write content to a skill file, creating parent directories if needed
#[tauri::command]
async fn write_skill(
    path_access: State<'_, PathAccessManager>,
    path: String,
    content: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Write,
        )
        .await?;
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create directories: {}", e))?;
    }
    std::fs::write(&p, &content).map_err(|e| format!("Cannot write skill file: {}", e))
}

/// Delete a skill file; remove the parent directory if it becomes empty
#[tauri::command]
async fn delete_skill(
    path_access: State<'_, PathAccessManager>,
    path: String,
    tab_id: Option<String>,
) -> Result<(), String> {
    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Delete,
        )
        .await?;
    let p = p.as_path();
    std::fs::remove_file(p).map_err(|e| format!("Failed to delete skill file: {}", e))?;

    // If the parent directory is now empty, remove it too
    if let Some(parent) = p.parent() {
        if parent.is_dir() {
            let is_empty = std::fs::read_dir(parent)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if is_empty {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }

    Ok(())
}

/// Unified endpoint that returns all commands and skills in a single call
#[tauri::command]
async fn list_all_commands(cwd: Option<String>) -> Result<Vec<UnifiedCommand>, String> {
    let mut commands: Vec<UnifiedCommand> = vec![];

    // 1. Built-in commands: (name, description, has_args, execution)
    // execution: "ui" = handled in frontend, "cli" = run as separate CLI process, "session" = needs active CLI session
    let builtins: [(&str, &str, bool, &str); 24] = [
        ("/ask", "Ask a question without making changes", false, "ui"),
        ("/bug", "Report a bug with Claude Code", false, "ui"),
        (
            "/bypass",
            "Switch to bypass mode (skip all permission prompts)",
            false,
            "ui",
        ),
        ("/clear", "Clear conversation history", false, "ui"),
        ("/code", "Switch to code mode (default)", false, "ui"),
        (
            "/compact",
            "Compact conversation to reduce context",
            false,
            "session",
        ),
        (
            "/context",
            "Manage context files and directories",
            false,
            "session",
        ),
        ("/cost", "Show session cost and token usage", false, "ui"),
        (
            "/doctor",
            "Check Claude Code health status",
            false,
            "session",
        ),
        ("/export", "Export conversation to markdown", true, "ui"),
        ("/help", "Show available commands", false, "ui"),
        (
            "/init",
            "Initialize project configuration",
            false,
            "session",
        ),
        ("/mcp", "Manage MCP server connections", false, "session"),
        ("/memory", "View or edit MEMORY.md files", false, "session"),
        (
            "/permissions",
            "View and manage tool permissions",
            false,
            "session",
        ),
        ("/plan", "Enter plan mode for complex tasks", false, "ui"),
        ("/rename", "Rename the current session", true, "ui"),
        (
            "/rewind",
            "Rewind conversation to a previous turn",
            false,
            "ui",
        ),
        ("/stats", "Show session statistics", false, "session"),
        (
            "/statusline",
            "Configure status line display",
            false,
            "session",
        ),
        ("/tasks", "View running background tasks", false, "session"),
        (
            "/teleport",
            "Teleport context to a new session",
            false,
            "session",
        ),
        (
            "/todos",
            "View todo items from the session",
            false,
            "session",
        ),
        ("/usage", "Show detailed token usage breakdown", false, "ui"),
    ];
    for (name, desc, has_args, execution) in &builtins {
        commands.push(UnifiedCommand {
            name: name.to_string(),
            description: desc.to_string(),
            source: "builtin".to_string(),
            category: "builtin".to_string(),
            has_args: *has_args,
            path: None,
            immediate: true,
            execution: Some(execution.to_string()),
        });
    }

    // Helper: scan a directory for .md command files
    fn scan_commands_dir(dir: &std::path::Path, source: &str) -> Vec<UnifiedCommand> {
        let mut cmds = vec![];
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return cmds,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map_or(false, |e| e == "md") {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                let name = format!("/{}", stem);

                let content = std::fs::read_to_string(&path).unwrap_or_default();
                let description = content
                    .lines()
                    .next()
                    .map(|line| line.trim_start_matches('#').trim().to_string())
                    .unwrap_or_else(|| stem.clone());
                let has_args = content.contains("$ARGUMENTS");

                cmds.push(UnifiedCommand {
                    name,
                    description,
                    source: source.to_string(),
                    category: "command".to_string(),
                    has_args,
                    path: None,
                    immediate: false,
                    execution: None,
                });
            }
        }
        cmds
    }

    // Helper: scan a skills directory for */SKILL.md
    fn scan_skills_dir(dir: &std::path::Path, source: &str) -> Vec<UnifiedCommand> {
        let mut found = vec![];
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return found,
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if entry_path.is_dir() {
                let skill_file = entry_path.join("SKILL.md");
                if skill_file.exists() {
                    let name = entry_path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let name_with_slash = format!("/{}", name);
                    let content = std::fs::read_to_string(&skill_file).unwrap_or_default();
                    let (fm, body) = parse_skill_frontmatter(&content);

                    let description = fm
                        .description
                        .clone()
                        .or_else(|| {
                            body.lines()
                                .find(|line| !line.trim().is_empty())
                                .map(|line| line.trim_start_matches('#').trim().to_string())
                        })
                        .unwrap_or_else(|| name.clone());

                    let has_args = fm.argument_hint.is_some();
                    let path = skill_file.to_string_lossy().to_string();

                    found.push(UnifiedCommand {
                        name: name_with_slash,
                        description,
                        source: source.to_string(),
                        category: "skill".to_string(),
                        has_args,
                        path: Some(path),
                        immediate: false,
                        execution: None,
                    });
                }
            }
        }
        found
    }

    // 2. Global custom commands: ~/.claude/commands/*.md
    if let Some(home) = dirs::home_dir() {
        let global_dir = home.join(".claude").join("commands");
        commands.extend(scan_commands_dir(&global_dir, "global"));
    }

    // 3. Project custom commands: {cwd}/.claude/commands/*.md
    if let Some(ref cwd_path) = cwd {
        let project_dir = std::path::Path::new(cwd_path)
            .join(".claude")
            .join("commands");
        commands.extend(scan_commands_dir(&project_dir, "project"));
    }

    // 4. Global skills: ~/.claude/skills/*/SKILL.md
    if let Some(home) = dirs::home_dir() {
        let global_dir = home.join(".claude").join("skills");
        commands.extend(scan_skills_dir(&global_dir, "global"));
    }

    // 5. Project skills: {cwd}/.claude/skills/*/SKILL.md
    if let Some(ref cwd_path) = cwd {
        let project_dir = std::path::Path::new(cwd_path)
            .join(".claude")
            .join("skills");
        commands.extend(scan_skills_dir(&project_dir, "project"));
    }

    Ok(commands)
}

/// Toggle a skill's enabled/disabled state by writing/removing
/// `disable-model-invocation` in its YAML frontmatter.
#[tauri::command]
async fn toggle_skill_enabled(
    path_access: State<'_, PathAccessManager>,
    path: String,
    enabled: bool,
    tab_id: Option<String>,
) -> Result<(), String> {
    let p = path_access
        .validate(
            std::path::Path::new(&path),
            tab_id.as_deref(),
            PathCapability::Write,
        )
        .await?;
    let content =
        std::fs::read_to_string(&p).map_err(|e| format!("Cannot read skill file: {}", e))?;
    let new_content = if enabled {
        // Remove disable-model-invocation (or set to false)
        update_frontmatter_field(&content, "disable-model-invocation", None)
    } else {
        // Set disable-model-invocation: true
        update_frontmatter_field(&content, "disable-model-invocation", Some("true"))
    };
    std::fs::write(&p, &new_content).map_err(|e| format!("Cannot write skill file: {}", e))
}

// --- Git / Shell helpers for Rewind code restore ---

/// Resolve a usable git binary path on macOS without triggering the Xcode CLT install popup.
///
/// **Why this exists**: macOS ships `/usr/bin/git` as a shim. When Xcode Command Line Tools
/// (CLT) are not installed, running `/usr/bin/git` spawns a **GUI dialog** asking the user to
/// install CLT. TOKENICODE calls git for snapshot/rewind on every message, so this popup
/// would appear repeatedly.
///
/// Strategy:
///   1. `xcode-select -p` — checks if CLT is installed (silent, never triggers popup).
///   2. CLT installed → safe to use bare "git" (resolves to /usr/bin/git which works).
///   3. CLT not installed → scan known third-party git locations (Homebrew, MacPorts, Nix, etc.)
///      skipping `/usr/bin/git` (the shim) to avoid the popup.
///   4. Nothing found → return None; caller returns Err without spawning any process.
///
/// Result is cached for the process lifetime via OnceLock.
#[cfg(target_os = "macos")]
fn resolve_git_binary() -> Option<&'static str> {
    static GIT_BIN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    GIT_BIN
        .get_or_init(|| {
            // Check if Xcode CLT is installed (xcode-select -p does NOT trigger popup)
            let clt_check = std::process::Command::new("xcode-select")
                .arg("-p")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if let Ok(status) = clt_check {
                if status.success() {
                    // CLT installed → /usr/bin/git works, use bare "git" to respect PATH order
                    return Some("git".to_string());
                }
            }

            // CLT not installed → scan known third-party git install locations.
            // IMPORTANT: Do NOT include /usr/bin/git here — that's the shim that triggers the popup.
            let candidates = [
                "/opt/homebrew/bin/git",                 // Homebrew (Apple Silicon)
                "/usr/local/bin/git",                    // Homebrew (Intel) or manual install
                "/opt/local/bin/git",                    // MacPorts
                "/nix/var/nix/profiles/default/bin/git", // Nix
            ];
            for path in &candidates {
                if std::path::Path::new(path).exists() {
                    log::warn!("resolve_git_binary: CLT not installed, using {}", path);
                    return Some(path.to_string());
                }
            }

            log::warn!("resolve_git_binary: no git found (CLT not installed, no third-party git)");
            None
        })
        .as_deref()
}

/// Run a git command in a specific working directory and return stdout.
/// Only allows safe, read-or-restore git operations.
#[tauri::command]
async fn run_git_command(cwd: String, args: Vec<String>) -> Result<String, String> {
    // Allowlist: only safe git subcommands
    let allowed_subcommands = [
        "status",
        "diff",
        "log",
        "show",
        "stash",
        "checkout",
        "rev-parse",
        "hash-object",
        "cat-file",
    ];
    let subcmd = args.first().map(|s| s.as_str()).unwrap_or("");
    if !allowed_subcommands.contains(&subcmd) {
        return Err(format!("Git subcommand '{}' not allowed", subcmd));
    }

    // P1-1: Reject null bytes in args (could truncate strings in C-level APIs)
    for arg in &args {
        if arg.contains('\0') {
            return Err("Arguments must not contain null bytes".to_string());
        }
    }

    // P1-1: Validate cwd is an existing directory
    let cwd_path = std::path::Path::new(&cwd);
    if !cwd_path.is_dir() {
        return Err(format!("Working directory does not exist: {}", cwd));
    }

    // P1-1: Reject dangerous git flags that could enable command execution
    let dangerous_prefixes = ["-c", "--exec", "--upload-pack", "--receive-pack"];
    for arg in &args[1..] {
        let lower = arg.to_lowercase();
        for prefix in &dangerous_prefixes {
            if lower == *prefix || lower.starts_with(&format!("{}=", prefix)) {
                return Err(format!("Git flag '{}' not allowed", arg));
            }
        }
    }

    // On macOS, resolve git binary without triggering Xcode CLT popup
    #[cfg(target_os = "macos")]
    let git_bin = resolve_git_binary()
        .ok_or_else(|| "git not available (no Xcode CLT or Homebrew git found)".to_string())?;
    #[cfg(not(target_os = "macos"))]
    let git_bin = "git";

    let mut cmd = Command::new(git_bin);
    cmd.args(&args).current_dir(&cwd);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x08000000);
    let output = cmd
        .output()
        .await
        .map_err(|e| format!("Failed to run git: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        return Err(format!("git {} failed: {}", subcmd, stderr));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Rewind files to a CLI checkpoint via `claude --resume <session_id> --rewind-files <uuid>`.
/// This delegates file restoration to the CLI's native checkpoint system.
#[tauri::command]
async fn rewind_files(
    session_id: String,
    checkpoint_uuid: String,
    cwd: String,
) -> Result<String, String> {
    // P1-1: Validate session_id and checkpoint_uuid look like UUIDs (hex + hyphens only)
    fn is_uuid_like(s: &str) -> bool {
        s.len() >= 32 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    }
    if !is_uuid_like(&session_id) {
        return Err(format!("Invalid session_id format: {}", session_id));
    }
    if !is_uuid_like(&checkpoint_uuid) {
        return Err(format!(
            "Invalid checkpoint_uuid format: {}",
            checkpoint_uuid
        ));
    }

    let claude_bin = find_claude_binary().unwrap_or_else(|| {
        #[cfg(target_os = "windows")]
        {
            "claude.cmd".to_string()
        }
        #[cfg(not(target_os = "windows"))]
        {
            "claude".to_string()
        }
    });

    let enriched_path = build_enriched_path();

    let mut rewind_cmd = tokio::process::Command::new(&claude_bin);
    rewind_cmd
        .args(&["--resume", &session_id, "--rewind-files", &checkpoint_uuid])
        .current_dir(&cwd)
        .env("PATH", &enriched_path)
        .env("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "1")
        .env_remove("CLAUDECODE");
    // Disable MSYS2 auto path conversion on Windows (Chinese path fix)
    #[cfg(target_os = "windows")]
    rewind_cmd
        .env("MSYS_NO_PATHCONV", "1")
        .env("MSYS2_ARG_CONV_EXCL", "*");

    let output = rewind_cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("Failed to run claude --rewind-files: {}", e))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("rewind_files failed: {}", stderr))
    }
}

// ── Setup: CLI Detection, Installation & Login ──────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
struct CliStatus {
    installed: bool,
    path: Option<String>,
    version: Option<String>,
    git_bash_missing: bool,
}

/// Run a Claude CLI subcommand (e.g. `claude doctor`) as a one-shot process
/// and return its combined stdout/stderr output.
#[tauri::command]
async fn run_claude_command(subcommand: String, cwd: Option<String>) -> Result<String, String> {
    // P1-1: Allowlist safe subcommands
    let allowed = ["doctor", "--version", "config", "mcp"];
    if !allowed.contains(&subcommand.as_str()) {
        return Err(format!("Claude subcommand '{}' not allowed", subcommand));
    }

    let binary = find_claude_binary().ok_or_else(|| "Claude CLI not found".to_string())?;
    let enriched_path = build_enriched_path();
    #[cfg(target_os = "windows")]
    let mut cmd = if claude_needs_cmd_wrapper(&binary) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(&binary).arg(&subcommand);
        c
    } else {
        let mut c = Command::new(&binary);
        c.arg(&subcommand);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = Command::new(&binary);
        c.arg(&subcommand);
        c
    };
    cmd.env("PATH", &enriched_path);
    cmd.env_remove("CLAUDECODE");
    cmd.stdin(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(0x08000000);
        // Disable MSYS2 auto path conversion on Windows (Chinese path fix)
        cmd.env("MSYS_NO_PATHCONV", "1")
            .env("MSYS2_ARG_CONV_EXCL", "*");
    }
    if let Some(ref dir) = cwd {
        cmd.current_dir(dir);
    }
    let future = cmd.output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(30), future)
        .await
        .map_err(|_| format!("claude {} timed out after 30s", subcommand))?
        .map_err(|e| format!("Failed to run claude {}: {}", subcommand, e))?;
    let stdout = strip_ansi(&String::from_utf8_lossy(&output.stdout));
    let stderr = strip_ansi(&String::from_utf8_lossy(&output.stderr));
    if output.status.success() {
        let combined = if stderr.is_empty() {
            stdout
        } else {
            format!("{}\n{}", stdout, stderr)
        };
        Ok(combined.trim().to_string())
    } else {
        let combined = format!("{}\n{}", stdout, stderr);
        Err(combined.trim().to_string())
    }
}

/// Remove a claude.exe that Windows refuses to execute (error 193 / "16-bit application").
///
/// This covers the full set of known CLI locations, not just `~/.claude/local/`:
///   - The AppLocal native-install dir (`cli_download_dir()`)
///   - The app's npm-global prefix (where `@anthropic-ai/claude-code` lives)
///
/// For the npm case we also purge the `@anthropic-ai/claude-code` package dir
/// so a subsequent scan falls back to the working `claude.cmd` shim (or triggers
/// a clean reinstall), instead of re-discovering the same bad exe on the next run.
#[cfg(target_os = "windows")]
fn remove_corrupt_claude_exe(suspect_path: &str) {
    let suspect = std::path::Path::new(suspect_path);
    if suspect.exists() {
        match std::fs::remove_file(suspect) {
            Ok(()) => log::warn!("[cli_repair] removed corrupt exe: {}", suspect.display()),
            Err(e) => log::error!("[cli_repair] failed to remove {}: {}", suspect.display(), e),
        }
    }

    // If the suspect lives inside our npm-global prefix, purge the pkg dir
    // so find_claude_binary doesn't re-discover the same bad exe.
    if let Ok(npm_dir) = npm_global_dir() {
        let npm_dir_str = npm_dir.to_string_lossy().to_string();
        if suspect_path.starts_with(npm_dir_str.as_str()) {
            let pkg = npm_dir
                .join("node_modules")
                .join("@anthropic-ai")
                .join("claude-code");
            if pkg.exists() {
                match std::fs::remove_dir_all(&pkg) {
                    Ok(()) => log::warn!("[cli_repair] removed corrupt pkg: {}", pkg.display()),
                    Err(e) => {
                        log::error!("[cli_repair] failed to remove pkg {}: {}", pkg.display(), e)
                    }
                }
            }
        }
    }
}

/// Check whether the Claude CLI is installed and return its path and version.
#[tauri::command]
async fn check_claude_cli() -> Result<CliStatus, String> {
    log::debug!("[check_claude_cli] START");
    let binary = find_claude_binary();
    log::info!("[check_claude_cli] find_claude_binary => {:?}", binary);
    match binary {
        Some(path) => {
            // Try to get the version
            let enriched_path = build_enriched_path();
            log::debug!("[check_claude_cli] running '{} --version'...", path);

            // On Windows, .cmd files need cmd /C wrapper
            #[cfg(target_os = "windows")]
            let output_result = {
                let needs_cmd = path.ends_with(".cmd") || path.ends_with(".bat");
                let fut = if needs_cmd {
                    Command::new("cmd")
                        .args(["/C", &path, "--version"])
                        .env("PATH", &enriched_path)
                        .creation_flags(0x08000000)
                        .output()
                } else {
                    Command::new(&path)
                        .arg("--version")
                        .env("PATH", &enriched_path)
                        .creation_flags(0x08000000)
                        .output()
                };
                match tokio::time::timeout(std::time::Duration::from_secs(5), fut).await {
                    Ok(r) => r,
                    Err(_) => {
                        log::warn!(
                            "[check_claude_cli] --version timed out for '{}', trying fallback...",
                            path
                        );
                        let fallback = find_claude_binary_ordered()
                            .into_iter()
                            .find(|p| p != &path);
                        let git_bash_missing = find_git_bash().is_none();
                        return match fallback {
                            Some(alt_path) => {
                                log::info!("[check_claude_cli] fallback found: {}", alt_path);
                                Ok(CliStatus {
                                    installed: true,
                                    path: Some(alt_path),
                                    version: None,
                                    git_bash_missing,
                                })
                            }
                            None => Ok(CliStatus {
                                installed: false,
                                path: None,
                                version: None,
                                git_bash_missing: false,
                            }),
                        };
                    }
                }
            };
            #[cfg(not(target_os = "windows"))]
            let output_result = match tokio::time::timeout(
                std::time::Duration::from_secs(5),
                Command::new(&path)
                    .arg("--version")
                    .env("PATH", &enriched_path)
                    .output(),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => {
                    log::warn!(
                        "[check_claude_cli] --version timed out for '{}', trying fallback...",
                        path
                    );
                    // The app-local binary is hanging; try to find an alternative via system PATH
                    let fallback = find_claude_binary_ordered()
                        .into_iter()
                        .find(|p| p != &path);
                    let git_bash_missing = false;
                    return match fallback {
                        Some(alt_path) => {
                            log::info!("[check_claude_cli] fallback found: {}", alt_path);
                            Ok(CliStatus {
                                installed: true,
                                path: Some(alt_path),
                                version: None,
                                git_bash_missing,
                            })
                        }
                        None => Ok(CliStatus {
                            installed: false,
                            path: None,
                            version: None,
                            git_bash_missing: false,
                        }),
                    };
                }
            };

            let version = match output_result {
                Ok(output) if output.status.success() => {
                    let raw = strip_ansi(&String::from_utf8_lossy(&output.stdout))
                        .trim()
                        .to_string();
                    if raw.is_empty() {
                        None
                    } else {
                        // NEW-Q: use a digit-scan parser so prefixed warnings
                        // (node deprecation, ANSI leftovers, "Claude Code v")
                        // don't cause us to drop the version entirely.
                        extract_semver(&raw)
                            .or_else(|| raw.split_whitespace().next().map(|s| s.to_string()))
                    }
                }
                Ok(_) => None,
                Err(ref e) => {
                    log::warn!("check_claude_cli: failed to execute '{}': {}", path, e);
                    // On Windows, error 193 means the binary is corrupt/incompatible
                    // ("不支持的 16 位应用程序"). Covers two known failure modes:
                    //   1. Native download truncated/corrupted in ~/.claude/local/
                    //   2. npm-installed @anthropic-ai/claude-code shipped a broken
                    //      Windows binary (upstream regression or optionalDep miss)
                    // In both cases, delete the corrupt file at the exact path that
                    // just failed, and for the npm case also purge the pkg so
                    // find_claude_binary falls back to the working .cmd shim.
                    #[cfg(target_os = "windows")]
                    {
                        if e.raw_os_error() == Some(193) {
                            log::warn!(
                                "error 193: removing corrupt binary at '{}' and re-searching...",
                                path
                            );
                            remove_corrupt_claude_exe(&path);
                            let alt = find_claude_binary();
                            let git_bash_missing = find_git_bash().is_none();
                            return match alt {
                                Some(alt_path) => Ok(CliStatus {
                                    installed: true,
                                    path: Some(alt_path),
                                    version: None,
                                    git_bash_missing,
                                }),
                                None => Ok(CliStatus {
                                    installed: false,
                                    path: None,
                                    version: None,
                                    git_bash_missing: false,
                                }),
                            };
                        }
                    }
                    // TK-319: Binary found but can't be executed → report as not installed
                    #[cfg(target_os = "windows")]
                    let git_bash_missing = find_git_bash().is_none();
                    #[cfg(not(target_os = "windows"))]
                    let git_bash_missing = false;
                    return Ok(CliStatus {
                        installed: false,
                        path: Some(path),
                        version: None,
                        git_bash_missing,
                    });
                }
            };
            // On Windows, check if git-bash is available (hard requirement for Claude Code)
            #[cfg(target_os = "windows")]
            let git_bash_missing = find_git_bash().is_none();
            #[cfg(not(target_os = "windows"))]
            let git_bash_missing = false;

            Ok(CliStatus {
                installed: true,
                path: Some(path),
                version,
                git_bash_missing,
            })
        }
        None => Ok(CliStatus {
            installed: false,
            path: None,
            version: None,
            git_bash_missing: false,
        }),
    }
}

// ─── CLI Diagnostics ───────────────────────────────────────

/// Scan all CLI installations and return candidates with version info.
#[tauri::command]
async fn diagnose_cli() -> Result<Vec<commands::cli_resolver::CliCandidate>, String> {
    let mut candidates = commands::cli_resolver::scan_all();
    let enriched_path = build_enriched_path();

    for candidate in &mut candidates {
        if !candidate.issues.is_empty() && candidate.version.is_none() {
            continue;
        }
        #[cfg(target_os = "windows")]
        let version_result = {
            let needs_cmd = candidate.path.ends_with(".cmd") || candidate.path.ends_with(".bat");
            let fut = if needs_cmd {
                Command::new("cmd")
                    .args(["/C", &candidate.path, "--version"])
                    .env("PATH", &enriched_path)
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(0x08000000)
                    .output()
            } else {
                Command::new(&candidate.path)
                    .arg("--version")
                    .env("PATH", &enriched_path)
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(0x08000000)
                    .output()
            };
            tokio::time::timeout(std::time::Duration::from_secs(3), fut).await
        };
        #[cfg(not(target_os = "windows"))]
        let version_result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            Command::new(&candidate.path)
                .arg("--version")
                .env("PATH", &enriched_path)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output(),
        )
        .await;

        match version_result {
            Ok(Ok(output)) if output.status.success() => {
                let raw = strip_ansi(&String::from_utf8_lossy(&output.stdout))
                    .trim()
                    .to_string();
                // NEW-Q: robust semver parse (same as check_claude_cli)
                if let Some(ver) = extract_semver(&raw)
                    .or_else(|| raw.split_whitespace().next().map(|s| s.to_string()))
                {
                    if !ver.is_empty() {
                        candidate.version = Some(ver);
                    }
                }
            }
            Ok(Ok(_)) => {
                candidate
                    .issues
                    .push("--version returned non-zero exit".to_string());
            }
            Ok(Err(e)) => {
                candidate.issues.push(format!("failed to execute: {}", e));
            }
            Err(_) => {
                candidate
                    .issues
                    .push("--version timed out (3s)".to_string());
            }
        }
    }

    Ok(candidates)
}

/// Clean up selected CLI installations.
#[tauri::command]
async fn cleanup_old_cli(
    targets: Vec<String>,
) -> Result<commands::cli_resolver::CleanupResult, String> {
    Ok(commands::cli_resolver::cleanup(&targets))
}

#[tauri::command]
async fn pin_cli(path: String) -> Result<(), String> {
    commands::cli_resolver::pin_cli(&path)
}

#[tauri::command]
async fn unpin_cli() -> Result<(), String> {
    commands::cli_resolver::unpin_cli()
}

#[tauri::command]
async fn get_pinned_cli() -> Result<Option<String>, String> {
    Ok(commands::cli_resolver::get_pinned_cli())
}

#[tauri::command]
async fn inject_cli_path(path: String) -> Result<String, String> {
    commands::cli_resolver::inject_path(&path)
}

#[tauri::command]
async fn delete_cli(path: String) -> Result<String, String> {
    commands::cli_resolver::delete_cli(&path)
}

/// Result of a CLI repair scan: which binaries were probed, removed, kept.
#[derive(serde::Serialize)]
struct RepairReport {
    scanned: Vec<String>,
    removed: Vec<String>,
    /// Non-fatal notes (e.g. "skipped non-app-local path").
    notes: Vec<String>,
}

/// Scan all discoverable Claude CLI binaries, probe each by running
/// `--version`, and remove any that fail with Windows error 193
/// ("不支持的 16 位应用程序" / not-a-valid-Win32-application).
///
/// User-facing repair entry point — reached from the CLI settings tab.
/// Safe to call on any platform (no-op on non-Windows, where error 193
/// does not occur).
#[tauri::command]
async fn repair_cli() -> Result<RepairReport, String> {
    let mut report = RepairReport {
        scanned: Vec::new(),
        removed: Vec::new(),
        notes: Vec::new(),
    };

    #[cfg(not(target_os = "windows"))]
    {
        report.notes.push(
            "Repair is a Windows-specific operation (error 193 / 16-bit app). No-op here."
                .to_string(),
        );
    }

    #[cfg(target_os = "windows")]
    {
        let enriched_path = build_enriched_path();
        let candidates = commands::cli_resolver::resolve_ordered();
        for (path, _source) in candidates {
            // Only probe .exe binaries — .cmd / .bat shims can't trigger error 193.
            if !path.ends_with(".exe") {
                continue;
            }
            report.scanned.push(path.clone());

            let probe = Command::new(&path)
                .arg("--version")
                .env("PATH", &enriched_path)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(0x08000000)
                .output();

            let probe_result = tokio::time::timeout(std::time::Duration::from_secs(5), probe).await;

            match probe_result {
                // Timed out: leave it alone. Could be a hang, not corruption.
                Err(_) => {
                    report
                        .notes
                        .push(format!("timed out probing {} — skipped", path));
                }
                Ok(Ok(_)) => {
                    // Exited (any status) — binary ran, not corrupt.
                }
                Ok(Err(ref e)) if e.raw_os_error() == Some(193) => {
                    log::warn!("[repair_cli] error 193 on {} — removing", path);
                    remove_corrupt_claude_exe(&path);
                    report.removed.push(path);
                }
                Ok(Err(e)) => {
                    report
                        .notes
                        .push(format!("spawn failed on {}: {}", path, e));
                }
            }
        }
    }

    Ok(report)
}

/// Detect whether the user is behind the GFW (China network).
/// Tries to connect to Google — if unreachable within 3 seconds, assume China network.
/// Result is cached for the lifetime of the process via OnceLock.
static CHINA_NETWORK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

async fn detect_china_network() -> bool {
    // Network detection must bypass proxy to test the real network path.
    // If proxy is used, Google might be reachable via proxy even in China,
    // giving a false negative.
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(std::time::Duration::from_secs(3))
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap_or_default();

    let is_china = client
        .head("https://www.google.com/generate_204")
        .send()
        .await
        .is_err();

    log::info!(
        "Network detection: {}",
        if is_china {
            "China (Google unreachable)"
        } else {
            "Global (Google reachable)"
        }
    );
    is_china
}

async fn is_china_network() -> bool {
    if let Some(&cached) = CHINA_NETWORK.get() {
        return cached;
    }
    let result = detect_china_network().await;
    let _ = CHINA_NETWORK.set(result);
    result
}

/// Install Claude CLI via npm. Supports system npm or local Node.js npm.
/// Install Claude CLI via npm. Supports system npm or local Node.js npm.
/// Uses --prefix to install into app-local directory when using local Node.js.
async fn install_cli_via_npm(app: &AppHandle, china: bool) -> Result<(), String> {
    let _ = emit_to_frontend(
        app,
        "setup:download:progress",
        serde_json::json!({
            "downloaded": 0, "total": 0, "percent": 0, "phase": "npm_fallback"
        }),
    );

    // Determine npm path: local Node.js takes priority, then system npm
    let npm_path = if let Some(local_bin) = get_local_node_bin() {
        #[cfg(target_os = "windows")]
        let npm = local_bin.join("npm.cmd");
        #[cfg(not(target_os = "windows"))]
        let npm = local_bin.join("npm");
        npm.to_string_lossy().to_string()
    } else {
        #[cfg(target_os = "windows")]
        let npm = "npm.cmd".to_string();
        #[cfg(not(target_os = "windows"))]
        let npm = "npm".to_string();
        npm
    };

    // Build PATH that includes local Node.js bin
    let enriched_path = build_enriched_path();

    // Always use --prefix to install into our controlled directory.
    // This avoids polluting system npm globals and ensures finalize_cli_install_paths
    // can reliably add the bin directory to PATH (fixes PowerShell not finding `claude`).
    let prefix_dir = npm_global_dir()?;
    std::fs::create_dir_all(&prefix_dir)
        .map_err(|e| format!("Failed to create npm-global dir: {}", e))?;

    // Use app-local npm cache to avoid EPERM when system cache dir is locked
    // (common on Windows with antivirus or concurrent npm processes).
    let cache_dir = npm_cache_dir()?;
    std::fs::create_dir_all(&cache_dir)
        .map_err(|e| format!("Failed to create npm-cache dir: {}", e))?;

    let registries: Vec<&str> = if china {
        vec![
            "https://registry.npmmirror.com",
            "https://mirrors.huaweicloud.com/repository/npm",
            "https://mirrors.cloud.tencent.com/npm",
            "https://registry.npmjs.org",
        ]
    } else {
        vec![
            "https://registry.npmjs.org",
            "https://registry.npmmirror.com",
        ]
    };

    let mut last_err = String::new();
    for registry in &registries {
        log::info!(
            "Trying npm install with registry: {} (prefix: {}, cache: {})",
            registry,
            prefix_dir.display(),
            cache_dir.display()
        );

        let _ = emit_to_frontend(
            app,
            "setup:download:progress",
            serde_json::json!({
                "downloaded": 0, "total": 0, "percent": 50, "phase": "npm_fallback"
            }),
        );

        // Build args — always use --prefix and --cache for isolation
        let args: Vec<String> = vec![
            "install".to_string(),
            "-g".to_string(),
            "@anthropic-ai/claude-code".to_string(),
            format!("--registry={}", registry),
            format!("--prefix={}", prefix_dir.display()),
            format!("--cache={}", cache_dir.display()),
        ];

        let args_str: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

        #[cfg(target_os = "windows")]
        let result = {
            let mut cmd = Command::new("cmd");
            cmd.arg("/C").arg(&npm_path);
            cmd.args(&args_str);
            cmd.env("PATH", &enriched_path)
                .stdin(Stdio::null())
                .creation_flags(0x08000000);
            tokio::time::timeout(std::time::Duration::from_secs(300), cmd.output()).await
        };
        #[cfg(not(target_os = "windows"))]
        let result = {
            let mut cmd = Command::new(&npm_path);
            cmd.args(&args_str)
                .env("PATH", &enriched_path)
                .stdin(Stdio::null());
            tokio::time::timeout(std::time::Duration::from_secs(300), cmd.output()).await
        };

        match result {
            Ok(Ok(output)) if output.status.success() => {
                log::info!("npm install succeeded via {}", registry);
                let _ = emit_to_frontend(
                    app,
                    "setup:download:progress",
                    serde_json::json!({
                        "downloaded": 0, "total": 0, "percent": 100, "phase": "installing"
                    }),
                );
                return Ok(());
            }
            Ok(Ok(output)) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                last_err = format!("npm install failed ({}): {}", registry, stderr);
                log::warn!("{}", last_err);
            }
            Ok(Err(e)) => {
                last_err = format!("npm not found or failed to run: {}", e);
                log::warn!("{}", last_err);
                return Err(last_err);
            }
            Err(_) => {
                last_err = format!("npm install timed out ({})", registry);
                log::warn!("{}", last_err);
            }
        }
    }

    Err(last_err)
}

/// Compare two semver-style version strings (e.g. "2.1.92" > "2.1.81").
/// Handles "v" prefix, "(Claude Code)" suffix, and non-numeric noise.
fn version_gt(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        // Take only the first whitespace-delimited token ("2.1.92 (Claude Code)" → "2.1.92")
        let ver = s
            .trim()
            .trim_start_matches('v')
            .split_whitespace()
            .next()
            .unwrap_or("");
        ver.split('.')
            .filter_map(|p| p.parse::<u64>().ok())
            .collect()
    };
    let va = parse(a);
    let vb = parse(b);
    // Only compare if both parsed to the same number of segments
    if va.len() != vb.len() && (va.is_empty() || vb.is_empty()) {
        return false;
    }
    va > vb
}

/// Return the platform key matching the server manifest (e.g. "win32-x64").
fn native_platform_key() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "win32-x64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "win32-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "darwin-arm64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "darwin-x64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-arm64"
    }
}

/// Probe a release base for `/latest` and return the version string.
async fn fetch_latest_version(client: &reqwest::Client, base: &str) -> Option<String> {
    let url = format!("{}/latest", base);
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    let v = text.trim().to_string();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Order the two release bases, prefer the one with the highest version.
///
/// This protects against mirror lag: if `herear.cn` is several versions behind
/// GCS (as happened 2026-04: GCS=2.1.114 vs mirror=2.1.92), we still serve the
/// latest to users and log a warning. If one source is unreachable, the other
/// is used unconditionally.
///
/// Returns `Vec<(base_url, version)>` in preferred order, empty if both fail.
async fn choose_native_sources(china: bool) -> Vec<(&'static str, String)> {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(6))
        .build()
    {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    // China: probe both (mirror has lower latency, GCS has the freshest version).
    // Non-China: GCS only — `herear.cn` is a China-oriented mirror with limited bandwidth.
    let bases: Vec<&'static str> = if china {
        vec![CLI_MIRROR_BASE, CLI_GCS_BASE]
    } else {
        vec![CLI_GCS_BASE]
    };

    let probes = futures_util::future::join_all(
        bases
            .iter()
            .map(|b| async { (*b, fetch_latest_version(&client, b).await) }),
    )
    .await;

    let mut available: Vec<(&'static str, String)> = probes
        .into_iter()
        .filter_map(|(b, v)| v.map(|v| (b, v)))
        .collect();

    if available.len() > 1 {
        // Log lag if the china mirror is behind GCS so ops can notice.
        if let (Some(mirror_v), Some(gcs_v)) = (
            available
                .iter()
                .find(|(b, _)| *b == CLI_MIRROR_BASE)
                .map(|(_, v)| v.clone()),
            available
                .iter()
                .find(|(b, _)| *b == CLI_GCS_BASE)
                .map(|(_, v)| v.clone()),
        ) {
            if version_gt(&gcs_v, &mirror_v) {
                log::info!(
                    "[native_download] mirror lag detected: herear.cn={} < GCS={} — preferring GCS",
                    mirror_v, gcs_v
                );
            }
        }
        // Sort descending by version — highest version first.
        available.sort_by(|a, b| {
            if version_gt(&a.1, &b.1) {
                std::cmp::Ordering::Less
            } else if version_gt(&b.1, &a.1) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        });
    }

    available
}

/// Download and install a native CLI binary into `~/.claude/local/`.
///
/// Shared by both `install_claude_cli` (first-time install) and `update_claude_cli`
/// (in-app update). Works for both China and non-China users:
///   - China: probes both `herear.cn` mirror and GCS, serves whichever has the
///     highest version (protects against mirror lag).
///   - Non-China: GCS only.
///
/// Native binary install is the preferred path because it bypasses the npm
/// optional-dependency fragility that caused TK-0.10.5's Windows install
/// failure (bin/claude.exe shipped by `@anthropic-ai/claude-code` was corrupt,
/// triggering Windows error 193 "16-bit application not supported").
async fn try_native_cli_download(app: Option<&AppHandle>, china: bool) -> Result<String, String> {
    let sources = choose_native_sources(china).await;
    if sources.is_empty() {
        return Err("No native release source reachable".to_string());
    }
    // All candidate sources agree on platform key + binary name; pick the winning
    // version from the first source and fetch its manifest for the checksum.
    let (primary_base, version) = sources[0].clone();
    log::info!(
        "[native_download] selected source: {} @ v{}",
        primary_base, version
    );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client: {e}"))?;

    // 1. Fetch manifest for checksum + binary name (try sources in order).
    let platform = native_platform_key();
    let mut expected_checksum = String::new();
    let mut binary_name = if cfg!(target_os = "windows") {
        "claude.exe"
    } else {
        "claude"
    }
    .to_string();
    let mut manifest_ok = false;

    for (base, ver) in &sources {
        if ver != &version {
            continue; // skip stale mirrors — we already committed to `version`
        }
        let url = format!("{}/{}/manifest.json", base, version);
        if let Ok(resp) = client.get(&url).send().await {
            if let Ok(manifest) = resp.json::<serde_json::Value>().await {
                if let Some(info) = manifest.get("platforms").and_then(|p| p.get(platform)) {
                    if let Some(cs) = info.get("checksum").and_then(|v| v.as_str()) {
                        expected_checksum = cs.to_string();
                    }
                    if let Some(bn) = info.get("binary").and_then(|v| v.as_str()) {
                        binary_name = bn.to_string();
                    }
                    manifest_ok = true;
                    break;
                }
            }
        }
    }
    if !manifest_ok {
        return Err(format!(
            "Cannot fetch manifest for v{} on platform {}",
            version, platform
        ));
    }

    // 2. Install path: ~/.claude/local/ (same layout as official install.sh).
    let home = dirs::home_dir().ok_or("Cannot determine home directory")?;
    let install_dir = home.join(".claude").join("local");
    std::fs::create_dir_all(&install_dir)
        .map_err(|e| format!("Cannot create ~/.claude/local/: {e}"))?;
    let dest_path = install_dir.join(&binary_name);
    let tmp_path = install_dir.join(format!("{}.tmp", binary_name));

    // 3. Stream binary to tmp file (~200MB).
    let dl_client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| format!("HTTP client: {e}"))?;

    let mut downloaded = false;
    for (base, ver) in &sources {
        if ver != &version {
            continue;
        }
        let url = format!("{}/{}/{}/{}", base, version, platform, binary_name);
        log::info!("[native_download] downloading from {}", url);
        if let Some(h) = app {
            let _ = emit_to_frontend(
                h,
                "setup:download:progress",
                serde_json::json!({
                    "downloaded": 0, "total": 0, "percent": 10, "phase": "native_download"
                }),
            );
        }

        let resp = match dl_client.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                log::warn!("[native_download] HTTP {} from {}", r.status(), base);
                continue;
            }
            Err(e) => {
                log::warn!("[native_download] request failed: {} ({})", e, base);
                continue;
            }
        };

        let total_bytes = resp.content_length();
        let mut written: u64 = 0;
        let mut stream = resp.bytes_stream();
        let mut file =
            std::fs::File::create(&tmp_path).map_err(|e| format!("Cannot create tmp file: {e}"))?;

        use std::io::Write;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("Download stream error: {e}"))?;
            file.write_all(&chunk)
                .map_err(|e| format!("Write error: {e}"))?;
            written += chunk.len() as u64;
            if let (Some(h), Some(total)) = (app, total_bytes) {
                let percent = ((written as f64 / total as f64) * 80.0) as u64 + 10;
                let _ = emit_to_frontend(
                    h,
                    "setup:download:progress",
                    serde_json::json!({
                        "downloaded": written, "total": total,
                        "percent": percent.min(90), "phase": "native_download"
                    }),
                );
            }
        }
        drop(file);

        // 4. Verify SHA-256 checksum.
        if !expected_checksum.is_empty() {
            use sha2::{Digest, Sha256};
            let data =
                std::fs::read(&tmp_path).map_err(|e| format!("Cannot read tmp file: {e}"))?;
            let actual = format!("{:x}", Sha256::digest(&data));
            if actual != expected_checksum {
                log::error!(
                    "[native_download] checksum mismatch: expected {}… got {}…",
                    &expected_checksum[..12.min(expected_checksum.len())],
                    &actual[..12.min(actual.len())]
                );
                let _ = std::fs::remove_file(&tmp_path);
                continue;
            }
            log::info!("[native_download] checksum verified");
        }

        downloaded = true;
        break;
    }

    if !downloaded {
        let _ = std::fs::remove_file(&tmp_path);
        return Err("All native download sources failed".to_string());
    }

    // 5. Set executable permission and move to final location.
    #[cfg(not(target_os = "windows"))]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o755));
    }

    // On Windows the running binary may be locked; try rename, then copy+delete.
    if std::fs::rename(&tmp_path, &dest_path).is_err() {
        std::fs::copy(&tmp_path, &dest_path).map_err(|e| format!("Cannot install binary: {e}"))?;
        let _ = std::fs::remove_file(&tmp_path);
    }

    log::info!(
        "[native_download] installed {} -> {}",
        binary_name,
        dest_path.display()
    );
    Ok(version)
}

/// Update the Claude CLI to the latest version.
/// Strategy (same for China and non-China):
///   Phase 1: Native binary via GCS (and herear.cn mirror for China) with lag detection
///   Phase 2: npm multi-registry fallback with version verification
#[tauri::command]
async fn update_claude_cli(app: AppHandle) -> Result<String, String> {
    let china = is_china_network().await;

    // Phase 1: Try native binary download.
    match try_native_cli_download(Some(&app), china).await {
        Ok(version) => {
            log::info!(
                "[update_claude_cli] native binary update success: v{}",
                version
            );
            return Ok(version);
        }
        Err(e) => {
            log::warn!(
                "[update_claude_cli] native binary skipped/failed: {}, using npm",
                e
            );
        }
    }

    // Phase 2: npm with multi-registry + version verification
    // For China: npmmirror first (fast), verify version matches target,
    // if stale → auto-retry with npm official
    let npm_path = if let Some(local_bin) = get_local_node_bin() {
        #[cfg(target_os = "windows")]
        let npm = local_bin.join("npm.cmd");
        #[cfg(not(target_os = "windows"))]
        let npm = local_bin.join("npm");
        npm.to_string_lossy().to_string()
    } else {
        #[cfg(target_os = "windows")]
        let npm = "npm.cmd".to_string();
        #[cfg(not(target_os = "windows"))]
        let npm = "npm".to_string();
        npm
    };

    let enriched_path = build_enriched_path();
    let prefix_dir = npm_global_dir()?;
    std::fs::create_dir_all(&prefix_dir)
        .map_err(|e| format!("Failed to create npm prefix dir: {e}"))?;
    let cache_dir = npm_cache_dir()?;
    std::fs::create_dir_all(&cache_dir).ok();

    // Fetch target version for post-install verification (herear.cn for China, GCS for others)
    let target_version = {
        let c = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        let urls = if china {
            vec![
                format!("{}/latest", CLI_MIRROR_BASE),
                format!("{}/latest", CLI_GCS_BASE),
            ]
        } else {
            vec![format!("{}/latest", CLI_GCS_BASE)]
        };
        let mut ver: Option<String> = None;
        for url in &urls {
            if let Ok(resp) = c.get(url).send().await {
                if let Ok(text) = resp.text().await {
                    let v = text.trim().to_string();
                    if !v.is_empty() {
                        ver = Some(v);
                        break;
                    }
                }
            }
        }
        ver
    };

    let registries: Vec<&str> = if china {
        vec![
            "https://registry.npmmirror.com",
            "https://registry.npmjs.org",
        ]
    } else {
        vec!["https://registry.npmjs.org"]
    };

    let mut last_err = String::new();
    for registry in &registries {
        log::info!("[update_claude_cli] trying npm registry: {}", registry);
        let _ = emit_to_frontend(
            &app,
            "setup:download:progress",
            serde_json::json!({
                "downloaded": 0, "total": 0, "percent": 30, "phase": "npm_fallback"
            }),
        );

        let args: Vec<String> = vec![
            "install".to_string(),
            "-g".to_string(),
            "@anthropic-ai/claude-code@latest".to_string(),
            format!("--registry={}", registry),
            format!("--prefix={}", prefix_dir.display()),
            format!("--cache={}", cache_dir.display()),
        ];
        let args_str: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

        #[cfg(target_os = "windows")]
        let result = {
            let mut cmd = Command::new("cmd");
            cmd.arg("/C").arg(&npm_path);
            cmd.args(&args_str);
            cmd.env("PATH", &enriched_path)
                .stdin(Stdio::null())
                .creation_flags(0x08000000);
            tokio::time::timeout(std::time::Duration::from_secs(300), cmd.output()).await
        };
        #[cfg(not(target_os = "windows"))]
        let result = {
            let mut cmd = Command::new(&npm_path);
            cmd.args(&args_str);
            cmd.env("PATH", &enriched_path).stdin(Stdio::null());
            tokio::time::timeout(std::time::Duration::from_secs(300), cmd.output()).await
        };

        match result {
            Ok(Ok(output)) if output.status.success() => {
                let check = check_claude_cli().await.unwrap_or(CliStatus {
                    installed: false,
                    version: None,
                    path: None,
                    git_bash_missing: false,
                });
                let version = check.version.unwrap_or_else(|| "unknown".to_string());
                log::info!(
                    "[update_claude_cli] npm installed v{} from {}",
                    version, registry
                );
                let _ = emit_to_frontend(
                    &app,
                    "setup:download:progress",
                    serde_json::json!({
                        "downloaded": 0, "total": 0, "percent": 100, "phase": "complete"
                    }),
                );

                // Version verification: if target is known and installed version is stale,
                // try next registry (npmmirror may be behind)
                if let Some(ref target) = target_version {
                    if version != *target && version_gt(target, &version) {
                        log::warn!(
                            "[update_claude_cli] v{} < target v{}, trying next registry",
                            version, target
                        );
                        last_err = format!(
                            "Mirror {} has v{} but latest is v{}",
                            registry, version, target
                        );
                        continue;
                    }
                }

                return Ok(version);
            }
            Ok(Ok(output)) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                last_err = format!(
                    "npm install failed ({}): {}",
                    registry,
                    stderr.chars().take(500).collect::<String>()
                );
                log::warn!("[update_claude_cli] {}", last_err);
            }
            Ok(Err(e)) => {
                last_err = format!("Failed to run npm: {e}");
                log::warn!("[update_claude_cli] {}", last_err);
            }
            Err(_) => {
                last_err = format!("npm install timed out ({})", registry);
                log::warn!("[update_claude_cli] {}", last_err);
            }
        }
    }

    Err(last_err)
}

/// Check if a newer CLI version is available.
/// Sources: herear.cn mirror (China-first) → GCS → npm registry.
#[derive(serde::Serialize)]
struct CliUpdateCheck {
    current: Option<String>,
    latest: Option<String>,
    update_available: bool,
}

#[tauri::command]
async fn check_cli_update() -> Result<CliUpdateCheck, String> {
    let cli = check_claude_cli().await.ok();
    let current = cli.as_ref().and_then(|c| c.version.clone());

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap_or_default();

    let china = is_china_network().await;

    // Version check sources: China users try herear.cn first (GCS may be slow/blocked)
    let version_urls: Vec<String> = if china {
        vec![
            format!("{}/latest", CLI_MIRROR_BASE),
            format!("{}/latest", CLI_GCS_BASE),
        ]
    } else {
        vec![
            format!("{}/latest", CLI_GCS_BASE),
            format!("{}/latest", CLI_MIRROR_BASE),
        ]
    };

    let mut latest: Option<String> = None;
    for url in &version_urls {
        if let Ok(resp) = client.get(url).send().await {
            if resp.status().is_success() {
                if let Ok(text) = resp.text().await {
                    let v = text.trim().to_string();
                    if !v.is_empty() {
                        latest = Some(v);
                        break;
                    }
                }
            }
        }
    }

    // Final fallback: npm registry
    if latest.is_none() {
        if let Ok(resp) = client
            .get("https://registry.npmjs.org/@anthropic-ai/claude-code/latest")
            .header("Accept", "application/json")
            .send()
            .await
        {
            let json: serde_json::Value = resp.json().await.unwrap_or_default();
            latest = json
                .get("version")
                .and_then(|v| v.as_str())
                .map(String::from);
        }
    }

    let update_available = match (&current, &latest) {
        (Some(cur), Some(lat)) => version_gt(lat.trim(), cur.trim()),
        _ => false,
    };

    Ok(CliUpdateCheck {
        current,
        latest,
        update_available,
    })
}

/// Install the Claude CLI via npm with network-aware mirror selection:
/// 0. Detect network environment (China vs Global)
/// 1. (Windows) Ensure git-bash is available — auto-install PortableGit if missing
/// 2. Ensure npm is available — download Node.js locally if needed
/// 3. Install CLI via npm with region-appropriate registry mirrors
#[tauri::command]
async fn install_claude_cli(app: AppHandle) -> Result<(), String> {
    // Skip installation if CLI already exists on system.
    // On Windows, still continue when git-bash is missing because reinstall is the repair path.
    let existing_cli = find_claude_binary();
    #[cfg(target_os = "windows")]
    let can_skip_install = existing_cli.is_some() && find_git_bash().is_some();
    #[cfg(not(target_os = "windows"))]
    let can_skip_install = existing_cli.is_some();
    if can_skip_install {
        log::info!("CLI already found on system, skipping installation");
        let _ = emit_to_frontend(
            &app,
            "setup:download:progress",
            serde_json::json!({
                "downloaded": 0, "total": 0, "percent": 100, "phase": "complete"
            }),
        );
        return Ok(());
    }

    // Phase 0: Detect network environment (used by all subsequent phases)
    let china = is_china_network().await;

    // Phase 1 (Windows only): Ensure git-bash is available
    #[cfg(target_os = "windows")]
    {
        if find_git_bash().is_none() {
            log::info!("git-bash not found, auto-installing PortableGit...");
            install_git_bash_inner(&app, china).await.map_err(|e| {
                format!(
                    "Failed to install Git for Windows: {}. \
                     Please install Git for Windows manually: https://git-scm.com/downloads/win",
                    e
                )
            })?;
        }

        // If CLI is already installed (only git-bash was missing), skip download phases
        if find_claude_binary().is_some() {
            log::info!("CLI already installed, git-bash was the only missing dependency");
            finalize_cli_install_paths(&app);
            return Ok(());
        }
    }

    // Phase 2: Try native binary download first.
    // Preferred over npm because:
    //   (a) Binary is served directly by Anthropic's GCS bucket — no npm
    //       optional-dependency machinery that can silently skip the
    //       Windows-specific package (TK-0.10.5 field report).
    //   (b) No Node.js dependency on the happy path. Node.js install is
    //       still triggered below if native fails, so npm can take over.
    match try_native_cli_download(Some(&app), china).await {
        Ok(version) => {
            log::info!(
                "[install_claude_cli] native binary install success: v{}",
                version
            );
            finalize_cli_install_paths(&app);
            let _ = emit_to_frontend(
                &app,
                "setup:download:progress",
                serde_json::json!({
                    "downloaded": 0, "total": 0, "percent": 100, "phase": "complete"
                }),
            );
            return Ok(());
        }
        Err(e) => {
            log::warn!(
                "[install_claude_cli] native binary unavailable: {}, falling back to npm",
                e
            );
        }
    }

    // Phase 3: Ensure npm is available for the fallback path.
    let has_npm = is_system_npm_available().await || get_local_node_bin().is_some();

    if !has_npm {
        log::info!("npm not available, deploying Node.js locally...");
        install_node_env_inner(&app, china).await.map_err(|e| {
            format!(
                "Failed to install Node.js runtime: {}. Please install Node.js manually.",
                e
            )
        })?;
    }

    // Phase 4: Install CLI via npm (fallback).
    install_cli_via_npm(&app, china)
        .await
        .map_err(|npm_err| format!("CLI installation failed via npm: {}", npm_err))?;

    log::info!("CLI installed via npm");
    finalize_cli_install_paths(&app);
    Ok(())
}

/// Inject a directory into the user's Unix shell profile PATH.
/// Appends an export line to the first existing profile file (.zshrc, .bashrc, etc.).
#[cfg(not(target_os = "windows"))]
fn inject_unix_shell_path(dir: &str) {
    let home = match dirs::home_dir() {
        Some(h) => h,
        None => return,
    };
    let export_line = format!("export PATH=\"{}:$PATH\"", dir);
    let marker = "# Added by TOKENICODE";
    let block = format!("\n{}\n{}\n", marker, export_line);

    let profiles = [
        home.join(".zshrc"),
        home.join(".bashrc"),
        home.join(".bash_profile"),
        home.join(".profile"),
    ];

    // Check if already injected
    for p in &profiles {
        if let Ok(c) = std::fs::read_to_string(p) {
            if c.contains(&export_line) {
                return;
            }
        }
    }

    // Append to the first existing profile
    for p in &profiles {
        if p.exists() {
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(p) {
                use std::io::Write;
                let _ = f.write_all(block.as_bytes());
                log::info!("Injected PATH into {}", p.display());
                return;
            }
        }
    }

    // None exist — create ~/.profile
    let _ = std::fs::write(home.join(".profile"), block);
    log::info!("Created ~/.profile with PATH injection");
}

/// Post-install: add relevant directories to Windows user PATH and emit completion.
fn finalize_cli_install_paths(app: &AppHandle) {
    #[cfg(target_os = "windows")]
    {
        // Collect all directories that should be on PATH
        let mut dirs_to_add: Vec<String> = vec![];

        if let Some(cli_dir) = cli_download_dir() {
            dirs_to_add.push(cli_dir.to_string_lossy().to_string());
        }
        if let Some(node_bin) = get_local_node_bin() {
            dirs_to_add.push(node_bin.to_string_lossy().to_string());
        }
        if let Some(npm_bin) = get_npm_global_bin() {
            dirs_to_add.push(npm_bin.to_string_lossy().to_string());
        }
        // Include local PortableGit bin and cmd directories
        if let Ok(git_dir) = git_download_dir() {
            let git_bin = git_dir.join("bin");
            if git_bin.exists() {
                dirs_to_add.push(git_bin.to_string_lossy().to_string());
            }
            let git_cmd = git_dir.join("cmd");
            if git_cmd.exists() {
                dirs_to_add.push(git_cmd.to_string_lossy().to_string());
            }
        }

        for dir in &dirs_to_add {
            let ps_script = format!(
                "$old = [Environment]::GetEnvironmentVariable('Path','User'); \
                 if ($old -and -not $old.Contains('{}')) {{ \
                   [Environment]::SetEnvironmentVariable('Path', $old + ';{}', 'User') \
                 }} elseif (-not $old) {{ \
                   [Environment]::SetEnvironmentVariable('Path', '{}', 'User') \
                 }}",
                dir.replace('\'', "''"),
                dir.replace('\'', "''"),
                dir.replace('\'', "''"),
            );
            let path_result = std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
                .creation_flags(0x08000000)
                .output();
            match path_result {
                Ok(output) if output.status.success() => {
                    log::info!("Added to user PATH: {}", dir);
                }
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    log::warn!("Failed to add to PATH: {}", stderr);
                }
                Err(e) => log::error!("Failed to run PowerShell for PATH: {}", e),
            }
        }

        // Set CLAUDE_CODE_GIT_BASH_PATH user env var so `claude` works from any terminal
        if let Some(bash_path) = find_git_bash() {
            let ps_script = format!(
                "[Environment]::SetEnvironmentVariable('CLAUDE_CODE_GIT_BASH_PATH', '{}', 'User')",
                bash_path.replace('\'', "''"),
            );
            let result = std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
                .creation_flags(0x08000000)
                .output();
            match result {
                Ok(output) if output.status.success() => {
                    log::info!("Set CLAUDE_CODE_GIT_BASH_PATH={}", bash_path);
                }
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    log::warn!("Failed to set CLAUDE_CODE_GIT_BASH_PATH: {}", stderr);
                }
                Err(e) => log::error!("Failed to run PowerShell for env var: {}", e),
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(node_bin) = get_local_node_bin() {
            inject_unix_shell_path(&node_bin.to_string_lossy());
        }
        if let Some(npm_bin) = get_npm_global_bin() {
            inject_unix_shell_path(&npm_bin.to_string_lossy());
        }
        let _ = app;
    }

    let _ = emit_to_frontend(
        app,
        "setup:download:progress",
        serde_json::json!({
            "downloaded": 0, "total": 0, "percent": 100, "phase": "complete"
        }),
    );
}

// ─── Node.js local deployment ──────────────────────────────────────────

/// Hardcoded Node.js LTS version for local deployment.
const NODE_LTS_VERSION: &str = "v22.22.0";

/// Primary Node.js download base URL (official).
const NODE_DIST_OFFICIAL: &str = "https://nodejs.org/dist";

/// China mirror: npmmirror CDN for Node.js binaries.
const NODE_DIST_NPMMIRROR: &str = "https://cdn.npmmirror.com/binaries/node";

/// China mirror: Huawei Cloud for Node.js binaries.
const NODE_DIST_HUAWEI: &str = "https://mirrors.huaweicloud.com/nodejs";

/// Directory for app-local Node.js installation.
fn node_download_dir() -> Result<std::path::PathBuf, String> {
    app_data_dir().map(|d| d.join("node"))
}

/// Directory for npm global installs (--prefix target).
pub(crate) fn npm_global_dir() -> Result<std::path::PathBuf, String> {
    app_data_dir().map(|d| d.join("npm-global"))
}

/// Directory for npm cache (avoids system cache EPERM on Windows).
fn npm_cache_dir() -> Result<std::path::PathBuf, String> {
    app_data_dir().map(|d| d.join("npm-cache"))
}

/// Get the bin directory of the local Node.js installation, if it exists.
pub(crate) fn get_local_node_bin() -> Option<std::path::PathBuf> {
    let node_dir = node_download_dir().ok()?;
    #[cfg(target_os = "windows")]
    {
        // Windows: node.exe is at the root of the extracted directory
        let node_exe = node_dir.join("node.exe");
        if node_exe.exists() {
            return Some(node_dir);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let bin = node_dir.join("bin");
        if bin.join("node").exists() {
            return Some(bin);
        }
    }
    None
}

/// Get the bin directory of npm-global, if it exists.
pub(crate) fn get_npm_global_bin() -> Option<std::path::PathBuf> {
    let dir = npm_global_dir().ok()?;
    #[cfg(target_os = "windows")]
    let bin = dir.clone();
    #[cfg(not(target_os = "windows"))]
    let bin = dir.join("bin");
    if bin.exists() {
        Some(bin)
    } else {
        None
    }
}

/// Determine Node.js archive filename and format for the current platform.
fn get_node_archive_info() -> Result<(String, &'static str), String> {
    // Returns (filename, extension)
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok((format!("node-{}-darwin-arm64", NODE_LTS_VERSION), "tar.gz")),
        ("macos", "x86_64") => Ok((format!("node-{}-darwin-x64", NODE_LTS_VERSION), "tar.gz")),
        ("windows", "x86_64") => Ok((format!("node-{}-win-x64", NODE_LTS_VERSION), "zip")),
        ("windows", "aarch64") => Ok((format!("node-{}-win-arm64", NODE_LTS_VERSION), "zip")),
        ("linux", "x86_64") => Ok((format!("node-{}-linux-x64", NODE_LTS_VERSION), "tar.gz")),
        ("linux", "aarch64") => Ok((format!("node-{}-linux-arm64", NODE_LTS_VERSION), "tar.gz")),
        (os, arch) => Err(format!("Unsupported platform for Node.js: {}-{}", os, arch)),
    }
}

/// Check if npm is available on the system (not counting local Node.js).
async fn is_system_npm_available() -> bool {
    let enriched_path = build_enriched_path();

    // 1. Direct PATH check
    #[cfg(target_os = "windows")]
    let result = {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "npm.cmd", "--version"])
            .env("PATH", &enriched_path)
            .stdin(Stdio::null())
            .creation_flags(0x08000000);
        tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output()).await
    };
    #[cfg(not(target_os = "windows"))]
    let result = {
        let mut cmd = Command::new("npm");
        cmd.arg("--version")
            .env("PATH", &enriched_path)
            .stdin(Stdio::null());
        tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output()).await
    };

    if matches!(&result, Ok(Ok(output)) if output.status.success()) {
        return true;
    }

    // 2. Fallback: login shell (macOS/Linux GUI apps don't inherit shell PATH)
    #[cfg(not(target_os = "windows"))]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
        let shell_result = {
            let mut cmd = Command::new(&shell);
            cmd.args(["-l", "-c", "npm --version"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output()).await
        };
        if matches!(shell_result, Ok(Ok(output)) if output.status.success()) {
            log::warn!(
                "npm found via login shell ({}) but not via enriched PATH",
                shell
            );
            return true;
        }
    }

    false
}

#[derive(Serialize)]
struct NodeEnvStatus {
    node_available: bool,
    node_version: Option<String>,
    node_source: Option<String>, // "system" | "local"
    npm_available: bool,
}

#[tauri::command]
async fn check_node_env() -> Result<NodeEnvStatus, String> {
    let enriched_path = build_enriched_path();

    // 1. Check local Node.js first
    if let Some(local_bin) = get_local_node_bin() {
        let node_path = local_bin.join(if cfg!(target_os = "windows") {
            "node.exe"
        } else {
            "node"
        });
        let mut node_cmd = Command::new(&node_path);
        node_cmd.arg("--version").stdin(Stdio::null());
        #[cfg(target_os = "windows")]
        node_cmd.creation_flags(0x08000000);
        if let Ok(Ok(output)) =
            tokio::time::timeout(std::time::Duration::from_secs(10), node_cmd.output()).await
        {
            if output.status.success() {
                let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
                return Ok(NodeEnvStatus {
                    node_available: true,
                    node_version: Some(version),
                    node_source: Some("local".to_string()),
                    npm_available: true, // local Node.js always comes with npm
                });
            }
        }
    }

    // 2. Check system Node.js
    #[cfg(target_os = "windows")]
    let node_result = {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "node", "--version"])
            .env("PATH", &enriched_path)
            .stdin(Stdio::null())
            .creation_flags(0x08000000);
        tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output()).await
    };
    #[cfg(not(target_os = "windows"))]
    let node_result = {
        let mut cmd = Command::new("node");
        cmd.arg("--version")
            .env("PATH", &enriched_path)
            .stdin(Stdio::null());
        tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output()).await
    };

    match node_result {
        Ok(Ok(output)) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let npm_available = is_system_npm_available().await;
            Ok(NodeEnvStatus {
                node_available: true,
                node_version: Some(version),
                node_source: Some("system".to_string()),
                npm_available,
            })
        }
        _ => Ok(NodeEnvStatus {
            node_available: false,
            node_version: None,
            node_source: None,
            npm_available: is_system_npm_available().await,
        }),
    }
}

/// Download and extract Node.js LTS to the local app directory.
#[tauri::command]
async fn install_node_env(app: AppHandle) -> Result<(), String> {
    let china = is_china_network().await;
    install_node_env_inner(&app, china).await
}

async fn install_node_env_inner(app: &AppHandle, china: bool) -> Result<(), String> {
    let (archive_name, ext) = get_node_archive_info()?;
    let filename = format!("{}.{}", archive_name, ext);

    let install_dir = node_download_dir()?;
    std::fs::create_dir_all(&install_dir)
        .map_err(|e| format!("Failed to create node dir: {}", e))?;

    let client = build_smart_http_client(
        std::time::Duration::from_secs(10),
        std::time::Duration::from_secs(120),
    )
    .await;

    // Network-aware source ordering
    let sources: Vec<String> = if china {
        vec![
            format!("{}/{}/{}", NODE_DIST_NPMMIRROR, NODE_LTS_VERSION, filename),
            format!("{}/{}/{}", NODE_DIST_HUAWEI, NODE_LTS_VERSION, filename),
            format!("{}/{}/{}", NODE_DIST_OFFICIAL, NODE_LTS_VERSION, filename),
        ]
    } else {
        vec![
            format!("{}/{}/{}", NODE_DIST_OFFICIAL, NODE_LTS_VERSION, filename),
            format!("{}/{}/{}", NODE_DIST_NPMMIRROR, NODE_LTS_VERSION, filename),
        ]
    };

    let mut last_err = String::new();
    let mut archive_bytes: Option<Vec<u8>> = None;

    for (i, url) in sources.iter().enumerate() {
        log::info!("Trying Node.js download: {}", url);
        let _ = emit_to_frontend(
            app,
            "setup:download:progress",
            serde_json::json!({
                "downloaded": 0, "total": 0, "percent": 0, "phase": "node_downloading"
            }),
        );

        match download_with_progress(app, &client, url, "node_downloading").await {
            Ok(bytes) => {
                log::info!("Node.js download succeeded from source {}", i);
                archive_bytes = Some(bytes);
                break;
            }
            Err(e) => {
                last_err = format!("Source {}: {}", url, e);
                log::warn!("{}", last_err);
            }
        }
    }

    let bytes = archive_bytes
        .ok_or_else(|| format!("All Node.js download sources failed: {}", last_err))?;

    // Extract
    let _ = emit_to_frontend(
        app,
        "setup:download:progress",
        serde_json::json!({
            "downloaded": 0, "total": 0, "percent": 85, "phase": "node_extracting"
        }),
    );

    extract_node_archive(&bytes, ext, &archive_name, &install_dir)?;

    // Set executable permissions on Unix
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let bin_dir = install_dir.join("bin");
        if bin_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(&bin_dir) {
                for entry in entries.flatten() {
                    let _ = std::fs::set_permissions(
                        entry.path(),
                        std::fs::Permissions::from_mode(0o755),
                    );
                }
            }
        }
    }

    let _ = emit_to_frontend(
        app,
        "setup:download:progress",
        serde_json::json!({
            "downloaded": 0, "total": 0, "percent": 100, "phase": "node_complete"
        }),
    );

    log::info!(
        "Node.js {} installed to {:?}",
        NODE_LTS_VERSION, install_dir
    );
    Ok(())
}

// ─── Git for Windows (PortableGit) local deployment ─────────────────────────

/// PortableGit version for auto-deployment on Windows (when git-bash is missing).
#[cfg(target_os = "windows")]
const GIT_PORTABLE_VERSION: &str = "2.47.1.2";

/// Git for Windows release tag (used in download URLs).
#[cfg(target_os = "windows")]
const GIT_RELEASE_TAG: &str = "v2.47.1.windows.2";

/// GitHub releases URL for Git for Windows.
#[cfg(target_os = "windows")]
const GIT_DIST_GITHUB: &str = "https://github.com/git-for-windows/git/releases/download";

/// China mirror: npmmirror binary mirror.
#[cfg(target_os = "windows")]
const GIT_DIST_NPMMIRROR: &str = "https://registry.npmmirror.com/-/binary/git-for-windows";

/// China mirror: Huawei Cloud.
#[cfg(target_os = "windows")]
const GIT_DIST_HUAWEI: &str = "https://mirrors.huaweicloud.com/git-for-windows";

/// Download and install PortableGit to provide bash.exe on Windows.
/// The .7z.exe self-extracting archive is downloaded and executed silently.
#[cfg(target_os = "windows")]
async fn install_git_bash_inner(app: &AppHandle, china: bool) -> Result<(), String> {
    let install_dir = git_download_dir()?;

    // If an incomplete installation exists (no bash.exe), clean it up
    if install_dir.exists() {
        let bash = install_dir.join("bin").join("bash.exe");
        if !bash.exists() {
            log::warn!("Incomplete Git installation found, cleaning up...");
            let _ = std::fs::remove_dir_all(&install_dir);
        }
    }

    // Already installed?
    if install_dir.join("bin").join("bash.exe").exists() {
        log::info!("PortableGit already installed at {:?}", install_dir);
        return Ok(());
    }

    std::fs::create_dir_all(&install_dir)
        .map_err(|e| format!("Failed to create git dir: {}", e))?;

    // Determine architecture: x64 or arm64 (64-bit only)
    let arch_suffix = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "64", // x86_64 and fallback
    };
    let filename = format!(
        "PortableGit-{}-{}-bit.7z.exe",
        GIT_PORTABLE_VERSION, arch_suffix
    );

    let sources: Vec<String> = if china {
        vec![
            // China: Huawei fastest, then npmmirror, GitHub last
            format!("{}/{}/{}", GIT_DIST_HUAWEI, GIT_RELEASE_TAG, filename),
            format!("{}/{}/{}", GIT_DIST_NPMMIRROR, GIT_RELEASE_TAG, filename),
            format!("{}/{}/{}", GIT_DIST_GITHUB, GIT_RELEASE_TAG, filename),
        ]
    } else {
        vec![
            format!("{}/{}/{}", GIT_DIST_GITHUB, GIT_RELEASE_TAG, filename),
            format!("{}/{}/{}", GIT_DIST_HUAWEI, GIT_RELEASE_TAG, filename),
            format!("{}/{}/{}", GIT_DIST_NPMMIRROR, GIT_RELEASE_TAG, filename),
        ]
    };

    let client = build_smart_http_client(
        std::time::Duration::from_secs(15), // Fast failover between mirrors
        std::time::Duration::from_secs(300), // 5 min for large download
    )
    .await;

    let mut last_err = String::new();
    let mut archive_bytes: Option<Vec<u8>> = None;

    for url in &sources {
        log::info!("Trying PortableGit download: {}", url);
        let _ = emit_to_frontend(
            app,
            "setup:download:progress",
            serde_json::json!({
                "downloaded": 0, "total": 0, "percent": 0, "phase": "git_downloading"
            }),
        );

        match download_with_progress(app, &client, url, "git_downloading").await {
            Ok(bytes) => {
                log::info!("PortableGit download succeeded ({} bytes)", bytes.len());
                archive_bytes = Some(bytes);
                break;
            }
            Err(e) => {
                last_err = format!("Source {}: {}", url, e);
                log::warn!("{}", last_err);
            }
        }
    }

    let bytes =
        archive_bytes.ok_or_else(|| format!("All Git download sources failed: {}", last_err))?;

    // Write the .7z.exe to a temp file
    let temp_path = install_dir.join(&filename);
    std::fs::write(&temp_path, &bytes)
        .map_err(|e| format!("Failed to write PortableGit archive: {}", e))?;

    let _ = emit_to_frontend(
        app,
        "setup:download:progress",
        serde_json::json!({
            "downloaded": 0, "total": 0, "percent": 85, "phase": "git_extracting"
        }),
    );

    // Run the self-extracting archive silently: -o<dir> -y
    log::info!("Extracting PortableGit to {:?}...", install_dir);
    let extract_result = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        Command::new(&temp_path)
            .args([&format!("-o{}", install_dir.display()), "-y"])
            .stdin(Stdio::null())
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .output(),
    )
    .await;

    // Clean up the downloaded archive regardless of result
    let _ = std::fs::remove_file(&temp_path);

    match extract_result {
        Ok(Ok(output)) if output.status.success() => {
            log::info!("PortableGit extraction succeeded");
        }
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "PortableGit extraction failed (exit {}): {}",
                output.status, stderr
            ));
        }
        Ok(Err(e)) => {
            return Err(format!("Failed to run PortableGit extractor: {}", e));
        }
        Err(_) => {
            return Err("PortableGit extraction timed out after 120s".to_string());
        }
    }

    // Verify bash.exe exists
    let bash = install_dir.join("bin").join("bash.exe");
    if !bash.exists() {
        return Err("bash.exe not found after PortableGit extraction".to_string());
    }

    let _ = emit_to_frontend(
        app,
        "setup:download:progress",
        serde_json::json!({
            "downloaded": 0, "total": 0, "percent": 100, "phase": "git_complete"
        }),
    );

    log::info!("PortableGit installed to {:?}", install_dir);
    Ok(())
}

/// Download a URL with streaming progress events.
async fn download_with_progress(
    app: &AppHandle,
    client: &reqwest::Client,
    url: &str,
    phase: &str,
) -> Result<Vec<u8>, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Request failed: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }

    let total = resp.content_length().unwrap_or(0);
    let mut downloaded: u64 = 0;
    let mut bytes = Vec::with_capacity(total as usize);
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("Stream error: {}", e))?;
        bytes.extend_from_slice(&chunk);
        downloaded += chunk.len() as u64;

        let percent = if total > 0 {
            (downloaded * 80 / total) as u8
        } else {
            0
        };
        let _ = emit_to_frontend(
            app,
            "setup:download:progress",
            serde_json::json!({
                "downloaded": downloaded, "total": total, "percent": percent, "phase": phase
            }),
        );
    }

    Ok(bytes)
}

/// Extract a Node.js archive (tar.gz or zip) into the target directory.
fn extract_node_archive(
    data: &[u8],
    ext: &str,
    _archive_name: &str,
    install_dir: &std::path::Path,
) -> Result<(), String> {
    match ext {
        "tar.gz" => {
            let decoder = flate2::read::GzDecoder::new(std::io::Cursor::new(data));
            let mut archive = tar::Archive::new(decoder);

            // Node.js tar.gz extracts to a subdirectory like "node-v22.22.0-darwin-arm64/"
            // We want the contents directly in install_dir
            for entry in archive.entries().map_err(|e| format!("tar error: {}", e))? {
                let mut entry = entry.map_err(|e| format!("tar entry error: {}", e))?;
                let path = entry.path().map_err(|e| format!("path error: {}", e))?;

                // Strip the top-level directory (e.g., "node-v22.22.0-darwin-arm64/bin/node" -> "bin/node")
                let stripped: std::path::PathBuf = path
                    .components()
                    .skip(1) // skip "node-v22.22.0-platform/"
                    .collect();

                if stripped.as_os_str().is_empty() {
                    continue; // skip the top-level dir itself
                }

                let target = install_dir.join(&stripped);
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }

                entry
                    .unpack(&target)
                    .map_err(|e| format!("unpack error for {:?}: {}", stripped, e))?;
            }
            Ok(())
        }
        "zip" => {
            let reader = std::io::Cursor::new(data);
            let mut archive =
                zip::ZipArchive::new(reader).map_err(|e| format!("zip open error: {}", e))?;

            for i in 0..archive.len() {
                let mut file = archive
                    .by_index(i)
                    .map_err(|e| format!("zip entry error: {}", e))?;

                let name = file.name().to_string();
                // Strip top-level directory (e.g., "node-v22.22.0-win-x64/node.exe" -> "node.exe")
                let stripped: String = name.splitn(2, '/').nth(1).unwrap_or("").to_string();
                if stripped.is_empty() {
                    continue;
                }

                let target = install_dir.join(&stripped);
                if file.is_dir() {
                    let _ = std::fs::create_dir_all(&target);
                } else {
                    if let Some(parent) = target.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let mut outfile = std::fs::File::create(&target)
                        .map_err(|e| format!("create file error: {}", e))?;
                    std::io::copy(&mut file, &mut outfile)
                        .map_err(|e| format!("write error: {}", e))?;
                }
            }
            Ok(())
        }
        _ => Err(format!("Unsupported archive format: {}", ext)),
    }
}

/// Start the Claude OAuth login flow by running `claude login`.
#[tauri::command]
async fn start_claude_login(app: AppHandle) -> Result<(), String> {
    let claude_bin = find_claude_binary().ok_or_else(|| {
        "Claude CLI not found. Please install it first via the Setup Wizard.".to_string()
    })?;
    let enriched_path = build_enriched_path();

    // On Windows, .cmd/.bat files must be launched via cmd /C (same logic as start_session)
    #[cfg(target_os = "windows")]
    let mut child = {
        let needs_cmd = claude_bin.ends_with(".cmd")
            || claude_bin.ends_with(".bat")
            || (!claude_bin.contains('\\')
                && !claude_bin.contains('/')
                && !claude_bin.contains('.'));
        let mut cmd = if needs_cmd {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(&claude_bin);
            c
        } else {
            Command::new(&claude_bin)
        };
        cmd.args(["login"])
            .env("PATH", &enriched_path)
            .env_remove("CLAUDECODE")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .spawn()
            .map_err(|e| format!("Failed to start login (tried '{}'): {}", claude_bin, e))?
    };
    #[cfg(not(target_os = "windows"))]
    let mut child = Command::new(&claude_bin)
        .args(["login"])
        .env("PATH", &enriched_path)
        .env_remove("CLAUDECODE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to start login (tried '{}'): {}", claude_bin, e))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let app1 = app.clone();
    let stdout_handle = tokio::spawn(async move {
        if let Some(out) = stdout {
            let reader = BufReader::new(out);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = emit_to_frontend(
                    &app1,
                    "setup:login:output",
                    serde_json::json!({ "stream": "stdout", "line": line }),
                );
            }
        }
    });

    let app2 = app.clone();
    let stderr_handle = tokio::spawn(async move {
        if let Some(err) = stderr {
            let reader = BufReader::new(err);
            let mut lines = reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = emit_to_frontend(
                    &app2,
                    "setup:login:output",
                    serde_json::json!({ "stream": "stderr", "line": line }),
                );
            }
        }
    });

    let status = child
        .wait()
        .await
        .map_err(|e| format!("Login process error: {}", e))?;

    let _ = stdout_handle.await;
    let _ = stderr_handle.await;

    let code = status.code().unwrap_or(-1);
    let _ = app.emit_to(
        "main",
        "setup:login:exit",
        serde_json::json!({ "code": code }),
    );

    if code != 0 {
        return Err(format!("Login exited with code {}", code));
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
struct AuthStatus {
    authenticated: bool,
    unknown: bool,
}

/// Check whether the Claude CLI is authenticated by running a lightweight check.
#[tauri::command]
async fn check_claude_auth() -> Result<AuthStatus, String> {
    let claude_bin = find_claude_binary().unwrap_or_else(|| {
        #[cfg(target_os = "windows")]
        {
            "claude.cmd".to_string()
        }
        #[cfg(not(target_os = "windows"))]
        {
            "claude".to_string()
        }
    });
    let enriched_path = build_enriched_path();

    // First try a quick credential file check (instant, no subprocess)
    if let Some(home) = dirs::home_dir() {
        let cred_path = home.join(".claude").join("credentials.json");
        if cred_path.exists() {
            // Parse JSON and check for actual token fields
            if let Ok(content) = std::fs::read_to_string(&cred_path) {
                if let Ok(json) = serde_json::from_str::<Value>(&content) {
                    let has_token = ["claudeAiOAuthToken", "accessToken", "token", "apiKey"]
                        .iter()
                        .any(|key| {
                            json.get(key)
                                .and_then(|v| v.as_str())
                                .map(|s| !s.is_empty())
                                .unwrap_or(false)
                        });
                    if has_token {
                        return Ok(AuthStatus {
                            authenticated: true,
                            unknown: false,
                        });
                    }
                }
                // JSON invalid or no token found — fall through to claude doctor
            }
        }
        // Also check .claude.json (older format)
        let alt_path = std::path::Path::new(&home).join(".claude.json");
        if alt_path.exists() {
            return Ok(AuthStatus {
                authenticated: true,
                unknown: false,
            });
        }
    }

    // Fallback: run `claude doctor` with a shorter timeout
    #[cfg(target_os = "windows")]
    let mut cmd = if claude_needs_cmd_wrapper(&claude_bin) {
        let mut c = Command::new("cmd");
        c.args(["/C", &claude_bin, "doctor"]);
        c
    } else {
        let mut c = Command::new(&claude_bin);
        c.arg("doctor");
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = Command::new(&claude_bin);
        c.arg("doctor");
        c
    };
    cmd.env("PATH", &enriched_path).env_remove("CLAUDECODE");
    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x08000000);
    let result = tokio::time::timeout(std::time::Duration::from_secs(8), cmd.output()).await;

    match result {
        Ok(Ok(output)) => {
            let stdout = String::from_utf8_lossy(&output.stdout).to_lowercase();
            let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
            let combined = format!("{} {}", stdout, stderr);

            let has_auth_issue = combined.contains("not authenticated")
                || combined.contains("not logged in")
                || combined.contains("login required")
                || combined.contains("unauthorized")
                || combined.contains("no api key");

            Ok(AuthStatus {
                authenticated: output.status.success() && !has_auth_issue,
                unknown: false,
            })
        }
        Ok(Err(e)) => Err(format!("Failed to run auth check: {}", e)),
        Err(_) => {
            // Timeout — cannot determine auth status
            Ok(AuthStatus {
                authenticated: false,
                unknown: true,
            })
        }
    }
}

/// Path to the session-names metadata file (~/.claude/tokenicode_session_names.json).
fn session_names_path() -> Result<std::path::PathBuf, String> {
    let home = dirs::home_dir().ok_or("Cannot find home dir")?;
    Ok(home.join(".claude").join("tokenicode_session_names.json"))
}

/// Load custom session display names from disk.
#[tauri::command]
async fn load_custom_previews() -> Result<Value, String> {
    let path = session_names_path()?;
    if !path.exists() {
        return Ok(serde_json::json!({}));
    }
    let content = std::fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read session names: {}", e))?;
    serde_json::from_str(&content).map_err(|e| format!("Failed to parse session names: {}", e))
}

/// Save custom session display names to disk.
#[tauri::command]
async fn save_custom_previews(data: Value) -> Result<(), String> {
    let path = session_names_path()?;
    let content = serde_json::to_string_pretty(&data)
        .map_err(|e| format!("Failed to serialize session names: {}", e))?;
    std::fs::write(&path, content).map_err(|e| format!("Failed to write session names: {}", e))
}

fn tokenicode_data_path(filename: &str) -> Result<std::path::PathBuf, String> {
    let home = dirs::home_dir().ok_or("Cannot find home dir")?;
    let dir = home.join(".tokenicode");
    if !dir.exists() {
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create .tokenicode dir: {}", e))?;
    }
    Ok(dir.join(filename))
}

/// Load pinned session IDs from disk.
#[tauri::command]
async fn load_pinned_sessions() -> Result<Value, String> {
    let path = tokenicode_data_path("pinned.json")?;
    if !path.exists() {
        return Ok(serde_json::json!([]));
    }
    let content = std::fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read pinned sessions: {}", e))?;
    serde_json::from_str(&content).map_err(|e| format!("Failed to parse pinned sessions: {}", e))
}

/// Save pinned session IDs to disk.
#[tauri::command]
async fn save_pinned_sessions(data: Value) -> Result<(), String> {
    let path = tokenicode_data_path("pinned.json")?;
    let content = serde_json::to_string_pretty(&data)
        .map_err(|e| format!("Failed to serialize pinned sessions: {}", e))?;
    std::fs::write(&path, content).map_err(|e| format!("Failed to write pinned sessions: {}", e))
}

/// Load archived session IDs from disk.
#[tauri::command]
async fn load_archived_sessions() -> Result<Value, String> {
    let path = tokenicode_data_path("archived.json")?;
    if !path.exists() {
        return Ok(serde_json::json!([]));
    }
    let content = std::fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read archived sessions: {}", e))?;
    serde_json::from_str(&content).map_err(|e| format!("Failed to parse archived sessions: {}", e))
}

/// Save archived session IDs to disk.
#[tauri::command]
async fn save_archived_sessions(data: Value) -> Result<(), String> {
    let path = tokenicode_data_path("archived.json")?;
    let content = serde_json::to_string_pretty(&data)
        .map_err(|e| format!("Failed to serialize archived sessions: {}", e))?;
    std::fs::write(&path, content).map_err(|e| format!("Failed to write archived sessions: {}", e))
}

/// Load session groups (the grouping ledger) from disk.
#[tauri::command]
async fn load_session_groups() -> Result<Value, String> {
    let path = tokenicode_data_path("groups.json")?;
    if !path.exists() {
        return Ok(serde_json::json!([]));
    }
    let content = std::fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read session groups: {}", e))?;
    serde_json::from_str(&content).map_err(|e| format!("Failed to parse session groups: {}", e))
}

/// Save session groups (the grouping ledger) to disk.
#[tauri::command]
async fn save_session_groups(data: Value) -> Result<(), String> {
    let path = tokenicode_data_path("groups.json")?;
    let content = serde_json::to_string_pretty(&data)
        .map_err(|e| format!("Failed to serialize session groups: {}", e))?;
    std::fs::write(&path, content).map_err(|e| format!("Failed to write session groups: {}", e))
}

/// Max wall-clock time the title-gen spawn may run. Beyond this we return
/// `Ok(None)` — the frontend shows a default title and the user can rename
/// later. Chosen for two reasons:
///   1. Title gen is best-effort cosmetic metadata; hanging the main stream on
///      it (v0.5.2-era regression) is never acceptable.
///   2. Haiku round-trips complete in ~2–4s typical. 10s covers cold TLS +
///      provider warmup without tolerating outright hangs.
const TITLE_GEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Generate a short AI title for a session by spawning a separate Claude CLI process.
/// Uses Haiku model for fast, cheap title generation. Completely isolated from the
/// main conversation channel — spawns a new process that exits after one response.
///
/// Returns:
///   - `Ok(Some(title))` — successful, usable title
///   - `Ok(None)` — timeout, empty/unparseable output, or provider missing haiku
///     mapping. Caller should fall back to default title. Never blocks the UI.
///   - `Err(msg)` — hard failure worth surfacing (binary missing, bad input).
#[tauri::command]
async fn generate_session_title(
    user_message: String,
    assistant_message: String,
    provider_id: Option<String>,
) -> Result<Option<String>, String> {
    // Safe UTF-8 truncation (don't slice mid-character)
    fn safe_truncate(s: &str, max_bytes: usize) -> &str {
        if s.len() <= max_bytes {
            return s;
        }
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    }

    let user_msg = safe_truncate(&user_message, 500);
    let asst_msg = safe_truncate(&assistant_message, 500);

    let prompt = format!(
        "Generate a very short title (5-10 words, in the same language as the conversation) for this conversation. Reply with ONLY the title text, no quotes, no extra text, no explanation.\n\nUser: {}\n\nAssistant: {}",
        user_msg, asst_msg
    );

    // Resolve model and env vars for provider
    let (provider_env, provider_keys_to_remove, model_name) = if let Some(ref pid) = provider_id {
        let (env, keys, _args, _caps) = resolve_provider_env(Some(pid))?;
        // Find haiku tier mapping from provider
        let providers_file = load_providers()?;
        let provider = providers_file.providers.iter().find(|p| p.id == *pid);
        let haiku_model = provider.and_then(|p| {
            p.model_mappings
                .iter()
                .find(|m| m.tier == "haiku" && !m.provider_model.is_empty())
                .map(|m| m.provider_model.clone())
        });
        match haiku_model {
            Some(m) => (env, keys, m),
            None => {
                // Provider has no haiku mapping — degrade silently, don't error.
                log::warn!(
                    "[title-gen] provider {} has no haiku mapping, skipping",
                    pid
                );
                return Ok(None);
            }
        }
    } else {
        (
            HashMap::new(),
            vec![],
            "claude-haiku-4-5-20251001".to_string(),
        )
    };

    // Resolve claude binary
    let claude_bin = find_claude_binary().ok_or_else(|| "Claude CLI not found".to_string())?;

    let enriched_path = build_enriched_path();

    // Spawn a one-shot CLI process: -p for single prompt, --output-format json for structured output
    let mut args = vec![
        "-p".to_string(),
        prompt,
        "--model".to_string(),
        model_name,
        "--output-format".to_string(),
        "json".to_string(),
        "--max-turns".to_string(),
        "1".to_string(),
        "--dangerously-skip-permissions".to_string(),
    ];
    if provider_id.is_some() {
        args.extend(["--setting-sources".to_string(), "project,local".to_string()]);
    }

    // Build the unified env config. Replaces ~20 lines of scattered .env /
    // .env_remove calls with a single grep-able "ClaudeEnvConfig" site.
    let auth_mode = if provider_id.is_some() {
        env_manager::AuthMode::ThirdParty
    } else {
        env_manager::AuthMode::Native
    };
    let mut extra = provider_env.clone();

    // Inject proxy env vars from login shell for GUI apps (macOS/Linux only)
    #[cfg(not(target_os = "windows"))]
    {
        let proxy_env = login_shell_proxy_env();
        for (k, v) in proxy_env {
            if std::env::var(k).is_err() && !extra.contains_key(k) {
                extra.insert(k.clone(), v.clone());
            }
        }
    }

    let cfg = env_manager::ClaudeEnvConfig {
        auth_mode,
        enriched_path: Some(enriched_path),
        extra,
        extra_remove: provider_keys_to_remove,
    };

    let mut cmd = tokio::process::Command::new(&claude_bin);
    cmd.args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    env_manager::apply_to_command(&mut cmd, &cfg);

    // Suppress console window on Windows
    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW

    // Spawn + wait under a timeout. If the child hangs (e.g. 401-retry loop
    // inside the Haiku CLI when ANTHROPIC_AUTH_TOKEN was set to ""),
    // `tokio::time::timeout` fires and we degrade instead of blocking the
    // main streaming loop forever.
    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn claude for title gen: {}", e))?;

    let output = match tokio::time::timeout(TITLE_GEN_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            return Err(format!("Failed to wait for title gen process: {}", e));
        }
        Err(_) => {
            log::warn!(
                "[title-gen] timed out after {}s, returning default title",
                TITLE_GEN_TIMEOUT.as_secs()
            );
            return Ok(None);
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        log::warn!(
            "[title-gen] process failed (status={:?}): {}",
            output.status.code(),
            stderr.chars().take(200).collect::<String>()
        );
        return Ok(None);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);

    // Parse JSON output — Claude CLI --output-format json returns:
    // { "type": "result", "result": "the title text", ... }
    if let Ok(json) = serde_json::from_str::<Value>(stdout.trim()) {
        let title = json
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .to_string();
        if title.is_empty() {
            return Ok(None);
        }
        return Ok(Some(title));
    }

    // Fallback: if not valid JSON, try to use raw stdout as title
    let raw = stdout.trim().trim_matches('"').to_string();
    if raw.is_empty() || raw.len() > 200 {
        return Ok(None);
    }
    Ok(Some(raw))
}

/// Open a native terminal window to run `claude login`.
/// On macOS: uses osascript to open Terminal.app.
/// On Linux: tries common terminal emulators.
/// On Windows: opens cmd.exe with enriched PATH.
#[tauri::command]
async fn open_terminal_login() -> Result<(), String> {
    let claude_bin = find_claude_binary().ok_or_else(|| {
        "Claude CLI not found. Please install it first via the Setup Wizard.".to_string()
    })?;

    #[cfg(target_os = "macos")]
    {
        let command = format!("{} login", shell_single_quote(&claude_bin));
        let script = format!(
            r#"tell application "Terminal"
    activate
    do script "{}"
end tell"#,
            command.replace('\\', "\\\\").replace('"', "\\\"")
        );
        std::process::Command::new("osascript")
            .args(["-e", &script])
            .spawn()
            .map_err(|e| format!("Failed to open Terminal: {}", e))?;
    }

    #[cfg(target_os = "linux")]
    {
        // Try common terminal emulators in order of preference
        let xterm_cmd = format!("{} login", shell_single_quote(&claude_bin));
        let terminals = [
            ("gnome-terminal", vec!["--", &claude_bin, "login"]),
            ("konsole", vec!["-e", &claude_bin, "login"]),
            ("xterm", vec!["-e", xterm_cmd.as_str()]),
        ];
        let mut opened = false;
        for (term, args) in &terminals {
            if std::process::Command::new(term)
                .args(args.iter().copied())
                .spawn()
                .is_ok()
            {
                opened = true;
                break;
            }
        }
        if !opened {
            return Err("No supported terminal emulator found".to_string());
        }
    }

    #[cfg(target_os = "windows")]
    {
        // Spawn cmd /k with CREATE_NEW_CONSOLE to open a visible terminal window.
        // This avoids the `start` command's tricky quoting rules.
        let enriched_path = build_enriched_path();
        std::process::Command::new("cmd")
            .arg("/k")
            .arg(&format!("\"{}\" login", claude_bin))
            .env("PATH", &enriched_path)
            .creation_flags(0x00000010) // CREATE_NEW_CONSOLE
            .spawn()
            .map_err(|e| format!("Failed to open terminal: {}", e))?;
    }

    Ok(())
}

/// Set the macOS dock icon dynamically from base64-encoded PNG data.
#[tauri::command]
async fn set_dock_icon(app: AppHandle, png_base64: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD
            .decode(&png_base64)
            .map_err(|e| format!("Invalid base64: {}", e))?;

        // NSApplication APIs must be called on the main thread
        app.run_on_main_thread(move || {
            objc::rc::autoreleasepool(|| unsafe {
                use objc::msg_send;
                use objc::runtime::{Class, Object};
                use objc::sel;
                use objc::sel_impl;

                let nsdata_class = Class::get("NSData").unwrap();
                let nsdata: *mut Object = msg_send![nsdata_class, alloc];
                let nsdata: *mut Object = msg_send![nsdata,
                    initWithBytes: data.as_ptr()
                    length: data.len()
                ];

                let nsimage_class = Class::get("NSImage").unwrap();
                let nsimage: *mut Object = msg_send![nsimage_class, alloc];
                let nsimage: *mut Object = msg_send![nsimage, initWithData: nsdata];

                if !nsimage.is_null() {
                    let nsapp_class = Class::get("NSApplication").unwrap();
                    let nsapp: *mut Object = msg_send![nsapp_class, sharedApplication];
                    let _: () = msg_send![nsapp, setApplicationIconImage: nsimage];
                }
            });
        })
        .map_err(|e| format!("Failed to run on main thread: {}", e))?;
    }

    #[cfg(not(target_os = "macos"))]
    let _ = app;

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // 日志插件最先注册：之后所有 setup / 命令里的 log::* 才会落盘（见 diagnostics.rs）
        .plugin(diagnostics::build_log_plugin())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(ProcessManager::new())
        .manage(StdinManager::new())
        .manage(BypassModeMap::new())
        .manage(WatcherManager::default())
        .manage(PathAccessManager::new())
        .plugin(tauri_plugin_process::init())
        .setup(|app| {
            // titleBarStyle: "Overlay" in tauri.conf.json handles macOS traffic lights
            // and native titlebar drag/double-click-to-maximize automatically.

            log::info!(
                "TOKENICODE {} 启动: os={} arch={} debug={} log_dir={:?}",
                tauri::Manager::package_info(app).version,
                std::env::consts::OS,
                std::env::consts::ARCH,
                cfg!(debug_assertions),
                tauri::Manager::path(app).app_log_dir().ok()
            );

            // One-time cleanup: purge desk_* entries from tracked_sessions.txt
            cleanup_tracked_sessions();

            // Propagate proxy env vars from login shell to the process environment
            // so that ALL HTTP clients (including the updater plugin) can reach
            // external services through the proxy.
            #[cfg(not(target_os = "windows"))]
            {
                let proxy_env = login_shell_proxy_env();
                for (k, v) in proxy_env {
                    if std::env::var(k).is_err() {
                        // SAFETY: called once during single-threaded setup
                        unsafe {
                            std::env::set_var(k, v);
                        }
                    }
                }
            }

            // Register updater plugin (desktop only)
            #[cfg(desktop)]
            app.handle()
                .plugin(tauri_plugin_updater::Builder::new().build())?;

            // Register test harness socket server (debug builds only).
            // Provides a Unix socket that tokenicode-cli.mjs connects to for
            // automated GUI testing. Release builds never include this.
            #[cfg(debug_assertions)]
            {
                let mcp_config = tauri_plugin_mcp::PluginConfig::new("TOKENICODE".to_string())
                    .start_socket_server(true)
                    .socket_path(std::path::PathBuf::from("/tmp/tokenicode-test.sock"));
                app.handle()
                    .plugin(tauri_plugin_mcp::init_with_config(mcp_config))?;
                log::info!("[TOKENICODE] Test harness registered on /tmp/tokenicode-test.sock");
            }

            #[cfg(not(desktop))]
            let _ = app;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            start_claude_session,
            send_stdin,
            send_raw_stdin,
            kill_session,
            list_active_processes,
            track_session,
            delete_session,
            list_sessions,
            search_sessions,
            load_session,
            add_path_grant,
            clear_path_grants,
            decode_project_dir,
            read_file_tree,
            read_file_content,
            write_file_content,
            copy_file,
            rename_file,
            delete_file,
            create_directory,
            open_in_vscode,
            reveal_in_finder,
            open_with_default_app,
            share_file,
            share_to_wechat,
            export_session_markdown,
            export_session_json,
            list_recent_projects,
            watch_directory,
            unwatch_directory,
            save_temp_file,
            get_file_size,
            check_file_access,
            read_file_base64,
            list_slash_commands,
            list_skills,
            read_skill,
            write_skill,
            delete_skill,
            toggle_skill_enabled,
            list_all_commands,
            run_git_command,
            rewind_files,
            set_dock_icon,
            run_claude_command,
            check_claude_cli,
            diagnose_cli,
            cleanup_old_cli,
            pin_cli,
            unpin_cli,
            get_pinned_cli,
            inject_cli_path,
            delete_cli,
            repair_cli,
            install_claude_cli,
            update_claude_cli,
            check_cli_update,
            check_node_env,
            install_node_env,
            start_claude_login,
            check_claude_auth,
            open_terminal_login,
            load_custom_previews,
            save_custom_previews,
            load_pinned_sessions,
            save_pinned_sessions,
            load_archived_sessions,
            save_archived_sessions,
            load_session_groups,
            save_session_groups,
            generate_session_title,
            load_providers,
            save_providers,
            test_provider_connection,
            respond_permission,
            send_control_request,
            commands::feedback::submit_feedback,
            commands::feedback::feedback_is_configured,
            diagnostics::get_log_dir,
            diagnostics::open_log_dir,
            diagnostics::export_diagnostics,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod decode_tests {
    use super::decode_project_name;
    use tempfile::TempDir;

    /// Encode a Unix absolute path the way Claude CLI encodes project dirs:
    /// `/` → `-`, `.` before a path component → empty part (so `/.foo` → `--foo`).
    fn encode_path(path: &str) -> String {
        // Replace leading `/` with `-`, then all remaining `/` with `-`.
        // Dots at the start of a component become empty parts between dashes.
        let mut encoded = String::new();
        for ch in path.chars() {
            if ch == '/' {
                encoded.push('-');
            } else {
                encoded.push(ch);
            }
        }
        encoded
    }

    #[test]
    fn test_simple_no_ambiguity() {
        // When no filesystem probing is needed (all parts are unambiguous
        // single-segment names), the decoder just replaces `-` with `/`.
        // Use a path prefix that definitely does NOT exist so the decoder
        // falls back to segment-per-dash.
        let result = decode_project_name("-nonexistent9999-aaa-bbb-ccc");
        assert_eq!(result, "/nonexistent9999/aaa/bbb/ccc");
    }

    #[test]
    fn test_hyphenated_dir_with_tempdir() {
        // Create a real directory structure with a hyphenated leaf name so
        // the filesystem probe can disambiguate.
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join("sub");
        let hyphenated = base.join("ppt-maker");
        std::fs::create_dir_all(&hyphenated).unwrap();

        // Encode the path: e.g. /tmp/xxx/sub/ppt-maker
        let full_path = hyphenated.to_string_lossy().to_string();
        let encoded = encode_path(&full_path);

        let result = decode_project_name(&encoded);
        assert_eq!(
            result, full_path,
            "Decoder should find the hyphenated dir on disk and keep the hyphen"
        );
    }

    #[test]
    fn test_hidden_dir_double_dash_with_tempdir() {
        // Create .claude-worktrees/condescending-brown inside a temp dir
        let tmp = TempDir::new().unwrap();
        let hidden = tmp
            .path()
            .join(".claude-worktrees")
            .join("condescending-brown");
        std::fs::create_dir_all(&hidden).unwrap();

        let full_path = hidden.to_string_lossy().to_string();
        let encoded = encode_path(&full_path);
        // The `.` in `.claude-worktrees` encodes as an empty part → `--claude-worktrees`
        let encoded = encoded.replacen("-.", "--", 1);

        let result = decode_project_name(&encoded);
        println!("Encoded: {}", encoded);
        println!("Result:  {}", result);
        assert!(
            result.contains(".claude"),
            "Expected .claude in path, got: {}",
            result
        );
    }

    #[test]
    fn test_space_in_dir_name_with_tempdir() {
        // Create a dir with a space in its name
        let tmp = TempDir::new().unwrap();
        let spaced = tmp.path().join("jd 设计");
        std::fs::create_dir_all(&spaced).unwrap();

        let full_path = spaced.to_string_lossy().to_string();
        // Claude CLI encodes spaces as dashes too (same as `/`)
        let encoded = encode_path(&full_path).replace(' ', "-");

        let result = decode_project_name(&encoded);
        assert_eq!(
            result, full_path,
            "Decoder should find the space-containing dir on disk"
        );
    }

    #[test]
    fn test_no_false_positive_without_dir() {
        // When the hyphenated path does NOT exist on disk, the decoder
        // should fall back to treating each dash as a separator.
        let result = decode_project_name("-nonexistent9999-sub-ppt-maker");
        assert_eq!(result, "/nonexistent9999/sub/ppt/maker");
    }
}

#[cfg(test)]
mod strip_thinking_tests {
    use super::strip_thinking_from_value;
    use serde_json::json;

    #[test]
    fn test_strip_thinking_removes_thinking_blocks() {
        let mut value = json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "private thoughts"},
                    {"type": "text", "text": "Hello!"},
                    {"type": "redacted_thinking", "data": "opaque"},
                ]
            }
        });
        let stripped = strip_thinking_from_value(&mut value);
        assert_eq!(stripped, Some(2));
        let content = value["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
    }

    #[test]
    fn test_strip_thinking_preserves_other_types() {
        let mut value = json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Hello!"},
                    {"type": "tool_use", "id": "t1", "name": "bash"},
                    {"type": "tool_result", "tool_use_id": "t1", "content": "output"},
                ]
            }
        });
        let stripped = strip_thinking_from_value(&mut value);
        assert_eq!(stripped, None);
        assert_eq!(value["message"]["content"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn test_strip_thinking_user_message_unchanged() {
        let mut value = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": "What is 2+2?"
            }
        });
        let stripped = strip_thinking_from_value(&mut value);
        assert_eq!(stripped, None);
    }

    #[test]
    fn test_strip_thinking_empty_content() {
        let mut value = json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": []
            }
        });
        let stripped = strip_thinking_from_value(&mut value);
        assert_eq!(stripped, None);
    }

    #[test]
    fn test_strip_thinking_only_thinking_blocks() {
        // Edge case: all blocks are thinking — result is empty content array
        let mut value = json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "hmm"},
                    {"type": "redacted_thinking", "data": "abc"},
                ]
            }
        });
        let stripped = strip_thinking_from_value(&mut value);
        assert_eq!(stripped, Some(2));
        assert_eq!(value["message"]["content"].as_array().unwrap().len(), 0);
    }
}
