//! A terminal that does not show what is typed, and one that forgets what was typed.

#![allow(unsafe_code, reason = "the C library's calls for a terminal: each block says why it is sound")]

use std::fs::File;
use std::io::{Error, Read as _, Result};
use std::os::fd::{AsFd as _, AsRawFd as _};

use agent_logic::secret::Zeroizing;

/// The longest line read, in bytes; what follows is discarded.
const LINE_BYTES: usize = 256;

/// The C library's calls; the values without a `cfg` are the same on Linux and macOS.
mod sys {
    use std::ffi::c_int;

    #[cfg(target_os = "macos")]
    pub(super) type Flags = std::ffi::c_ulong;
    #[cfg(not(target_os = "macos"))]
    pub(super) type Flags = std::ffi::c_uint;

    /// `struct termios`, with more room at its end than either system needs.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(super) struct Termios {
        _input_output_control: [Flags; 3],
        pub(super) local: Flags,
        _rest: [u64; 8],
    }

    pub(super) const TCIFLUSH: c_int = if cfg!(target_os = "macos") { 1 } else { 0 };
    pub(super) const TCSAFLUSH: c_int = 2;
    pub(super) const ECHO: Flags = 8;

    unsafe extern "C" {
        pub(super) fn tcflush(fd: c_int, queue: c_int) -> c_int;
        pub(super) fn tcgetattr(fd: c_int, settings: *mut Termios) -> c_int;
        pub(super) fn tcsetattr(fd: c_int, when: c_int, settings: *const Termios) -> c_int;
    }
}

/// Discards what was typed on stdin and is not read yet.
pub(super) fn discard_typed() {
    // SAFETY: the call checks the descriptor itself and changes no memory.
    let _ = unsafe { sys::tcflush(std::io::stdin().as_raw_fd(), sys::TCIFLUSH) };
}

/// Stdin with its echo off; once dropped its settings are back. Typed text that is still unread at
/// either change is discarded, so the rest of a longer paste reaches no later prompt and no shell.
pub(super) struct Hidden {
    terminal: File,
    before: sys::Termios,
}

impl Hidden {
    /// Fails when stdin is not a terminal.
    pub(super) fn new() -> Result<Self> {
        let terminal = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        let mut before = sys::Termios::default();
        // SAFETY: the descriptor is open, and the buffer holds a whole `struct termios`.
        if unsafe { sys::tcgetattr(terminal.as_raw_fd(), &raw mut before) } != 0 {
            return Err(Error::last_os_error());
        }
        let mut hidden = before;
        hidden.local &= !sys::ECHO;
        let this = Self { terminal, before };
        this.set(&hidden)?;
        Ok(this)
    }

    fn set(&self, settings: &sys::Termios) -> Result<()> {
        // SAFETY: the descriptor is open, and `tcgetattr` filled the settings.
        match unsafe { sys::tcsetattr(self.terminal.as_raw_fd(), sys::TCSAFLUSH, settings) } {
            0 => Ok(()),
            _ => Err(Error::last_os_error()),
        }
    }

    /// The terminal, for the thread that reads it.
    pub(super) fn terminal(&self) -> Result<File> {
        self.terminal.try_clone()
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        let _ = self.set(&self.before);
    }
}

/// One line without its end, in buffers of a fixed size that are wiped; `None` once the terminal is
/// closed. A line that is not text comes back empty.
pub(super) fn read_line(mut terminal: File) -> Result<Option<Zeroizing<String>>> {
    let mut typed = Zeroizing::new([0u8; LINE_BYTES]);
    let mut len = 0usize;
    while let Some(free) = typed.get_mut(len..).filter(|free| !free.is_empty()) {
        let read = terminal.read(free)?;
        len = len.saturating_add(read);
        if read == 0 || typed.get(..len).is_some_and(|line| line.ends_with(b"\n")) {
            break;
        }
    }
    if len == 0 {
        return Ok(None);
    }
    let text = typed.get(..len).and_then(|line| std::str::from_utf8(line).ok()).unwrap_or_default();
    let mut line = Zeroizing::new(String::with_capacity(LINE_BYTES));
    line.push_str(text.trim_end_matches(['\r', '\n']));
    Ok(Some(line))
}
