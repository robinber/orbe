//! Optional, independently cancellable voice input and playback.

use std::io::{self, Write};
use std::path::Path;
use tokio::sync::watch;

use crate::Result;

#[cfg(target_os = "macos")]
mod gemini;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
mod session;
#[cfg(target_os = "macos")]
use session::{Audio, Incoming, Input, Outgoing, Provider};

pub(super) fn toggle(line: &str, allowed: bool, switch: &watch::Sender<bool>) -> Result<bool> {
    let enabled = match line.trim() {
        "/voice off" => false,
        "/voice on" => true,
        _ => return Ok(false),
    };
    if allowed {
        switch.send_replace(enabled);
        if !enabled {
            writeln!(io::stderr(), "Voice off.")?;
        }
    } else {
        writeln!(
            io::stderr(),
            "Start Orbe with --voice to enable voice mode."
        )?;
    }
    Ok(true)
}

// The text client owns the switch. Any change drops the current audio devices,
// remaining playback and the current request, even if off/on were coalesced.
pub(super) async fn run(project: &Path, mut switch: watch::Receiver<bool>) -> Result<()> {
    loop {
        let enabled = *switch.borrow_and_update();
        if enabled {
            tokio::select! {
                biased;
                changed = switch.changed() => {
                    changed?;
                    continue;
                }
                result = listen(project) => if let Err(error) = result {
                    writeln!(io::stderr(), "Voice off ({error}). Use /voice on to try again.")?;
                },
            }
        }
        switch.changed().await?;
    }
}

#[cfg(target_os = "macos")]
async fn listen(project: &Path) -> Result<()> {
    let shortcut = match std::env::var("ORBE_VOICE_SHORTCUT") {
        Ok(value) if !value.is_empty() && value.len() <= 128 => value,
        Err(std::env::VarError::NotPresent) => "Control+Shift+Space".into(),
        _ => return Err("invalid ORBE_VOICE_SHORTCUT".into()),
    };
    let label = project
        .file_name()
        .unwrap_or(project.as_os_str())
        .to_string_lossy();
    writeln!(io::stderr(), "{}", gemini::NOTICE)?;
    let audio = mac::Mac::open(&label, &shortcut)?;
    writeln!(
        io::stderr(),
        "Hold {shortcut:?} to speak. Use /voice off to stop."
    )?;
    session::listen::<gemini::Gemini>(audio).await
}

#[cfg(not(target_os = "macos"))]
async fn listen(_: &Path) -> Result<()> {
    Err("voice mode requires macOS".into())
}
