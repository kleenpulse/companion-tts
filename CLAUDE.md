# Companion TTS

Windows floating companion (Tauri v2) that tails Claude Code session transcripts
(`~/.claude/projects/**/*.jsonl`) and speaks Claude's output aloud.
ElevenLabs `eleven_flash_v2_5` primary, Mistral Voxtral TTS fallback, Fish Audio
`s3-pro-free` (the $0 fair-use tier; unbilled like the locals — paid `s3-pro`
402s without API credit, and 402 trips the breaker like a bad key), then three
keyless local providers: Echo (`echo_tts.rs`, an HTTP call to a speech
server the user runs on loopback, default `http://127.0.0.1:8765`, env
`ECHO_TTS_URL`; nothing is bundled; eligible only while a 3s background
probe of `/api/health` says ready, and each flip re-emits `settings-updated`
so the plan head moves; level comes from the request's `gain`, never from
`PROVIDER_BOOST`; settings `echoCues` lets it whisper and shout from the
wording; `echo_server.rs` runs settings `echoServerCommand` in
`echoServerDir` at launch unless a server already answers, and on quit
stops only the tree it started — a kill-on-close job object on Windows, so
the server cannot outlive the app; output goes to app-data
`echo-server.log`), Piper neural (`piper_tts.rs`, in-process piper-rs =
ort + espeak-ng; voices downloaded to app-data `piper\` from rhasspy/piper-voices;
eligible only with a voice installed; inference on one dedicated hot thread) and
Windows on-device (WinRT `local_tts.rs`, always works). Settings migration keeps
`provider_order` ending …piper→windows, slots `fish` after the last cloud id
and `echo` directly ahead of `piper`; locals and fish excluded from monthly
chars.
Piper build needs `src-tauri/.cargo/config.toml` env pins (gitignored —
copy from `config.toml.example`; libclang + cmake pip wheels, MSVC includes
for bindgen) and bundles `resources/espeak-ng-data`
(espeak-ng is GPL-3 — copyleft applies if the app is ever distributed).

## Commands

- `npm run tauri dev` — run the app (needs Rust + MSVC Build Tools)
- `npm test` — vitest (transform/blurbs/queue + engine behaviour via
  `speech/testkit.ts` — the headless harness that boots a real Engine)
- `cargo test` in `src-tauri/` — tailer/parser fixtures, provider walk, tail core
  (`cargo test -- --ignored` adds the Echo round trip; it needs the speech
  server running)
- `node scripts/fake-session.mjs --interval 1500` — emit a fake session to narrate
  (flags: `--split-writes`, `--truncate-at N`, `--sessions 2`, `--loop`)
- `node scripts/demo-session.mjs` — camera-ready ~90s marketing session: narration,
  blurbs, plan approval, question, permission alert (triple ping), chime
  (flags: `--speed 1.5`, `--loop`)
- `npm run bump patch|minor|major` — cut a release: refuses dirty tree / empty
  `[Unreleased]`, syncs package.json + tauri.conf.json + Cargo.toml + Cargo.lock,
  cuts CHANGELOG.md (bundled into the panel via `?raw` — the What's New card and
  settings changelog read it), commits `chore(release): vX.Y.Z`, tags. Never pushes.
- `gh workflow run release.yml --ref <branch>` — build all three platforms'
  bundles (NSIS / AppImage + deb / arm64 dmg) as workflow artifacts; never
  touches a Release. A pushed `v*` tag attaches the same bundles to one draft
  Release. `scripts/ci-smoke.sh` boots the macOS/Linux bundles on the runner —
  the only launch they get (maintainer is on Windows); bundle targets live in
  `tauri.linux.conf.json` / `tauri.macos.conf.json`.
- API keys: settings UI, or env `ELEVEN_LABS` / `MISTRAL_API_KEY` / `FISH_AUDIO`
  (process env only — nothing loads `.env`)

## Architecture

Two static webview windows (`fab` 64×64 always-on-top + `panel` 380×660).
**Rust classifies, TS phrases**: `watcher.rs`→`tailer.rs`→`parser.rs` emit compact
`session-event`s (noise never crosses IPC); the fab window's `speech/engine.ts`
transforms, queues, and plays (constructed at `fab/engineInstance.ts` — the
composition root; engine.ts itself is node-clean and must never import
bus/theme/fabStore/Player as values). The panel is a remote control over tauri events
(`engine-state` / `engine-cmd`). Synthesis is a Rust command (`synth.rs`, reqwest)
so keys stay native-side and CORS never applies. Synthesized bytes persist in
app-data `audio-cache\` (`audio_cache.rs`; keyed sha256 of provider|model|voice|text,
`_shared` scope for blurb/attention vocabulary, per-session dirs purged by
`hide_session`) — a hit skips the API, monthly chars, and breaker bookkeeping but
still emits `synth-used`. The 20Hz `viz-env` stream carries `utteranceId`+`frac`
so the panel's typewriter reveal (settings `typewriter`) tracks playback without
touching the 150ms-debounced engine-state. When the panel opens, the fab
window hides and an inline dial takes over (engine keeps running hidden — the
anti-throttling browser args make that safe).

**Attention alerts** (`attention.rs` + `speech/attention.ts`): the transcript is
silent while Claude Code waits on a permission prompt, so stall-guessing would
false-alarm on slow commands. Instead we install two Claude Code hooks
(`~/.claude/settings.json`, one shared helper script in app-data — PowerShell
on Windows, POSIX `sh` elsewhere; original settings backed up once to
`settings.json.companion-bak`) that append a line to `notifications.jsonl`,
which Rust tails EOF-primed and emits as `attention-event`s. The ps1 writes a
normalized `{session_id, message}` line; the sh helper appends the raw payload
(no JSON tooling can be assumed off-Windows) and `attention::parse_line`
normalizes both shapes. **`PermissionRequest`** is the
load-bearing one — it fires as the prompt renders and ONLY when one is actually
shown (verified: allow-listed and auto-approved tools produce nothing). Its
payload has `tool_name`, not `message`, so it is phrased into the same
sentence (by the ps1, or by `parse_line` for sh-helper lines). `Notification` is kept only for the 60s-idle "waiting for your input"
notice: Claude Code gates it behind a presence check, so it stays silent
whenever you're at the keyboard — never rely on it for permission alerts. The
helper must print nothing to stdout (a `PermissionRequest` hook's stdout can
steer the permission decision). Permission alerts ping immediately and arm a
grace window before *speaking*, canceled by fresh transcript activity —
settings `attentionDelayMs` (Instant/1.5s/3s/5s pills; `ATTENTION_DELAY_STEPS`
in `settings.rs` snaps stray values so exactly one pill lights);
AskUserQuestion/ExitPlanMode are announced straight from the transcript (they
never fire a hook).

## Load-bearing invariants (violate = broken product)

- `additionalBrowserArgs` must keep wry's `--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection`
  AND `--autoplay-policy=no-user-gesture-required`, IDENTICAL on both windows
  (tauri #11144). The boot chime is the canary.
- Windows are declared statically in `tauri.conf.json` — runtime window creation
  breaks transparency on Windows (tauri #12450). The fab window is resized ONLY
  by `windows::apply_fab_scale` (settings fabScale ≤3.0; UI speaks levels 1–10;
  suppressed, center-preserving) — the dial itself scales via CSS transform in
  `Fab.tsx`, and its canvases must back at dpr×fabScale (`pixelScale` prop) or
  the transform blurs them.
- Tailer: offset only ever advances past a complete `\n`; truncation resets to
  new EOF (never 0); unknown pre-existing files prime at EOF — history is never
  narrated. uuid LRU dedupes replays.
- Chime dedupes by `message.id`: the final thinking AND text lines of a turn
  both carry `stop_reason:"end_turn"` with the same msg id.
- Mojibake repair is a targeted table in `transform.ts` — a blanket latin1→utf8
  round-trip corrupts the correctly-encoded majority of transcripts. Never.
- Queue: prose is never auto-dropped (verbatim contract); only blurbs yield to
  backpressure. Playback is strictly in-order.
- One `<audio>` element for life — `createMediaElementSource` is once-per-element.

## House style

Graphite bench tokens + amethyst accent (`src/styles/globals.css`), Space Mono
uppercase micro-labels, hairline borders, elevation by `panel`→`raised` (no
shadows), spring `{stiffness:350, damping:30}`. The grainient conic ring appears
ONLY on the speaking FAB state.

Dark-native with a token-driven light variant: settings `theme`
("dark"|"light"|"system", `shared/theme.ts` sets `html[data-theme]`, both
windows). Only semantic tokens + `bench-700/500` flip — viz lens fields
(`bg-bench-950`), viz palettes, and the grainient ring stay dark in any theme
(additive ribbons need a dark ground).
