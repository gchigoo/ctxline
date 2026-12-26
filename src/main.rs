use ctxline::stdin::read_bounded_from_stdin;
use ctxline::{
    ColorMode, LayoutMode, NO_STATUS_LINE, Options, RenderMode, VERSION, render_status_json,
};
use std::env;
use std::ffi::OsString;
use std::io::{self, ErrorKind, Write};
use std::process::ExitCode;

const USAGE_TEXT: &str = "Usage: ctxline [OPTIONS]\n\n\
Reads Claude Code or Google Antigravity CLI status JSON from stdin and prints a compact status line.\n\n\
Options:\n\
  -h, --help                 show usage and exit 0\n\
  -V, --version              print `ctxline <version>` and exit 0\n\
      --mode <MODE>          output mode: auto (default), compact, antigravity\n\
      --compact              alias for `--mode compact`\n\
      --antigravity          alias for `--mode antigravity`\n\
      --layout <LAYOUT>      Antigravity layout: single (default), two-line\n\
      --color[=<WHEN>]       ANSI colors: always or never (default: never; respects NO_COLOR)\n\
      --no-color             disable ANSI colors\n\
      --bar-width <N>        progress bar width in cells (4..=64, default: 18)\n\
      --speed                show estimated output token throughput (tok/s) via local temp cache\n\
      --speed-window <SECS>  enable speed with rolling window in seconds (5..=3600)\n\n\
Examples:\n\
  printf '{\"context_window\":{...}}' | ctxline\n\
  ctxline --color --speed --layout single < agy-status.json\n\
  ctxline --help\n\
  ctxline --version";

#[derive(Debug)]
enum CliAction {
    Run(Options),
    PrintAndExit(String),
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let no_color_env = env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());

    let action = match parse_args(&args, no_color_env) {
        Ok(action) => action,
        Err(msg) => {
            let _ = writeln!(io::stderr().lock(), "ctxline: {msg}\n\n{USAGE_TEXT}");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::PrintAndExit(text) => write_stdout_line(&text),
        CliAction::Run(options) => {
            let line = read_bounded_from_stdin(options.max_stdin_bytes).map_or_else(
                |_| NO_STATUS_LINE.to_string(),
                |input| render_status_json(&input, &options),
            );
            write_stdout_line(&line)
        }
    }
}

fn parse_args(args: &[OsString], no_color_env: bool) -> Result<CliAction, String> {
    let mut options = Options::default();
    let mut color_requested: Option<ColorMode> = None;
    let mut index = 0_usize;

    while index < args.len() {
        let Some(arg) = args[index].to_str() else {
            return Err("invalid non-UTF-8 command-line argument".to_string());
        };
        match arg {
            "-h" | "--help" => return Ok(CliAction::PrintAndExit(USAGE_TEXT.to_string())),
            "-V" | "--version" => {
                return Ok(CliAction::PrintAndExit(format!("ctxline {VERSION}")));
            }
            "--compact" => options.render_mode = RenderMode::Compact,
            "--antigravity" => options.render_mode = RenderMode::Antigravity,
            "--color" => color_requested = Some(ColorMode::Always),
            "--no-color" => color_requested = Some(ColorMode::Never),
            "--speed" => options.show_speed = true,
            "--speed-window" => {
                index += 1;
                let value = next_arg_value(args, index, "--speed-window")?;
                options.show_speed = true;
                options.speed_window_secs = Some(parse_speed_window(value)?);
            }
            "--mode" => {
                index += 1;
                let value = next_arg_value(args, index, "--mode")?;
                options.render_mode = parse_render_mode(value)?;
            }
            "--layout" => {
                index += 1;
                let value = next_arg_value(args, index, "--layout")?;
                options.layout_mode = parse_layout_mode(value)?;
            }
            "--bar-width" => {
                index += 1;
                let value = next_arg_value(args, index, "--bar-width")?;
                options.bar_width = parse_bar_width(value)?;
            }
            _ if arg.starts_with("--mode=") => {
                options.render_mode = parse_render_mode(&arg["--mode=".len()..])?;
            }
            _ if arg.starts_with("--layout=") => {
                options.layout_mode = parse_layout_mode(&arg["--layout=".len()..])?;
            }
            _ if arg.starts_with("--color=") => {
                color_requested = Some(parse_color_mode(&arg["--color=".len()..])?);
            }
            _ if arg.starts_with("--bar-width=") => {
                options.bar_width = parse_bar_width(&arg["--bar-width=".len()..])?;
            }
            _ if arg.starts_with("--speed-window=") => {
                options.show_speed = true;
                options.speed_window_secs =
                    Some(parse_speed_window(&arg["--speed-window=".len()..])?);
            }
            other => {
                return Err(format!(
                    "unknown argument: {}",
                    sanitize_cli_arg_for_error(other)
                ));
            }
        }
        index += 1;
    }

    options.color_mode = match color_requested {
        Some(ColorMode::Always) if !no_color_env => ColorMode::Always,
        _ => ColorMode::Never,
    };

    Ok(CliAction::Run(options))
}

fn next_arg_value<'a>(args: &'a [OsString], index: usize, flag: &str) -> Result<&'a str, String> {
    args.get(index)
        .and_then(|v| v.to_str())
        .ok_or_else(|| format!("missing value for {flag}"))
}

const MAX_CLI_ARG_ERROR_CHARS: usize = 64;

fn sanitize_cli_arg_for_error(raw: &str) -> String {
    let mut out = String::new();
    for (index, ch) in raw.chars().enumerate() {
        if index >= MAX_CLI_ARG_ERROR_CHARS {
            out.push('…');
            break;
        }
        out.push(if ch.is_control() || is_unsafe_cli_format_char(ch) {
            '?'
        } else {
            ch
        });
    }
    out
}

fn is_unsafe_cli_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn parse_render_mode(value: &str) -> Result<RenderMode, String> {
    match value {
        "auto" => Ok(RenderMode::Auto),
        "compact" => Ok(RenderMode::Compact),
        "antigravity" => Ok(RenderMode::Antigravity),
        other => Err(format!(
            "invalid mode '{}' (expected: auto, compact, antigravity)",
            sanitize_cli_arg_for_error(other)
        )),
    }
}

fn parse_layout_mode(value: &str) -> Result<LayoutMode, String> {
    match value {
        "single" => Ok(LayoutMode::Single),
        "two-line" => Ok(LayoutMode::TwoLine),
        other => Err(format!(
            "invalid layout '{}' (expected: single, two-line)",
            sanitize_cli_arg_for_error(other)
        )),
    }
}

fn parse_color_mode(value: &str) -> Result<ColorMode, String> {
    match value {
        "always" => Ok(ColorMode::Always),
        "never" => Ok(ColorMode::Never),
        other => Err(format!(
            "invalid color mode '{}' (expected: always, never)",
            sanitize_cli_arg_for_error(other)
        )),
    }
}

fn parse_bar_width(value: &str) -> Result<usize, String> {
    let parsed: usize = value.parse().map_err(|_| {
        format!(
            "invalid bar width '{}' (expected integer 4..=64)",
            sanitize_cli_arg_for_error(value)
        )
    })?;
    if !(4..=64).contains(&parsed) {
        return Err(format!(
            "bar width {parsed} out of range (expected integer 4..=64)"
        ));
    }
    Ok(parsed)
}

fn parse_speed_window(value: &str) -> Result<u64, String> {
    let parsed: u64 = value.parse().map_err(|_| {
        format!(
            "invalid speed window '{}' (expected integer 5..=3600)",
            sanitize_cli_arg_for_error(value)
        )
    })?;
    if !(5..=3_600).contains(&parsed) {
        return Err(format!(
            "speed window {parsed} out of range (expected integer 5..=3600)"
        ));
    }
    Ok(parsed)
}

fn write_stdout_line(text: &str) -> ExitCode {
    let mut stdout = io::stdout().lock();
    write_stdout_line_with(&mut stdout, text, |msg| {
        let _ = writeln!(io::stderr().lock(), "{msg}");
    })
}

fn write_stdout_line_with<W: Write, F: FnOnce(&str)>(
    stdout: &mut W,
    text: &str,
    report_err: F,
) -> ExitCode {
    match writeln!(stdout, "{text}").and_then(|()| stdout.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if is_benign_stdout_error(&err) => ExitCode::SUCCESS,
        Err(err) => {
            report_err(&format!("ctxline: stdout write failed: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn is_benign_stdout_error(err: &io::Error) -> bool {
    err.kind() == ErrorKind::BrokenPipe || is_benign_windows_stdout_error(err)
}

#[cfg(windows)]
fn is_benign_windows_stdout_error(err: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED,
    };
    err.raw_os_error()
        .and_then(|c| u32::try_from(c).ok())
        .is_some_and(|code| {
            matches!(
                code,
                ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED
            )
        })
}

#[cfg(not(windows))]
fn is_benign_windows_stdout_error(_err: &io::Error) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingWriter {
        make_err: fn() -> io::Error,
    }

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err((self.make_err)())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_help_and_version_in_argument_order() {
        match parse_args(&os(&["--version", "--help"]), false).unwrap() {
            CliAction::PrintAndExit(text) => assert!(text.starts_with("ctxline ")),
            CliAction::Run(_) => panic!("expected version output"),
        }
        match parse_args(&os(&["-h", "--version"]), false).unwrap() {
            CliAction::PrintAndExit(text) => assert!(text.starts_with("Usage: ctxline")),
            CliAction::Run(_) => panic!("expected help output"),
        }
    }

    #[test]
    fn parses_antigravity_cli_flags_and_respects_no_color_env() {
        let CliAction::Run(opts) = parse_args(
            &os(&[
                "--antigravity",
                "--layout=two-line",
                "--color",
                "--bar-width",
                "12",
                "--speed-window=45",
            ]),
            false,
        )
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(RenderMode::Antigravity, opts.render_mode);
        assert_eq!(LayoutMode::TwoLine, opts.layout_mode);
        assert_eq!(ColorMode::Always, opts.color_mode);
        assert_eq!(12, opts.bar_width);
        assert!(opts.show_speed);
        assert_eq!(Some(45), opts.speed_window_secs);

        let CliAction::Run(muted) = parse_args(&os(&["--color", "--speed"]), true).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(ColorMode::Never, muted.color_mode);
        assert!(muted.show_speed);
        assert!(muted.speed_window_secs.is_none());
    }

    #[test]
    fn rejects_unknown_flags_and_invalid_values() {
        assert!(parse_args(&os(&["--bogus"]), false).is_err());
        assert!(parse_args(&os(&["--bar-width", "2"]), false).is_err());
        assert!(parse_args(&os(&["--mode", "invalid"]), false).is_err());
        assert!(parse_args(&os(&["--speed-window", "2"]), false).is_err());
    }

    #[test]
    fn invalid_argument_error_messages_sanitize_control_and_bidi_characters() {
        let err = parse_args(&os(&["--mode", "\x1b[31m\n\u{202e}bad"]), false).unwrap_err();
        assert!(!err.contains('\x1b'), "error contained raw ESC: {err:?}");
        assert!(!err.contains('\n'), "error contained raw newline: {err:?}");
        assert!(
            !err.contains('\r'),
            "error contained raw carriage return: {err:?}"
        );
        assert!(
            !err.contains('\u{202e}'),
            "error contained raw BiDi control: {err:?}"
        );
        assert!(err.contains("invalid mode"));

        let unknown = parse_args(&os(&["--\x1b[31m\n"]), false).unwrap_err();
        assert!(!unknown.contains('\x1b'));
        assert!(!unknown.contains('\n'));

        let bounded = parse_args(&os(&["--mode", &"a".repeat(200)]), false).unwrap_err();
        assert!(
            bounded.chars().count() < 150,
            "error not bounded: {bounded:?}"
        );
    }

    #[test]
    fn benign_stdout_pipe_errors_succeed_silently() {
        let mut broken = FailingWriter {
            make_err: || io::Error::new(ErrorKind::BrokenPipe, "pipe closed"),
        };
        let mut reported = String::new();
        let code = write_stdout_line_with(&mut broken, "hello", |msg| reported.push_str(msg));
        assert_eq!(ExitCode::SUCCESS, code);
        assert_eq!(reported, "");

        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED};
            assert!(is_benign_stdout_error(&io::Error::from_raw_os_error(
                i32::try_from(ERROR_NO_DATA).unwrap()
            )));
            assert!(is_benign_stdout_error(&io::Error::from_raw_os_error(
                i32::try_from(ERROR_PIPE_NOT_CONNECTED).unwrap()
            )));
        }
    }

    #[test]
    fn unexpected_stdout_errors_report_reason_and_fail() {
        let mut failing = FailingWriter {
            make_err: || io::Error::new(ErrorKind::PermissionDenied, "access denied"),
        };
        let mut reported = String::new();
        let code = write_stdout_line_with(&mut failing, "hello", |msg| reported.push_str(msg));
        assert_eq!(ExitCode::FAILURE, code);
        assert!(reported.contains("ctxline: stdout write failed:"));
        assert!(reported.contains("access denied"));
    }
}
