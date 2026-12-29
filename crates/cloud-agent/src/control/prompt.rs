//! Typed confirmations for control changes, read within a bound from the terminal, or over the
//! pipes a supervisor gives in its place.

use std::collections::VecDeque;
use std::io::{BufRead, IsTerminal, Write};
use std::sync::Mutex;
use std::time::Duration;

use agent_logic::secret::Zeroizing;
use agent_logic::store::PROMPT_FDS_ENV;
use anyhow::{Context as _, Result, anyhow, bail};

mod hidden;
#[cfg(unix)]
mod pipes;

/// Longest wait for a typed answer.
pub const PROMPT_TIMEOUT: Duration = Duration::from_secs(900);

/// One typed confirmation, its text printed before it is put.
#[derive(Clone, Copy, Debug)]
pub struct Question<'a> {
    /// The exact text to type.
    pub phrase: &'a str,
    /// How long the answer may take.
    pub limit: Duration,
    /// Whether 'skip' is accepted too.
    pub skip: bool,
    /// Whether its text reached the output.
    pub printed: bool,
}

/// Where typed answers come from.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait Prompter: Send + Sync {
    /// Whether a person can answer.
    fn interactive(&self) -> bool;
    /// One line without its newline; `None` when nothing arrived within `timeout`.
    async fn line(&self, timeout: Duration) -> Result<Option<String>>;
    /// Forgets what was typed until now, so that it answers nothing that is asked from now on.
    fn forget_typed(&self) {}
    /// One line that holds a secret, asked for with `prompt`: never echoed, in a buffer wiped once dropped.
    async fn secret_line(
        &self,
        prompt: &str,
        out: &mut (dyn Write + Send),
        timeout: Duration,
    ) -> Result<Option<Zeroizing<String>>> {
        write!(out, "{prompt}").and(out.flush())?;
        Ok(self.line(timeout).await?.map(Zeroizing::new))
    }
    /// The line typed for `question`; `None` when nothing arrived within its limit.
    async fn answer(&self, question: Question<'_>) -> Result<Option<String>> {
        self.line(question.limit).await
    }
}

/// The pipes [`take_pipes`] found.
#[cfg(unix)]
static PIPES: std::sync::OnceLock<pipes::Pipes> = std::sync::OnceLock::new();

/// Who answers a control command: the pipes the process was given, else the terminal.
pub(crate) fn prompter() -> &'static dyn Prompter {
    #[cfg(unix)]
    if let Some(pipes) = PIPES.get() {
        return pipes;
    }
    &Terminal
}

/// # Safety
/// First in `main`: no other thread runs, and nothing else owns the pipes [`PROMPT_FDS_ENV`] names.
#[expect(unsafe_code, clippy::disallowed_methods, reason = "first in main, before any other thread")]
pub unsafe fn take_pipes() -> Result<()> {
    let Some(value) = std::env::var_os(PROMPT_FDS_ENV) else {
        return Ok(());
    };
    // SAFETY: the caller upholds the # Safety contract.
    unsafe { std::env::remove_var(PROMPT_FDS_ENV) };
    #[cfg(unix)]
    {
        // SAFETY: the caller upholds the # Safety contract.
        let pipes = unsafe { pipes::Pipes::open(&value) }?;
        PIPES.set(pipes).map_err(|_| anyhow!("{PROMPT_FDS_ENV}: the pipes are taken already"))
    }
    #[cfg(not(unix))]
    {
        drop(value);
        bail!("{PROMPT_FDS_ENV} does not work on this platform")
    }
}

/// The process's stdin.
pub struct Terminal;

/// What a thread that reads the terminal gets.
type Read<T> = tokio::sync::oneshot::Receiver<std::io::Result<Option<T>>>;

/// The read of a line for which a wait was too short: the next wait takes it over, so that what is
/// typed then answers that one.
static OPEN_READ: Mutex<Option<Read<String>>> = Mutex::new(None);

#[async_trait::async_trait]
impl Prompter for Terminal {
    fn interactive(&self) -> bool {
        std::io::stdin().is_terminal()
    }

    async fn line(&self, timeout: Duration) -> Result<Option<String>> {
        let open = agent_logic::sync::lock(&OPEN_READ).take();
        let mut read = open.map_or_else(
            || {
                start_read(|| {
                    let mut line = String::new();
                    std::io::stdin().lock().read_line(&mut line)?;
                    Ok(Some(line).filter(|line| !line.is_empty()))
                })
            },
            Ok,
        )?;
        let Ok(line) = tokio::time::timeout(timeout, &mut read).await else {
            *agent_logic::sync::lock(&OPEN_READ) = Some(read);
            return Ok(None);
        };
        Ok(what_was_read(line)?.map(|line| line.trim_end_matches(['\r', '\n']).to_string()))
    }

    fn forget_typed(&self) {
        hidden::discard_typed();
        let mut open = agent_logic::sync::lock(&OPEN_READ);
        *open = open.take().filter(Read::is_empty);
    }

    async fn secret_line(
        &self,
        prompt: &str,
        out: &mut (dyn Write + Send),
        timeout: Duration,
    ) -> Result<Option<Zeroizing<String>>> {
        // Dropped with this call, so a timeout or a stop puts the terminal back too.
        let hidden = hidden::Hidden::new().context("a secret is typed on a terminal only")?;
        write!(out, "{prompt}").and(out.flush())?;
        let terminal = hidden.terminal()?;
        let read = start_read(|| hidden::read_line(terminal))?;
        let line = tokio::time::timeout(timeout, read).await.map_or(Ok(None), what_was_read)?;
        writeln!(out)?;
        Ok(line)
    }
}

/// Runs `read` on a plain thread: one left blocked must not hold the runtime's shutdown.
fn start_read<T: Send + 'static>(
    read: impl FnOnce() -> std::io::Result<Option<T>> + Send + 'static,
) -> Result<Read<T>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("control-prompt".into())
        .spawn(move || {
            let _ = tx.send(read());
        })
        .map_err(|e| anyhow!("could not read the terminal: {e}"))?;
    Ok(rx)
}

fn what_was_read<T>(read: Result<std::io::Result<Option<T>>, tokio::sync::oneshot::error::RecvError>) -> Result<Option<T>> {
    read.map_err(|_| anyhow!("the terminal read stopped"))?.map_err(|e| anyhow!("could not read the terminal: {e}"))
}

/// Answers given in advance, for tests and scripted runs.
pub struct Scripted {
    answers: Mutex<VecDeque<String>>,
    interactive: bool,
}

impl Scripted {
    pub fn new<I: IntoIterator<Item = S>, S: Into<String>>(answers: I) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().map(Into::into).collect()),
            interactive: true,
        }
    }

    /// No terminal at all.
    pub fn none() -> Self {
        Self { answers: Mutex::new(VecDeque::new()), interactive: false }
    }
}

#[async_trait::async_trait]
impl Prompter for Scripted {
    fn interactive(&self) -> bool {
        self.interactive
    }

    async fn line(&self, _: Duration) -> Result<Option<String>> {
        Ok(agent_logic::sync::lock(&self.answers).pop_front())
    }
}

/// How `--yes` applies to one confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Yes {
    /// `--yes` was given and is accepted here.
    Given,
    /// Not given: the phrase must be typed.
    NotGiven,
    /// Never accepted, as with `--force`.
    Refused,
}

/// Result of a confirmation prompt that also allows an explicit skip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptOutcome {
    Confirmed,
    Skipped,
}

/// Requires `expected` typed exactly; `--yes` skips it only where accepted.
pub async fn confirm_typed(
    prompter: &dyn Prompter,
    out: &mut dyn Write,
    expected: &str,
    yes: Yes,
) -> Result<()> {
    if yes == Yes::Given {
        return Ok(());
    }
    if !prompter.interactive() {
        bail!(
            "no terminal to confirm on: this change needs the typed confirmation '{expected}'{}",
            if yes == Yes::NotGiven { " (or --yes)" } else { "" }
        );
    }
    let printed = write!(out, "Type '{expected}' to continue: ").and(out.flush()).is_ok();
    match prompter.answer(Question { phrase: expected, limit: PROMPT_TIMEOUT, skip: false, printed }).await? {
        Some(answer) if answer.trim() == expected => Ok(()),
        Some(_) => bail!("not confirmed: the text typed was not '{expected}'; nothing was signed"),
        None => bail!("not confirmed within {PROMPT_TIMEOUT:?}; nothing was signed"),
    }
}

/// Requires `expected` typed exactly to confirm, or `'skip'` / pressing Enter to skip cleanly.
pub async fn confirm_typed_or_skip(
    prompter: &dyn Prompter,
    out: &mut dyn Write,
    expected: &str,
) -> Result<PromptOutcome> {
    if !prompter.interactive() {
        bail!("no terminal to confirm on: this change needs the typed confirmation '{expected}'");
    }
    let printed = write!(
        out,
        "Type '{expected}' to continue, or 'skip' (or press Enter) to skip linking: "
    )
    .and(out.flush())
    .is_ok();
    match prompter.answer(Question { phrase: expected, limit: PROMPT_TIMEOUT, skip: true, printed }).await? {
        Some(answer) if answer.trim() == expected => Ok(PromptOutcome::Confirmed),
        Some(answer) if answer.trim().is_empty() || answer.trim().eq_ignore_ascii_case("skip") => {
            Ok(PromptOutcome::Skipped)
        }
        Some(_) => bail!("not confirmed: the text typed was not '{expected}'; nothing was signed"),
        None => bail!("not confirmed within {PROMPT_TIMEOUT:?}; nothing was signed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_exact_phrase_confirms() {
        let mut out = Vec::new();
        confirm_typed(&Scripted::new(["link"]), &mut out, "link", Yes::NotGiven).await.unwrap();
        assert!(String::from_utf8_lossy(&out).contains("Type 'link'"));
        for typed in ["Link", "lin", "yes"] {
            let err = confirm_typed(&Scripted::new([typed]), &mut out, "link", Yes::NotGiven).await.unwrap_err();
            assert!(err.to_string().contains("not confirmed"), "{err}");
        }
        assert!(confirm_typed(&Scripted::new(Vec::<String>::new()), &mut out, "link", Yes::NotGiven).await.is_err());
    }

    #[test]
    fn a_typed_answer_is_awaited_for_15_minutes() {
        assert_eq!(PROMPT_TIMEOUT, Duration::from_secs(15 * 60));
    }

    #[tokio::test]
    async fn yes_skips_only_where_accepted_and_no_terminal_refuses() {
        let mut out = Vec::new();
        confirm_typed(&Scripted::none(), &mut out, "add", Yes::Given).await.unwrap();
        let err = confirm_typed(&Scripted::none(), &mut out, "add", Yes::NotGiven).await.unwrap_err();
        assert!(err.to_string().contains("(or --yes)"), "{err}");
        let err = confirm_typed(&Scripted::none(), &mut out, "freeze x", Yes::Refused).await.unwrap_err();
        assert!(!err.to_string().contains("--yes"), "{err}");
    }

    #[tokio::test]
    async fn confirm_typed_or_skip_accepts_phrase_or_skip_or_enter_and_rejects_typos_and_eof() {
        let mut out = Vec::new();
        assert_eq!(
            confirm_typed_or_skip(&Scripted::new(["link"]), &mut out, "link").await.unwrap(),
            PromptOutcome::Confirmed
        );
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("Type 'link' to continue"), "{text}");
        assert!(text.contains("'skip'"), "{text}");

        for skip_input in ["", "   ", "skip", "SKIP", " Skip "] {
            let mut buf = Vec::new();
            assert_eq!(
                confirm_typed_or_skip(&Scripted::new([skip_input]), &mut buf, "link")
                    .await
                    .unwrap(),
                PromptOutcome::Skipped,
                "input={skip_input:?}"
            );
        }

        for bad in ["Link", "lin", "no"] {
            let mut buf = Vec::new();
            let err = confirm_typed_or_skip(&Scripted::new([bad]), &mut buf, "link")
                .await
                .unwrap_err();
            assert!(err.to_string().contains("not confirmed: the text typed was not 'link'"), "{err}");
        }

        let mut buf = Vec::new();
        let err = confirm_typed_or_skip(&Scripted::new(Vec::<String>::new()), &mut buf, "link")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not confirmed within"), "{err}");
    }
}
