use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use super::*;

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("clipboard-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A program of the test's own that keeps its arguments and its stdin in files beside it.
fn program(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let kept = dir.join(format!("{name}-kept")).display().to_string();
    fs::write(&path, format!("#!/bin/sh\nprintf '%s,' \"$@\" > '{kept}'\ncat >> '{kept}'\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(target_os = "macos")]
#[test]
fn the_mac_script_marks_the_text_and_an_empty_one_empties_the_pasteboard() {
    let named = format!("$.NSPasteboard.pasteboardWithName(\"cloud-agent-test-{}\")", std::process::id());
    let on_it = |script: &str| {
        let script = script.replace("$.NSPasteboard.generalPasteboard", &named);
        assert!(script.contains(&named) && !script.contains("generalPasteboard"), "a test never uses the person's own");
        script
    };
    let (script, take_back) = (on_it(MAC_SCRIPT), on_it(MAC_TAKE_BACK_SCRIPT));
    let osascript = SystemClipboard::find().unwrap().program;
    let give = |script: &str, text: &str| run(&osascript, &["-l", "JavaScript", "-e", script], text, LIMIT).unwrap();
    let put = |text: &str| give(&script, text);
    let read = || {
        let held = format!(
            "ObjC.import('AppKit'); const board = {named}; const text = ObjC.unwrap(board.stringForType('public.utf8-plain-text')); \
             JSON.stringify([text || '', ...(ObjC.deepUnwrap(board.types) || [])])"
        );
        let out = Command::new(&osascript).args(["-l", "JavaScript", "-e", &held]).output().unwrap();
        serde_json::from_slice::<Vec<String>>(&out.stdout).unwrap()
    };

    put("some words");
    let held = read();
    assert_eq!(held[0], "some words");
    for mark in ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType"] {
        assert!(held.iter().any(|kind| kind == mark), "{held:?}");
    }
    put("");
    assert_eq!(read(), [""]);

    give(&take_back, "some words");
    assert_eq!(read(), [""], "an empty one is left as it is");
    put("other words");
    give(&take_back, "some words");
    assert_eq!(read()[0], "other words", "only the text given is taken back");
    give(&take_back, "other words");
    assert_eq!(read(), [""]);
}

#[test]
fn on_a_desktop_only_xclip_gets_the_text_and_only_on_its_stdin() {
    let dir = folder("desktop");
    let found = |vars: &[(&str, &str)]| {
        let path = dir.as_os_str().to_owned();
        SystemClipboard::on_a_desktop(|name| match name {
            "PATH" => Some(path.clone()),
            _ => vars.iter().find(|(var, _)| *var == name).map(|(_, value)| value.into()),
        })
    };
    let (wayland, x11) = (("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0"));
    let refused = |vars: &[(&str, &str)]| found(vars).err().unwrap().to_string().contains("needs xclip installed");
    program(&dir, "wl-copy");
    assert!(refused(&[wayland, x11]), "wl-copy is not used");

    program(&dir, "xclip");
    assert!(refused(&[]) && refused(&[("DISPLAY", "")]) && refused(&[wayland]), "xclip has no display");
    let clipboard = found(&[wayland, x11]).unwrap();
    assert_eq!(clipboard.program, dir.join("xclip"));
    for text in ["some words", ""] {
        clipboard.put(text).unwrap();
        assert_eq!(fs::read_to_string(dir.join("xclip-kept")).unwrap(), format!("-selection,clipboard,{text}"));
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// An `xclip` of the test's own, whose clipboard is a file beside it; without the file it fails to print.
fn xclip_with_a_file(dir: &Path) -> (SystemClipboard, PathBuf) {
    let (path, file) = (dir.join("xclip"), dir.join("held"));
    let held = file.display();
    fs::write(&path, format!("#!/bin/sh\nif [ \"$3\" = -o ]; then exec cat '{held}'; fi\ncat > '{held}'\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let found = SystemClipboard::on_a_desktop(|name| match name {
        "PATH" => Some(format!("{}:/usr/bin:/bin", dir.display()).into()),
        "DISPLAY" => Some(":0".into()),
        _ => None,
    });
    (found.unwrap(), file)
}

#[test]
fn a_text_is_taken_back_only_while_the_clipboard_holds_it() {
    let dir = folder("take-back");
    let (clipboard, file) = xclip_with_a_file(&dir);
    let held = || fs::read_to_string(&file).unwrap();
    let text = "a secret line ".repeat(900);
    clipboard.put(&text).unwrap();
    assert_eq!(held(), text);
    clipboard.take_back(&text).unwrap();
    assert_eq!(held(), "");

    for other in ["other words", &text[1..], &format!("{text}."), &"longer than a pipe takes ".repeat(20_000)] {
        fs::write(&file, other).unwrap();
        clipboard.take_back(&text).unwrap();
        assert!(held() == other, "what was copied since stays");
    }
    fs::remove_file(&file).unwrap();
    clipboard.take_back(&text).unwrap();
    assert!(!file.exists(), "a clipboard without text is left as it is");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_clipboard_that_cannot_be_looked_at_is_emptied() {
    struct Blind(std::cell::RefCell<String>);
    impl Clipboard for Blind {
        fn put(&self, text: &str) -> Result<()> {
            *self.0.borrow_mut() = text.to_owned();
            Ok(())
        }
        fn take_back(&self, _: &str) -> Result<()> {
            bail!("it does not say what it holds")
        }
    }
    let clipboard = Blind(std::cell::RefCell::new("a secret".into()));
    drop(TakenBack { clipboard: &clipboard, text: "a secret" });
    assert_eq!(*clipboard.0.borrow(), "");
}

#[test]
fn a_program_that_fails_or_does_not_end_is_an_error() {
    let started = Instant::now();
    let err = |program: &str, args: &[&str]| {
        run(Path::new(program), args, "some words", Duration::from_millis(300)).unwrap_err().to_string()
    };
    assert!(err("/bin/sh", &["-c", "cat > /dev/null; exit 3"]).contains("exit status: 3"));
    assert!(err("/bin/sh", &["-c", "exec sleep 20"]).contains("did not end within 300ms"));
    assert!(err("/no/such/program", &[]).contains("does not start"));
    let hangs = prints(Path::new("/bin/sh"), &["-c", "echo some words; exec sleep 20"], "some words\n", Duration::from_millis(300));
    assert!(hangs.unwrap_err().to_string().contains("did not end within 300ms"));
    assert!(started.elapsed() < LIMIT);
}
