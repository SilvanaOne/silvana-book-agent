//! Typed confirmations over the two pipes a supervisor without a terminal gives the process.

#![allow(unsafe_code, reason = "fcntl, and the two descriptors that the supervisor gives: each block says why it is sound")]

use std::ffi::{OsStr, c_int};
use std::fs::File;
use std::io::{ErrorKind, Read as _, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{AsFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::FileTypeExt as _;
use std::sync::Mutex;
use std::time::Duration;

use agent_logic::secret::Zeroizing;
use agent_logic::store::PROMPT_FDS_ENV;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use tokio::net::unix::pipe;

use super::{Prompter, Question};

/// The longest answer line in bytes, its newline included.
const ANSWER_BYTES: usize = 256;
/// The first descriptor after stdin, stdout and stderr.
const FIRST_FD: RawFd = 3;

/// `fcntl` of the C library; the values are the same on Linux, macOS and the BSDs.
mod sys {
    use std::ffi::c_int;

    pub(super) const F_GETFD: c_int = 1;
    pub(super) const F_SETFD: c_int = 2;
    pub(super) const F_GETFL: c_int = 3;
    pub(super) const FD_CLOEXEC: c_int = 1;
    pub(super) const O_ACCMODE: c_int = 3;
    pub(super) const O_RDONLY: c_int = 0;
    pub(super) const O_WRONLY: c_int = 1;

    unsafe extern "C" {
        pub(super) fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    }
}

/// The end the questions are written to and the end the answers are read from.
struct Ends {
    questions: OwnedFd,
    answers: OwnedFd,
}

/// Each question is one line of JSON and each answer one line of text. A question without an
/// answer closes both pipes, so a late answer never meets the next question.
pub(super) struct Pipes(Mutex<Option<Ends>>);

/// `Q,A`: two decimal descriptors, each at least [`FIRST_FD`] and not equal.
fn parse(value: &OsStr) -> Option<(RawFd, RawFd)> {
    let number = |text: &str| {
        let decimal = text.bytes().all(|b| b.is_ascii_digit());
        text.parse::<RawFd>()
            .ok()
            .filter(|fd| decimal && *fd >= FIRST_FD)
    };
    let (q, a) = value.to_str()?.split_once(',')?;
    let (q, a) = (number(q)?, number(a)?);
    (q != a).then_some((q, a))
}

/// Refuses a descriptor that is not open or not this end of a pipe; no child process inherits it.
fn check_end(fd: RawFd, access: c_int) -> Result<()> {
    // SAFETY: `fcntl` checks the descriptor itself, and this command only reads its flags.
    let flags = unsafe { sys::fcntl(fd, sys::F_GETFD) };
    ensure!(flags != -1, "descriptor {fd} is not open");
    // SAFETY: the descriptor is open, and `ManuallyDrop` leaves it open.
    let file = ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
    ensure!(
        file.metadata().is_ok_and(|m| m.file_type().is_fifo()),
        "descriptor {fd} is not a pipe"
    );
    // SAFETY: the descriptor is open, and this command only reads its flags.
    let mode = unsafe { sys::fcntl(fd, sys::F_GETFL) };
    ensure!(
        mode != -1 && mode & sys::O_ACCMODE == access,
        "descriptor {fd} is the wrong end of its pipe"
    );
    // SAFETY: the descriptor is open, and only its close-on-exec flag changes.
    let set = unsafe { sys::fcntl(fd, sys::F_SETFD, flags | sys::FD_CLOEXEC) };
    ensure!(
        set != -1,
        "descriptor {fd} does not take close-on-exec: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

impl Pipes {
    /// # Safety
    /// Nothing else in the process owns the descriptors `value` names; refused, they stay open.
    pub(super) unsafe fn open(value: &OsStr) -> Result<Self> {
        let (q, a) = parse(value).ok_or_else(|| {
            anyhow!("{PROMPT_FDS_ENV} must be Q,A: two pipe descriptors in decimal, each at least {FIRST_FD}, not equal")
        })?;
        check_end(q, sys::O_WRONLY)
            .and_then(|()| check_end(a, sys::O_RDONLY))
            .map_err(|e| anyhow!("{PROMPT_FDS_ENV}: {e}"))?;
        // SAFETY: both are open, and the caller vouches that nothing else owns them.
        let (questions, answers) = unsafe { (OwnedFd::from_raw_fd(q), OwnedFd::from_raw_fd(a)) };
        Ok(Self(Mutex::new(Some(Ends { questions, answers }))))
    }
}

/// The line that puts a question, in this order.
#[derive(serde::Serialize)]
struct QuestionLine<'a> {
    phrase: &'a str,
    seconds: u64,
    skip: bool,
}

/// Refuses whatever the answer pipe holds already: it answers nothing that was asked.
fn nothing_yet(mut answers: &File) -> Result<()> {
    loop {
        match answers.read(&mut [0_u8; 1]) {
            Ok(0) => bail!("the answer pipe has ended"),
            Ok(_) => bail!("an answer came before the question"),
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => bail!("the answer pipe cannot be read: {e}"),
        }
    }
}

/// One line without its newline, read byte by byte: what follows it stays in the pipe, where it
/// is early for the next question.
async fn answer_line(answers: &pipe::Receiver) -> Result<String> {
    let mut line = Vec::with_capacity(ANSWER_BYTES);
    loop {
        answers
            .readable()
            .await
            .context("the answer pipe cannot be read")?;
        let mut byte = [0_u8; 1];
        match answers.try_read(&mut byte) {
            Ok(0) => bail!("the answer pipe ended before a whole line"),
            Ok(_) if byte == *b"\n" => break,
            Ok(_) => line.extend(byte),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(e) => bail!("the answer pipe cannot be read: {e}"),
        }
        ensure!(
            line.len() < ANSWER_BYTES,
            "the answer is longer than {ANSWER_BYTES} bytes"
        );
    }
    String::from_utf8(line).map_err(|_| anyhow!("the answer is not UTF-8"))
}

/// Puts the question and reads its answer; the ends come back with it, ready for the next one.
async fn ask(ends: Ends, question: Question<'_>) -> Result<(String, Ends)> {
    ensure!(
        question.phrase.len() < ANSWER_BYTES,
        "the phrase is longer than an answer may be ({ANSWER_BYTES} bytes)"
    );
    // The question goes out once its text and all before it are printed; log lines may follow.
    ensure!(question.printed, "the question could not be printed");
    std::io::stdout()
        .flush()
        .and_then(|()| std::io::stderr().flush())
        .context("the output cannot be written")?;
    let line = QuestionLine {
        phrase: question.phrase,
        seconds: question.limit.as_secs(),
        skip: question.skip,
    };
    let mut line = serde_json::to_string(&line)?;
    line.push('\n');
    let questions =
        pipe::Sender::from_owned_fd(ends.questions).context("the question pipe cannot be used")?;
    let answers =
        pipe::Receiver::from_owned_fd(ends.answers).context("the answer pipe cannot be used")?;
    // A read of its own: the receiver can report an empty pipe until its first event.
    let early = answers
        .as_fd()
        .try_clone_to_owned()
        .map(File::from)
        .context("the answer pipe cannot be used")?;
    let mut rest = line.as_bytes();
    while !rest.is_empty() {
        questions
            .writable()
            .await
            .context("the question pipe cannot be written")?;
        nothing_yet(&early)?;
        match questions.try_write(rest) {
            Ok(0) => bail!("the question pipe takes nothing"),
            Ok(n) => rest = rest.get(n..).unwrap_or_default(),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(e) => bail!("the question pipe cannot be written: {e}"),
        }
    }
    let answer = answer_line(&answers).await?;
    let ends = Ends {
        questions: questions.into_nonblocking_fd()?,
        answers: answers.into_nonblocking_fd()?,
    };
    Ok((answer, ends))
}

#[async_trait::async_trait]
impl Prompter for Pipes {
    fn interactive(&self) -> bool {
        true
    }

    async fn line(&self, _: Duration) -> Result<Option<String>> {
        bail!("the prompt pipes take only the answer to a confirmation")
    }

    async fn secret_line(&self, _: &str, _: &mut (dyn Write + Send), _: Duration) -> Result<Option<Zeroizing<String>>> {
        bail!("a secret cannot be typed over the prompt pipes: run this command on a terminal")
    }

    async fn answer(&self, question: Question<'_>) -> Result<Option<String>> {
        let ends = agent_logic::sync::lock(&self.0).take();
        let ends = ends.ok_or_else(|| {
            anyhow!("not confirmed: the prompt pipes are closed; nothing was signed")
        })?;
        match tokio::time::timeout(question.limit, ask(ends, question)).await {
            Err(_) => Ok(None),
            Ok(Err(e)) => bail!("not confirmed: {e:#}; nothing was signed"),
            Ok(Ok((answer, ends))) => {
                *agent_logic::sync::lock(&self.0) = Some(ends);
                Ok(Some(answer))
            }
        }
    }
}

#[cfg(test)]
mod tests;
