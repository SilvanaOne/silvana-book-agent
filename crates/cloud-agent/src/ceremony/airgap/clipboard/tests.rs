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
    let script = MAC_SCRIPT.replace("$.NSPasteboard.generalPasteboard", &named);
    assert!(script.contains(&named) && !script.contains("generalPasteboard"), "a test never uses the person's own");
    let osascript = SystemClipboard::find().unwrap().program;
    let put = |text: &str| run(&osascript, &["-l", "JavaScript", "-e", &script], text, LIMIT).unwrap();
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

#[test]
fn a_program_that_fails_or_does_not_end_is_an_error() {
    let started = Instant::now();
    let err = |program: &str, args: &[&str]| {
        run(Path::new(program), args, "some words", Duration::from_millis(300)).unwrap_err().to_string()
    };
    assert!(err("/bin/sh", &["-c", "cat > /dev/null; exit 3"]).contains("exit status: 3"));
    assert!(err("/bin/sh", &["-c", "exec sleep 20"]).contains("did not end within 300ms"));
    assert!(err("/no/such/program", &[]).contains("does not start"));
    assert!(started.elapsed() < LIMIT);
}
