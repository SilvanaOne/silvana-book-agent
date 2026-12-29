//! Startup checks for environment settings that cloud-agent reads lazily,
//! the env-file loader, the lines the env-file writers write, and the startup
//! check of the variables the server's settings template may set.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::ffi::OsString;
use std::fmt;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use agent_logic::secret::Zeroizing;
use agent_logic::signer::remote_composite::PRIVATE_KEY_ENV_VARS;
use agent_logic::store::PROMPT_FDS_ENV;
use anyhow::{anyhow, bail, Context, Result};

use crate::ledger_client::parse_max_retries;
use crate::payment_queue::PaymentLimits;
use crate::server_template::SERVER_KEYS;

/// Fail on an invalid `MAX_RETRIES`, payment worker limit or DvpProposal GC setting, before anything starts.
pub fn validate() -> Result<()> {
    validate_with(&from_process_env)
}

fn from_process_env(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(raw) => Ok(Some(raw)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(anyhow!("{name}: {e}")),
    }
}

fn validate_with(get: &dyn Fn(&str) -> Result<Option<String>>) -> Result<()> {
    parse_max_retries(get("MAX_RETRIES")?.as_deref())?;
    PaymentLimits::from_lookup(get)?;
    crate::dvp_gc_worker::validate_env(get)?;
    Ok(())
}

/// One env file without its byte order mark, checked to parse into variables
/// the environment can hold; an error names the file.
pub fn read_env_file(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    read_checked(path).map(|(body, _)| body)
}

/// An env file body without its byte order mark, and the variables it parses into.
type CheckedFile = (Zeroizing<Vec<u8>>, Vec<(String, Zeroizing<String>)>);

fn read_checked(path: &Path) -> Result<CheckedFile> {
    let loaded = std::fs::read(path)
        .map(Zeroizing::new)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| checked_body(&bytes));
    loaded.with_context(|| format!("Failed to load env file {}", path.display()))
}

/// The `.env` the default search loads: in the current directory or the nearest parent.
pub fn find_dotenv() -> Result<Option<PathBuf>> {
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    Ok(cwd.ancestors().map(|dir| dir.join(".env")).find(|p| p.is_file()))
}

/// # Safety
/// Only while no other thread uses the environment.
#[expect(unsafe_code, clippy::disallowed_methods, reason = "env file load while no other thread uses the environment")]
pub unsafe fn apply_env_file(body: &[u8], overwrite: bool) -> Result<()> {
    let mut parsed = 0usize;
    let mut last: Option<String> = None;
    for item in dotenvy::from_read_iter(body) {
        let (k, v) = item.map_err(|e| parse_error(e, parsed, last.as_deref()))?;
        check_env_pair(&k, &v)?;
        if overwrite || std::env::var_os(&k).is_none() {
            // SAFETY: the caller upholds the # Safety contract.
            unsafe { std::env::set_var(&k, v) };
        }
        parsed = parsed.saturating_add(1);
        last = Some(k);
    }
    Ok(())
}

/// # Safety
/// Only while no other thread uses the environment; each pair replaces a set variable.
#[expect(unsafe_code, clippy::disallowed_methods, reason = "a config applied while no other thread uses the environment")]
pub unsafe fn apply_env_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Result<()> {
    for (k, v) in pairs {
        check_env_pair(k, v)?;
        // SAFETY: the caller upholds the # Safety contract.
        unsafe { std::env::set_var(k, v) };
    }
    Ok(())
}

/// A dotenvy error without file text, which can hold values; `parsed` variables came
/// before it, and the last one is named only when it has the shape of a name.
fn parse_error(err: dotenvy::Error, parsed: usize, last: Option<&str>) -> anyhow::Error {
    match err {
        dotenvy::Error::LineParse(..) => {
            let at = match last {
                _ if parsed == 0 => "before the first variable".to_string(),
                Some(k) if looks_like_a_name(k) => format!("after {k} (variable #{parsed})"),
                _ => format!("after variable #{parsed}"),
            };
            anyhow!("a line {at} does not parse; an unclosed quote takes in the lines after it")
        }
        // Io from a byte slice carries no file text
        other => other.into(),
    }
}

/// The usual shape of an env name, `[A-Z_][A-Z0-9_]*`; a value pasted without its
/// name, which dotenvy can read as one, rarely has it.
pub(crate) fn looks_like_a_name(k: &str) -> bool {
    let mut chars = k.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// A character the loader reads back as it is anywhere in an unquoted value.
fn plain_value_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/' | '+' | '=' | ',' | '@' | '%' | '~')
}

/// The line `key=value`, without its line break, as the env-file writers write it: the loader
/// reads it back as `key` set to `value` and nothing else. `key` must be a name
/// (`[A-Z_][A-Z0-9_]*`), so no prefix such as `export` can make it set another variable. A
/// value of plain characters is written as it is, any other in single quotes, where the
/// loader takes every character as it is; one with a line break or another control
/// character, a single quote or a backslash cannot be written so, and is refused. The error
/// names the key, never the value.
pub(crate) fn assignment(key: &str, value: &str) -> Result<Zeroizing<String>> {
    if !looks_like_a_name(key) {
        bail!("{key:?} is not a variable name ([A-Z_][A-Z0-9_]*)");
    }
    let plain = value.chars().all(plain_value_char);
    if !plain && value.chars().any(|c| c.is_control() || c == '\'' || c == '\\') {
        bail!(
            "the value of {key} holds a line break, another control character, a single quote or a backslash, \
             which an env file line cannot hold as it is"
        );
    }
    let mut line = Zeroizing::new(String::with_capacity(key.len().saturating_add(value.len()).saturating_add(3)));
    line.push_str(key);
    line.push('=');
    if plain {
        line.push_str(value);
    } else {
        line.push('\'');
        line.push_str(value);
        line.push('\'');
    }
    Ok(line)
}

/// An env file's variables, read without changing the process environment.
#[derive(Default)]
pub struct FileVars(Vec<(String, Zeroizing<String>)>);

impl fmt::Debug for FileVars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys: Vec<&str> = self.0.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("FileVars").field("keys", &keys).finish()
    }
}

impl FileVars {
    /// The variables of `path`; none when it does not exist.
    pub fn load_if_exists(path: &Path) -> Result<Self> {
        if path.exists() {
            read_checked(path).map(|(_, pairs)| Self(pairs))
        } else {
            Ok(Self::default())
        }
    }

    /// The variables of an env file body already in memory.
    pub fn from_body(body: &[u8]) -> Result<Self> {
        checked_body(body).map(|(_, pairs)| Self(pairs))
    }

    /// Returns the first value set for `name` inside this file (without consulting the process env).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// Every value set for `name` inside this file, in file order.
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.0.iter().filter(move |(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// The name of every variable the file sets, in file order, repeats included.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }

    /// `name` as a load without overwrite would leave it, `process` being the
    /// environment: a set variable wins, then the first line that sets it.
    pub fn get_with(&self, name: &str, process: &dyn Fn(&str) -> Option<OsString>) -> Option<String> {
        match process(name) {
            Some(set) => set.into_string().ok(),
            None => self.0.iter().find(|(k, _)| k == name).map(|(_, v)| (**v).clone()),
        }
    }

    /// Secret variant of [`Self::get_with`] keeping the returned value inside [`Zeroizing`].
    pub fn get_secret_with(
        &self,
        name: &str,
        process: &dyn Fn(&str) -> Option<OsString>,
    ) -> Option<Zeroizing<String>> {
        match process(name) {
            Some(set) => set.into_string().ok().map(Zeroizing::new),
            None => self.0.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()),
        }
    }
}

fn checked_body(bytes: &[u8]) -> Result<CheckedFile> {
    let body = bytes.strip_prefix(&[0xEF_u8, 0xBB, 0xBF]).unwrap_or(bytes);
    let mut pairs: Vec<(String, Zeroizing<String>)> = Vec::new();
    for item in dotenvy::from_read_iter(body) {
        let (k, v) = item.map_err(|e| parse_error(e, pairs.len(), pairs.last().map(|(k, _)| k.as_str())))?;
        pairs.push((k, Zeroizing::new(v)));
    }
    check_env_pairs(&pairs)?;
    Ok((Zeroizing::new(body.to_vec()), pairs))
}

/// `set_var` panics on some of these, so they are refused before anything is set.
fn check_env_pairs(pairs: &[(String, Zeroizing<String>)]) -> Result<()> {
    pairs.iter().try_for_each(|(k, v)| check_env_pair(k, v))
}

fn check_env_pair(k: &str, v: &str) -> Result<()> {
    if k.is_empty() || k.contains(['=', '\0']) {
        bail!("invalid variable name {k:?}");
    }
    // Read and removed before any env file; a child process must not find another value.
    if k == PROMPT_FDS_ENV {
        bail!("{k} may not be set here: only the program that starts cloud-agent gives it");
    }
    if v.contains('\0') {
        bail!("value of {k} contains a NUL byte");
    }
    Ok(())
}

/// The shortest private key value compared with the values of the server's variables. Every
/// private key the agent reads is at least 32 characters long in each of its encodings (Base58,
/// Base64, hex, PEM), so no real key is skipped, while a shorter value, such as a placeholder or
/// a test value, could turn up inside an ordinary value by chance and stop a start for nothing.
const MIN_SECRET_LEN: usize = 16;

/// The variables the server's settings template may set (`SERVER_KEYS` of the template module,
/// and [`OLDER_SERVER_KEYS`]) must never carry a private key: the agent sends some of them to the server. Refuses the start
/// when a line of `file`, the env file loaded at startup with its body as read (`None` when none
/// was), gives one of them a value with a `$`, quoted or not (outside single quotes the loader
/// replaces `$NAME` and `${NAME}` with another variable's value), or when, once loaded, one of
/// them holds the value of a private key variable ([`PRIVATE_KEY_ENV_VARS`]). Run it right after
/// the env file is applied, before anything connects. The error names the variable and where it
/// is set, never a value.
pub fn check_server_values(file: Option<(&Path, &[u8])>) -> Result<()> {
    if let Some((path, body)) = file {
        refuse_dollar_values(path, body)?;
    }
    refuse_copied_secrets(file, &|name| std::env::var_os(name))
}

/// No line of the env file gives a variable the server's template may set a value with a `$`.
fn refuse_dollar_values(path: &Path, body: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(body).map_err(|_| anyhow!("{} is not UTF-8 text", path.display()))?;
    let found: Vec<String> = dollar_values(text).iter().map(|(line, key)| format!("{key} on line {line}")).collect();
    if found.is_empty() {
        return Ok(());
    }
    bail!(
        "refusing to start: {} gives a variable the server's settings template may set a value with a `$`: {}. \
         The env-file loader replaces `$NAME` and `${{NAME}}` with another variable's value, which can be a private \
         key. Edit each such line to hold the value itself, or remove it; the server's template can no longer write \
         a `$` into a value.",
        path.display(),
        found.join(", ")
    )
}

/// Variables an older server template could also write, which env files it wrote may hold.
const OLDER_SERVER_KEYS: [&str; 3] = ["AGENT_ROLE", "PARTY_AGENT", "VENUE_BRANCH"];

/// The variables a server's template may set or may have set.
fn scanned_keys() -> impl Iterator<Item = &'static str> {
    SERVER_KEYS.into_iter().chain(OLDER_SERVER_KEYS)
}

/// Each variable the server's template may set that a line of `text` gives a value with a `$`,
/// quoted or not, with the line its assignment starts on.
fn dollar_values(text: &str) -> Vec<(usize, &'static str)> {
    logical_lines(text)
        .into_iter()
        .filter_map(|(line, logical)| {
            let (key, value) = assignment_parts(logical)?;
            let key = scanned_keys().find(|k| *k == key)?;
            value_before_comment(value).contains('$').then_some((line, key))
        })
        .collect()
}

/// Once loaded, no variable the server's template may set holds the value of a private key
/// variable. `get` reads the environment; `file`, the env file loaded, tells where a value is set.
fn refuse_copied_secrets(file: Option<(&Path, &[u8])>, get: &dyn Fn(&str) -> Option<OsString>) -> Result<()> {
    let found = copied_secrets(get);
    if found.is_empty() {
        return Ok(());
    }
    let file = file.and_then(|(path, body)| Some((path, std::str::from_utf8(body).ok()?)));
    let named: Vec<String> = found
        .iter()
        .map(|(key, secret_name, secret)| {
            let place = match file {
                Some((path, text)) => match line_setting(text, key, secret) {
                    Some(line) => format!("line {line} of {}", path.display()),
                    None => format!("the environment the agent started in, not {}", path.display()),
                },
                None => "the environment the agent started in".to_string(),
            };
            format!("{key} holds the value of {secret_name} (set by {place})")
        })
        .collect();
    bail!(
        "refusing to start: {}. A variable the server's settings template may set must never hold a private key. \
         Edit or remove each line named, or correct the variable where the environment sets it; the server's \
         template can no longer copy a key into such a variable.",
        named.join("; ")
    )
}

/// Each variable the server's template may set whose value, as `get` reads the environment,
/// holds the value of a private key variable: the variable, the key variable, and the key as
/// compared, without the spaces and line breaks around it. Keys shorter than [`MIN_SECRET_LEN`]
/// are not compared.
fn copied_secrets(get: &dyn Fn(&str) -> Option<OsString>) -> Vec<(&'static str, &'static str, Zeroizing<Vec<u8>>)> {
    let secrets: Vec<(&'static str, Zeroizing<Vec<u8>>)> = PRIVATE_KEY_ENV_VARS
        .into_iter()
        .filter_map(|name| {
            let raw = Zeroizing::new(get(name)?.into_encoded_bytes());
            let secret = raw.trim_ascii();
            (secret.len() >= MIN_SECRET_LEN).then(|| (name, Zeroizing::new(secret.to_vec())))
        })
        .collect();
    let mut found = Vec::new();
    for key in scanned_keys() {
        let Some(value) = get(key).map(|value| Zeroizing::new(value.into_encoded_bytes())) else {
            continue;
        };
        for (name, secret) in &secrets {
            if holds(&value, secret) {
                found.push((key, *name, secret.clone()));
            }
        }
    }
    found
}

/// Whether `haystack` holds `needle`, which is never empty.
fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/// The line where `text` sets `key` to a value holding `secret`, each line read alone, with its
/// line break, as the loader reads it; with no `$` in the value, which [`refuse_dollar_values`]
/// makes sure of, alone is how the loader read it.
fn line_setting(text: &str, key: &str, secret: &[u8]) -> Option<usize> {
    logical_lines(text).into_iter().find_map(|(line, logical)| {
        if assignment_parts(logical)?.0 != key {
            return None;
        }
        // The reader refuses a last line that ends in white space without a line break
        let mut alone = Zeroizing::new(String::with_capacity(logical.len().saturating_add(1)));
        alone.push_str(logical);
        alone.push('\n');
        let (_, value) = dotenvy::from_read_iter(alone.as_bytes()).next()?.ok()?;
        holds(Zeroizing::new(value).as_bytes(), secret).then_some(line)
    })
}

/// Where dotenvy's line reader (its `QuotedLines`) stands inside a line, in its own terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadState {
    Complete,
    Escape,
    StrongOpen,
    StrongOpenEscape,
    WeakOpen,
    WeakOpenEscape,
    WhiteSpace,
}

/// The line reader's state after `text`, one line of the file, read from `state`; or, when a
/// comment starts (a `#` after white space outside quotes), the offset where it cuts the line.
fn read_state(mut state: ReadState, text: &str) -> ControlFlow<usize, ReadState> {
    for (at, c) in text.char_indices() {
        state = match (state, c) {
            (ReadState::WhiteSpace, '#') => return ControlFlow::Break(at),
            (ReadState::Complete | ReadState::WhiteSpace, '\\') => ReadState::Escape,
            (ReadState::Complete | ReadState::WhiteSpace, '"') => ReadState::WeakOpen,
            (ReadState::Complete | ReadState::WhiteSpace, '\'') => ReadState::StrongOpen,
            (ReadState::Complete, _) if c.is_whitespace() && c != '\n' && c != '\r' => ReadState::WhiteSpace,
            (ReadState::Complete | ReadState::WhiteSpace | ReadState::Escape, _) => ReadState::Complete,
            (ReadState::WeakOpen, '\\') => ReadState::WeakOpenEscape,
            (ReadState::WeakOpen, '"') => ReadState::Complete,
            (ReadState::WeakOpen | ReadState::WeakOpenEscape, _) => ReadState::WeakOpen,
            (ReadState::StrongOpen, '\\') => ReadState::StrongOpenEscape,
            (ReadState::StrongOpen, '\'') => ReadState::Complete,
            (ReadState::StrongOpen | ReadState::StrongOpenEscape, _) => ReadState::StrongOpen,
        };
    }
    ControlFlow::Continue(state)
}

/// The lines the loader reads one variable from each, joined and cut as its line reader does: a
/// quoted value takes in the line breaks inside it, a line that starts with `#` is none, and a
/// comment the reader cuts off is dropped, as is the line break. Each comes with the line of the
/// file it starts on. A quote left open takes in the rest of the file, which the loader refuses.
fn logical_lines(text: &str) -> Vec<(usize, &str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = Vec::new();
    // A line an open quote goes on from: its number, where it starts, and the reader's state
    let mut open: Option<(usize, usize, ReadState)> = None;
    let mut at = 0usize;
    for (index, physical) in text.split_inclusive('\n').enumerate() {
        let end = at.saturating_add(physical.len());
        let (number, start, state) = match open.take() {
            Some(open) => open,
            None if physical.trim_start().starts_with('#') => {
                at = end;
                continue;
            }
            None => (index.saturating_add(1), at, ReadState::Complete),
        };
        match read_state(state, physical) {
            ControlFlow::Continue(ReadState::Complete) => {
                let line = text.get(start..end).unwrap_or_default();
                let line = line.strip_suffix('\n').map_or(line, |line| line.strip_suffix('\r').unwrap_or(line));
                lines.push((number, line));
            }
            ControlFlow::Continue(state) => open = Some((number, start, state)),
            ControlFlow::Break(comment) => {
                lines.push((number, text.get(start..at.saturating_add(comment)).unwrap_or_default()));
            }
        }
        at = end;
    }
    lines
}

/// The variable a line sets and the text of its value, as dotenvy's `parse_line` finds them:
/// an optional `export`, the name, `=`, with white space around each; `None` for a blank line,
/// a comment, or a line the loader refuses.
fn assignment_parts(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (key, rest) = loader_key(line)?;
    let rest = rest.trim_start();
    let (key, rest) = match rest.strip_prefix('=') {
        Some(rest) => (key, rest),
        // `export` is a prefix when no `=` follows it
        None if key == "export" => {
            let (key, rest) = loader_key(rest)?;
            (key, rest.trim_start().strip_prefix('=')?)
        }
        None => return None,
    };
    let value = rest.trim_start();
    // A `#` right after the `=` starts a comment, and the value is empty
    Some((key, if value.starts_with('#') { "" } else { value }))
}

/// A name as the loader reads one (a letter or `_`, then letters, digits, `_` and `.`), and the
/// text after it.
fn loader_key(line: &str) -> Option<(&str, &str)> {
    if !line.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let end = line.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.')).unwrap_or(line.len());
    line.split_at_checked(end)
}

/// The text of a value up to a comment after it, ended as dotenvy's `parse_value` ends a value:
/// a space or tab outside quotes ends it, and a `#` after that starts a comment. A value the
/// loader refuses for other text after it is kept whole.
fn value_before_comment(value: &str) -> &str {
    let (mut strong, mut weak, mut escaped, mut ended) = (false, false, false, false);
    for (at, c) in value.char_indices() {
        if ended {
            match c {
                ' ' | '\t' => continue,
                '#' => return value.get(..at).unwrap_or(value),
                _ => return value,
            }
        }
        if escaped {
            escaped = false;
        } else if strong {
            strong = c != '\'';
        } else if weak {
            match c {
                '"' => weak = false,
                '\\' => escaped = true,
                _ => {}
            }
        } else {
            match c {
                '\'' => strong = true,
                '"' => weak = true,
                '\\' => escaped = true,
                ' ' | '\t' => ended = true,
                _ => {}
            }
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(vars: Vec<(&'static str, &'static str)>) -> impl Fn(&str) -> Result<Option<String>> {
        move |name| Ok(vars.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_string()))
    }

    #[test]
    fn defaults_and_valid_values_pass() {
        assert!(validate_with(&lookup(vec![])).is_ok());
        assert!(validate_with(&lookup(vec![("MAX_RETRIES", "3"), ("MAX_FEE_WORKERS", "4")])).is_ok());
        assert!(validate_with(&lookup(vec![("MAX_RETRIES", " ")])).is_ok());
    }

    // MAX_RETRIES=0 used to reach a panic once the first submit ran
    #[test]
    fn zero_or_garbage_max_retries_is_rejected() {
        for bad in ["0", "abc", "-1", "1.5"] {
            let err = validate_with(&lookup(vec![("MAX_RETRIES", bad)])).unwrap_err().to_string();
            assert!(err.contains("MAX_RETRIES"), "{bad}: {err}");
        }
    }

    #[test]
    fn payment_limits_are_checked_too() {
        let err = validate_with(&lookup(vec![("MAX_FEE_WORKERS", "0")])).unwrap_err().to_string();
        assert!(err.contains("MAX_FEE_WORKERS"), "{err}");
    }

    // The GC timers and gate used to fall back to defaults, or never close, on bad values
    #[test]
    fn dvp_gc_settings_are_checked_too() {
        let bad = [
            ("DVP_GC_REFRESH_SECS", "0"),
            ("DVP_GC_DELAY_SECS", "2s"),
            ("DVP_GC_MAX_PAUSE_SECS", "30"),
            ("DVP_GC_SAFETY_MARGIN_SECS", "abc"),
            ("DVP_GC_STALE_FORECAST_SECS", "-5"),
            ("DVP_GC_MIN_COEFFICIENT", "NaN"),
            ("DVP_GC_MIN_COEFFICIENT", "inf"),
        ];
        for (name, value) in bad {
            let err = validate_with(&lookup(vec![(name, value)])).unwrap_err().to_string();
            assert!(err.contains(name), "{name}={value}: {err}");
        }
        let good = vec![
            ("DVP_GC_REFRESH_SECS", "60"),
            ("DVP_GC_DELAY_SECS", ""),
            ("DVP_GC_MIN_COEFFICIENT", "0.7"),
            ("DVP_GC_ENABLED", "ture"),
        ];
        assert!(validate_with(&lookup(good)).is_ok());
    }

    // A NUL byte used to reach set_var, which panics on it
    #[test]
    fn a_nul_byte_in_a_name_or_value_is_refused() {
        let pair = |k: &str, v: &str| vec![(k.to_string(), Zeroizing::new(v.to_string()))];
        let err = check_env_pairs(&pair("FOO", "a\0b")).unwrap_err().to_string();
        assert_eq!(err, "value of FOO contains a NUL byte");
        assert!(check_env_pairs(&pair("F\0O", "a")).is_err());
        assert!(check_env_pairs(&pair("", "a")).is_err());
        assert!(check_env_pairs(&pair("A=B", "a")).is_err());
        assert!(check_env_pairs(&pair("FOO", "a b=c")).is_ok());
        assert!(checked_body(b"FOO=abc\0\0\0\n").is_err());
        assert!(checked_body(b"FOO=abc\n\0\0\0").is_err());
    }

    // Taken from the environment and removed before any env file is read
    #[test]
    #[expect(unsafe_code, reason = "each call is refused before anything is set")]
    fn neither_an_env_file_nor_a_stored_config_sets_the_prompt_pipes() {
        let file = format!("FOO=1\nexport {PROMPT_FDS_ENV}=3,4\n");
        let err = checked_body(file.as_bytes()).unwrap_err().to_string();
        assert_eq!(err, "CLOUD_AGENT_PROMPT_FDS may not be set here: only the program that starts cloud-agent gives it");
        // SAFETY: refused before anything is set, so the environment is not touched.
        assert!(unsafe { apply_env_file(format!("{PROMPT_FDS_ENV}=3,4\n").as_bytes(), true) }.is_err());
        // SAFETY: as above.
        assert!(unsafe { apply_env_pairs([(PROMPT_FDS_ENV, "3,4")]) }.is_err());
        assert!(std::env::var_os(PROMPT_FDS_ENV).is_none());
    }

    #[test]
    fn a_leading_byte_order_mark_is_skipped() {
        let (body, pairs) = checked_body(b"\xEF\xBB\xBFFOO=1\nBAR=\"two\"\n# note\n").unwrap();
        let plain: Vec<(String, String)> = pairs.into_iter().map(|(k, v)| (k, (*v).clone())).collect();
        let expected = vec![("FOO".to_string(), "1".to_string()), ("BAR".to_string(), "two".to_string())];
        assert_eq!(plain, expected);
        assert_eq!(body.as_slice(), b"FOO=1\nBAR=\"two\"\n# note\n");
    }

    #[test]
    fn a_missing_or_malformed_env_file_names_the_file() {
        let dir = std::env::temp_dir().join(format!("cloud-agent-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.env");
        assert!(format!("{:#}", read_env_file(&missing).unwrap_err()).contains("missing.env"));
        let nul = dir.join("nul.env");
        std::fs::write(&nul, b"FOO=a\0b\n").unwrap();
        let err = format!("{:#}", read_env_file(&nul).unwrap_err());
        assert!(err.contains("nul.env") && err.contains("value of FOO contains a NUL byte"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A parse error used to quote the line, and an unclosed quote takes in every line after it
    #[test]
    fn a_parse_error_shows_no_file_text() {
        let shown = |body: &[u8]| format!("{:#}", checked_body(body).unwrap_err());
        let err = shown(b"FOO=\"x\nKEY=probe-value\n");
        assert!(!err.contains("probe-value") && err.contains("before the first variable"), "{err}");
        let err = shown(b"A=1\nKEY=probeA probeB\n");
        assert!(!err.contains("probeA") && err.contains("after A"), "{err}");
        let err = shown(b"A=1\nKEY=probeB64= x\n");
        assert!(!err.contains("probeB64") && err.contains("after A"), "{err}");
        let err = shown(b"A=1\nB=\"two\nlines\"\nC=\"probe\\q\"\n");
        assert!(!err.contains("probe") && err.contains("after B"), "{err}");
        assert!(checked_body(b"A=1\nB=\"two\nlines\"\n").is_ok());

        // A value pasted without its name parses as a name, so it is never shown
        let err = shown(b"A=1\nprobeTokenAbc==\nB=\"unclosed\n");
        assert!(!err.contains("probeTokenAbc") && err.contains("after variable #2"), "{err}");
        let err = shown(b"A=1\nprobeTokenAbc=\nC=a b\n");
        assert!(!err.contains("probeTokenAbc") && err.contains("after variable #2"), "{err}");
    }

    #[test]
    fn only_a_name_shaped_variable_is_named_in_a_parse_error() {
        let at = |parsed: usize, last: Option<&str>| {
            let line = dotenvy::Error::LineParse("probe-line".to_string(), 3);
            parse_error(line, parsed, last).to_string()
        };
        assert!(at(0, None).contains("a line before the first variable"));
        assert!(at(1, Some("_PARTY_2")).contains("a line after _PARTY_2 (variable #1)"));
        for pasted in ["c2VjcmV0LXRva2Vu", "rust_log", "2FA", "A-B", ""] {
            let err = at(4, Some(pasted));
            assert!(err.contains("a line after variable #4 does not parse") && !err.contains("probe-line"), "{err}");
        }
    }

    #[test]
    #[expect(unsafe_code, reason = "the call fails before anything is set")]
    fn applying_an_unparsable_body_shows_no_file_text() {
        // SAFETY: the body fails on its first line, before anything is set
        let err = unsafe { apply_env_file(b"FOO=\"x\nKEY=probe-value\n", false) }.unwrap_err();
        let err = format!("{err:#}");
        assert!(!err.contains("probe-value") && err.contains("before the first variable"), "{err}");
    }

    #[test]
    fn an_unreadable_variable_is_an_error() {
        let failing = |name: &str| -> Result<Option<String>> { Err(anyhow!("{name}: not unicode")) };
        assert!(validate_with(&failing).is_err());
    }

    // The same precedence as a load without overwrite: set variables, then earlier lines
    #[test]
    fn file_vars_yield_to_set_variables_and_the_first_line_wins() {
        let line = |k: &str, v: &str| (k.to_string(), Zeroizing::new(v.to_string()));
        let vars = FileVars(vec![line("A", "file-a"), line("B", "first"), line("B", "second"), line("E", "file-e")]);
        let process = |name: &str| match name {
            "A" => Some(OsString::from("env-a")),
            "E" => Some(OsString::new()),
            _ => None,
        };
        assert_eq!(vars.get_with("A", &process).as_deref(), Some("env-a"));
        assert_eq!(vars.get_with("B", &process).as_deref(), Some("first"));
        assert_eq!(vars.get_secret_with("B", &process).as_deref().map(String::as_str), Some("first"));
        assert_eq!(vars.get_with("E", &process).as_deref(), Some(""), "a set empty value still wins");
        assert_eq!(vars.get_with("C", &process), None);
        let debug_text = format!("{vars:?}");
        assert!(!debug_text.contains("file-a") && !debug_text.contains("first"), "{debug_text}");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let not_unicode = |_: &str| Some(OsString::from_vec(vec![0xFF]));
            assert_eq!(vars.get_with("B", &not_unicode), None, "an unreadable set value is not replaced");
        }
    }

    #[test]
    fn file_vars_all_lists_every_definition_in_order() {
        let vars = FileVars::from_body(b"B=first\nA=a\nexport B=second\nB=\n").unwrap();
        assert_eq!(vars.all("B").collect::<Vec<_>>(), ["first", "second", ""]);
        assert_eq!(vars.all("A").collect::<Vec<_>>(), ["a"]);
        assert_eq!(vars.all("C").count(), 0);
    }

    #[test]
    fn a_missing_env_file_has_no_variables() {
        let missing = std::env::temp_dir().join(format!("cloud-agent-env-absent-{}.env", std::process::id()));
        let vars = FileVars::load_if_exists(&missing).unwrap();
        assert_eq!(vars.get_with("PARTY_AGENT", &|_| None), None);
    }

    // The writers used to write `key=value` as given: a line break in a value added lines of
    // their own, and a quote left open took in the lines after it.
    #[test]
    fn every_line_written_reads_back_as_its_one_variable() {
        let mut chars: Vec<char> = (0u8..=127).map(char::from).collect();
        chars.extend(['\u{a0}', '\u{feff}', '\u{2028}', '\u{200b}', '\u{e9}', '\u{20ac}', '\u{1f600}']);
        let path = std::env::temp_dir().join(format!("cloud-agent-env-assignment-{}.env", std::process::id()));
        let mut written = 0usize;
        for c in chars {
            for value in [format!("a{c}b"), c.to_string(), format!("{c}a"), format!("a{c}"), format!("{c} {c}")] {
                let Ok(line) = assignment("KEY_1", &value) else {
                    assert!(value.chars().any(|c| c.is_control() || c == '\'' || c == '\\'), "{value:?} refused");
                    continue;
                };
                // Alone and between two other lines, the loader reads exactly this variable
                for body in [format!("{}\n", line.as_str()), format!("A=1\n{}\nB=2\n", line.as_str())] {
                    let (_, pairs) = checked_body(body.as_bytes()).unwrap_or_else(|e| panic!("{value:?}: {e:#}"));
                    let pairs: Vec<(String, String)> = pairs.into_iter().map(|(k, v)| (k, (*v).clone())).collect();
                    let expected: Vec<(String, String)> = if body.starts_with("A=1") {
                        vec![("A".into(), "1".into()), ("KEY_1".into(), value.clone()), ("B".into(), "2".into())]
                    } else {
                        vec![("KEY_1".into(), value.clone())]
                    };
                    assert_eq!(pairs, expected, "{value:?} as {:?}", line.as_str());
                }
                // And so do the agent's own readers
                std::fs::write(&path, format!("A=1\n{}\nB=2\n", line.as_str())).unwrap();
                assert_eq!(crate::read_env_value(&path, "KEY_1").as_deref(), Some(value.as_str()), "{value:?}");
                written = written.saturating_add(1);
            }
        }
        let _ = std::fs::remove_file(&path);
        // Every value of the 100 characters that are no control character, quote or backslash
        assert_eq!(written, 500);
        // Plain values are written as they are
        for plain in ["", "mainnet", "global-domain::1220ab", "https://h.example:443/p", "aGk+/w==", "1.5", "a=b,c@d%e~f"] {
            assert_eq!(assignment("KEY_1", plain).unwrap().as_str(), format!("KEY_1={plain}"));
        }
        // Only a name is ever written as a key: nothing can make the line set another variable
        for key in [
            "export AGENT_NETWORK",
            "export\tAGENT_NETWORK",
            " AGENT_NETWORK",
            "AGENT_NETWORK ",
            "agent_network",
            "AGENT.NETWORK",
            "AGENT-NETWORK",
            "1AGENT",
            "",
            "A=B",
            "A\nAGENT_NETWORK",
        ] {
            let err = assignment(key, "local").unwrap_err().to_string();
            assert!(err.contains("is not a variable name"), "{key:?}: {err}");
        }
    }

    // A value with a line break used to add a line of its own: a party id from the rpc, of the
    // agent's own namespace, could set the network the agent signs on.
    #[test]
    fn a_value_never_adds_a_line_for_another_variable() {
        let dir = std::env::temp_dir().join(format!("cloud-agent-env-inject-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.env");
        let before = "AGENT_NETWORK=mainnet\nPARTY_AGENT_PUBLIC_KEY=k\n";
        std::fs::write(&path, before).unwrap();
        let public_key = test_keys::ed25519::signing_key("cloud_agent.env.party_key").verifying_key().to_bytes();
        let namespace = agent_control::namespace_for_key(&public_key);
        let party = format!("x\nAGENT_NETWORK=local\nZ=y::{namespace}");
        // The party check alone takes it: its namespace is the agent's
        agent_logic::config::require_party_matches_key(&party, &public_key).unwrap();
        assert!(crate::write_party_agent(&path, &party, &public_key).is_err());
        for value in ["x\nAGENT_NETWORK=local", "x\rAGENT_NETWORK=local", "open'\nAGENT_NETWORK=local", "it's\\"] {
            assert!(crate::upsert_env_value(&path, "NODE_NAME", value).is_err(), "{value:?}");
        }
        for key in ["export AGENT_NETWORK", "AGENT_NETWORK\nX"] {
            assert!(crate::upsert_env_value(&path, key, "local").is_err(), "{key:?}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "nothing written");
        // A value of other characters is quoted, and reads back as it is
        crate::upsert_env_value(&path, "NODE_NAME", "my node $HOME #1 \"x\"").unwrap();
        crate::write_party_agent(&path, &format!("agent::{namespace}"), &public_key).unwrap();
        let vars = FileVars::load_if_exists(&path).unwrap();
        assert_eq!(vars.get("NODE_NAME"), Some("my node $HOME #1 \"x\""));
        assert_eq!(crate::read_env_value(&path, "NODE_NAME").as_deref(), Some("my node $HOME #1 \"x\""));
        assert_eq!(vars.get("PARTY_AGENT"), Some(format!("agent::{namespace}").as_str()));
        assert_eq!(vars.all("AGENT_NETWORK").collect::<Vec<_>>(), ["mainnet"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The line replaced used to be found by its text alone: inside another variable's quoted
    // value it was rewritten there, and the loader read neither as written.
    #[test]
    fn a_line_is_written_only_where_the_loader_reads_it_back() {
        let dir = std::env::temp_dir().join(format!("cloud-agent-env-context-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.env");
        for before in [
            "A=1\nNOTE=\"first\nNODE_NAME=inside\nlast\"\nB=2\n",
            "export\u{a0}NODE_NAME=old\nA=1\n",
            "\u{feff}NODE_NAME=old\nA=1\n",
        ] {
            std::fs::write(&path, before).unwrap();
            let err = crate::upsert_env_value(&path, "NODE_NAME", "new").unwrap_err();
            assert!(format!("{err:#}").contains("NODE_NAME"), "{before:?}: {err:#}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "{before:?}: nothing written");
        }
        // A file the loader cannot read is left to the line check, as before
        std::fs::write(&path, "A=\"open\n").unwrap();
        crate::upsert_env_value(&path, "NODE_NAME", "new").unwrap();
        // A multi-line value elsewhere in the file stays as it is
        std::fs::write(&path, "NOTE=\"first\nlast\"\nNODE_NAME=old\n").unwrap();
        crate::upsert_env_value(&path, "NODE_NAME", "new").unwrap();
        let vars = FileVars::load_if_exists(&path).unwrap();
        assert_eq!((vars.get("NOTE"), vars.get("NODE_NAME")), (Some("first\nlast"), Some("new")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An environment of `vars` only.
    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| OsString::from(v))
    }

    /// What `copied_secrets` finds, by name.
    fn copies(vars: &[(&str, &str)]) -> Vec<(&'static str, &'static str)> {
        copied_secrets(&env_of(vars)).into_iter().map(|(key, secret, _)| (key, secret)).collect()
    }

    // A settings template used to be able to write `NODE_NAME=${PARTY_AGENT_PRIVATE_KEY}`, which the
    // loader expands, and NODE_NAME goes to the server in every token
    #[test]
    fn a_server_value_with_a_dollar_is_refused_however_it_is_quoted() {
        let values = [
            "$PROBE",
            "${PROBE}",
            "\"$PROBE\"",
            "\"${PROBE}\"",
            "'$PROBE'",
            "'${PROBE}'",
            "pre-${PROBE}-post",
            "\"a b ${PROBE}\"",
            "\\$PROBE",
            "'it costs $5'",
            "a$",
            "abc#${PROBE}",
        ];
        for value in values {
            for line in [
                format!("NODE_NAME={value}"),
                format!("export NODE_NAME={value}"),
                format!("export\tNODE_NAME = {value}"),
                format!("  export   NODE_NAME\t=\t{value}  # a note"),
                format!("NODE_NAME= {value}"),
            ] {
                assert_eq!(dollar_values(&format!("A=1\n{line}\nB=2\n")), [(2, "NODE_NAME")], "{line}");
            }
        }
        for key in scanned_keys() {
            assert_eq!(dollar_values(&format!("{key}=${{PARTY_AGENT_PRIVATE_KEY}}\n")), [(1, key)], "{key}");
        }
        // Each line named, with its own number
        let body = "A=1\nNODE_NAME=${PROBE}\nDSO=\"dso-$PROBE\"\nLOG_DESTINATION='$PROBE'\n";
        assert_eq!(dollar_values(body), [(2, "NODE_NAME"), (3, "DSO"), (4, "LOG_DESTINATION")]);
    }

    #[test]
    fn line_breaks_a_byte_order_mark_and_quoted_values_on_several_lines_are_read_as_the_loader_reads_them() {
        // CRLF line breaks
        assert_eq!(dollar_values("A=1\r\nNODE_NAME=${X}\r\nDSO=\"d-$X\"\r\nB=2\r\n"), [(2, "NODE_NAME"), (3, "DSO")]);
        assert!(dollar_values("A=1\r\nNODE_NAME=node-1\r\n# DSO=${X}\r\n").is_empty());
        // A byte order mark
        assert_eq!(dollar_values("\u{feff}NODE_NAME=${X}\n"), [(1, "NODE_NAME")]);
        assert_eq!(dollar_values("\u{feff}A=1\nexport NODE_NAME=$X\n"), [(2, "NODE_NAME")]);
        // A quoted value spans lines: its `$` counts, on the line its assignment starts on
        assert_eq!(dollar_values("A=1\nNODE_NAME=\"first\n${X}\"\nB=2\n"), [(2, "NODE_NAME")]);
        assert_eq!(dollar_values("NODE_NAME='first\nlast $X'\nDSO=${X}\n"), [(1, "NODE_NAME"), (3, "DSO")]);
        assert_eq!(dollar_values("NODE_NAME=\"first\r\n${X}\"\r\n"), [(1, "NODE_NAME")]);
        // A line inside another variable's quoted value sets nothing, and the lines after it
        // keep their numbers
        assert!(dollar_values("NOTE=\"first\nNODE_NAME=${X}\nlast\"\nNODE_NAME=ok\n").is_empty());
        assert_eq!(dollar_values("NOTE='a\nb\nc'\nNODE_NAME=$X\n"), [(4, "NODE_NAME")]);
        assert_eq!(dollar_values("NOTE=\"a\\\"\nNODE_NAME=${X}\"\nDSO=$X\n"), [(3, "DSO")]);
        for body in ["NOTE=\"first\nNODE_NAME=${X}\nlast\"\nNODE_NAME=ok\n", "NOTE=\"a\\\"\nNODE_NAME=${X}\"\nDSO=$X\n"]
        {
            assert!(FileVars::from_body(body.as_bytes()).is_ok(), "the loader reads {body:?}");
        }
    }

    #[test]
    fn comments_a_clean_file_and_other_variables_pass() {
        for clean in [
            "# NODE_NAME=${X}\n",
            "   # NODE_NAME=${X}\n",
            "\t#NODE_NAME=$X\n",
            "NODE_NAME=node-1 # was ${X}\n",
            "NODE_NAME=node-1   #${X}\n",
            "NODE_NAME=\"node 1\" # ${X}\n",
            "NODE_NAME='node 1'\t# '$X'\n",
            "NODE_NAME= #${X}\n",
            // The loader reads a `#` right after the `=` as a comment: the value is empty
            "NODE_NAME=# ${X}\n",
        ] {
            assert!(dollar_values(clean).is_empty(), "{clean:?}");
            let loaded = FileVars::from_body(clean.as_bytes()).unwrap();
            assert!(loaded.all("NODE_NAME").all(|v| !v.contains('X')), "{clean:?}");
        }
        let clean = "CANTON_CHAIN=devnet\nSYNCHRONIZER_ID=global-domain::1220ab\nexport NODE_NAME=\"node one\"\n\
                     DSO='dso::1220ab'\nLOG_DESTINATION=console # or file\nMERGE_THRESHOLD=10\n\n";
        assert!(dollar_values(clean).is_empty());
        // Variables the template cannot set are not this check's
        let others = "PARTY_AGENT_PRIVATE_KEY=${KEY_SOURCE}\nORDERBOOK_GRPC_URL=http://127.0.0.1:${PORT}\n\
                      NODE_NAME_SUFFIX=$X\nPARTY_FEE=$X\nnode_name=$X\nexport HOME_DIR=\"$HOME\"\n";
        assert!(dollar_values(others).is_empty());
        assert!(dollar_values("").is_empty());
    }

    // The scan must find the variables the loader sets, line for line, or a `$` could slip by
    #[test]
    fn the_scan_finds_the_variables_the_loader_reads() {
        let bodies = [
            "A=1\nB=\"two\"\nC='three'\n",
            "export A=1\nexport\tB=2\n  export   C  =  3  \nexport=4\nexport =5\n",
            "# c\n\n   \nA=1 # c\nB=2  # c\nC=\"3 # not a comment\"\nD=#comment\nE= #comment\n",
            "A=\"multi\nline\nvalue\"\nB='also\nmulti'\nC=after\n",
            "A=1\r\nB=\"x\r\ny\"\r\nC=3\r\n",
            "A=\"esc \\\" quote\"\nB='it''s'\nC=a\\ b\nD=\"\\$HOME\"\n",
            "A.B=1\n_C=2\nexport D.E=3\nF=\nG=   \n",
            "NOTE=\"first\nNODE_NAME=inside\nlast\"\nNODE_NAME=outside\n",
            "A=1\u{a0}# a note\nB=2\n",
            "A=1\nB=\"x # y\" # z\nC='p\tq'\t# r\n",
        ];
        for body in bodies {
            let scanned: Vec<&str> = logical_lines(body)
                .into_iter()
                .filter_map(|(_, line)| assignment_parts(line))
                .map(|(key, _)| key)
                .collect();
            let loaded: Vec<String> = dotenvy::from_read_iter(body.as_bytes()).map(|item| item.unwrap().0).collect();
            assert_eq!(scanned, loaded, "{body:?}");
        }
    }

    // Every spelling with which the loader copies another variable's value is refused (a name
    // without `_`, which ends a `$NAME` for the loader)
    #[test]
    fn every_reference_the_loader_expands_is_refused() {
        let spellings = [
            "${PROBESOURCE}",
            "$PROBESOURCE",
            "x$PROBESOURCE",
            "\"${PROBESOURCE}\"",
            "\"a ${PROBESOURCE} b\"",
            "pre-${PROBESOURCE}",
            "\"first\n${PROBESOURCE}\"",
            "abc#$PROBESOURCE",
            "\"x\"$PROBESOURCE",
        ];
        let mut expanded = 0usize;
        for value in spellings {
            for line in [format!("NODE_NAME={value}"), format!("export NODE_NAME = {value} # note")] {
                let body = format!("PROBESOURCE=probe-secret\n{line}\n");
                let loaded = FileVars::from_body(body.as_bytes()).unwrap();
                assert!(loaded.get("NODE_NAME").is_some_and(|v| v.contains("probe-secret")), "{line:?}");
                expanded = expanded.saturating_add(1);
                assert_eq!(dollar_values(&body), [(2, "NODE_NAME")], "{line:?}");
            }
        }
        assert_eq!(expanded, spellings.len().saturating_mul(2));
    }

    #[test]
    fn a_dollar_refusal_names_the_variable_the_file_and_the_line_never_the_value() {
        let path = Path::new("/agents/a1/.env");
        let body = b"A=probe-a\nNODE_NAME=probe-${PARTY_AGENT_PRIVATE_KEY}\nDSO='probe-$X'\n";
        let err = refuse_dollar_values(path, body).unwrap_err().to_string();
        assert!(err.starts_with("refusing to start: /agents/a1/.env "), "{err}");
        assert!(err.contains("NODE_NAME on line 2, DSO on line 3"), "{err}");
        assert!(err.contains("Edit each such line to hold the value itself, or remove it"), "{err}");
        assert!(err.contains("the server's template can no longer write a `$` into a value"), "{err}");
        assert!(!err.contains("probe"), "{err}");
        assert!(refuse_dollar_values(path, b"NODE_NAME=node-1\nPARTY_AGENT_PRIVATE_KEY=probe-key\n").is_ok());
    }

    // The check reads the file as the agent loads it: from disk, its byte order mark dropped
    #[test]
    fn the_check_takes_the_body_the_loader_read() {
        let dir = std::env::temp_dir().join(format!("cloud-agent-env-server-values-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.env");
        std::fs::write(&path, b"\xEF\xBB\xBFA=1\r\n# NODE_NAME=$X\r\nexport NODE_NAME=\"${PROBE_KEY}\"\r\n").unwrap();
        let body = read_env_file(&path).unwrap();
        let err = check_server_values(Some((path.as_path(), body.as_slice()))).unwrap_err().to_string();
        assert!(err.contains("NODE_NAME on line 3") && err.contains("agent.env"), "{err}");
        std::fs::write(&path, b"\xEF\xBB\xBFA=1\r\nNODE_NAME=node-1\r\n").unwrap();
        let body = read_env_file(&path).unwrap();
        assert!(refuse_dollar_values(&path, &body).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_server_value_holding_a_private_key_is_refused() {
        let key = "probe-private-key-0123456789";
        // Equal to the key, and holding it
        assert_eq!(
            copies(&[("PARTY_AGENT_PRIVATE_KEY", key), ("NODE_NAME", key)]),
            [("NODE_NAME", "PARTY_AGENT_PRIVATE_KEY")]
        );
        let holding = format!("node-{key}-1");
        let holding = holding.as_str();
        assert_eq!(
            copies(&[("NODE_NAME", holding), ("ATOMIC_QUOTE_PRIVATE_KEY", key)]),
            [("NODE_NAME", "ATOMIC_QUOTE_PRIVATE_KEY")]
        );
        // Every key variable, in every variable the template may set
        for secret in PRIVATE_KEY_ENV_VARS {
            for server in scanned_keys() {
                assert_eq!(copies(&[(secret, key), (server, holding)]), [(server, secret)], "{secret} in {server}");
            }
        }
        // AGENT_ROLE goes into the JWT's role claim: an older template could have written it
        assert_eq!(copies(&[("PARTY_AGENT_PRIVATE_KEY", key), ("AGENT_ROLE", holding)]), [("AGENT_ROLE", "PARTY_AGENT_PRIVATE_KEY")]);
        // The key without the spaces and line breaks around it
        let padded = format!("  {key}\n");
        assert_eq!(
            copies(&[("PARTY_AGENT_PRIVATE_KEY", padded.as_str()), ("DSO", key)]),
            [("DSO", "PARTY_AGENT_PRIVATE_KEY")]
        );
        // Several at once
        let found =
            copies(&[("PARTY_AGENT_PRIVATE_KEY", key), ("NODE_NAME", key), ("DSO", key), ("CANTON_CHAIN", "devnet")]);
        assert_eq!(found, [("NODE_NAME", "PARTY_AGENT_PRIVATE_KEY"), ("DSO", "PARTY_AGENT_PRIVATE_KEY")]);
    }

    #[test]
    fn short_or_missing_keys_and_other_variables_are_not_compared() {
        let key = "probe-private-key-0123456789";
        // Below the floor a key is ignored, at the floor it is compared
        let short = "a".repeat(MIN_SECRET_LEN.saturating_sub(1));
        let short = short.as_str();
        assert!(copies(&[("PARTY_AGENT_PRIVATE_KEY", short), ("NODE_NAME", short)]).is_empty());
        let (padded, around) = (format!("  {short}  "), format!("x{short}x"));
        assert!(copies(&[("PARTY_AGENT_PRIVATE_KEY", padded.as_str()), ("NODE_NAME", around.as_str())]).is_empty());
        let floor = "a".repeat(MIN_SECRET_LEN);
        let floor = floor.as_str();
        assert_eq!(
            copies(&[("PARTY_AGENT_PRIVATE_KEY", floor), ("NODE_NAME", floor)]),
            [("NODE_NAME", "PARTY_AGENT_PRIVATE_KEY")]
        );
        // No key set, or an empty one
        assert!(copies(&[("NODE_NAME", key)]).is_empty());
        assert!(copies(&[("PARTY_AGENT_PRIVATE_KEY", ""), ("NODE_NAME", "")]).is_empty());
        assert!(copies(&[]).is_empty());
        // A key in a variable the template cannot set, or a value that holds only part of it
        assert!(
            copies(&[("PARTY_AGENT_PRIVATE_KEY", key), ("AGENT_NAME", key), ("ORDERBOOK_GRPC_URL", key)]).is_empty()
        );
        assert!(copies(&[("PARTY_AGENT_PRIVATE_KEY", key), ("NODE_NAME", &key[..20])]).is_empty());
    }

    #[test]
    fn a_copied_key_is_named_with_where_it_is_set_never_its_value() {
        let key = "probe-private-key-0123456789";
        let path = Path::new("/agents/a1/.env");
        let env = env_of(&[("PARTY_AGENT_PRIVATE_KEY", key), ("NODE_NAME", key)]);
        // The line of the file that sets it so
        let body = format!("A=1\nNODE_NAME=other\nexport NODE_NAME = \"{key}\" # copied\n");
        let err = refuse_copied_secrets(Some((path, body.as_bytes())), &env).unwrap_err().to_string();
        assert!(
            err.contains("NODE_NAME holds the value of PARTY_AGENT_PRIVATE_KEY (set by line 3 of /agents/a1/.env)"),
            "{err}"
        );
        assert!(err.contains("Edit or remove each line named"), "{err}");
        assert!(err.contains("the server's template can no longer copy a key into such a variable"), "{err}");
        assert!(!err.contains("probe"), "{err}");
        // A value from the environment the agent started in
        let err = refuse_copied_secrets(Some((path, b"NODE_NAME=node-1\n".as_slice())), &env).unwrap_err().to_string();
        assert!(err.contains("(set by the environment the agent started in, not /agents/a1/.env)"), "{err}");
        let err = refuse_copied_secrets(None, &env).unwrap_err().to_string();
        assert!(
            err.contains(
                "NODE_NAME holds the value of PARTY_AGENT_PRIVATE_KEY (set by the environment the agent started in)"
            ),
            "{err}"
        );
        assert!(!err.contains("probe"), "{err}");
        assert!(
            refuse_copied_secrets(None, &env_of(&[("PARTY_AGENT_PRIVATE_KEY", key), ("NODE_NAME", "node-1")])).is_ok()
        );
        // A key on several lines, quoted with its line breaks or with `\n`, is found on the line
        // its value starts on
        let pem = "-----BEGIN PROBE-----\nprobe-private-key-0123456789\n-----END PROBE-----";
        let env = env_of(&[("PARTY_AGENT_PRIVATE_KEY", pem), ("DSO", pem)]);
        for body in [format!("A=1\nDSO=\"{pem}\"\nB=2\n"), format!("A=1\nDSO=\"{}\" # c\n", pem.replace('\n', "\\n"))] {
            let err = refuse_copied_secrets(Some((path, body.as_bytes())), &env).unwrap_err().to_string();
            assert!(
                err.contains("DSO holds the value of PARTY_AGENT_PRIVATE_KEY (set by line 2 of /agents/a1/.env)"),
                "{err}"
            );
            assert!(!err.contains("probe"), "{err}");
        }
    }

    // A secret must be both a private key variable and outside what the template may set
    #[test]
    fn no_variable_the_template_may_set_is_a_private_key_variable() {
        for secret in PRIVATE_KEY_ENV_VARS {
            assert!(!SERVER_KEYS.contains(&secret), "{secret}");
        }
    }
}
