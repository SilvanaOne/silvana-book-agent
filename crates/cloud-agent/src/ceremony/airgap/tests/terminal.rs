//! The commands on a pseudo-terminal: this test program runs itself there, with a clipboard of its
//! own that says on stderr what is put on it.

#![allow(unsafe_code, reason = "the C library's calls for a pseudo-terminal: each block says why it is sound")]

use std::ffi::{CStr, c_char, c_int, c_ulong};
use std::io::BufRead as _;
use std::os::fd::FromRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Instant;

use super::*;

const ARGS: &str = "AIRGAP_TERMINAL_TEST_ARGS";
const LIMIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(10);
const MAX_OUTPUT: u64 = 1 << 20;
const O_RDWR: c_int = 2;
const O_NOCTTY: c_int = if cfg!(target_os = "macos") { 0x2_0000 } else { 0x100 };
const TIOCSCTTY: c_ulong = if cfg!(target_os = "macos") { 0x2000_7461 } else { 0x540E };
const SIGHUP: c_int = 1;
const SIGTERM: c_int = 15;
const CTRL_C: &str = "\x03";
const CTRL_Z: &str = "\x1a";

unsafe extern "C" {
    fn posix_openpt(flags: c_int) -> c_int;
    fn grantpt(fd: c_int) -> c_int;
    fn unlockpt(fd: c_int) -> c_int;
    fn ptsname_r(fd: c_int, name: *mut c_char, len: usize) -> c_int;
    fn setsid() -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn kill(pid: c_int, signal: c_int) -> c_int;
}

/// Says on stderr, one line each, what is put on it.
struct Told;

impl Clipboard for Told {
    fn put(&self, text: &str) -> Result<()> {
        Ok(writeln!(std::io::stderr(), "{text}")?)
    }
}

#[derive(clap::Parser)]
struct Airgap {
    #[command(subcommand)]
    command: AirgapCommands,
}

/// Does nothing unless a [`Session`] started it.
#[test]
fn the_command_itself() {
    let Ok(args) = std::env::var(ARGS) else { return };
    let command = <Airgap as clap::Parser>::try_parse_from(args.split('\n')).unwrap().command;
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let roots = [ledger_key::root_of(&sample_key(false), "devnet")];
    let ended = runtime.block_on(run_with(command, || Ok(Told), &roots));
    println!("Ended: {ended:?}");
    std::process::exit(i32::from(ended.is_err()));
}

/// A command with a pseudo-terminal as its controlling terminal, all it printed there, and all it
/// put on its clipboard.
struct Session {
    child: Child,
    keyboard: fs::File,
    /// Open as long as the session, so that all output can be read.
    _terminal: fs::File,
    printed: Arc<Mutex<Vec<u8>>>,
    puts: Arc<Mutex<Vec<String>>>,
    read_to: usize,
}

impl Session {
    fn start(args: &[&str]) -> Self {
        Self::start_with(args, |_| {})
    }

    /// `redirect` may replace stdin, which is the terminal otherwise.
    fn start_with(args: &[&str], redirect: impl FnOnce(&mut Command)) -> Self {
        let mut name = [0 as c_char; 128];
        // SAFETY: each call gets the descriptor just opened and a buffer of the length given.
        let keyboard = unsafe {
            let fd = posix_openpt(O_RDWR | O_NOCTTY);
            assert!(fd >= 0 && grantpt(fd) == 0 && unlockpt(fd) == 0);
            assert_eq!(ptsname_r(fd, name.as_mut_ptr(), name.len()), 0);
            fs::File::from_raw_fd(fd)
        };
        // SAFETY: `ptsname_r` ended the name with a zero.
        let path = unsafe { CStr::from_ptr(name.as_ptr()) }.to_str().unwrap();
        let terminal = fs::File::options().read(true).write(true).custom_flags(O_NOCTTY).open(path).unwrap();
        let stream = || Stdio::from(terminal.try_clone().unwrap());
        let this = format!("{}::the_command_itself", module_path!().split_once("::").unwrap().1);
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([this.as_str(), "--exact", "--nocapture"])
            .env(ARGS, [&["airgap"], args].concat().join("\n"))
            .stdin(stream())
            .stdout(stream())
            .stderr(Stdio::piped());
        redirect(&mut command);
        let fd = terminal.as_raw_fd();
        // SAFETY: both calls are async-signal-safe, and the descriptor stays open until the exec.
        unsafe {
            command.pre_exec(move || match setsid() != -1 && ioctl(fd, TIOCSCTTY, 0 as c_int) != -1 {
                true => Ok(()),
                false => Err(std::io::Error::last_os_error()),
            });
        }
        let mut child = command.spawn().unwrap();
        let (printed, puts) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let (screen, all) = (keyboard.try_clone().unwrap(), printed.clone());
        std::thread::spawn(move || {
            for byte in std::io::BufReader::new(screen.take(MAX_OUTPUT)).bytes() {
                let Ok(byte) = byte else { return };
                all.lock().unwrap().push(byte);
            }
        });
        let (told, all) = (child.stderr.take().unwrap(), puts.clone());
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(told.take(MAX_OUTPUT)).lines() {
                let Ok(line) = line else { return };
                all.lock().unwrap().push(line);
            }
        });
        Self { child, keyboard, _terminal: terminal, printed, puts, read_to: 0 }
    }

    fn printed(&self) -> String {
        text(&self.printed.lock().unwrap())
    }

    fn wait_for(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let until = Instant::now() + LIMIT;
        while !done(self) {
            assert!(Instant::now() < until, "{what} did not come in time");
            std::thread::sleep(POLL);
        }
    }

    /// Waits for `text` after what was awaited before.
    fn expect(&mut self, text: &str) {
        self.wait_for(text, |session| {
            let found = session.printed()[session.read_to..].find(text);
            session.read_to += found.map_or(0, |at| at + text.len());
            found.is_some()
        });
    }

    /// The `n`th text put on the clipboard, counted from 0.
    fn put(&mut self, n: usize) -> String {
        self.wait_for("the clipboard", |session| session.puts.lock().unwrap().len() > n);
        self.puts.lock().unwrap()[n].clone()
    }

    /// Asked at the keyboard's end, which stays open once the command has ended.
    fn echoes(&self) -> bool {
        let stty = Command::new("stty").arg("-a").stdin(self.keyboard.try_clone().unwrap()).output().unwrap();
        let settings = text(&stty.stdout);
        let mut words = settings.split_whitespace();
        words.find_map(|word| ["echo", "-echo"].contains(&word).then_some(word == "echo")).unwrap()
    }

    fn type_text(&mut self, text: &str) {
        self.keyboard.write_all(text.as_bytes()).unwrap();
    }

    /// Types `text` at a hidden prompt, where nothing is echoed from the prompt on.
    fn answer_hidden(&mut self, prompt: &str, text: &str) {
        self.expect(prompt);
        assert!(!self.echoes(), "the terminal echoes");
        self.type_text(text);
    }

    fn end(&mut self) -> ExitStatus {
        let mut ended = None;
        self.wait_for("the end", |session| {
            ended = session.child.try_wait().unwrap();
            ended.is_some()
        });
        ended.unwrap()
    }

    /// Up to the prompt at which the new key waits on the clipboard.
    fn copied_key(dir: &Path) -> (Self, String) {
        let mut session = Self::start(&["init-root", "--name", "lp-1", "--dir", dir.to_str().unwrap()]);
        session.expect("Type 'yes' to continue: ");
        session.type_text("yes\n");
        session.expect("then press Return: ");
        let key = session.put(0);
        assert_eq!(key.len(), 2 * SEED_RECORD_LEN);
        (session, key)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_new_key_is_pasted_back_unseen() {
    let dir = folder("terminal-new");
    let (mut session, key) = Session::copied_key(&dir);
    assert!(!session.echoes());
    // A key pasted here is neither shown nor taken for the one pasted back.
    session.type_text(&format!("{key}\n{key}\n"));
    assert_eq!(session.put(1), "", "empty before the paste");
    session.answer_hidden("to copy it once more: ", &format!("{key}\n"));
    session.expect("Ended: Ok");
    assert!(session.end().success());
    assert_eq!(session.put(2), "", "empty at the end");
    assert!(session.echoes(), "the terminal is as before");
    assert_holds_none_of(&session.printed(), &key);
    assert_eq!(files_in(&dir), [ROOT_PUB_FILE]);
    let stored = fs::read(dir.join(ROOT_PUB_FILE)).unwrap();
    assert_eq!(serde_json::from_slice::<RootPub>(&stored).unwrap(), public_of(&key));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_stop_empties_the_clipboard_and_puts_the_terminal_back() {
    let dir = folder("terminal-stop");
    for stop in [Ok(CTRL_C), Ok(CTRL_Z), Err(SIGTERM), Err(SIGHUP)] {
        let (mut session, _) = Session::copied_key(&dir);
        match stop {
            Ok(typed) => session.type_text(typed),
            // SAFETY: the child runs and is not waited for yet, so the pid is its own.
            Err(signal) => assert_eq!(unsafe { kill(session.child.id() as c_int, signal) }, 0),
        }
        session.expect("stopped: nothing was written and this key is void");
        assert_eq!(session.end().code(), Some(1));
        assert_eq!(session.put(1), "");
        assert!(session.echoes(), "the terminal is as before");
        assert!(files_in(&dir).is_empty());
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_request_is_signed_with_a_key_pasted_unseen_and_the_rest_of_a_longer_paste_is_discarded() {
    let dir = folder("terminal-sign");
    fs::create_dir_all(&dir).unwrap();
    let (_, request) = sample::verified_op_rotation("lp-1").unwrap();
    let (request, _) = write_request(&dir, &request);
    let response = dir.join("response.json");
    let mut session =
        Session::start(&["sign", "--in", request.to_str().unwrap(), "--out", response.to_str().unwrap()]);
    session.expect("Type 'sign serial 2' to continue: ");
    session.type_text("sign serial 2\n");
    let (prompt, key) = ("from the password manager (hidden): ", sample_key(false));
    session.answer_hidden(prompt, &format!("{}\nsome words\n", "0".repeat(300)));
    session.expect("Not taken: a root key is 176 hex digits.");
    session.answer_hidden(prompt, &format!(" {key} \n"));
    session.expect("Ended: Ok");
    assert!(session.end().success() && response.exists());
    assert_eq!(session.put(0), "", "emptied after the key");
    let printed = session.printed();
    assert_eq!(printed.matches("Not taken").count(), 1, "{printed}");
    assert!(!printed.contains("some words") && !printed.contains("00000000"), "{printed}");
    assert_holds_none_of(&printed, &key);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_error_that_quotes_a_file_is_shown_in_safe_text() {
    let dir = folder("terminal-error");
    fs::create_dir_all(&dir).unwrap();
    let (request, response) = (dir.join("request.json"), dir.join("response.json"));
    fs::write(&request, r#"{"\u001b[2J": 1}"#).unwrap();
    let mut session =
        Session::start(&["sign", "--in", request.to_str().unwrap(), "--out", response.to_str().unwrap()]);
    session.expect("Ended: Err(");
    session.expect("?[2J");
    assert_eq!(session.end().code(), Some(1));
    assert!(!session.printed().contains("\x1b[2J"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_pipe_is_refused_even_with_a_terminal_beside_it() {
    let dir = folder("terminal-pipe");
    let mut session = Session::start_with(&["init-root", "--name", "lp-1", "--dir", dir.to_str().unwrap()], |command| {
        command.stdin(Stdio::piped());
    });
    // The command may have ended before it could be given an answer.
    let _ = session.child.stdin.take().unwrap().write_all(b"yes\n\n");
    session.expect("never read from a file or a pipe");
    assert_eq!(session.end().code(), Some(1));
    assert!(session.puts.lock().unwrap().is_empty() && !dir.exists());
}

/// Up to the prompt at which the ledger service's new line waits on the clipboard, as its second text.
fn copied_line() -> (Session, String) {
    let mut session = Session::start(&["ledger-key", "--network", "devnet"]);
    session.expect("Type 'sign ledger key devnet' to continue: ");
    session.type_text("sign ledger key devnet\n");
    session.answer_hidden("from the password manager (hidden): ", &format!("{}\n", sample_key(false)));
    session.expect("Press Return here once that is done: ");
    assert!(!session.echoes());
    assert_eq!((session.put(0), session.put(1)), (String::new(), String::new()), "emptied after the key");
    let line = session.put(2);
    assert!(line.starts_with("LEDGER_PROOF=LP1."), "one whole line");
    (session, line)
}

#[test]
fn the_ledger_s_line_is_on_the_clipboard_until_return_and_never_on_the_terminal() {
    let (mut session, line) = copied_line();
    session.type_text("\n");
    session.expect("The line is no longer on the clipboard.");
    session.expect("Ended: Ok");
    assert!(session.end().success());
    assert_eq!(session.put(3), "");
    assert!(session.echoes(), "the terminal is as before");
    assert_holds_none_of(&session.printed(), &sample_key(false));
    ledger_key::assert_holds_no_proof_of(&session.printed(), &line);
}

#[test]
fn a_stop_takes_the_ledger_s_line_back() {
    for stop in [CTRL_C, CTRL_Z] {
        let (mut session, _) = copied_line();
        session.type_text(stop);
        session.expect("stopped: a new LEDGER_PROOF line that is not in the env file yet is void");
        assert_eq!(session.end().code(), Some(1));
        assert_eq!(session.put(3), "");
        assert!(session.echoes(), "the terminal is as before");
    }
}

/// A session whose key is pasted, and the way to put a request into its folder.
fn waiting_session(dir: &Path) -> (Session, impl Fn(&str)) {
    fs::create_dir_all(dir).unwrap();
    let mut session = Session::start(&["session", "--dir", dir.to_str().unwrap()]);
    let prompt = "Paste the root key's entry from the password manager (hidden): ";
    session.answer_hidden(prompt, &format!("{}\n", sample_key(false)));
    session.expect("Press Enter to end the session.");
    assert_eq!(session.put(0), "", "the clipboard is emptied after the key");
    assert!(session.echoes(), "the terminal is as before");
    let dir = dir.to_owned();
    let put = move |name: &str| {
        let (part, (_, request)) = (dir.join(format!(".{name}")), sample::op_recovery("lp-1").unwrap());
        fs::write(&part, serde_json::to_vec(&request).unwrap()).unwrap();
        fs::rename(&part, dir.join(name)).unwrap();
    };
    (session, put)
}

#[test]
fn what_is_typed_answers_what_a_session_asks_and_enter_ends_it_only_while_it_waits() {
    let dir = folder("terminal-session");
    let (mut session, put) = waiting_session(&dir);
    let phrase = "Type 'sign serial 2' to continue: ";
    // Words typed before the phrase is asked, and an Enter too many after it, answer nothing.
    session.type_text("some words");
    put("request-1.json");
    session.expect(phrase);
    session.type_text("sign serial 2\n\n");
    session.expect("may be carried back now");
    session.expect("Press Enter to end the session.");
    assert!(dir.join("response-1.json").exists() && !session.printed().contains("not confirmed"));

    put("request-2.json");
    session.expect(phrase);
    session.type_text("\n");
    session.expect("not confirmed");
    session.expect(phrase);
    session.type_text("sign serial 2\n");
    session.expect("Press Enter to end the session.");
    assert!(dir.join("response-2.json").exists());
    session.type_text("\n");
    session.expect("The session has ended");
    session.expect("Ended: Ok");
    assert!(session.end().success());
    assert_holds_none_of(&session.printed(), &sample_key(false));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_stop_ends_a_session_while_it_waits_and_at_a_phrase() {
    for asked in [false, true] {
        let dir = folder("terminal-session-stop");
        let (mut session, put) = waiting_session(&dir);
        if asked {
            put("request-1.json");
            session.expect("Type 'sign serial 2' to continue: ");
            // SAFETY: the child runs and is not waited for yet, so the pid is its own.
            assert_eq!(unsafe { kill(session.child.id() as c_int, SIGTERM) }, 0);
        } else {
            session.type_text(CTRL_C);
        }
        session.expect("stopped: the key is no longer in memory");
        assert_eq!(session.end().code(), Some(1));
        assert!(!dir.join("response-1.json").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
