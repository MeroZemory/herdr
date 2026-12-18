//! One-shot run of the configured pane shell for launch resolution (shell on
//! demand). No PTY and no window; the profile loads as in a pane. At most one
//! probe process exists at a time, and a probe that outlives its timeout is
//! terminated.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

static PROBE_RUNNING: Mutex<()> = Mutex::new(());

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub(crate) fn run_shell_probe(
    shell: &str,
    encoded_script: &str,
    env: &[(String, String)],
    timeout: Duration,
) -> Result<String, String> {
    let _single = PROBE_RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut command = std::process::Command::new(shell);
    command
        .args([
            "-NoLogo",
            "-NonInteractive",
            "-EncodedCommand",
            encoded_script,
        ])
        .env_clear()
        .envs(
            env.iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .map_err(|err| format!("failed to start shell probe: {err}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "shell probe has no stdout".to_string())?;
    // The reader reports through a channel so that a pipe held open by a
    // profile's background child cannot block the probe past its deadline (M2).
    let (output_tx, output_rx) = std::sync::mpsc::channel();
    let _reader = crate::thread_spawn::spawn_named("herdr-shell-probe-read", move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = output_tx.send(bytes);
    })
    .map_err(|err| format!("failed to start shell probe reader: {err}"))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) | Err(_) => break None,
        }
    };
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        // The reader ends once the killed process's pipe closes; a grandchild
        // that inherited stdout could keep it open, so do not wait for it.
        return Err(format!(
            "shell probe timed out after {}s",
            timeout.as_secs()
        ));
    }
    let bytes = crate::launch_resolve::finish_probe_output(&output_rx, deadline)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
