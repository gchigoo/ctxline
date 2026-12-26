use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ctxline")
}

fn write_stdin_tolerating_broken_pipe(stdin: &mut impl Write, input: &[u8]) {
    if let Err(err) = stdin.write_all(input) {
        assert_eq!(
            std::io::ErrorKind::BrokenPipe,
            err.kind(),
            "unexpected stdin write error: {err}"
        );
    }
}

fn speed_cache_dir_name() -> String {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` has no preconditions.
        format!("ctxline-speed-{}", unsafe { libc::geteuid() })
    }
    #[cfg(not(unix))]
    {
        "ctxline-speed".to_string()
    }
}

fn run_with_stdin(args: &[&str], input: &[u8]) -> (i32, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .env_remove("NO_COLOR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn ctxline");

    if let Some(mut stdin) = child.stdin.take() {
        write_stdin_tolerating_broken_pipe(&mut stdin, input);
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
fn concatenated_json_objects_parse_first_value_from_single_write() {
    let input = b"{\"model\":{\"id\":\"a\"},\"context_window\":{\"used_percentage\":10,\"context_window_size\":100000}}\n{\"second\":2}\n";
    let (code, stdout, _) = run_with_stdin(&[], input);
    assert_eq!(0, code);
    let line = stdout.trim();
    assert!(line.contains("ctx 10%"), "unexpected output: {line:?}");
    assert!(line.contains("10K/100K"), "unexpected output: {line:?}");
    assert!(!line.contains("no status json"));
}

#[cfg(unix)]
#[test]
fn unix_stdin_handles_nonblocking_pipe_with_delayed_data() {
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid array of two descriptors.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    assert_eq!(0, rc);
    // SAFETY: `pipe` initialized both descriptors and ownership moves into `OwnedFd`.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: `pipe` initialized both descriptors and ownership moves into `OwnedFd`.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    // SAFETY: `read_fd` is a live descriptor.
    let flags = unsafe { libc::fcntl(read_fd.as_raw_fd(), libc::F_GETFL) };
    assert!(flags >= 0);
    // SAFETY: `read_fd` is a live descriptor.
    let rc = unsafe { libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
    assert_eq!(0, rc);

    let child = Command::new(bin())
        .stdin(Stdio::from(read_fd))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ctxline");

    let payload = br#"{"model":{"id":"deepseek-v4-pro[1m]"},"context_window":{"used_percentage":38.2,"total_input_tokens":380000,"total_output_tokens":2000,"context_window_size":1000000}}"#;
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut written = 0_usize;
        while written < payload.len() {
            // SAFETY: the remaining payload is valid and `write_fd` is live.
            let n = unsafe {
                libc::write(
                    write_fd.as_raw_fd(),
                    payload[written..].as_ptr().cast::<libc::c_void>(),
                    payload.len() - written,
                )
            };
            assert!(n > 0);
            written += usize::try_from(n).unwrap();
        }
    });

    let output = child.wait_with_output().expect("wait ctxline");
    writer.join().expect("writer thread");
    assert_eq!(0, output.status.code().unwrap_or(-1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("382K/1.0M"),
        "unexpected stdout: {stdout:?}"
    );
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

fn run_with_stdin_env(
    args: &[&str],
    input: &[u8],
    envs: &[(&str, &std::ffi::OsStr)],
) -> (i32, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .env_remove("NO_COLOR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn ctxline");

    if let Some(mut stdin) = child.stdin.take() {
        write_stdin_tolerating_broken_pipe(&mut stdin, input);
    }

    let output = child.wait_with_output().expect("wait ctxline");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[cfg(unix)]
fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().create(path)
}

struct CliTempDirGuard(std::path::PathBuf);

impl CliTempDirGuard {
    fn new(label: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut attempts = 0_u32;
        loop {
            let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "ctxline-cli-test-{label}-{}-{seq}-{nanos}-{attempts}",
                std::process::id()
            ));
            match create_private_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempts < 100 => {
                    attempts += 1;
                }
                Err(err) => panic!("create isolated temp dir: {err}"),
            }
        }
    }
}

impl Drop for CliTempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn speed_flag_reports_tok_per_sec_across_invocations() {
    let temp = CliTempDirGuard::new("speed");
    let temp_os = temp.0.as_os_str();
    let envs = [("TMPDIR", temp_os), ("TEMP", temp_os), ("TMP", temp_os)];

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
    let (code, first_out, _) =
        run_with_stdin_env(&["--speed"], first.to_string().as_bytes(), &envs);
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
    let (code, second_out, _) =
        run_with_stdin_env(&["--speed"], second.to_string().as_bytes(), &envs);
    assert_eq!(0, code);
    assert!(
        second_out.contains("tok/s"),
        "expected tok/s in output, got: {second_out:?}"
    );

    // Subsequent identical idle invocations must preserve tok/s without rewriting the cache file.
    let cache_dir = temp.0.join(speed_cache_dir_name());
    let json_files: Vec<_> = std::fs::read_dir(&cache_dir)
        .expect("read isolated speed cache dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    assert_eq!(1, json_files.len());
    let before_bytes = std::fs::read(&json_files[0]).expect("read seeded cache");

    std::thread::sleep(std::time::Duration::from_millis(20));
    let (code, third_out, _) =
        run_with_stdin_env(&["--speed"], second.to_string().as_bytes(), &envs);
    assert_eq!(0, code);
    assert!(third_out.contains("tok/s"));
    let after_bytes = std::fs::read(&json_files[0]).expect("read cache after idle tick");
    assert_eq!(before_bytes, after_bytes);
}
