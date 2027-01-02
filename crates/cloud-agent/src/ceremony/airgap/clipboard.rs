//! The clipboard, through the program the system has for it. The text goes to the program's stdin,
//! never into its arguments.

use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use agent_logic::secret::Zeroizing;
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

/// Empties the pasteboard if it holds what comes on stdin, or a text that it does not show.
const MAC_TAKE_BACK_SCRIPT: &str = r#"
ObjC.import("AppKit");
const text = $.NSFileHandle.fileHandleWithStandardInput.readDataToEndOfFile;
const board = $.NSPasteboard.generalPasteboard;
const kind = "public.utf8-plain-text";
const held = board.dataForType(kind);
const hides = held.isNil() && !board.availableTypeFromArray($([kind])).isNil();
if (hides || (!held.isNil() && held.isEqualToData(text))) board.prepareForNewContentsWithOptions(1);
"#;

/// Where a secret passes between this program and the password manager.
pub trait Clipboard {
    /// Puts `text` in place of what the clipboard holds; an empty one empties it.
    fn put(&self, text: &str) -> Result<()>;

    /// Empties the clipboard if it still holds `text`. One that cannot tell is emptied in any case.
    fn take_back(&self, _text: &str) -> Result<()> {
        self.put("")
    }
}

/// Empties the clipboard once dropped, so also after a refusal, a timeout or a stop.
pub(super) struct Emptied<'a>(pub(super) &'a dyn Clipboard);

impl Drop for Emptied<'_> {
    fn drop(&mut self) {
        warn_if_left(self.0.put(""));
    }
}

/// Takes `text` back from the clipboard once dropped; what was copied there since stays.
pub(super) struct TakenBack<'a> {
    pub(super) clipboard: &'a dyn Clipboard,
    pub(super) text: &'a str,
}

impl TakenBack<'_> {
    pub(super) fn now(&self) -> Result<()> {
        // A clipboard that cannot be looked at may still hold the text.
        self.clipboard.take_back(self.text).or_else(|_| self.clipboard.put(""))
    }
}

impl Drop for TakenBack<'_> {
    fn drop(&mut self) {
        warn_if_left(self.now());
    }
}

fn warn_if_left(emptied: Result<()>) {
    if let Err(e) = emptied {
        let _ = writeln!(std::io::stderr(), "The clipboard may still hold the secret: copy something else now ({e:#})");
    }
}

/// The clipboard of this system.
pub struct SystemClipboard {
    program: PathBuf,
    args: &'static [&'static str],
    look: Look,
}

/// How its program tells whether the clipboard still holds a text.
enum Look {
    /// With these arguments it compares its stdin and empties the clipboard itself.
    Compares(&'static [&'static str]),
    /// With these arguments it prints what the clipboard holds.
    Prints(&'static [&'static str]),
}

impl SystemClipboard {
    /// Fails when the system has no program for its clipboard.
    pub fn find() -> Result<Self> {
        if cfg!(target_os = "macos") {
            return Ok(Self {
                program: "/usr/bin/osascript".into(),
                args: &["-l", "JavaScript", "-e", MAC_SCRIPT],
                look: Look::Compares(&["-l", "JavaScript", "-e", MAC_TAKE_BACK_SCRIPT]),
            });
        }
        Self::on_a_desktop(|name| std::env::var_os(name))
    }

    /// `xclip` from the folders of `PATH`.
    fn on_a_desktop(var: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let path = var("PATH").unwrap_or_default();
        var("DISPLAY")
            .filter(|display| !display.is_empty())
            .and_then(|_| std::env::split_paths(&path).map(|dir| dir.join("xclip")).find(|program| program.is_file()))
            .map(|program| Self {
                program,
                args: &["-selection", "clipboard"],
                look: Look::Prints(&["-selection", "clipboard", "-o"]),
            })
            .ok_or_else(|| anyhow!("no clipboard: a root key needs xclip installed and a desktop session with DISPLAY set"))
    }
}

impl Clipboard for SystemClipboard {
    fn put(&self, text: &str) -> Result<()> {
        run(&self.program, self.args, text, LIMIT)
    }

    fn take_back(&self, text: &str) -> Result<()> {
        match self.look {
            Look::Compares(args) => run(&self.program, args, text, LIMIT),
            Look::Prints(args) if prints(&self.program, args, text, LIMIT)? => self.put(""),
            Look::Prints(_) => Ok(()),
        }
    }
}

/// Runs `program` with `text` on its stdin; one that fails or takes longer than `limit` is an error.
fn run(program: &Path, args: &[&str], text: &str, limit: Duration) -> Result<()> {
    let name = program.display();
    let started = Instant::now();
    let mut child = start(program, args, Stdio::piped(), Stdio::null())?;
    // Short enough for the pipe, so this does not wait for the program.
    let given = child.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(text.as_bytes()));
    let status = end(&mut child, program, started, limit)?;
    ensure!(status.success(), "{name} failed: {status}");
    given.with_context(|| format!("{name} did not read the text"))
}

/// Whether `program` prints `text` and nothing else. One that fails does not: `xclip` does so when the
/// clipboard is empty or holds no text.
fn prints(program: &Path, args: &[&str], text: &str, limit: Duration) -> Result<bool> {
    let started = Instant::now();
    let mut child = start(program, args, Stdio::null(), Stdio::piped())?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("no output of {}", program.display()))?;
    let most = text.len().saturating_add(1);
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            // Room for all of it, so that no copy is left behind.
            let mut printed = Zeroizing::new(Vec::with_capacity(most.saturating_add(1)));
            let read = stdout.take(u64::try_from(most).unwrap_or(u64::MAX)).read_to_end(&mut printed);
            let _ = tx.send(read.map(|_| printed));
        })
        .context("the clipboard cannot be read")?;
    if !end(&mut child, program, started, limit)?.success() {
        return Ok(false);
    }
    let printed = rx
        .recv_timeout(limit)
        .map_err(|_| anyhow!("the output of {} does not end", program.display()))?
        .context("the clipboard cannot be read")?;
    Ok(printed.as_slice() == text.as_bytes())
}

fn start(program: &Path, args: &[&str], stdin: Stdio, stdout: Stdio) -> Result<Child> {
    Command::new(program)
        .args(args)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(Stdio::null())
        // Ctrl-C does not reach it, so it can still empty the clipboard.
        .process_group(0)
        .spawn()
        .with_context(|| format!("{} does not start", program.display()))
}

/// Waits for `child`, which is stopped once `limit` has passed since `started`.
fn end(child: &mut Child, program: &Path, started: Instant, limit: Duration) -> Result<ExitStatus> {
    let name = program.display();
    loop {
        match child.try_wait().with_context(|| format!("{name} cannot be waited for"))? {
            Some(status) => return Ok(status),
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
