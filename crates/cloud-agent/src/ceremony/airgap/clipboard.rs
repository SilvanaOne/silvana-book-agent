//! The clipboard, through the program the system has for it. The text goes to the program's stdin,
//! never into its arguments.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};

/// Longest wait for the clipboard's program.
const LIMIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);

/// Empties the pasteboard, then puts stdin on it: for this Mac only, and marked so that clipboard
/// managers leave it out.
const MAC_SCRIPT: &str = r#"
ObjC.import("AppKit");
const text = $.NSFileHandle.fileHandleWithStandardInput.readDataToEndOfFile;
const board = $.NSPasteboard.generalPasteboard;
const put = (data, type) => {
  if (!board.setDataForType(data, type)) throw new Error("the clipboard did not take it");
};
board.prepareForNewContentsWithOptions(1);
if (text.length > 0) {
  put($.NSData.data, "org.nspasteboard.ConcealedType");
  put($.NSData.data, "org.nspasteboard.TransientType");
  put(text, "public.utf8-plain-text");
}
"#;

/// Where a secret passes between this program and the password manager.
pub trait Clipboard {
    /// Puts `text` in place of what the clipboard holds; an empty one empties it.
    fn put(&self, text: &str) -> Result<()>;
}

/// Empties the clipboard once dropped, so also after a refusal, a timeout or a stop.
pub(super) struct Emptied<'a>(pub(super) &'a dyn Clipboard);

impl Drop for Emptied<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.0.put("") {
            let _ = writeln!(std::io::stderr(), "The clipboard may still hold the secret: copy something else now ({e:#})");
        }
    }
}

/// The clipboard of this system.
pub struct SystemClipboard {
    program: PathBuf,
    args: &'static [&'static str],
}

impl SystemClipboard {
    /// Fails when the system has no program for its clipboard.
    pub fn find() -> Result<Self> {
        if cfg!(target_os = "macos") {
            return Ok(Self { program: "/usr/bin/osascript".into(), args: &["-l", "JavaScript", "-e", MAC_SCRIPT] });
        }
        Self::on_a_desktop(|name| std::env::var_os(name))
    }

    /// `xclip` from the folders of `PATH`.
    fn on_a_desktop(var: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let path = var("PATH").unwrap_or_default();
        var("DISPLAY")
            .filter(|display| !display.is_empty())
            .and_then(|_| std::env::split_paths(&path).map(|dir| dir.join("xclip")).find(|program| program.is_file()))
            .map(|program| Self { program, args: &["-selection", "clipboard"] })
            .ok_or_else(|| anyhow!("no clipboard: a root key needs xclip installed and a desktop session with DISPLAY set"))
    }
}

impl Clipboard for SystemClipboard {
    fn put(&self, text: &str) -> Result<()> {
        run(&self.program, self.args, text, LIMIT)
    }
}

/// Runs `program` with `text` on its stdin; one that fails or takes longer than `limit` is an error.
fn run(program: &Path, args: &[&str], text: &str, limit: Duration) -> Result<()> {
    let name = program.display();
    let started = Instant::now();
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Ctrl-C does not reach it, so it can still empty the clipboard.
        .process_group(0)
        .spawn()
        .with_context(|| format!("{name} does not start"))?;
    // Short enough for the pipe, so this does not wait for the program.
    let given = child.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(text.as_bytes()));
    loop {
        match child.try_wait().with_context(|| format!("{name} cannot be waited for"))? {
            Some(status) => {
                ensure!(status.success(), "{name} failed: {status}");
                return given.with_context(|| format!("{name} did not read the text"));
            }
            None if started.elapsed() < limit => std::thread::sleep(POLL),
            None => {
                let _ = child.kill();
                bail!("{name} did not end within {limit:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests;
