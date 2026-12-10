use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ctxline")
}

fn run_with_stdin(args: &[&str], input: &[u8]) -> (i32, String, String) {
    let mut child = Command::new(bin())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ctxline");

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input).expect("write stdin");
    }

    let output = child.wait_with_output().expect("wait ctxline");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn help_and_version_flags_work() {
    let (code, stdout, _) = run_with_stdin(&["--help"], b"");
    assert_eq!(0, code);
    assert!(stdout.contains("Usage: ctxline"));

    let (code, stdout, _) = run_with_stdin(&["--version"], b"");
    assert_eq!(0, code);
    assert_eq!(
        format!("ctxline {}", env!("CARGO_PKG_VERSION")),
        stdout.trim()
    );

    let (code, _, stderr) = run_with_stdin(&["--invalid-flag"], b"");
    assert_eq!(2, code);
    assert!(stderr.contains("unknown argument"));
}

#[test]
fn claude_code_payload_with_leading_whitespace_and_bom() {
    let mut input = vec![0xEF, 0xBB, 0xBF];
    input.extend_from_slice(
        br#"   {"model":{"id":"deepseek-v4-pro[1m]"},"context_window":{"used_percentage":38.2,"total_input_tokens":380000,"total_output_tokens":2000,"context_window_size":1000000}}"#,
    );
    let (code, stdout, _) = run_with_stdin(&[], &input);
    assert_eq!(0, code);
    let line = stdout.trim();
    assert_eq!(
        "deepseek-v4-pro[1m] │ ctx 38.2% │ 382K/1.0M │ ███████░░░░░░░░░░░",
        line
    );
}

#[test]
fn claude_code_null_percentage_does_not_discard_valid_counts() {
    let input = br#"{"model":{"id":"claude-sonnet-4"},"context_window":{"used_percentage":null,"total_input_tokens":40000,"total_output_tokens":10000,"context_window_size":200000,"current_usage":null}}"#;
    let (code, stdout, _) = run_with_stdin(&[], input);
    assert_eq!(0, code);
    let line = stdout.trim();
    assert!(line.contains("claude-sonnet-4"));
    assert!(line.contains("ctx 25%"));
    assert!(line.contains("50K/200K"));
}

#[test]
fn utf8_model_name_is_not_corrupted() {
    let input = "{\"model\":{\"display_name\":\"中文模型—Pro\"},\"context_window\":{\"used_percentage\":10,\"context_window_size\":100000}}".as_bytes();
    let (code, stdout, _) = run_with_stdin(&[], input);
    assert_eq!(0, code);
    assert!(stdout.starts_with("中文模型—Pro │ ctx 10% │ 10K/100K"));
}

#[test]
fn antigravity_payload_renders_enhanced_status_line() {
    let input = br#"{
        "product": "antigravity",
        "model": {"id": "Gemini 4 Argon (Medium)", "display_name": "Gemini 4 Argon (Medium)", "effort": "medium"},
        "context_window": {
            "total_input_tokens": 88244,
            "total_output_tokens": 61074,
            "context_window_size": 1048576,
            "used_percentage": 14.24
        },
        "agent_state": "idle",
        "cycle_mode": "plan",
        "vcs": {"type": "git", "branch": "main", "dirty": true},
        "sandbox": {"enabled": true},
        "artifact_count": 2,
        "task_count": 1,
        "quota": {
            "gemini-weekly": {"remaining_fraction": 0.9378, "reset_in_seconds": 560580}
        },
        "cost": {"total_usd": 0.4213, "estimated": false}
    }"#;

    let (code, stdout, _) = run_with_stdin(&[], input);
    assert_eq!(0, code);
    let line = stdout.trim();
    assert!(line.contains("READY"));
    assert!(line.contains("Gemini 4 Argon (Medium)"));
    assert!(line.contains("ctx 14.2%"));
    assert!(line.contains("149.3K/1.0M"));
    assert!(line.contains("main*"));
    assert!(line.contains("plan · sandbox"));
    assert!(line.contains("quota 94% (6d11h)"));
    assert!(line.contains("tasks 1 · art 2"));
    assert!(line.contains("$0.42"));

    let (code, compact_out, _) = run_with_stdin(&["--compact"], input);
    assert_eq!(0, code);
    let compact_line = compact_out.trim();
    assert!(compact_line.starts_with("Gemini 4 Argon (Medium) │ ctx 14.2% │ 149.3K/1.0M"));
    assert!(!compact_line.contains("READY"));

    let (code, two_line_out, _) = run_with_stdin(&["--layout", "two-line", "--color"], input);
    assert_eq!(0, code);
    let lines: Vec<&str> = two_line_out.lines().collect();
    assert_eq!(2, lines.len());
    assert!(lines[0].contains("READY"));
    assert!(lines[0].contains("\x1b["));
    assert!(lines[1].contains("ctx 14.2%"));
}

#[test]
fn emits_output_without_stdin_eof_even_with_leading_spaces() {
    let mut child = Command::new(bin())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ctxline");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");

    stdin.write_all(b"  \n").expect("write leading whitespace");
    stdin.flush().expect("flush whitespace");
    stdin
        .write_all(br#"{"model":{"id":"deepseek-v4-pro[1m]"},"context_window":{"used_percentage":38.2,"total_input_tokens":380000,"total_output_tokens":2000,"context_window_size":1000000}}"#)
        .expect("write json");
    stdin.flush().expect("flush json");

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read stdout line");
    assert!(line.contains("382K/1.0M"));

    drop(stdin);
    let status = child.wait().expect("wait child");
    assert!(status.success());
}

#[test]
fn oversized_stdin_falls_back_cleanly() {
    let mut payload = Vec::with_capacity(300 * 1024);
    payload.extend_from_slice(br#"{"padding":""#);
    payload.resize(280 * 1024, b'a');
    payload.extend_from_slice(br#""}"#);

    let (code, stdout, _) = run_with_stdin(&[], &payload);
    assert_eq!(0, code);
    assert_eq!("ctxline │ no status json", stdout.trim());
}

#[test]
fn antigravity_multiturn_keeps_percent_and_tokens_consistent() {
    let input = br#"{
        "product": "antigravity",
        "model": {"id": "Gemini 4 Neon (XHigh)", "display_name": "Gemini 4 Neon (XHigh)"},
        "agent_state": "working",
        "cycle_mode": "auto",
        "context_window": {
            "total_input_tokens": 500000,
            "total_output_tokens": 53800,
            "context_window_size": 1048576,
            "used_percentage": 25.0,
            "current_usage": {
                "input_tokens": 180000,
                "output_tokens": 2000,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 82000
            }
        }
    }"#;

    let (code, stdout, _) = run_with_stdin(&[], input);
    assert_eq!(0, code);
    let line = stdout.trim();
    assert!(line.contains("ctx 25%"));
    assert!(line.contains("262K/1.0M"));
    assert!(!line.contains("553.8K"));
}

#[test]
fn speed_flag_reports_tok_per_sec_across_invocations() {
    let session = format!("ctxline-cli-speed-{}", std::process::id());
    let first = serde_json::json!({
        "product": "antigravity",
        "conversation_id": session,
        "model": {"id": "Gemini 4 Neon (XHigh)", "display_name": "Gemini 4 Neon (XHigh)"},
        "agent_state": "working",
        "context_window": {
            "total_input_tokens": 100_000,
            "total_output_tokens": 1_000,
            "context_window_size": 1_000_000,
            "used_percentage": 10.0
        }
    });
    let (code, first_out, _) = run_with_stdin(&["--speed"], first.to_string().as_bytes());
    assert_eq!(0, code);
    assert!(!first_out.contains("tok/s"));

    std::thread::sleep(std::time::Duration::from_millis(600));

    let second = serde_json::json!({
        "product": "antigravity",
        "conversation_id": session,
        "model": {"id": "Gemini 4 Neon (XHigh)", "display_name": "Gemini 4 Neon (XHigh)"},
        "agent_state": "idle",
        "context_window": {
            "total_input_tokens": 100_000,
            "total_output_tokens": 1_060,
            "context_window_size": 1_000_000,
            "used_percentage": 10.0
        }
    });
    let (code, second_out, _) = run_with_stdin(&["--speed"], second.to_string().as_bytes());
    assert_eq!(0, code);
    assert!(
        second_out.contains("tok/s"),
        "expected tok/s in output, got: {second_out:?}"
    );
}
