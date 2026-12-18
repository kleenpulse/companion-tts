//! Echo provider: neural speech from a speech server the user runs on this
//! machine. It was built against a Kokoro-82M server; any server that keeps
//! the contract below will do. Nothing is bundled and no key exists — the
//! provider is eligible only while the server answers its health check, so
//! an install without one never sees it in a walk. `echo_server.rs` can
//! start and stop the server alongside the app when the user gives it the
//! start command.
//!
//! The server contract, all JSON unless noted:
//!   GET  /api/health → `{"ok": true, "ready": true}` once the model is loaded
//!   GET  /api/voices → `{"voices": [{"id": "af_heart", "label": "…"}, …]}`
//!   POST /api/wav    ← `{"text", "voice", "speed", "gain", "cues"}` → one WAV file

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};

const DEFAULT_URL: &str = "http://127.0.0.1:8765";
/// Process env only, like the API keys — for a server on another port.
const URL_ENV: &str = "ECHO_TTS_URL";
pub const DEFAULT_VOICE: &str = "af_heart";
/// Asked of the server, which scales the whole clip and keeps it under full
/// scale. Raw narration peaks around 0.35–0.6 against Piper's 0.95; this
/// closes most of that gap and still leaves a shouted line room to be louder
/// than the narration around it. Not done with the player's provider boost:
/// its limiter would flatten exactly those shouts. Part of the cache key.
pub const GAIN: f32 = 1.5;

const PROBE_EVERY: Duration = Duration::from_secs(3);
/// A refused loopback connect takes about two seconds on Windows — don't wait.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// A server busy synthesizing can miss one probe; a single miss must not
/// flip the plan (every flip is announced aloud as a voice switch).
const MISSES_BEFORE_DOWN: u32 = 2;

/// Last known answer to "would a synthesis succeed right now?". The poller
/// owns it; the eligibility predicate reads it, so planning stays free of I/O.
static READY: AtomicBool = AtomicBool::new(false);

pub fn ready() -> bool {
    READY.load(Ordering::Relaxed)
}

fn base_url() -> String {
    resolve_url(std::env::var(URL_ENV).ok().as_deref())
}

/// Pure half of base_url: a blank override means the default.
fn resolve_url(env: Option<&str>) -> String {
    let url = env.map(str::trim).filter(|v| !v.is_empty()).unwrap_or(DEFAULT_URL);
    url.trim_end_matches('/').to_string()
}

/// Stored selection → the id sent to the server. Blank means the default voice.
fn voice_or_default(voice: &str) -> &str {
    let voice = voice.trim();
    if voice.is_empty() {
        DEFAULT_VOICE
    } else {
        voice
    }
}

/// The post-processing half of the cache key: everything besides voice and
/// text that changes the bytes the server returns.
pub fn cache_tag(cues: bool) -> String {
    format!("wav/g{GAIN}/{}", if cues { "cues" } else { "plain" })
}

#[derive(Deserialize)]
struct Health {
    #[serde(default)]
    ok: bool,
    /// False while the model is still loading — a request would wait on it
    /// and likely outlive the synth timeout.
    #[serde(default)]
    ready: bool,
}

async fn probe(client: &reqwest::Client) -> bool {
    let Ok(res) = client
        .get(format!("{}/api/health", base_url()))
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
    else {
        return false;
    };
    if !res.status().is_success() {
        return false;
    }
    matches!(res.json::<Health>().await, Ok(h) if h.ok && h.ready)
}

/// Is anything serving the health route at all? True for a server that is
/// still loading its model — it holds the port, so starting a second one
/// could only fail.
pub async fn answering(client: &reqwest::Client) -> bool {
    client
        .get(format!("{}/api/health", base_url()))
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
        .is_ok()
}

/// Record the server's state; on a change, re-broadcast settings so both
/// windows pick up the new plan head (the same channel a pasted key uses).
fn set_ready(app: &AppHandle, ready: bool) {
    if READY.swap(ready, Ordering::Relaxed) != ready {
        eprintln!("[echo] speech server {}", if ready { "ready" } else { "not answering" });
        let _ = app.emit("settings-updated", crate::settings::payload(app));
    }
}

/// Watch the server for the life of the app. Call after state is managed.
pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        let client = app.state::<crate::synth::SynthState>().client.clone();
        let mut misses = 0u32;
        // A server that is already up is recorded first, so the plan knows
        // it before the webviews ask; only then is the user's start command
        // considered (it never runs against a server that answers).
        if tauri::async_runtime::block_on(probe(&client)) {
            set_ready(&app, true);
        }
        crate::echo_server::sync(&app);
        loop {
            if tauri::async_runtime::block_on(probe(&client)) {
                misses = 0;
                set_ready(&app, true);
            } else {
                misses += 1;
                if misses >= MISSES_BEFORE_DOWN {
                    set_ready(&app, false);
                }
            }
            crate::echo_server::check(&app);
            std::thread::sleep(PROBE_EVERY);
        }
    });
}

struct RequestError {
    message: String,
    /// Nothing is listening — as opposed to a server that answered badly.
    server_gone: bool,
}

impl RequestError {
    fn answered(message: String) -> Self {
        Self { message, server_gone: false }
    }
}

/// The request itself, free of app state so a test can drive it.
async fn request_wav(
    client: &reqwest::Client,
    base: &str,
    voice: &str,
    cues: bool,
    text: &str,
) -> Result<Vec<u8>, RequestError> {
    let res = client
        .post(format!("{base}/api/wav"))
        .json(&serde_json::json!({
            "text": text,
            "voice": voice_or_default(voice),
            "speed": 1,
            "gain": GAIN,
            "cues": cues,
        }))
        .send()
        .await
        .map_err(|e| RequestError {
            message: format!("echo network: {e}"),
            server_gone: e.is_connect(),
        })?;

    let status = res.status();
    if !status.is_success() {
        let body = res.text().await.unwrap_or_default();
        return Err(RequestError::answered(format!(
            "echo {status}: {}",
            body.chars().take(200).collect::<String>()
        )));
    }
    let bytes = res
        .bytes()
        .await
        .map_err(|e| RequestError::answered(format!("echo body: {e}")))?;
    Ok(bytes.to_vec())
}

/// One finished WAV for `text`. `cues` lets the server read whispers and
/// shouts from the wording (reporting verbs, all-caps sentences).
pub async fn synthesize(
    app: &AppHandle,
    client: &reqwest::Client,
    voice: &str,
    cues: bool,
    text: &str,
) -> Result<Vec<u8>, String> {
    request_wav(client, &base_url(), voice, cues, text).await.map_err(|e| {
        // The server is gone: drop out of the walk now instead of failing
        // (and counting toward an auto-switch) until the next probe.
        if e.server_gone {
            set_ready(app, false);
        }
        e.message
    })
}

/// A voice the server offers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EchoVoice {
    pub id: String,
    pub label: String,
}

#[derive(Deserialize)]
struct VoiceList {
    voices: Vec<EchoVoice>,
}

/// The server's voice list for the panel's dropdown. Errors when the server
/// is not answering — the panel then shows only the stored selection.
#[tauri::command]
pub async fn list_echo_voices(
    state: State<'_, crate::synth::SynthState>,
) -> Result<Vec<EchoVoice>, String> {
    let res = state
        .client
        .get(format!("{}/api/voices", base_url()))
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("echo network: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("echo {}", res.status()));
    }
    res.json::<VoiceList>()
        .await
        .map(|list| list.voices)
        .map_err(|e| format!("echo voices: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_defaults_and_ignores_blank_overrides() {
        assert_eq!(resolve_url(None), DEFAULT_URL);
        assert_eq!(resolve_url(Some("  ")), DEFAULT_URL);
        assert_eq!(resolve_url(Some("http://127.0.0.1:9000/")), "http://127.0.0.1:9000");
    }

    #[test]
    fn blank_voice_means_the_default() {
        assert_eq!(voice_or_default(""), DEFAULT_VOICE);
        assert_eq!(voice_or_default("  "), DEFAULT_VOICE);
        assert_eq!(voice_or_default(" am_michael "), "am_michael");
    }

    #[test]
    fn cache_tag_separates_cued_from_plain_audio() {
        assert_eq!(cache_tag(true), "wav/g1.5/cues");
        assert_eq!(cache_tag(false), "wav/g1.5/plain");
    }

    /// The real server's shapes — extra fields (device, name, grade…) must
    /// not break parsing.
    #[test]
    fn parses_the_server_json() {
        let h: Health = serde_json::from_str(r#"{"ok":true,"device":"cuda","ready":true}"#).unwrap();
        assert!(h.ok && h.ready);
        let loading: Health = serde_json::from_str(r#"{"ok":true,"ready":false}"#).unwrap();
        assert!(!loading.ready);

        let list: VoiceList = serde_json::from_str(
            r#"{"voices":[{"id":"af_heart","name":"Heart","region":"US","gender":"female","grade":"A","label":"Heart · US · A"}]}"#,
        )
        .unwrap();
        assert_eq!(list.voices[0].id, "af_heart");
        assert_eq!(list.voices[0].label, "Heart · US · A");
    }

    /// End to end against a running speech server: `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs the speech server running on 127.0.0.1:8765"]
    fn live_server_returns_a_wav() {
        let client = reqwest::Client::new();
        tauri::async_runtime::block_on(async {
            assert!(probe(&client).await, "server not ready");
            let base = base_url();
            let Ok(bytes) = request_wav(&client, &base, "", true, "Companion online.").await else {
                panic!("synthesis failed");
            };
            assert_eq!(&bytes[..4], b"RIFF");
            assert_eq!(&bytes[8..12], b"WAVE");
            assert!(bytes.len() > 10_000);
            // An unknown voice is the server's error to report, not a hang.
            let Err(e) = request_wav(&client, &base, "no_such_voice", true, "Hello.").await else {
                panic!("unknown voice should be refused");
            };
            assert!(e.message.starts_with("echo 400"), "{}", e.message);
            assert!(!e.server_gone);
        });
    }

    /// A closed port reads as "server gone", which is what takes the provider
    /// out of the walk at once.
    #[test]
    fn refused_connection_reads_as_server_gone() {
        // Bind then drop: a port that was just free and has no listener.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let result =
            tauri::async_runtime::block_on(request_wav(&client, &base, "", true, "Hello."));
        let Err(e) = result else { panic!("a closed port should refuse") };
        assert!(e.server_gone, "{}", e.message);
        assert!(e.message.starts_with("echo network"));
    }
}
