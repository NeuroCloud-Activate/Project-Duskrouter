//! Local harness detection: filesystem/existence checks only, never
//! executes a harness.
//!
//! - Antigravity: `agy` on PATH (or in common install locations),
//!   spawned as `agy acp --disable-telemetry`.
//! - Claude: `claude-agent-acp` adapter preferred, `npx
//!   @agentclientprotocol/claude-agent-acp` as fallback; both require a
//!   local `claude` CLI whose path is passed via `CLAUDE_CODE_EXECUTABLE`.

use super::{AcpHarnessKind, HarnessSpec};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Adapter package used by the npx fallback.
const CLAUDE_ADAPTER_PACKAGE: &str = "@agentclientprotocol/claude-agent-acp@0.120.1";

/// Detect locally installed Claude and Antigravity ACP harnesses.
/// Checks PATH plus common Windows install locations; never executes
/// the harness. Always returns exactly two specs (Claude, Antigravity),
/// with `available`/`detail` reflecting what was found.
pub fn detect_harnesses() -> Vec<HarnessSpec> {
    vec![detect_claude(), detect_antigravity()]
}

fn detect_antigravity() -> HarnessSpec {
    match find_on_path(&["agy"]) {
        Some(path) => HarnessSpec {
            kind: AcpHarnessKind::Antigravity,
            command: "agy".to_string(),
            args: vec!["acp".to_string(), "--disable-telemetry".to_string()],
            env: BTreeMap::new(),
            available: true,
            detail: format!("found agy at {}", path.display()),
        },
        None => HarnessSpec {
            kind: AcpHarnessKind::Antigravity,
            command: "agy".to_string(),
            args: vec!["acp".to_string(), "--disable-telemetry".to_string()],
            env: BTreeMap::new(),
            available: false,
            detail: "agy not found on PATH or in common install locations".to_string(),
        },
    }
}

fn detect_claude() -> HarnessSpec {
    let claude_cli = find_on_path(&["claude"]);
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    if let Some(path) = &claude_cli {
        env.insert(
            "CLAUDE_CODE_EXECUTABLE".to_string(),
            path.to_string_lossy().into_owned(),
        );
    }
    // Prefer the installed adapter binary; fall back to npx.
    let (command, args, adapter_detail) = if find_on_path(&["claude-agent-acp"]).is_some() {
        (
            "claude-agent-acp".to_string(),
            Vec::new(),
            "claude-agent-acp found on PATH".to_string(),
        )
    } else if find_on_path(&["npx"]).is_some() {
        (
            "npx".to_string(),
            vec![CLAUDE_ADAPTER_PACKAGE.to_string()],
            format!("claude-agent-acp not found; npx fallback ({CLAUDE_ADAPTER_PACKAGE})"),
        )
    } else {
        (
            "claude-agent-acp".to_string(),
            Vec::new(),
            "neither claude-agent-acp nor npx found on PATH".to_string(),
        )
    };
    let available = claude_cli.is_some()
        && (command == "claude-agent-acp" && find_on_path(&["claude-agent-acp"]).is_some()
            || command == "npx");
    let detail = match &claude_cli {
        Some(path) => format!(
            "{adapter_detail}; claude CLI at {} (requires Claude Code >= 2.1.327)",
            path.display()
        ),
        None => format!("{adapter_detail}; claude CLI not found (adapter requires it via CLAUDE_CODE_EXECUTABLE)"),
    };
    HarnessSpec {
        kind: AcpHarnessKind::Claude,
        command,
        args,
        env,
        available,
        detail,
    }
}

/// Resolve `name` against PATH entries plus common Windows install
/// locations. On Windows also tries `.exe`/`.cmd`/`.bat` suffixes.
/// Existence (and, off Windows, executability) only — nothing runs.
fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    for name in names {
        for dir in search_dirs() {
            for candidate in candidate_paths(&dir, name) {
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn candidate_paths(dir: &Path, name: &str) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".exe") || lower.ends_with(".cmd") || lower.ends_with(".bat") {
            vec![dir.join(name)]
        } else {
            vec![
                dir.join(format!("{name}.exe")),
                dir.join(format!("{name}.cmd")),
                dir.join(format!("{name}.bat")),
                dir.join(name),
            ]
        }
    }
    #[cfg(not(windows))]
    {
        vec![dir.join(name)]
    }
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(path) {
            Ok(m) => m.permissions().mode() & 0o111 != 0,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if !dir.as_os_str().is_empty() {
                dirs.push(dir);
            }
        }
    }
    // Common Windows install locations (not on PATH for many installs):
    // npm global prefix, %LOCALAPPDATA%\\Programs, per-user .local\\bin.
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            dirs.push(PathBuf::from(appdata).join("npm"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(PathBuf::from(&local).join("Programs"));
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            dirs.push(PathBuf::from(&profile).join(".local").join("bin"));
            dirs.push(PathBuf::from(&profile).join(".cargo").join("bin"));
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::super::{AcpHarnessKind, HarnessSpec};
    use super::*;
    use std::io::Write;

    /// Writes an executable-looking fake harness file in `dir`.
    fn write_fake(dir: &std::path::Path, name: &str) {
        let p = dir.join(name);
        let mut f = std::fs::File::create(&p).expect("write fake harness");
        #[cfg(windows)]
        writeln!(f, "@echo off\r\nrem fake harness").unwrap();
        #[cfg(not(windows))]
        writeln!(f, "#!/bin/sh\nexit 0").unwrap();
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod fake");
        }
    }

    /// Runs `detect_harnesses()` with `PATH` replaced by `path_var`
    /// (serialised via a process-wide lock because PATH is global).
    /// Also clears APPDATA/LOCALAPPDATA/USERPROFILE so the extra Windows
    /// install-location fallbacks cannot leak host installs into the test.
    fn detect_with_path(path_var: &str) -> Vec<HarnessSpec> {
        use std::sync::Mutex;
        static LOCK: Mutex<()> = Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let old_path = std::env::var_os("PATH");
        let old_appdata = std::env::var_os("APPDATA");
        let old_local = std::env::var_os("LOCALAPPDATA");
        let old_profile = std::env::var_os("USERPROFILE");
        // SAFETY: only this test touches these vars while holding the lock.
        unsafe {
            std::env::set_var("PATH", path_var);
            std::env::remove_var("APPDATA");
            std::env::remove_var("LOCALAPPDATA");
            std::env::remove_var("USERPROFILE");
        }
        let specs = detect_harnesses();
        unsafe {
            match old_path {
                Some(v) => std::env::set_var("PATH", v),
                None => std::env::remove_var("PATH"),
            }
            match old_appdata {
                Some(v) => std::env::set_var("APPDATA", v),
                None => std::env::remove_var("APPDATA"),
            }
            match old_local {
                Some(v) => std::env::set_var("LOCALAPPDATA", v),
                None => std::env::remove_var("LOCALAPPDATA"),
            }
            match old_profile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
        specs
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "duskrouter-acp-detect-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn detect_returns_both_kinds_with_expected_specs() {
        let dir = temp_dir("both");
        write_fake(&dir, "agy");
        write_fake(&dir, "claude-agent-acp");
        write_fake(&dir, "claude");

        let specs = detect_with_path(&dir.to_string_lossy());
        let agy = specs
            .iter()
            .find(|s| s.kind == AcpHarnessKind::Antigravity)
            .expect("antigravity spec present");
        assert!(agy.available, "agy on PATH => available: {}", agy.detail);
        assert_eq!(agy.command, "agy");
        assert_eq!(agy.args, vec!["acp", "--disable-telemetry"]);

        let claude = specs
            .iter()
            .find(|s| s.kind == AcpHarnessKind::Claude)
            .expect("claude spec present");
        assert!(claude.available, "claude-agent-acp + claude on PATH => available: {}", claude.detail);
        assert_eq!(claude.command, "claude-agent-acp");
        assert!(
            claude.env.contains_key("CLAUDE_CODE_EXECUTABLE"),
            "claude spec must set CLAUDE_CODE_EXECUTABLE: {:?}",
            claude.env
        );
        let exe = &claude.env["CLAUDE_CODE_EXECUTABLE"];
        assert!(exe.to_ascii_lowercase().contains("claude"), "exec path points at claude: {exe}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_unavailable_when_path_empty() {
        let dir = temp_dir("empty");
        let specs = detect_with_path(&dir.to_string_lossy());
        assert_eq!(specs.len(), 2, "both kinds always reported");
        for s in &specs {
            assert!(!s.available, "{:?} must be unavailable with empty PATH: {}", s.kind, s.detail);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_claude_via_npx_when_adapter_missing() {
        let dir = temp_dir("npx");
        write_fake(&dir, "npx");
        write_fake(&dir, "claude");
        // No claude-agent-acp on PATH.
        let specs = detect_with_path(&dir.to_string_lossy());
        let claude = specs
            .iter()
            .find(|s| s.kind == AcpHarnessKind::Claude)
            .expect("claude spec present");
        assert!(
            claude.available,
            "npx + claude fallback must be available: {}",
            claude.detail
        );
        assert_eq!(claude.command, "npx");
        assert!(
            claude.args.iter().any(|a| a.contains("@agentclientprotocol/claude-agent-acp")),
            "npx args must name the adapter package: {:?}",
            claude.args
        );
        assert!(claude.env.contains_key("CLAUDE_CODE_EXECUTABLE"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_claude_unavailable_without_claude_cli() {
        let dir = temp_dir("noclaude");
        write_fake(&dir, "claude-agent-acp");
        // Adapter present but no claude CLI: per task context the adapter
        // requires CLAUDE_CODE_EXECUTABLE, so unavailable.
        let specs = detect_with_path(&dir.to_string_lossy());
        let claude = specs
            .iter()
            .find(|s| s.kind == AcpHarnessKind::Claude)
            .expect("claude spec present");
        assert!(
            !claude.available,
            "claude spec must be unavailable without claude CLI: {}",
            claude.detail
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
