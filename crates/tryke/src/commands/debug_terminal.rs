use std::fs::{File, OpenOptions};

use anyhow::{Context as _, Result};
#[cfg(unix)]
use nix::sys::termios::{SetArg, Termios, tcgetattr, tcsetattr};

#[cfg(unix)]
const TERMINAL: &str = "/dev/tty";
#[cfg(not(unix))]
const TERMINAL: &str = "CONIN$";

/// The user's terminal, on loan to a worker that runs a debugger.
///
/// The debugger's prompt turns off echo and line buffering while it reads a
/// line. A worker killed at the prompt, such as by Ctrl+C, cannot turn them
/// back on, so dropping this restores the original settings.
pub(super) struct DebugTerminal {
    #[cfg(unix)]
    terminal: File,
    #[cfg(unix)]
    settings: Termios,
}

impl DebugTerminal {
    /// # Errors
    /// Returns an error if this process has no terminal.
    pub(super) fn open() -> Result<Self> {
        let terminal = open_terminal().context("`--pdb` needs a terminal")?;
        #[cfg(unix)]
        {
            let settings = tcgetattr(&terminal).context("Failed to read terminal settings")?;
            Ok(Self { terminal, settings })
        }
        #[cfg(not(unix))]
        {
            drop(terminal);
            Ok(Self {})
        }
    }
}

fn open_terminal() -> std::io::Result<File> {
    OpenOptions::new().read(true).write(true).open(TERMINAL)
}

#[cfg(unix)]
impl Drop for DebugTerminal {
    fn drop(&mut self) {
        if let Err(error) = tcsetattr(&self.terminal, SetArg::TCSADRAIN, &self.settings) {
            log::warn!("Failed to restore terminal settings: {error}");
        }
    }
}
