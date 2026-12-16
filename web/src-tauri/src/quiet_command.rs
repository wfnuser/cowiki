//! Child processes started from the desktop app must never open a console
//! window of their own.
//!
//! CoWiki is a GUI binary (windows_subsystem = "windows"), so a console
//! program started without `CREATE_NO_WINDOW` gets a brand-new console that
//! flashes on screen (or stays open). Probes, native Agent sessions, Git
//! helpers and the taskkill fallback all go through this helper.

use std::ffi::OsStr;
use std::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Starts suspended so the caller can place the process in a Job Object before
/// it runs any code (and therefore before it can start children of its own).
#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x0000_0004;

/// A [`Command`] for a console program that must not create a console window.
pub(crate) fn quiet(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// A quiet [`Command`] whose process starts suspended, ready to be assigned to
/// a Job Object and resumed.
#[cfg(windows)]
pub(crate) fn quiet_suspended(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    use std::os::windows::process::CommandExt;
    command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    command
}
