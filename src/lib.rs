pub mod format;
pub mod models;
pub mod speed;
pub mod status;
pub mod stdin;
pub mod transcript;

use models::context_window_for_model_candidates;
use speed::{SpeedConfig, update_speed_for_status};
use status::{AntigravityInfo, Product, StatusError, parse_status_input};
use std::path::Path;
use transcript::{EstimateOptions, estimate_from_jsonl_file};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const NO_STATUS_LINE: &str = "ctxline │ no status json";
pub const FALLBACK_MODEL: &str = "ctxline";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Native,
    Transcript,
    Fallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMode {
    #[default]
    Never,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderMode {
    #[default]
    Auto,
    Compact,
    Antigravity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutMode {
    #[default]
    Single,
    TwoLine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub max_stdin_bytes: usize,
    pub max_transcript_bytes: usize,
    pub transcript_bytes_per_token: usize,
    pub bar_width: usize,
    pub color_mode: ColorMode,
    pub render_mode: RenderMode,
    pub layout_mode: LayoutMode,
    pub show_speed: bool,
    pub speed_window_secs: Option<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_stdin_bytes: 256 * 1024,
            max_transcript_bytes: 4 * 1024 * 1024,
            transcript_bytes_per_token: 3,
            bar_width: 18,
            color_mode: ColorMode::Never,
            render_mode: RenderMode::Auto,
            layout_mode: LayoutMode::Single,
            show_speed: false,
            speed_window_secs: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextUsage {
    pub product: Product,
    pub model: String,
    pub used_tokens: u64,
    pub max_tokens: u64,
    pub percent: f64,
    pub mode: Mode,
    pub speed_tok_per_sec: Option<f64>,
    pub antigravity: AntigravityInfo,
}

pub fn context_usage_from_status_json(
    input: &[u8],
    options: &Options,
) -> Result<ContextUsage, StatusError> {
    let status = parse_status_input(input)?;
    let product = status.product;
    let model = status
        .preferred_model_name()
        .map_or_else(|| FALLBACK_MODEL.to_string(), ToOwned::to_owned);
    let max_tokens = status.context_window_size.unwrap_or_else(|| {
        context_window_for_model_candidates(
            status.model_id.as_deref(),
            status.model_display_name.as_deref(),
        )
    });
    let native_usage = if status.invalid_context_window {
        None
    } else {
        resolve_native_usage(&status, max_tokens)
    };
    let speed_tok_per_sec = if options.show_speed {
        update_speed_for_status(
            &status,
            SpeedConfig {
                window_secs: options.speed_window_secs,
            },
        )
    } else {
        None
    };
    let antigravity = status.antigravity;

    if let Some((used_tokens, percent)) = native_usage {
        return Ok(ContextUsage {
            product,
            model,
            used_tokens,
            max_tokens,
            percent,
            mode: Mode::Native,
            speed_tok_per_sec,
            antigravity,
        });
    }

    if let Some(path) = status.transcript_path {
        let used_tokens = estimate_from_jsonl_file(
            Path::new(&path),
            EstimateOptions {
                max_transcript_bytes: options.max_transcript_bytes,
                transcript_bytes_per_token: options.transcript_bytes_per_token,
            },
        );
        return Ok(ContextUsage {
            product,
            model,
            used_tokens,
            max_tokens,
            percent: estimate_percent(used_tokens, max_tokens),
            mode: Mode::Transcript,
            speed_tok_per_sec,
            antigravity,
        });
    }

    Ok(ContextUsage {
        product,
        model,
        used_tokens: 0,
        max_tokens,
        percent: 0.0,
        mode: Mode::Fallback,
        speed_tok_per_sec,
        antigravity,
    })
}

/// Maximum percentage-point divergence allowed between a candidate token count
/// and the host's authoritative `used_percentage` before treating the count as
/// a different metric (such as cumulative multi-turn session totals).
const PERCENT_MATCH_TOLERANCE: f64 = 0.6;

fn resolve_native_usage(status: &status::StatusInfo, max_tokens: u64) -> Option<(u64, f64)> {
    let total_present = status.total_input_tokens.is_some() || status.total_output_tokens.is_some();
    let total_raw = if total_present {
        let input_tokens = status.total_input_tokens.unwrap_or(0);
        let output_tokens = status.total_output_tokens.unwrap_or(0);
        input_tokens.checked_add(output_tokens)
    } else {
        None
    };
    if total_present && total_raw.is_none() {
        return None;
    }
    let total_sum = total_raw.filter(|&sum| sum <= max_tokens);

    let current_in = status
        .current_usage
        .as_ref()
        .and_then(status::CurrentUsage::context_tokens)
        .filter(|&sum| sum <= max_tokens);
    let current_all = status
        .current_usage
        .as_ref()
        .and_then(status::CurrentUsage::total_tokens)
        .filter(|&sum| sum <= max_tokens);

    if let Some(percent) = status.used_percentage {
        let mut best: Option<(u64, f64)> = None;
        for candidate in [current_in, current_all, total_sum].into_iter().flatten() {
            let diff = (estimate_percent(candidate, max_tokens) - percent).abs();
            if diff <= PERCENT_MATCH_TOLERANCE && best.is_none_or(|(_, best_diff)| diff < best_diff)
            {
                best = Some((candidate, diff));
            }
        }
        if let Some((tokens, _)) = best {
            return Some((tokens, percent));
        }
        return Some((estimate_tokens_from_percent(percent, max_tokens), percent));
    }

    if let Some(tokens) = current_in {
        return Some((tokens, estimate_percent(tokens, max_tokens)));
    }
    if let Some(tokens) = total_sum {
        return Some((tokens, estimate_percent(tokens, max_tokens)));
    }
    None
}

pub fn render_status_json(input: &[u8], options: &Options) -> String {
    context_usage_from_status_json(input, options).map_or_else(
        |_| NO_STATUS_LINE.to_string(),
        |usage| format::format_context_line(&usage, options),
    )
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn estimate_tokens_from_percent(percent: f64, max_tokens: u64) -> u64 {
    if max_tokens == 0 {
        return 0;
    }
    let clamped = format::clamp_percent(percent);
    ((clamped * max_tokens as f64) / 100.0).round() as u64
}

#[allow(clippy::cast_precision_loss)]
fn estimate_percent(used_tokens: u64, max_tokens: u64) -> f64 {
    if max_tokens == 0 {
        return 0.0;
    }
    (used_tokens as f64 / max_tokens as f64) * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(unix)]
    fn create_exclusive_temp_file(path: &Path) -> std::io::Result<fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }

    #[cfg(not(unix))]
    fn create_exclusive_temp_file(path: &Path) -> std::io::Result<fs::File> {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }

    struct TempFileGuard(PathBuf);

    impl TempFileGuard {
        fn new(label: &str, content: &str) -> Self {
            use std::io::Write;
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let mut attempts = 0_u32;
            loop {
                let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| duration.as_nanos());
                let path = std::env::temp_dir().join(format!(
                    "ctxline-lib-{label}-{}-{seq}-{nanos}-{attempts}.jsonl",
                    std::process::id()
                ));
                match create_exclusive_temp_file(&path) {
                    Ok(mut file) => {
                        file.write_all(content.as_bytes()).unwrap();
                        file.flush().unwrap();
                        return Self(path);
                    }
                    Err(err)
                        if err.kind() == std::io::ErrorKind::AlreadyExists && attempts < 100 =>
                    {
                        attempts += 1;
                    }
                    Err(err) => panic!("failed to create temp file: {err}"),
                }
            }
        }
    }

    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    #[test]
    fn native_context_usage_from_status_line() {
        let input = br#"{"model":{"id":"deepseek-v4-pro[1m]"},"context_window":{"used_percentage":38.2,"total_input_tokens":380000,"total_output_tokens":2000,"context_window_size":1000000}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!("deepseek-v4-pro[1m]", usage.model);
        assert_eq!(382_000, usage.used_tokens);
        assert_eq!(1_000_000, usage.max_tokens);
        assert!((usage.percent - 38.2).abs() < 0.0001);
    }

    #[test]
    fn derive_native_used_tokens_from_percentage() {
        let input = br#"{"model":{"display_name":"deepseek-v4-flash"},"context_window":{"used_percentage":25.0,"context_window_size":128000}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!("deepseek-v4-flash", usage.model);
        assert_eq!(32_000, usage.used_tokens);
        assert_eq!(128_000, usage.max_tokens);
        assert!((usage.percent - 25.0).abs() < 0.0001);
    }

    #[test]
    fn transcript_fallback_usage() {
        let tmp = TempFileGuard::new(
            "transcript",
            "{\"message\":{\"content\":\"hello world from transcript\"}}\n",
        );
        let payload = serde_json::json!({
            "model": {"id": "deepseek-v4-flash"},
            "transcript_path": tmp.0.to_string_lossy(),
        });
        let usage =
            context_usage_from_status_json(payload.to_string().as_bytes(), &Options::default())
                .unwrap();
        assert_eq!(Mode::Transcript, usage.mode);
        assert_eq!("deepseek-v4-flash", usage.model);
        assert_eq!(models::FLASH_WINDOW, usage.max_tokens);
        assert_eq!(9, usage.used_tokens);
        assert!(usage.percent > 0.0);
    }

    #[test]
    fn malformed_status_json_returns_error() {
        let err = context_usage_from_status_json(b"not json", &Options::default()).unwrap_err();
        assert_eq!(StatusError::InvalidPayload, err);
    }

    #[test]
    fn output_formatting_is_one_line_and_safe() {
        let usage = ContextUsage {
            product: Product::ClaudeCode,
            model: "deepseek-v4-flash".to_string(),
            used_tokens: 3_800,
            max_tokens: models::FLASH_WINDOW,
            percent: 2.5,
            mode: Mode::Transcript,
            speed_tok_per_sec: None,
            antigravity: AntigravityInfo::default(),
        };
        let line = format::format_context_line(&usage, &Options::default());
        assert!(!line.contains('\n'));
        assert!(line.starts_with("deepseek-v4-flash"));
        assert_eq!(18, line.matches('█').count() + line.matches('░').count());
    }

    #[test]
    fn invalid_native_fields_fall_back() {
        let input = br#"{"model":{"display_name":"deepseek-v4-flash"},"context_window":{"used_percentage":125.0,"context_window_size":128000}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Fallback, usage.mode);
        assert_eq!(0, usage.used_tokens);
        assert_eq!(128_000, usage.max_tokens);
    }

    #[test]
    fn overflowing_native_token_sum_is_ignored() {
        let input = br#"{"model":{"id":"deepseek-v4-flash"},"context_window":{"total_input_tokens":10000000000000000000,"total_output_tokens":10000000000000000000,"context_window_size":128000}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Fallback, usage.mode);
        assert_eq!(0, usage.used_tokens);
        assert_eq!(128_000, usage.max_tokens);
    }

    #[test]
    fn partially_invalid_native_token_fields_are_ignored() {
        let input = br#"{"model":{"id":"deepseek-v4-flash"},"context_window":{"total_input_tokens":1.5,"total_output_tokens":1,"context_window_size":128000}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Fallback, usage.mode);
        assert_eq!(0, usage.used_tokens);
        assert_eq!(128_000, usage.max_tokens);
    }

    #[test]
    fn large_native_integers_are_not_rounded_into_valid_usage() {
        let input = br#"{"model":{"id":"deepseek-v4-flash"},"context_window":{"total_input_tokens":9007199254740993,"context_window_size":9007199254740992}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Fallback, usage.mode);
        assert_eq!(0, usage.used_tokens);
        assert_eq!(128_000, usage.max_tokens);
    }

    #[test]
    fn native_counts_drive_used_tokens_when_percentage_is_also_present() {
        let input = br#"{"model":{"id":"deepseek-v4-flash"},"context_window":{"used_percentage":1.1,"total_input_tokens":1234,"context_window_size":128000}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!(1_234, usage.used_tokens);
        assert_eq!(128_000, usage.max_tokens);
        assert!((usage.percent - 1.1).abs() < 0.0001);
    }

    #[test]
    fn overflowing_native_token_sum_is_not_masked_by_valid_percentage() {
        let input = br#"{"model":{"id":"deepseek-v4-flash"},"context_window":{"used_percentage":1.0,"total_input_tokens":10000000000000000000,"total_output_tokens":10000000000000000000,"context_window_size":1000}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Fallback, usage.mode);
        assert_eq!(0, usage.used_tokens);
        assert_eq!(1_000, usage.max_tokens);
    }

    #[test]
    fn claude_code_cumulative_totals_past_window_reconcile_with_used_percentage() {
        let input = br#"{
            "model": {"id": "claude-sonnet-4"},
            "context_window": {
                "context_window_size": 200000,
                "used_percentage": 42.5,
                "total_input_tokens": 500000,
                "total_output_tokens": 25000,
                "current_usage": null
            }
        }"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!(200_000, usage.max_tokens);
        assert_eq!(85_000, usage.used_tokens);
        assert!((usage.percent - 42.5).abs() < 0.0001);
    }

    #[test]
    fn long_session_falls_back_to_current_usage_when_cumulative_totals_exceed_window() {
        let input = br#"{
            "model": {"id": "claude-sonnet-4"},
            "context_window": {
                "total_input_tokens": 500000,
                "total_output_tokens": 25000,
                "context_window_size": 200000,
                "used_percentage": 42.5,
                "current_usage": {
                    "input_tokens": 50000,
                    "cache_creation_input_tokens": 5000,
                    "cache_read_input_tokens": 30000
                }
            }
        }"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!(85_000, usage.used_tokens);
        assert_eq!(200_000, usage.max_tokens);
        assert!((usage.percent - 42.5).abs() < 0.0001);
    }

    #[test]
    fn model_id_infers_window_even_when_display_name_is_friendly() {
        let input = br#"{"model":{"id":"deepseek-v4-pro[1m]","display_name":"DeepSeek Pro"},"context_window":{"used_percentage":50.0}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!("DeepSeek Pro", usage.model);
        assert_eq!(1_000_000, usage.max_tokens);
        assert_eq!(500_000, usage.used_tokens);
    }

    #[test]
    fn antigravity_unknown_zero_window_infers_from_gemini_model() {
        let input = br#"{
            "product": "antigravity",
            "model": {"id": "Gemini 4 Argon (Medium)", "display_name": "Gemini 4 Argon (Medium)"},
            "context_window": {
                "total_input_tokens": 50000,
                "total_output_tokens": 10000,
                "context_window_size": 0,
                "used_percentage": 6.0
            }
        }"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Product::Antigravity, usage.product);
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!(60_000, usage.used_tokens);
        assert_eq!(1_000_000, usage.max_tokens);
    }

    #[test]
    fn prefers_current_usage_over_divergent_cumulative_totals() {
        let input = br#"{
            "product": "antigravity",
            "model": {"id": "Gemini 4 Neon (XHigh)", "display_name": "Gemini 4 Neon (XHigh)"},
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
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!(262_000, usage.used_tokens);
        assert_eq!(1_048_576, usage.max_tokens);
        assert!((usage.percent - 25.0).abs() < 0.0001);
    }

    #[test]
    fn derives_tokens_from_used_percentage_when_cumulative_totals_diverge_without_current_usage() {
        let input = br#"{
            "product": "antigravity",
            "model": {"id": "Gemini 4 Neon (XHigh)", "display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "total_input_tokens": 500000,
                "total_output_tokens": 53800,
                "context_window_size": 1048576,
                "used_percentage": 25.0,
                "current_usage": null
            }
        }"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!(262_144, usage.used_tokens);
        assert_eq!(1_048_576, usage.max_tokens);
        assert!((usage.percent - 25.0).abs() < 0.0001);
    }

    #[test]
    fn antigravity_long_session_past_window_cumulative_still_uses_percentage_when_current_null() {
        let input = br#"{
            "product": "antigravity",
            "model": {"id": "Gemini 4 Neon (XHigh)", "display_name": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "total_input_tokens": 1400000,
                "total_output_tokens": 120000,
                "context_window_size": 1048576,
                "used_percentage": 35.0,
                "current_usage": null
            }
        }"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!(367_002, usage.used_tokens);
        assert!((usage.percent - 35.0).abs() < 0.0001);
    }

    #[test]
    fn post_compact_zero_percent_does_not_adopt_small_cumulative_totals() {
        let input = br#"{
            "product": "antigravity",
            "model": {"id": "Gemini 4 Neon (XHigh)"},
            "context_window": {
                "total_input_tokens": 15000,
                "total_output_tokens": 0,
                "context_window_size": 1048576,
                "used_percentage": 0.0,
                "current_usage": null
            }
        }"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(Mode::Native, usage.mode);
        assert_eq!(0, usage.used_tokens);
        assert!((usage.percent - 0.0).abs() < 0.0001);
    }

    #[test]
    fn percent_token_derivation_avoids_ieee754_floor_off_by_one() {
        let input = br#"{"model":{"id":"deepseek-v4-pro[1m]"},"context_window":{"used_percentage":14.2,"context_window_size":1000000}}"#;
        let usage = context_usage_from_status_json(input, &Options::default()).unwrap();
        assert_eq!(142_000, usage.used_tokens);
    }
}
