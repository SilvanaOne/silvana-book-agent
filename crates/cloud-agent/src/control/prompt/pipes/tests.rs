//! The pipe prompter over real pipes; each test holds the supervisor's ends.

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, PipeReader, PipeWriter};
use std::os::fd::{AsRawFd as _, IntoRawFd as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::Instant;

use agent_control::LinkPurpose;
use agent_logic::control_store::MARKER_ENV;

use super::super::{
    PromptOutcome, Yes, confirm_typed, confirm_typed_or_skip, prompter, take_pipes,
};
use super::*;
use crate::control::test_support::{FakeRpc, TestAgent, link_cmd, offer};
use crate::control::{ControlOptions, run_control, run_control_with};

/// Far below the prompt's own limit, so a test that would wait for that one fails.
const PATIENCE: Duration = Duration::from_secs(120);

async fn soon<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(PATIENCE, work)
        .await
        .expect("it ends in time")
}

fn opened(value: &str) -> Result<Pipes> {
    // SAFETY: an accepted descriptor was given up by its test; a refused one stays the test's own.
    unsafe { Pipes::open(OsStr::new(value)) }
}

fn refusal(value: &str) -> String {
    let refused = opened(value).err().map(|e| e.to_string());
    refused.unwrap_or_else(|| panic!("{value:?} was accepted"))
}

/// The prompter on two new pipes, the end its questions arrive on and the end to answer on.
fn supervised() -> (Pipes, BufReader<PipeReader>, PipeWriter) {
    let (asked, questions) = std::io::pipe().unwrap();
    let (answers, reply) = std::io::pipe().unwrap();
    let (q, a) = (questions.into_raw_fd(), answers.into_raw_fd());
    (
        opened(&format!("{q},{a}")).unwrap(),
        BufReader::new(asked),
        reply,
    )
}

/// Reads one question, then writes `answer`; the ends come back, open, with the question.
fn answering(
    mut asked: BufReader<PipeReader>,
    mut reply: PipeWriter,
    answer: &[u8],
) -> JoinHandle<(String, BufReader<PipeReader>, PipeWriter)> {
    let answer = answer.to_vec();
    std::thread::spawn(move || {
        let mut question = String::new();
        asked.read_line(&mut question).unwrap();
        reply.write_all(&answer).unwrap();
        (question, asked, reply)
    })
}

/// Everything asked and not read yet, once the prompter's end is closed.
fn rest(mut asked: BufReader<PipeReader>) -> String {
    let mut text = String::new();
    asked.read_to_string(&mut text).unwrap();
    text
}

/// `confirm_typed` for `phrase` with `answer` given to the question.
async fn confirm_with(phrase: &str, answer: &[u8]) -> Result<()> {
    let (pipes, asked, reply) = supervised();
    let supervisor = answering(asked, reply, answer);
    let confirmed = soon(confirm_typed(&pipes, &mut Vec::new(), phrase, Yes::Refused)).await;
    let (question, ..) = supervisor.join().unwrap();
    assert!(question.contains(phrase), "{question}");
    confirmed
}

#[tokio::test]
async fn the_exact_phrase_confirms_and_the_question_names_it() {
    let (pipes, asked, reply) = supervised();
    let supervisor = answering(asked, reply, b"transfer 5 CC\n");
    let mut out = Vec::new();
    soon(confirm_typed(
        &pipes,
        &mut out,
        "transfer 5 CC",
        Yes::Refused,
    ))
    .await
    .unwrap();
    assert_eq!(out, b"Type 'transfer 5 CC' to continue: ");
    let (question, ..) = supervisor.join().unwrap();
    assert_eq!(
        question,
        "{\"phrase\":\"transfer 5 CC\",\"seconds\":900,\"skip\":false}\n"
    );
}

#[tokio::test]
async fn a_question_that_takes_skip_says_so() {
    for (answer, outcome) in [
        ("link\n", PromptOutcome::Confirmed),
        ("skip\n", PromptOutcome::Skipped),
        ("\n", PromptOutcome::Skipped),
    ] {
        let (pipes, asked, reply) = supervised();
        let supervisor = answering(asked, reply, answer.as_bytes());
        let given = soon(confirm_typed_or_skip(&pipes, &mut Vec::new(), "link")).await;
        assert_eq!(given.unwrap(), outcome, "{answer:?}");
        let (question, ..) = supervisor.join().unwrap();
        assert_eq!(
            question,
            "{\"phrase\":\"link\",\"seconds\":900,\"skip\":true}\n"
        );
    }
    let (pipes, asked, reply) = supervised();
    drop(reply);
    let ended = soon(confirm_typed_or_skip(&pipes, &mut Vec::new(), "link")).await;
    assert!(
        ended.is_err(),
        "the end of the pipe is no 'skip': {ended:?}"
    );
    assert_eq!(rest(asked), "");
}

#[tokio::test]
async fn a_phrase_reaches_the_supervisor_whatever_it_holds() {
    let phrase = "add \"Käse\\n\" key";
    let (pipes, asked, reply) = supervised();
    let supervisor = answering(asked, reply, format!("{phrase}\n").as_bytes());
    soon(confirm_typed(
        &pipes,
        &mut Vec::new(),
        phrase,
        Yes::NotGiven,
    ))
    .await
    .unwrap();
    let (question, ..) = supervisor.join().unwrap();
    let question: serde_json::Value = serde_json::from_str(&question).unwrap();
    assert_eq!(question["phrase"], phrase);
}

#[tokio::test]
async fn any_other_line_does_not_confirm() {
    let unended = b"x".repeat(ANSWER_BYTES);
    let long = [unended.as_slice(), b"\n"].concat();
    let cases: [(&[u8], &str); 7] = [
        (b"Link\n", "the text typed was not 'link'"),
        (b"lin\n", "the text typed was not 'link'"),
        (b"skip\n", "the text typed was not 'link'"),
        (b"\n", "the text typed was not 'link'"),
        (&long, "the answer is longer than 256 bytes"),
        (&unended, "the answer is longer than 256 bytes"),
        (b"link\xff\n", "the answer is not UTF-8"),
    ];
    for (answer, why) in cases {
        let err = confirm_with("link", answer).await.unwrap_err().to_string();
        assert!(
            err.starts_with("not confirmed: ") && err.contains(why),
            "{err}"
        );
        assert!(err.ends_with("nothing was signed"), "{err}");
    }
}

#[tokio::test]
async fn a_line_holds_up_to_256_bytes_and_a_phrase_that_needs_more_is_not_asked() {
    let phrase = "x".repeat(ANSWER_BYTES - 1);
    confirm_with(&phrase, format!("{phrase}\n").as_bytes())
        .await
        .unwrap();

    let (pipes, asked, _reply) = supervised();
    let phrase = "x".repeat(ANSWER_BYTES);
    let err = soon(confirm_typed(
        &pipes,
        &mut Vec::new(),
        &phrase,
        Yes::Refused,
    ))
    .await;
    let err = err.unwrap_err().to_string();
    assert!(
        err.contains("the phrase is longer than an answer may be"),
        "{err}"
    );
    assert_eq!(rest(asked), "");
}

#[tokio::test]
async fn an_answer_before_the_question_is_refused_and_nothing_is_asked() {
    for early in [&b"link\n"[..], b"l", b"\n"] {
        let (pipes, asked, mut reply) = supervised();
        reply.write_all(early).unwrap();
        let err = soon(confirm_typed(&pipes, &mut Vec::new(), "link", Yes::Refused)).await;
        let err = err.unwrap_err().to_string();
        assert!(
            err.contains("an answer came before the question"),
            "{early:?}: {err}"
        );
        assert_eq!(rest(asked), "", "{early:?}");
        assert!(reply.write_all(b"link\n").is_err(), "the pipe is closed");
    }
}

#[tokio::test]
async fn each_question_takes_one_line_and_what_follows_it_is_early() {
    let (pipes, asked, reply) = supervised();
    let mut out = Vec::new();
    let supervisor = answering(asked, reply, b"link\n");
    soon(confirm_typed(&pipes, &mut out, "link", Yes::Refused))
        .await
        .unwrap();
    let (_, asked, reply) = supervisor.join().unwrap();

    let supervisor = answering(asked, reply, b"add\nremove\n");
    soon(confirm_typed(&pipes, &mut out, "add", Yes::Refused))
        .await
        .unwrap();
    let (question, asked, _reply) = supervisor.join().unwrap();
    assert!(question.contains("\"add\""), "{question}");

    let err = soon(confirm_typed(&pipes, &mut out, "remove", Yes::Refused)).await;
    let err = err.unwrap_err().to_string();
    assert!(err.contains("an answer came before the question"), "{err}");
    assert_eq!(rest(asked), "");
}

#[tokio::test]
async fn the_end_of_the_pipe_does_not_confirm() {
    for sent in [&b""[..], b"link"] {
        let (pipes, mut asked, mut reply) = supervised();
        let supervisor = std::thread::spawn(move || {
            asked.read_line(&mut String::new()).unwrap();
            reply.write_all(sent).unwrap();
        });
        let err = soon(confirm_typed(&pipes, &mut Vec::new(), "link", Yes::Refused)).await;
        let err = err.unwrap_err().to_string();
        assert!(
            err.contains("the answer pipe ended before a whole line"),
            "{sent:?}: {err}"
        );
        supervisor.join().unwrap();
    }

    let (pipes, asked, reply) = supervised();
    drop(reply);
    let err = soon(confirm_typed(&pipes, &mut Vec::new(), "link", Yes::Refused)).await;
    let err = err.unwrap_err().to_string();
    assert!(err.contains("the answer pipe has ended"), "{err}");
    assert_eq!(rest(asked), "", "nobody is left to answer it");

    let (pipes, asked, _reply) = supervised();
    drop(asked);
    let err = soon(confirm_typed(&pipes, &mut Vec::new(), "link", Yes::Refused)).await;
    let err = err.unwrap_err().to_string();
    assert!(err.contains("the question pipe cannot be written"), "{err}");
}

#[tokio::test]
async fn no_whole_line_within_the_limit_is_no_answer_and_a_later_one_goes_nowhere() {
    let limit = Duration::from_secs(2);
    let question = Question {
        phrase: "link",
        limit,
        skip: false,
        printed: true,
    };
    for sent in [&b""[..], b"link"] {
        let (pipes, asked, reply) = supervised();
        let supervisor = answering(asked, reply, sent);
        let started = Instant::now();
        assert_eq!(soon(pipes.answer(question)).await.unwrap(), None);
        assert!(started.elapsed() >= limit, "{:?}", started.elapsed());
        let (line, asked, mut reply) = supervisor.join().unwrap();
        assert_eq!(line, "{\"phrase\":\"link\",\"seconds\":2,\"skip\":false}\n");
        assert!(reply.write_all(b"link\n").is_err(), "the pipe is closed");
        let err = soon(confirm_typed(&pipes, &mut Vec::new(), "link", Yes::Refused)).await;
        let err = err.unwrap_err().to_string();
        assert!(err.contains("the prompt pipes are closed"), "{err}");
        assert_eq!(rest(asked), "", "it is not asked again");
    }
}

#[tokio::test]
async fn a_question_nobody_reads_ends_with_its_limit() {
    let (asked, questions) = std::io::pipe().unwrap();
    let (answers, _reply) = std::io::pipe().unwrap();
    let full = pipe::Sender::from_owned_fd(questions.try_clone().unwrap().into()).unwrap();
    let mut full = File::from(full.into_nonblocking_fd().unwrap());
    for size in [4096, 1] {
        while full.write(&vec![b'.'; size]).is_ok() {}
    }
    let (q, a) = (questions.into_raw_fd(), answers.into_raw_fd());
    let pipes = opened(&format!("{q},{a}")).unwrap();
    let question = Question {
        phrase: "link",
        limit: Duration::from_secs(1),
        skip: false,
        printed: true,
    };
    assert_eq!(soon(pipes.answer(question)).await.unwrap(), None);
    drop(full);
    let text = rest(BufReader::new(asked));
    assert!(text.bytes().all(|b| b == b'.'), "no part of it was written");
}

#[test]
fn an_open_question_does_not_hold_up_the_end_of_the_runtime() {
    let (pipes, mut asked, _reply) = supervised();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let question = Question {
        phrase: "link",
        limit: PATIENCE,
        skip: false,
        printed: true,
    };
    runtime.spawn(async move { pipes.answer(question).await });
    let mut question = String::new();
    asked.read_line(&mut question).unwrap();
    assert!(question.contains("\"link\""), "{question}");
    let (ended, end) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(runtime);
        ended.send(())
    });
    end.recv_timeout(PATIENCE).expect("no read holds it up");
    assert_eq!(rest(asked), "", "the pipe is closed with the runtime");
}

/// An output that takes nothing.
struct Broken;

impl std::io::Write for Broken {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_question_that_was_not_printed_is_not_asked() {
    let (pipes, asked, _reply) = supervised();
    let err = soon(confirm_typed(&pipes, &mut Broken, "link", Yes::Refused)).await;
    let err = err.unwrap_err().to_string();
    assert!(err.contains("the question could not be printed"), "{err}");
    assert_eq!(rest(asked), "");

    let (pipes, asked, _reply) = supervised();
    let err = soon(confirm_typed_or_skip(&pipes, &mut Broken, "link")).await;
    let err = err.unwrap_err().to_string();
    assert!(err.contains("the question could not be printed"), "{err}");
    assert_eq!(rest(asked), "");
}

#[tokio::test]
async fn only_a_confirmation_goes_over_the_pipes() {
    let (pipes, asked, mut reply) = supervised();
    assert!(pipes.interactive());
    reply.write_all(b"typed\n").unwrap();
    let err = pipes.line(PATIENCE).await.unwrap_err().to_string();
    assert!(err.contains("only the answer to a confirmation"), "{err}");
    let err = pipes.secret_line("Key: ", &mut Vec::new(), PATIENCE).await.unwrap_err().to_string();
    assert!(
        err.contains("a secret cannot be typed over the prompt pipes"),
        "{err}"
    );
    drop(pipes);
    assert_eq!(rest(asked), "");
}

#[test]
fn a_malformed_value_is_refused() {
    let values = [
        "",
        ",",
        "5",
        "5,",
        ",6",
        "5,6,7",
        "5;6",
        "5 6",
        "5,x",
        "+5,6",
        "-5,6",
        " 5,6",
        "5, 6",
        "5,6\n",
        "0x5,6",
        "2,5",
        "5,0",
        "5,5",
        "5,05",
        "5,99999999999",
    ];
    for value in values {
        let err = refusal(value);
        assert!(
            err.starts_with("CLOUD_AGENT_PROMPT_FDS must be Q,A: "),
            "{value:?}: {err}"
        );
    }
    let bytes = OsString::from_vec(b"5,6\xff".to_vec());
    // SAFETY: a value that is not text names no descriptor.
    assert!(unsafe { Pipes::open(&bytes) }.is_err());
}

#[test]
fn a_descriptor_that_is_closed_no_pipe_or_the_wrong_end_is_refused_and_left_open() {
    let (mut answers, mut questions) = std::io::pipe().unwrap();
    let (q, a) = (questions.as_raw_fd(), answers.as_raw_fd());
    let path = std::env::temp_dir().join(format!("cloud-agent-no-pipe-{}", std::process::id()));
    let mut file = File::create(&path).unwrap();
    let (socket, _peer) = UnixStream::pair().unwrap();
    // Above any limit of open files, so no other test opens it.
    let closed = 1_000_000_000;
    for (value, why) in [
        (
            format!("{closed},{a}"),
            format!("descriptor {closed} is not open"),
        ),
        (
            format!("{q},{closed}"),
            format!("descriptor {closed} is not open"),
        ),
        (
            format!("{},{a}", file.as_raw_fd()),
            format!("descriptor {} is not a pipe", file.as_raw_fd()),
        ),
        (
            format!("{q},{}", file.as_raw_fd()),
            format!("descriptor {} is not a pipe", file.as_raw_fd()),
        ),
        (
            format!("{q},{}", socket.as_raw_fd()),
            format!("descriptor {} is not a pipe", socket.as_raw_fd()),
        ),
        (
            format!("{a},{q}"),
            format!("descriptor {a} is the wrong end of its pipe"),
        ),
    ] {
        assert_eq!(
            refusal(&value),
            format!("CLOUD_AGENT_PROMPT_FDS: {why}"),
            "{value}"
        );
    }
    file.write_all(b"still open").unwrap();
    questions.write_all(b"still open").unwrap();
    drop(questions);
    let mut text = String::new();
    answers.read_to_string(&mut text).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(text, "still open");
}

#[test]
fn the_pipes_are_closed_in_a_child_process() {
    let (_asked, questions) = std::io::pipe().unwrap();
    let (answers, _reply) = std::io::pipe().unwrap();
    let ends = [questions.into_raw_fd(), answers.into_raw_fd()];
    // SAFETY: both descriptors are open and stay so while `pipes` lives.
    let flags = |fd: RawFd| unsafe { sys::fcntl(fd, sys::F_GETFD) };
    for fd in ends {
        // SAFETY: the descriptor is open; as a supervisor hands it over, it survives an exec.
        assert_eq!(unsafe { sys::fcntl(fd, sys::F_SETFD, 0) }, 0);
        assert_eq!(flags(fd) & sys::FD_CLOEXEC, 0);
    }
    let pipes = opened(&format!("{},{}", ends[0], ends[1])).unwrap();
    for fd in ends {
        assert_eq!(flags(fd) & sys::FD_CLOEXEC, sys::FD_CLOEXEC);
    }
    drop(pipes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_control_command_signs_only_with_its_answer_from_the_pipes() {
    let rpc = FakeRpc::start().await;
    for (tag, answer, linked) in [
        ("pipes-yes", b"link\n", true),
        ("pipes-no", b"lnik\n", false),
    ] {
        let agent = TestAgent::temp(&rpc, tag);
        let (code, _) = offer(&rpc, LinkPurpose::Link, Some(&agent.party), &[0x21]);
        let (pipes, asked, reply) = supervised();
        let supervisor = answering(asked, reply, answer);
        let mut out = Vec::new();
        let ran = soon(Box::pin(run_control_with(
            agent.config.clone(),
            &agent.env(),
            Some(agent.env_file.clone()),
            link_cmd(&code),
            &pipes,
            &mut out,
        )))
        .await;
        let shown = String::from_utf8_lossy(&out).into_owned();
        assert_eq!(ran.is_ok(), linked, "{ran:?}: {shown}");
        assert_eq!(agent.head().is_some(), linked, "{shown}");
        let (question, ..) = supervisor.join().unwrap();
        assert!(question.starts_with("{\"phrase\":\"link\","), "{question}");
        assert!(shown.contains("Type 'link' to continue"), "{shown}");
    }
}

/// Set in the child process of the tests below.
const CHILD_ENV: &str = "CLOUD_AGENT_TEST_PROMPT_CHILD";

/// Runs the test `name` of this binary as a supervised process and gives `answers` to its
/// questions; returns each question with what the output held when it arrived.
fn supervise<const N: usize>(name: &str, answers: [&'static str; N]) -> [(String, String); N] {
    let printed = std::env::temp_dir().join(format!("cloud-agent-{name}-{}", std::process::id()));
    let (asked, questions) = std::io::pipe().unwrap();
    let (answered, mut reply) = std::io::pipe().unwrap();
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            r#"exec "$0" "$@" 3>&1 4<&0 >"$PRINTED" 2>&1 </dev/null"#,
        ])
        .arg(std::env::current_exe().unwrap())
        .arg(format!("control::prompt::pipes::tests::{name}"))
        .args(["--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .env(PROMPT_FDS_ENV, "3,4")
        .env("PRINTED", &printed)
        .env_remove(MARKER_ENV)
        .stdin(answered)
        .stdout(questions)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let output = printed.clone();
    let supervisor = std::thread::spawn(move || {
        let mut asked = BufReader::new(asked);
        answers.map(|answer| {
            let mut question = String::new();
            asked.read_line(&mut question).unwrap();
            // What the output holds the moment the question arrives.
            let so_far = std::fs::read_to_string(&output).unwrap();
            let _ = writeln!(reply, "{answer}");
            (question, so_far)
        })
    });
    let deadline = Instant::now() + PATIENCE;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the supervised process did not end");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let asked = supervisor.join().unwrap();
    let all = std::fs::read_to_string(&printed).unwrap();
    let _ = std::fs::remove_file(&printed);
    assert!(status.success(), "{status}: {all}");
    asked
}

/// The supervised process: it takes the pipes as `main` does, prints on both streams and asks.
fn supervised_process() {
    // SAFETY: only this test runs in the process, and its parent gave it these pipes.
    unsafe { take_pipes() }.unwrap();
    assert!(std::env::var_os(PROMPT_FDS_ENV).is_none());
    // A child of its own sees neither the variable nor the pipes.
    let script = "echo ${CLOUD_AGENT_PROMPT_FDS-unset}; \
                  (true >&3) 2>/dev/null || echo closed; (true <&4) 2>/dev/null || echo closed";
    let seen = Command::new("/bin/sh")
        .args(["-c", script])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&seen.stdout),
        "unset\nclosed\nclosed\n"
    );

    let mut out = std::io::stdout();
    write!(out, "a line\nhalf a line, ").unwrap();
    writeln!(std::io::stderr(), "a warning").unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime
        .block_on(confirm_typed(prompter(), &mut out, "link", Yes::Refused))
        .unwrap();
    // Printed by another writer than the question's: the prompter flushes it all the same.
    write!(out, "the other half").unwrap();
    let mut sink = std::io::sink();
    runtime
        .block_on(confirm_typed(prompter(), &mut sink, "add", Yes::Refused))
        .unwrap();
}

#[test]
fn a_supervised_process_prints_everything_before_it_asks() {
    if std::env::var_os(CHILD_ENV).is_some() {
        return supervised_process();
    }
    let [first, second] = supervise(
        "a_supervised_process_prints_everything_before_it_asks",
        ["link", "add"],
    );
    assert_eq!(
        first.0,
        "{\"phrase\":\"link\",\"seconds\":900,\"skip\":false}\n"
    );
    let text = "a line\na warning\nhalf a line, Type 'link' to continue: ";
    assert!(first.1.ends_with(text), "{}", first.1);
    assert_eq!(
        second.0,
        "{\"phrase\":\"add\",\"seconds\":900,\"skip\":false}\n"
    );
    assert!(
        second.1.ends_with(&format!("{text}the other half")),
        "{}",
        second.1
    );
}

/// The supervised process: `control link` as the cli runs it, against an rpc of its own.
fn supervised_link() {
    // SAFETY: only this test runs in the process, and its parent gave it these pipes.
    unsafe { take_pipes() }.unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let rpc = FakeRpc::start().await;
        let agent = TestAgent::temp(&rpc, "pipes-cli");
        let (code, _) = offer(&rpc, LinkPurpose::Link, Some(&agent.party), &[0x21]);
        let options = ControlOptions {
            control_dir: Some(agent.base.clone()),
            env_file: Some(agent.env_file.clone()),
            dry_run: false,
        };
        soon(Box::pin(run_control(
            agent.config.clone(),
            options,
            link_cmd(&code),
        )))
        .await
        .unwrap();
        assert!(agent.head().is_some(), "it is linked");
    });
}

#[test]
fn a_control_command_of_a_supervised_process_asks_over_its_pipes() {
    if std::env::var_os(CHILD_ENV).is_some() {
        return supervised_link();
    }
    let [(question, shown)] = supervise(
        "a_control_command_of_a_supervised_process_asks_over_its_pipes",
        ["link"],
    );
    assert_eq!(
        question,
        "{\"phrase\":\"link\",\"seconds\":900,\"skip\":false}\n"
    );
    assert!(shown.ends_with("Type 'link' to continue: "), "{shown}");
}
