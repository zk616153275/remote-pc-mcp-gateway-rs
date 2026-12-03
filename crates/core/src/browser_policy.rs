//! Shared browser backend policy helpers for both `chrome-devtools-mcp` and `bsk` (BrowserSkill).
//!
//! Centralizes tool naming, file-path extraction/validation against `AllowedRoots`,
//! Google Gemini Web screenshot adaptation, and `bsk` binary discovery so Gateway and
//! Chrome Broker enforce identical security boundaries.

use crate::path_guard::{validate_workspace_path_lexical, AllowedRoots};
use serde_json::Value;
use std::path::PathBuf;

/// Returns true if a public MCP tool name belongs to the browser lane (`chrome_*` or `bsk_*`).
pub fn is_browser_tool_name(name: &str) -> bool {
    name.starts_with("chrome_") || name.starts_with("bsk_")
}

/// Converts an upstream browser MCP tool name into the public Gateway tool name.
/// - `bsk_*` tools are passed through verbatim to avoid double prefixes (`chrome_bsk_*`).
/// - All other tools (e.g. `chrome-devtools-mcp`) are prefixed with `chrome_`.
pub fn public_browser_tool_name(raw_name: &str) -> String {
    if raw_name.starts_with("bsk_") {
        raw_name.to_string()
    } else {
        format!("chrome_{raw_name}")
    }
}

/// Maps a public Gateway tool name back to the upstream browser MCP tool name.
pub fn upstream_browser_tool_name(public_name: &str) -> Option<&str> {
    if public_name.starts_with("bsk_") {
        Some(public_name)
    } else {
        public_name.strip_prefix("chrome_")
    }
}

/// Resolves the `bsk` executable path. If `configured` is empty or `"bsk"`, checks `PATH`
/// first and falls back to `%USERPROFILE%\.local\bin\bsk.exe` (or `$HOME/.local/bin/bsk`).
pub fn resolve_bsk_bin(configured: &str) -> String {
    let trimmed = configured.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("bsk") {
        return trimmed.to_string();
    }
    if let Some(found) = find_in_path("bsk") {
        return found.to_string_lossy().to_string();
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        let candidate = if cfg!(windows) {
            PathBuf::from(&home)
                .join(".local")
                .join("bin")
                .join("bsk.exe")
        } else {
            PathBuf::from(&home).join(".local").join("bin").join("bsk")
        };
        if candidate.is_file() {
            return candidate.to_string_lossy().to_string();
        }
    }
    if cfg!(windows) {
        "bsk.exe".to_string()
    } else {
        "bsk".to_string()
    }
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let candidates: Vec<String> = if cfg!(windows) {
        vec![format!("{bin}.exe"), format!("{bin}.cmd"), bin.to_string()]
    } else {
        vec![bin.to_string()]
    };
    for dir in std::env::split_paths(&path_var) {
        for name in &candidates {
            let full = dir.join(name);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

fn is_absolute_any_os(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    let bytes = s.as_bytes();
    // Windows drive path C:\... or C:/...
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    // Windows UNC path \\server\share or POSIX /...
    s.starts_with(r"\\") || s.starts_with('/')
}

fn push_string_or_array(val: &Value, field: &str, out: &mut Vec<(String, String)>) {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push((field.to_string(), trimmed.to_string()));
            }
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        out.push((field.to_string(), trimmed.to_string()));
                    }
                }
            }
        }
        _ => {}
    }
}

const NESTED_PATH_KEYS: &[&str] = &[
    "path",
    "paths",
    "file",
    "files",
    "filePath",
    "filePaths",
    "file_path",
    "file_paths",
    "out",
    "output",
    "savePath",
    "save_path",
    "destination",
    "dest",
    "dir",
    "directory",
];

fn collect_nested_paths(val: &Value, prefix: &str, out: &mut Vec<(String, String)>) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let full_key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                if NESTED_PATH_KEYS
                    .iter()
                    .any(|cand| cand.eq_ignore_ascii_case(k))
                {
                    push_string_or_array(v, &full_key, out);
                } else {
                    collect_nested_paths(v, &full_key, out);
                }
            }
        }
        Value::Array(arr) => {
            for (idx, item) in arr.iter().enumerate() {
                let full_key = format!("{prefix}[{idx}]");
                collect_nested_paths(item, &full_key, out);
            }
        }
        _ => {}
    }
}

/// Extracts all file path arguments from a browser tool call and checks whether a required
/// disk-output path was omitted (which could otherwise silently write to `Downloads` or `%TEMP%`).
pub fn extract_browser_tool_paths(
    raw_tool: &str,
    args: &Value,
) -> Result<Vec<(String, String)>, String> {
    let mut paths = Vec::new();
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    // 1. Standard chrome-devtools-mcp file read/write parameters
    for k in [
        "filePath",
        "filePaths",
        "sourcePath",
        "outputDirPath",
        "requestFilePath",
        "responseFilePath",
    ] {
        if let Some(v) = args.get(k) {
            push_string_or_array(v, k, &mut paths);
        }
    }

    // 2. BrowserSkill (bsk) tool-specific file read/write parameters
    match raw_tool {
        "bsk_inspect" => {
            if let Some(v) = args.get("file") {
                push_string_or_array(v, "file", &mut paths);
            }
            if let Some(v) = args.get("out") {
                push_string_or_array(v, "out", &mut paths);
            }
            if let Some(v) = args.get("output") {
                push_string_or_array(v, "output", &mut paths);
            }
            if let Some(v) = args.get("params") {
                collect_nested_paths(v, "params", &mut paths);
            }
        }
        "bsk_interact" => {
            if let Some(v) = args.get("params") {
                collect_nested_paths(v, "params", &mut paths);
            }
            for k in ["file", "files", "path", "out", "output"] {
                if let Some(v) = args.get(k) {
                    push_string_or_array(v, k, &mut paths);
                }
            }
            if matches!(action.as_str(), "download" | "save") && paths.is_empty() {
                return Err(format!(
                    "{raw_tool} action='{action}' requires an explicit absolute path inside allowed directories"
                ));
            }
        }
        "bsk_debug" => {
            if let Some(v) = args.get("output") {
                push_string_or_array(v, "output", &mut paths);
            }
            if let Some(v) = args.get("out") {
                push_string_or_array(v, "out", &mut paths);
            }
            if let Some(v) = args.get("params") {
                collect_nested_paths(v, "params", &mut paths);
            }
            if action == "export" && paths.is_empty() {
                return Err(
                    "bsk_debug action='export' requires an explicit absolute output path inside allowed directories"
                        .to_string(),
                );
            }
        }
        "bsk_video" => {
            if let Some(v) = args.get("out") {
                push_string_or_array(v, "out", &mut paths);
            }
            if let Some(v) = args.get("output") {
                push_string_or_array(v, "output", &mut paths);
            }
            if let Some(v) = args.get("params") {
                collect_nested_paths(v, "params", &mut paths);
            }
            if matches!(action.as_str(), "start" | "save" | "export") && paths.is_empty() {
                return Err(
                    "bsk_video 'out' must be an explicit absolute path inside allowed directories"
                        .to_string(),
                );
            }
        }
        "bsk_record" => {
            if let Some(v) = args.get("output") {
                push_string_or_array(v, "output", &mut paths);
            }
            if let Some(v) = args.get("out") {
                push_string_or_array(v, "out", &mut paths);
            }
            if let Some(v) = args.get("params") {
                collect_nested_paths(v, "params", &mut paths);
            }
            if matches!(action.as_str(), "export" | "save") && paths.is_empty() {
                return Err(
                    "bsk_record save/export requires an explicit absolute output path inside allowed directories"
                        .to_string(),
                );
            }
        }
        _ if raw_tool.starts_with("bsk_") => {
            // Defensive scan for future bsk tools that introduce file/out/output parameters
            for k in ["file", "out", "output"] {
                if let Some(v) = args.get(k) {
                    push_string_or_array(v, k, &mut paths);
                }
            }
            if let Some(v) = args.get("params") {
                collect_nested_paths(v, "params", &mut paths);
            }
        }
        _ => {}
    }

    // Enforce absolute paths for all bsk file parameters so remote VPS lexical validation
    // and local Windows daemon working-directory resolution can never diverge.
    if raw_tool.starts_with("bsk_") {
        for (field, p) in &paths {
            if !is_absolute_any_os(p) {
                return Err(format!(
                    "{raw_tool} '{field}' must be an absolute path inside allowed directories (got relative path '{p}')"
                ));
            }
        }
    }

    Ok(paths)
}

/// Validates all extracted browser tool file paths lexically (safe to run on remote Linux VPS Gateway).
pub fn validate_browser_tool_paths_lexical(
    raw_tool: &str,
    args: &Value,
    allowed_roots: &[String],
) -> Result<(), String> {
    let paths = extract_browser_tool_paths(raw_tool, args)?;
    for (field, fp) in paths {
        validate_workspace_path_lexical(&fp, allowed_roots)
            .map_err(|e| format!("{raw_tool} '{field}' rejected: {e}"))?;
    }
    Ok(())
}

/// Validates all extracted browser tool file paths against real local filesystem `AllowedRoots`
/// (symlink/junction-safe, used in local `chrome-broker`).
pub fn validate_browser_tool_paths_fs(
    raw_tool: &str,
    args: &Value,
    roots: &AllowedRoots,
) -> Result<(), String> {
    let paths = extract_browser_tool_paths(raw_tool, args)?;
    for (field, fp) in paths {
        roots
            .validate(&fp)
            .map_err(|e| format!("{raw_tool} '{field}' rejected: {e}"))?;
    }
    Ok(())
}

/// Returns an error message if a Google Gemini Web screenshot call is missing an explicit disk output path.
pub fn check_gemini_screenshot_path(raw_tool: &str, args: &Value) -> Option<&'static str> {
    if raw_tool == "take_screenshot" {
        let has_path = args
            .get("filePath")
            .and_then(Value::as_str)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !has_path {
            return Some(
                "Google Gemini Web strips inline MCP image blocks to {}. Pass an explicit absolute filePath inside an allowed directory.",
            );
        }
    } else if raw_tool == "bsk_inspect" {
        let is_screenshot = args
            .get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().eq_ignore_ascii_case("screenshot"))
            .unwrap_or(false);
        if is_screenshot {
            let has_out = args
                .get("out")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !has_out {
                return Some(
                    "Google Gemini Web strips inline MCP image blocks to {}. Pass an explicit absolute 'out' path inside an allowed directory when calling bsk_inspect(action='screenshot').",
                );
            }
        }
    }
    None
}

/// Returns the description suffix appended for Google Gemini Web screenshot tools.
pub fn gemini_screenshot_description_suffix(public_name: &str) -> Option<&'static str> {
    match public_name {
        "chrome_take_screenshot" => Some(
            " In Google Gemini Web, inline image blocks are stripped to {}; always pass an explicit absolute filePath inside an allowed directory.",
        ),
        "bsk_inspect" => Some(
            " In Google Gemini Web, inline image blocks are stripped to {}; when using action='screenshot', always pass an explicit absolute 'out' path inside an allowed directory.",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_name_mapping_avoids_double_prefix() {
        assert_eq!(public_browser_tool_name("list_pages"), "chrome_list_pages");
        assert_eq!(public_browser_tool_name("bsk_session"), "bsk_session");
        assert_eq!(
            upstream_browser_tool_name("chrome_list_pages"),
            Some("list_pages")
        );
        assert_eq!(
            upstream_browser_tool_name("bsk_session"),
            Some("bsk_session")
        );
        assert!(is_browser_tool_name("chrome_click"));
        assert!(is_browser_tool_name("bsk_interact"));
        assert!(!is_browser_tool_name("fs_read_file"));
    }

    #[test]
    fn validates_bsk_read_and_write_paths_lexically() {
        let roots = vec![r"D:\trading-AI".to_string()];

        // Allowed absolute paths
        assert!(validate_browser_tool_paths_lexical(
            "bsk_inspect",
            &json!({ "action": "screenshot", "out": r"D:\trading-AI\shot.png" }),
            &roots
        )
        .is_ok());

        // Outside allowed root (read via `file`)
        assert!(validate_browser_tool_paths_lexical(
            "bsk_inspect",
            &json!({ "action": "load", "file": r"C:\Windows\win.ini" }),
            &roots
        )
        .is_err());

        // Nested upload path outside allowed root
        assert!(validate_browser_tool_paths_lexical(
            "bsk_interact",
            &json!({ "action": "upload", "params": { "files": [r"C:\secret.txt"] } }),
            &roots
        )
        .is_err());

        // Relative path rejected for bsk
        assert!(validate_browser_tool_paths_lexical(
            "bsk_video",
            &json!({ "action": "start", "out": "video.mp4" }),
            &roots
        )
        .is_err());

        // Missing export output path rejected
        assert!(validate_browser_tool_paths_lexical(
            "bsk_debug",
            &json!({ "action": "export" }),
            &roots
        )
        .is_err());

        // Missing bsk_video out path rejected
        assert!(validate_browser_tool_paths_lexical(
            "bsk_video",
            &json!({ "action": "start" }),
            &roots
        )
        .is_err());

        // chrome-devtools sourcePath / outputDirPath outside allowed root rejected
        assert!(validate_browser_tool_paths_lexical(
            "evaluate_script",
            &json!({ "sourcePath": r"C:\Windows\win.ini" }),
            &roots
        )
        .is_err());
        assert!(validate_browser_tool_paths_lexical(
            "lighthouse_audit",
            &json!({ "outputDirPath": r"C:\Temp\audit" }),
            &roots
        )
        .is_err());
    }

    #[test]
    fn checks_gemini_screenshot_out_path() {
        assert!(
            check_gemini_screenshot_path("bsk_inspect", &json!({ "action": "screenshot" }))
                .is_some()
        );
        assert!(check_gemini_screenshot_path(
            "bsk_inspect",
            &json!({ "action": "screenshot", "out": r"D:\trading-AI\a.png" })
        )
        .is_none());
        assert!(check_gemini_screenshot_path("bsk_inspect", &json!({ "action": "dom" })).is_none());
    }
}
