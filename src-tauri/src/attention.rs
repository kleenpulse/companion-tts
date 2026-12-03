//! "Claude needs you" alerts. The transcript goes silent while Claude Code
//! waits on a permission prompt, so stall-guessing would false-alarm on every
//! slow command. Claude Code's hooks are the ground truth, so we install two
//! and tail their output the same way we tail transcripts (EOF-primed —
//! history is never re-announced):
//!
//! - `PermissionRequest` — runs immediately before a permission prompt renders.
//!   This is the load-bearing one. Payload carries `tool_name`, not `message`.
//! - `Notification` — permission + the 60s-idle "waiting for your input" notice.
//!   Claude Code gates it behind a *presence check*: if you're at the keyboard
//!   it decides you already saw the prompt and never sends it, which is exactly
//!   backwards for a companion whose job is "look over here". Kept only for the
//!   idle case; `PermissionRequest` carries permission alerts.
//!
//! One helper script serves both. On Windows it is PowerShell and normalizes
//! either payload down to `{session_id, message}` itself. Elsewhere it is a
//! POSIX `sh` script that appends the raw payload (no JSON tooling can be
//! assumed there) and `parse_line` does the same normalization on read — so
//! nothing downstream needs to know which hook, or which helper, fired.

use serde::Serialize;
use std::path::PathBuf;
use std::sync::mpsc;
use tauri::{AppHandle, Emitter, Manager};

use crate::tail::TailCursor;

const NOTIFICATIONS_FILE: &str = "notifications.jsonl";
const HOOK_SCRIPT: &str = if cfg!(windows) {
    "notification-hook.ps1"
} else {
    "notification-hook.sh"
};
/// Everything already in the file at boot is history we never speak, so past
/// this size it is emptied instead of kept. The sh helper appends whole hook
/// payloads (tool input included), which would otherwise grow without bound.
const NOTIFICATIONS_MAX_BYTES: u64 = 1024 * 1024;
const PERMISSION_PREFIX: &str = "Claude needs your permission to use ";
/// Marker used to recognize our hook entry inside ~/.claude/settings.json.
const HOOK_MARKER: &str = "com.vxrcel.companion-tts";
/// Hook events we install, both pointed at the same helper script.
const HOOK_EVENTS: [&str; 2] = ["PermissionRequest", "Notification"];
/// Seconds. `PermissionRequest` runs *before* the prompt renders, so a wedged
/// helper would stall the prompt itself. Cap it well under Claude Code's default.
const HOOK_TIMEOUT_SECS: u64 = 5;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttentionEvent {
    pub session_id: String,
    pub message: String,
}

fn app_data_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok()
}

fn claude_settings_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().home_dir().ok().map(|h| h.join(".claude").join("settings.json"))
}

/// The hook body, shared by both events: normalize stdin JSON down to one
/// `{session_id, message}` line and append it. `Notification` payloads carry
/// `message`; `PermissionRequest` payloads carry `tool_name`, which we phrase
/// into the same sentence Claude Code would have sent — so the Rust tailer and
/// `speech/attention.ts` stay blind to which hook fired.
///
/// Emits nothing on stdout: a `PermissionRequest` hook that printed JSON could
/// steer the permission decision, and this one must never have an opinion.
fn ps_script_body(file: &str) -> String {
    const BODY: &str = concat!(
        "$ErrorActionPreference = 'SilentlyContinue'\r\n",
        "$raw = [Console]::In.ReadToEnd()\r\n",
        "if (-not $raw) { exit 0 }\r\n",
        "try { $p = ConvertFrom-Json $raw -ErrorAction Stop } catch { exit 0 }\r\n",
        "if (-not $p) { exit 0 }\r\n",
        "$msg = [string]$p.message\r\n",
        "if (-not $msg -and $p.tool_name) {\r\n",
        "  $msg = 'Claude needs your permission to use ' + [string]$p.tool_name\r\n",
        "}\r\n",
        "if (-not $msg) { exit 0 }\r\n",
        "$line = @{ session_id = [string]$p.session_id; message = $msg } | ConvertTo-Json -Compress\r\n",
        "Add-Content -LiteralPath '@@FILE@@' -Value $line -Encoding UTF8\r\n",
    );
    BODY.replace("@@FILE@@", file)
}

/// Quote for POSIX sh: single quotes, with embedded ones closed and reopened.
/// The macOS app-data path always carries a space ("Application Support").
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The macOS/Linux twin. No `jq` or `python` can be assumed, and picking
/// fields out of JSON with sed misreads payloads whose tool input has its own
/// `message` key — so it appends the payload untouched, as one line, and
/// `parse_line` normalizes it. Silent on stdout for the same reason as above.
fn sh_script_body(file: &str) -> String {
    const BODY: &str = concat!(
        "#!/bin/sh\n",
        "exec >/dev/null 2>&1\n",
        "payload=$(tr -d '\\r\\n')\n",
        "[ -n \"$payload\" ] || exit 0\n",
        "printf '%s\\n' \"$payload\" >> @@FILE@@\n",
        "exit 0\n",
    );
    BODY.replace("@@FILE@@", &sh_quote(file))
}

fn hook_script_body(data_dir: &std::path::Path) -> String {
    let file = data_dir.join(NOTIFICATIONS_FILE);
    let file = file.to_string_lossy();
    if cfg!(windows) {
        ps_script_body(&file)
    } else {
        sh_script_body(&file)
    }
}

/// The command Claude Code runs for each hook event.
fn hook_command(script_path: &std::path::Path) -> String {
    let script = script_path.to_string_lossy();
    if cfg!(windows) {
        format!("powershell -NoProfile -ExecutionPolicy Bypass -File \"{script}\"")
    } else {
        format!("sh {}", sh_quote(&script))
    }
}

/// One `notifications.jsonl` line → event. Takes both shapes on disk: the
/// `{session_id, message}` line the PowerShell helper writes, and the raw hook
/// payload the sh helper appends (`message` for `Notification`, `tool_name`
/// for `PermissionRequest`, phrased into the sentence Claude Code would send).
fn parse_line(line: &str) -> Option<AttentionEvent> {
    let line = line.trim_start_matches('\u{feff}').trim();
    if line.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let message = match v["message"].as_str() {
        Some(m) if !m.is_empty() => m.to_string(),
        _ => {
            let tool = v["tool_name"].as_str().filter(|t| !t.is_empty())?;
            format!("{PERMISSION_PREFIX}{tool}")
        }
    };
    let session_id = v["session_id"].as_str().unwrap_or_default().to_string();
    Some(AttentionEvent { session_id, message })
}

/// Add our entry to `hooks.<event>` unless the marker is already there.
/// Returns true when the settings object was modified. Pure — the caller owns
/// reading, backing up, and writing the file.
fn ensure_hook_entry(
    root: &mut serde_json::Value,
    event: &str,
    command: &str,
) -> Result<bool, String> {
    let hooks = root
        .as_object_mut()
        .ok_or("~/.claude/settings.json is not a JSON object")?
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    let entries = hooks
        .as_object_mut()
        .ok_or("settings.json 'hooks' is not an object")?
        .entry(event)
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .ok_or_else(|| format!("settings.json hooks.{event} is not an array"))?;

    if entries.iter().any(|e| e.to_string().contains(HOOK_MARKER)) {
        return Ok(false); // already installed
    }
    entries.push(serde_json::json!({
        "matcher": "",
        "hooks": [{
            "type": "command",
            "command": command,
            "timeout": HOOK_TIMEOUT_SECS,
        }]
    }));
    Ok(true)
}

/// Idempotently install both hooks: write the helper script and add an entry per
/// event to ~/.claude/settings.json (original backed up once). Returns true if
/// the hooks are present when we're done. Existing installs pick up the new
/// `PermissionRequest` entry on the next boot — `lib.rs` calls this at startup.
pub fn ensure_hook(app: &AppHandle) -> Result<bool, String> {
    let data_dir = app_data_dir(app).ok_or("no app data dir")?;
    std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;

    // Helper script is ours — always rewrite so path/content stay current.
    let script_path = data_dir.join(HOOK_SCRIPT);
    std::fs::write(&script_path, hook_script_body(&data_dir)).map_err(|e| e.to_string())?;

    let settings_path = claude_settings_path(app).ok_or("no home dir")?;
    let mut root: serde_json::Value = match std::fs::read_to_string(&settings_path) {
        Ok(raw) => serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("~/.claude/settings.json is not valid JSON: {e}"))?,
        Err(_) => serde_json::json!({}),
    };
    if !root.is_object() {
        return Err("~/.claude/settings.json is not a JSON object".into());
    }

    let command = hook_command(&script_path);
    let mut added: Vec<&str> = Vec::new();
    for event in HOOK_EVENTS {
        if ensure_hook_entry(&mut root, event, &command)? {
            added.push(event);
        }
    }
    if added.is_empty() {
        return Ok(true);
    }

    // First write into a foreign config: keep a one-time backup beside it.
    let backup = settings_path.with_extension("json.companion-bak");
    if !backup.exists() {
        if let Ok(original) = std::fs::read(&settings_path) {
            let _ = std::fs::write(&backup, original);
        }
    }

    // At boot this runs before the watcher creates ~/.claude/projects, so on a
    // machine where Claude Code has not run yet the directory is still missing.
    if let Some(dir) = settings_path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let pretty = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    std::fs::write(&settings_path, pretty).map_err(|e| e.to_string())?;
    eprintln!(
        "[attention] {} hook(s) installed into {}",
        added.join(" + "),
        settings_path.display()
    );
    Ok(true)
}

/// True only when EVERY event we need carries the marker — a pre-PermissionRequest
/// install reads as not-installed so the panel offers the upgrade.
fn hook_installed(app: &AppHandle) -> bool {
    let Some(path) = claude_settings_path(app) else {
        return false;
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
    else {
        return false;
    };
    HOOK_EVENTS.iter().all(|event| {
        root["hooks"][event]
            .as_array()
            .map(|a| a.iter().any(|e| e.to_string().contains(HOOK_MARKER)))
            .unwrap_or(false)
    })
}

#[tauri::command]
pub fn attention_hook_status(app: AppHandle) -> bool {
    hook_installed(&app)
}

#[tauri::command]
pub fn install_attention_hook(app: AppHandle) -> Result<bool, String> {
    ensure_hook(&app)
}

/// Tail notifications.jsonl (EOF-primed) and emit attention events.
pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        let Some(data_dir) = app_data_dir(&app) else {
            return;
        };
        let _ = std::fs::create_dir_all(&data_dir);
        let file_path = data_dir.join(NOTIFICATIONS_FILE);

        // Prime at current EOF — old notifications are history, never spoken.
        let mut len = std::fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
        if len > NOTIFICATIONS_MAX_BYTES && std::fs::File::create(&file_path).is_ok() {
            len = 0;
        }
        let mut cursor = TailCursor::primed_at_eof(len);

        let (tx, rx) = mpsc::channel::<()>();
        use notify::Watcher;
        let mut watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                let hit = ev
                    .paths
                    .iter()
                    .any(|p| p.file_name().map(|n| n == NOTIFICATIONS_FILE).unwrap_or(false));
                if hit {
                    let _ = tx.send(());
                }
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("[attention] watcher failed: {e}");
                return;
            }
        };
        if let Err(e) = watcher.watch(&data_dir, notify::RecursiveMode::NonRecursive) {
            eprintln!("[attention] watch failed: {e}");
            return;
        }

        // Coalesce bursts (shared 40ms window), then drain new complete lines.
        while crate::watcher::recv_burst(&rx, |_| {}) {
            let Ok(mut file) = std::fs::File::open(&file_path) else {
                continue;
            };
            let len = file.metadata().map(|m| m.len()).unwrap_or(0);
            let Ok(lines) = cursor.drain(&mut file, len) else {
                continue;
            };

            for event in lines.iter().filter_map(|line| parse_line(line)) {
                let _ = app.emit("attention-event", event);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CMD: &str = "powershell -File \"C:\\x\\com.vxrcel.companion-tts\\notification-hook.ps1\"";

    fn install_all(root: &mut serde_json::Value) -> Vec<&'static str> {
        HOOK_EVENTS
            .into_iter()
            .filter(|e| ensure_hook_entry(root, e, CMD).unwrap())
            .collect()
    }

    #[test]
    fn installs_both_events_then_goes_quiet() {
        let mut root = json!({});
        assert_eq!(install_all(&mut root), vec!["PermissionRequest", "Notification"]);
        assert!(install_all(&mut root).is_empty(), "second run must be a no-op");
        for event in HOOK_EVENTS {
            let entries = root["hooks"][event].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{event} got duplicated");
            assert_eq!(entries[0]["hooks"][0]["timeout"], HOOK_TIMEOUT_SECS);
        }
    }

    #[test]
    fn upgrades_a_notification_only_install() {
        // What v0.5.x wrote: Notification alone, no timeout field.
        let mut root = json!({
            "hooks": { "Notification": [{ "matcher": "", "hooks": [{ "type": "command", "command": CMD }] }] }
        });
        assert_eq!(install_all(&mut root), vec!["PermissionRequest"]);
        assert_eq!(root["hooks"]["Notification"].as_array().unwrap().len(), 1);
        assert_eq!(root["hooks"]["PermissionRequest"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn preserves_foreign_hooks_and_settings() {
        let mut root = json!({
            "model": "opus",
            "hooks": {
                "SessionStart": [{ "hooks": [{ "type": "command", "command": "node caveman.js" }] }],
                "Notification": [{ "matcher": "", "hooks": [{ "type": "command", "command": "someone-elses.exe" }] }]
            }
        });
        install_all(&mut root);
        assert_eq!(root["model"], "opus");
        assert_eq!(root["hooks"]["SessionStart"][0]["hooks"][0]["command"], "node caveman.js");
        let notif = root["hooks"]["Notification"].as_array().unwrap();
        assert_eq!(notif.len(), 2, "foreign Notification hook must survive");
        assert_eq!(notif[0]["hooks"][0]["command"], "someone-elses.exe");
    }

    #[test]
    fn rejects_malformed_hook_shapes() {
        let mut root = json!({ "hooks": { "PermissionRequest": "nope" } });
        assert!(ensure_hook_entry(&mut root, "PermissionRequest", CMD).is_err());
        let mut root = json!({ "hooks": [] });
        assert!(ensure_hook_entry(&mut root, "Notification", CMD).is_err());
    }

    #[test]
    fn script_handles_both_payload_shapes() {
        let body = ps_script_body("C:\\data\\notifications.jsonl");
        assert!(body.contains("C:\\data\\notifications.jsonl"));
        assert!(body.contains("$p.message"), "Notification payload");
        assert!(body.contains("Claude needs your permission to use "), "PermissionRequest payload");
        assert!(!body.contains("@@FILE@@"), "placeholder left unsubstituted");
        // Anything on stdout could steer the permission decision.
        assert!(!body.contains("Write-Output") && !body.contains("Write-Host"));
    }

    #[test]
    fn sh_script_appends_quietly_to_a_quoted_path() {
        let body = sh_script_body("/Users/o'neil/Library/Application Support/x/notifications.jsonl");
        assert!(body.starts_with("#!/bin/sh\n"));
        assert!(!body.contains('\r'), "CRLF would break sh");
        assert!(body.contains(
            r#">> '/Users/o'\''neil/Library/Application Support/x/notifications.jsonl'"#
        ));
        assert!(!body.contains("@@FILE@@"), "placeholder left unsubstituted");
        // Anything on stdout could steer the permission decision.
        assert!(body.contains("exec >/dev/null 2>&1"));
    }

    #[test]
    fn hook_command_carries_the_marker_on_this_platform() {
        let dir = std::path::Path::new("base").join(HOOK_MARKER);
        let command = hook_command(&dir.join(HOOK_SCRIPT));
        assert!(command.contains(HOOK_MARKER), "hook_installed looks for the marker");
        assert!(command.contains(HOOK_SCRIPT));
    }

    #[test]
    fn parses_the_normalized_line_the_powershell_helper_writes() {
        let ev = parse_line("\u{feff}{\"session_id\":\"s1\",\"message\":\"Claude is waiting for your input\"}\r")
            .unwrap();
        assert_eq!(ev.session_id, "s1");
        assert_eq!(ev.message, "Claude is waiting for your input");
    }

    #[test]
    fn parses_raw_hook_payloads_the_sh_helper_appends() {
        // PermissionRequest: no top-level message; the tool input's own
        // `message` key must not be mistaken for one.
        let ev = parse_line(
            r#"{"session_id":"s2","hook_event_name":"PermissionRequest","tool_name":"SendMessage","tool_input":{"message":"hi"}}"#,
        )
        .unwrap();
        assert_eq!(ev.session_id, "s2");
        assert_eq!(ev.message, "Claude needs your permission to use SendMessage");

        // Notification: top-level message wins.
        let ev = parse_line(
            r#"{"session_id":"s3","hook_event_name":"Notification","message":"Claude is waiting for your input"}"#,
        )
        .unwrap();
        assert_eq!(ev.message, "Claude is waiting for your input");
    }

    #[test]
    fn drops_lines_with_nothing_to_say() {
        assert!(parse_line("").is_none());
        assert!(parse_line("not json").is_none());
        assert!(parse_line(r#"{"session_id":"s"}"#).is_none());
        assert!(parse_line(r#"{"session_id":"s","message":"","tool_name":""}"#).is_none());
    }
}
