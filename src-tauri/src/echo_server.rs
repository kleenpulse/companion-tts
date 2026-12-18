//! Keeper of the Echo speech server: runs the user's start command when the
//! app launches and stops that process tree when the app quits. Opt-in — a
//! blank `echoServerCommand` means the user runs the server themselves.
//!
//! Ownership is the whole contract: a server that was already answering is
//! never started over and never stopped. Only a tree this app spawned dies
//! with it.

use serde::Serialize;
use std::fs::File;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};

/// What the panel shows beside the Echo voice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerState {
    /// This app runs no server (no command, or one was already answering).
    Idle,
    /// Our process is alive but the server is not ready yet (model loading).
    Starting,
    Running,
    /// The command could not start, or exited on its own.
    Failed,
}

struct Owned {
    child: Child,
    /// Dropping the job kills every process in it, so the tree cannot
    /// outlive this app even when the app is killed rather than quit.
    #[cfg(windows)]
    job: job::Job,
}

enum Slot {
    Empty,
    Owned(Owned),
    Failed,
}

static SLOT: Mutex<Slot> = Mutex::new(Slot::Empty);
/// One sync at a time: the boot sync and a settings edit must not interleave
/// their stop → probe → start steps.
static SYNC: Mutex<()> = Mutex::new(());

pub fn state() -> ServerState {
    match &*SLOT.lock().unwrap() {
        Slot::Empty => ServerState::Idle,
        Slot::Failed => ServerState::Failed,
        Slot::Owned(_) if crate::echo_tts::ready() => ServerState::Running,
        Slot::Owned(_) => ServerState::Starting,
    }
}

fn log_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|dir| dir.join("echo-server.log"))
}

/// Command line → argv. Whitespace separates; double quotes group. A
/// backslash is always literal — Windows paths are full of them.
fn split_command(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut started = false;
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    args
}

fn launch(command: &str, dir: &str, log: Option<&PathBuf>) -> Result<Owned, String> {
    let argv = split_command(command);
    let (program, args) = argv.split_first().ok_or("empty command")?;
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null());
    let dir = dir.trim();
    if !dir.is_empty() {
        cmd.current_dir(dir);
    }
    // The server's own output, replaced on each start — the only place a
    // failed start can explain itself (the app has no console).
    match log.and_then(|path| File::create(path).ok()) {
        Some(file) => {
            let err = file.try_clone().map_err(|e| format!("log: {e}"))?;
            cmd.stdout(file).stderr(err);
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        // Its own process group, so stop can signal the whole tree.
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut child = cmd.spawn().map_err(|e| format!("could not start `{program}`: {e}"))?;
    #[cfg(windows)]
    {
        match job::Job::adopt(&child) {
            Ok(job) => Ok(Owned { child, job }),
            Err(e) => {
                // Without the job the tree could outlive us — don't keep it.
                let _ = child.kill();
                let _ = child.wait();
                Err(format!("job object: {e}"))
            }
        }
    }
    #[cfg(not(windows))]
    Ok(Owned { child })
}

fn kill(mut owned: Owned) {
    #[cfg(windows)]
    owned.job.terminate();
    #[cfg(unix)]
    {
        // TERM the group first so a launcher can pass it on; KILL what is left.
        let group = format!("-{}", owned.child.id());
        let _ = Command::new("kill").args(["-TERM", "--", &group]).status();
        for _ in 0..20 {
            if matches!(owned.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
    }
    let _ = owned.child.kill();
    let _ = owned.child.wait();
}

/// Stop the server if — and only if — this app started it.
pub fn stop() {
    let taken = std::mem::replace(&mut *SLOT.lock().unwrap(), Slot::Empty);
    if let Slot::Owned(owned) = taken {
        eprintln!("[echo] stopping the speech server this app started");
        kill(owned);
    }
}

/// Bring the running server in line with settings: stop ours, then start
/// the configured command unless a server already answers. Blocks on a
/// health probe — call from a worker thread, at boot and when the command
/// or folder changes.
pub fn sync(app: &AppHandle) {
    let _one_at_a_time = SYNC.lock().unwrap();
    stop();

    let (command, dir) = {
        let state = app.state::<crate::settings::SettingsState>();
        let s = state.0.lock().unwrap();
        (s.echo_server_command.trim().to_string(), s.echo_server_dir.clone())
    };
    let client = app.state::<crate::synth::SynthState>().client.clone();
    let next = if command.is_empty() {
        Slot::Empty
    } else if tauri::async_runtime::block_on(crate::echo_tts::answering(&client)) {
        eprintln!("[echo] a speech server already answers — leaving it alone");
        Slot::Empty
    } else {
        let log = log_path(app);
        match launch(&command, &dir, log.as_ref()) {
            Ok(owned) => {
                eprintln!("[echo] started the speech server (pid {})", owned.child.id());
                Slot::Owned(owned)
            }
            Err(e) => {
                eprintln!("[echo] {e}");
                if let Some(path) = &log {
                    let _ = std::fs::write(path, format!("{e}\n"));
                }
                Slot::Failed
            }
        }
    };
    *SLOT.lock().unwrap() = next;
    let _ = app.emit("settings-updated", crate::settings::payload(app));
}

/// Poller tick: notice when our process exited on its own.
pub fn check(app: &AppHandle) {
    let exited = {
        let mut slot = SLOT.lock().unwrap();
        let exited = match &mut *slot {
            Slot::Owned(owned) => matches!(owned.child.try_wait(), Ok(Some(_))),
            _ => false,
        };
        if exited {
            // Dropping the old slot closes the job, which reaps any stragglers.
            *slot = Slot::Failed;
        }
        exited
    };
    if exited {
        eprintln!("[echo] the speech server this app started has exited");
        let _ = app.emit("settings-updated", crate::settings::payload(app));
    }
}

#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct Job(HANDLE);

    // A job handle is a plain kernel handle, usable from any thread.
    unsafe impl Send for Job {}

    impl Job {
        /// Put `child` in a new kill-on-close job. Processes it spawns from
        /// here on join the job too, which is what catches a launcher's
        /// real worker (`uv run` → python).
        pub fn adopt(child: &std::process::Child) -> Result<Self, String> {
            unsafe {
                let job = Job(CreateJobObjectW(None, PCWSTR::null()).map_err(|e| e.to_string())?);
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
                .map_err(|e| e.to_string())?;
                AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle()))
                    .map_err(|e| e.to_string())?;
                Ok(job)
            }
        }

        pub fn terminate(&self) {
            unsafe {
                let _ = TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_whitespace_and_keeps_quoted_spans() {
        assert_eq!(
            split_command("uv run --no-sync english-tts serve"),
            ["uv", "run", "--no-sync", "english-tts", "serve"]
        );
        assert_eq!(
            split_command(r#"  "C:\Program Files\tts\serve.exe"   --port 8765 "#),
            [r"C:\Program Files\tts\serve.exe", "--port", "8765"]
        );
        // Quotes may sit inside a word, and an empty pair is an empty argument.
        assert_eq!(split_command(r#"--name="two words" """#), ["--name=two words", ""]);
        assert!(split_command("   ").is_empty());
    }

    #[test]
    fn a_command_that_cannot_start_is_an_error_not_a_panic() {
        let Err(e) = launch("no-such-program-companion-tts-test", "", None) else {
            panic!("a missing program should not launch");
        };
        assert!(e.contains("no-such-program-companion-tts-test"), "{e}");
        assert!(launch("   ", "", None).is_err());
    }

    /// The reason the job exists: killing the launcher must take the
    /// grandchild with it. `cmd /c ping` is a two-process tree.
    #[cfg(windows)]
    #[test]
    fn stopping_kills_the_whole_process_tree() {
        use std::os::windows::process::CommandExt;

        let owned = launch("cmd /c ping -n 60 127.0.0.1", "", None).expect("cmd should start");
        let query = format!(
            "(Get-CimInstance Win32_Process -Filter 'ParentProcessId={}').ProcessId",
            owned.child.id()
        );
        // Give cmd a moment to spawn ping, then find it.
        let mut grandchild = None;
        for _ in 0..10 {
            let out = Command::new("powershell")
                .args(["-NoProfile", "-Command", &query])
                .creation_flags(0x0800_0000)
                .output()
                .expect("powershell should run");
            grandchild = String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .find_map(|word| word.parse::<u32>().ok());
            if grandchild.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let Some(grandchild) = grandchild else {
            kill(owned);
            panic!("cmd never spawned ping — nothing to prove the tree kill with");
        };

        kill(owned);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let alive = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {grandchild}"), "/NH"])
            .creation_flags(0x0800_0000)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&grandchild.to_string()))
            .unwrap_or(false);
        assert!(!alive, "ping (pid {grandchild}) outlived its job");
    }
}
