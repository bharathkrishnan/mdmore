use std::io::Write;
use std::process::{Command, Stdio};

fn stdin_run(args: &[&str], source: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mdmore"))
        .args(args)
        .env_remove("NO_COLOR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn redirected_output_is_rendered_and_has_no_ansi() {
    let output = stdin_run(&[], "# Heading\n\n**hello** `world`\n");
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("hello world"));
    assert!(!text.contains('\x1b'));
}

#[test]
fn color_is_explicitly_available_to_external_pagers() {
    let output = stdin_run(&["--color", "always", "--no-pager"], "# Heading\n");
    assert!(output.status.success());
    assert!(output.stdout.contains(&0x1b));
}

#[test]
fn plain_overrides_forced_colors_and_accepts_dash() {
    let output = stdin_run(&["--plain", "--color", "always", "-"], "**hello**");
    assert!(output.status.success());
    assert!(!output.stdout.contains(&0x1b));
}

#[test]
fn invalid_width_and_missing_files_fail_clearly() {
    let output = stdin_run(&["--width", "0"], "");
    assert!(!output.status.success());
    let output = Command::new(env!("CARGO_BIN_EXE_mdmore"))
        .arg("/nonexistent/mdmore-test-file.md")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("mdmore-test-file.md")
    );
}

#[test]
fn invalid_utf8_is_rejected() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mdmore"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&[0xff, 0xfe])
        .unwrap();
    assert!(!child.wait_with_output().unwrap().status.success());
}

#[test]
fn file_errors_cannot_inject_terminal_controls() {
    let output = Command::new(env!("CARGO_BIN_EXE_mdmore"))
        .arg("/nonexistent/mdmore-\x1b]52;c;payload\x07\n\u{009b}2J\u{202e}.md")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("mdmore-]52;c;payload2J.md"), "{error:?}");
    assert!(error.ends_with('\n'));
    assert!(
        !error
            .trim_end_matches('\n')
            .chars()
            .any(|c| c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
        "{error:?}"
    );
}

#[test]
fn malformed_markdown_does_not_panic() {
    // Regression inputs from upstream parser security reports (#1179).
    for source in ["- [o]:u\n \t", " \u{fffd} ![[] ]()]]"] {
        let output = stdin_run(&["--plain"], source);
        assert!(
            output.status.success(),
            "{source:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn explicit_color_always_overrides_no_color_environment() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mdmore"))
        .args(["--color", "always", "--no-pager"])
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"# Heading").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let ansi = String::from_utf8(output.stdout).unwrap();
    assert!(ansi.contains("38;5;14"), "{ansi:?}");
}

#[test]
fn heading_option_opens_the_requested_heading() {
    let output = stdin_run(
        &["--plain", "--heading", "Second"],
        "# First\n\nBefore\n\n## Second\n\nAfter\n",
    );
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("Before"));
    assert!(text.contains("Second"));
    assert!(text.contains("After"));
    let missing = stdin_run(&["--heading", "Missing"], "# First\n");
    assert!(!missing.status.success());
    assert!(
        String::from_utf8(missing.stderr)
            .unwrap()
            .contains("heading not found")
    );
}

#[test]
fn osc8_hyperlinks_follow_color_settings() {
    let md = "Visit [mdmore](https://github.com/bharathkrishnan/mdmore).\n";

    let colored = stdin_run(&["--color", "always", "--no-pager"], md);
    assert!(colored.status.success());
    let ansi = String::from_utf8(colored.stdout).unwrap();
    assert!(
        ansi.contains("\x1b]8;;https://github.com/bharathkrishnan/mdmore\x1b\\"),
        "{ansi:?}"
    );
    assert!(ansi.contains("\x1b]8;;\x1b\\"), "{ansi:?}");

    for args in [&[][..], &["--plain"][..], &["--color", "never"][..]] {
        let plain = stdin_run(args, md);
        assert!(plain.status.success());
        assert!(!plain.stdout.contains(&0x1b), "args={args:?}");
    }
}
