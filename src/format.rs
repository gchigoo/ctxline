use crate::status::{AntigravityInfo, CostInfo, Product, QuotaEntry, SubagentSummary, VcsInfo};
use crate::{ColorMode, ContextUsage, LayoutMode, Options, RenderMode};

const MAX_MODEL_TEXT_BYTES: usize = 64;
const MAX_BADGE_TEXT_BYTES: usize = 32;
const SEP_PLAIN: &str = " │ ";
const SEP_COLOR: &str = "\x1b[90m │ \x1b[0m";

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const FG_RED: &str = "\x1b[91m";
const FG_GREEN: &str = "\x1b[92m";
const FG_YELLOW: &str = "\x1b[93m";
const FG_BLUE: &str = "\x1b[94m";
const FG_MAGENTA: &str = "\x1b[95m";
const FG_CYAN: &str = "\x1b[96m";
const FG_WHITE: &str = "\x1b[97m";
const FG_GRAY: &str = "\x1b[90m";

pub fn format_context_line(usage: &ContextUsage, options: &Options) -> String {
    let use_antigravity = match options.render_mode {
        RenderMode::Antigravity => true,
        RenderMode::Compact => false,
        RenderMode::Auto => usage.product == Product::Antigravity,
    };

    if use_antigravity {
        format_antigravity_status(usage, options)
    } else {
        format_compact_status_line(
            &usage.model,
            usage.percent,
            usage.used_tokens,
            usage.max_tokens,
            options.bar_width,
            usage.speed_tok_per_sec,
            options.color_mode,
        )
    }
}

pub fn clamp_percent(raw: f64) -> f64 {
    if raw.is_nan() {
        return 0.0;
    }
    let clamped = raw.clamp(0.0, 100.0);
    if clamped == 0.0 { 0.0 } else { clamped }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn displayed_tenths(percent: f64) -> u64 {
    (clamp_percent(percent) * 10.0).round() as u64
}

pub fn format_percent(percent: f64) -> String {
    let tenths = displayed_tenths(percent);
    if tenths % 10 == 0 {
        format!("{}", tenths / 10)
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    }
}

pub fn format_tokens(token_count: u64) -> String {
    if token_count < 1_000 {
        return token_count.to_string();
    }
    if (999_950..1_000_000).contains(&token_count) {
        return "1.0M".to_string();
    }
    if token_count >= 1_000_000 {
        return format_with_unit(token_count, 1_000_000, "M", token_count == 1_000_000);
    }
    format_with_unit(token_count, 1_000, "K", token_count == 1_000)
}

#[allow(clippy::cast_precision_loss)]
fn format_with_unit(token_count: u64, unit: u64, suffix: &str, force_decimal: bool) -> String {
    let exact_units = token_count % unit == 0;
    if exact_units && !force_decimal {
        return format!("{}{}", token_count / unit, suffix);
    }
    format!("{:.1}{}", token_count as f64 / unit as f64, suffix)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
pub fn format_bar(percent: f64, width: usize) -> String {
    let display_percent = displayed_tenths(percent) as f64 / 10.0;
    let filled = ((display_percent * width as f64) / 100.0)
        .round()
        .clamp(0.0, width as f64) as usize;
    let mut bar = String::with_capacity(width * "█".len());
    for index in 0..width {
        if index < filled {
            bar.push('█');
        } else {
            bar.push('░');
        }
    }
    bar
}

pub fn format_status_line(
    model: &str,
    percent: f64,
    used_tokens: u64,
    max_tokens: u64,
    bar_width: usize,
) -> String {
    format_compact_status_line(
        model,
        percent,
        used_tokens,
        max_tokens,
        bar_width,
        None,
        ColorMode::Never,
    )
}

fn format_compact_status_line(
    model: &str,
    percent: f64,
    used_tokens: u64,
    max_tokens: u64,
    bar_width: usize,
    speed_tok_per_sec: Option<f64>,
    color_mode: ColorMode,
) -> String {
    let model_text = sanitize_model_text(model);
    let pct_text = format_percent(percent);
    let used_text = format_tokens(used_tokens);
    let max_text = format_tokens(max_tokens);
    let bar_text = format_bar(percent, bar_width);
    let speed_seg = speed_tok_per_sec.and_then(|rate| format_speed(rate, color_mode));

    if color_mode == ColorMode::Never {
        let base = format!("{model_text} │ ctx {pct_text}% │ {used_text}/{max_text} │ {bar_text}");
        return match speed_seg {
            Some(speed) => format!("{base}{SEP_PLAIN}{speed}"),
            None => base,
        };
    }

    let pct_color = usage_color(percent);
    let base = format!(
        "{FG_WHITE}{BOLD}{model_text}{RESET}{SEP_COLOR}ctx {pct_color}{pct_text}%{RESET}{SEP_COLOR}{used_text}/{max_text}{SEP_COLOR}{pct_color}{bar_text}{RESET}"
    );
    match speed_seg {
        Some(speed) => format!("{base}{SEP_COLOR}{speed}"),
        None => base,
    }
}

pub fn sanitize_model_text(model: &str) -> String {
    sanitize_utf8_text(model, MAX_MODEL_TEXT_BYTES)
}

fn sanitize_utf8_text(input: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_bytes));
    for ch in input.chars() {
        let safe_ch = if ch.is_control() || is_unsafe_unicode_format(ch) {
            '?'
        } else {
            ch
        };
        let needed = safe_ch.len_utf8();
        if out.len() + needed > max_bytes {
            break;
        }
        out.push(safe_ch);
    }
    out
}

fn is_unsafe_unicode_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub fn format_reset_duration(seconds: u64) -> String {
    if seconds == 0 {
        return "now".to_string();
    }
    if seconds < 60 {
        return "<1m".to_string();
    }
    let total_minutes = seconds / 60;
    let days = total_minutes / (24 * 60);
    let hours = (total_minutes % (24 * 60)) / 60;
    let minutes = total_minutes % 60;

    if days > 0 {
        if hours > 0 {
            format!("{days}d{hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if minutes > 0 {
            format!("{hours}h{minutes}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{minutes}m")
    }
}

fn format_antigravity_status(usage: &ContextUsage, options: &Options) -> String {
    let color = options.color_mode;
    let ag = &usage.antigravity;
    let width = ag.terminal_width;
    let bar_width = adaptive_bar_width(options.bar_width, width, options.layout_mode);

    let state_seg = ag
        .agent_state
        .as_deref()
        .map(|state| format_agent_state(state, color));
    let confirm_seg = ag
        .tool_confirmation_pending
        .then(|| paint("!CONFIRM", &format!("{FG_RED}{BOLD}"), color));
    let model_seg = format_antigravity_model(&usage.model, ag.model_effort.as_deref(), color);
    let vcs_seg = ag.vcs.as_ref().and_then(|vcs| format_vcs(vcs, color));
    let badge_seg = format_modes(ag, color);

    let pct_text = format_percent(usage.percent);
    let pct_color = usage_color(usage.percent);
    let ctx_seg = paint(&format!("ctx {pct_text}%"), pct_color, color);
    let tokens_seg = format!(
        "{}/{}",
        format_tokens(usage.used_tokens),
        format_tokens(usage.max_tokens)
    );
    let bar_seg = paint(&format_bar(usage.percent, bar_width), pct_color, color);

    let quota_seg = ag.quota.as_ref().and_then(|q| format_quota(q, color));
    let speed_seg = usage
        .speed_tok_per_sec
        .and_then(|rate| format_speed(rate, color));
    let activity_seg = format_activity(ag, color);
    let cost_seg = ag.cost.as_ref().and_then(|c| format_cost(c, color));

    match options.layout_mode {
        LayoutMode::Single => {
            let mut required = Vec::with_capacity(5);
            if let Some(s) = state_seg {
                required.push(s);
            }
            if let Some(c) = confirm_seg {
                required.push(c);
            }
            required.push(model_seg);
            required.push(ctx_seg);

            let mut optional = Vec::with_capacity(8);
            if width.is_none_or(|w| w >= 68) {
                optional.push(tokens_seg);
            }
            optional.push(bar_seg);
            optional.extend(
                [
                    badge_seg,
                    quota_seg,
                    speed_seg,
                    vcs_seg,
                    activity_seg,
                    cost_seg,
                ]
                .into_iter()
                .flatten(),
            );

            join_within_width(&required, &optional, width, color)
        }
        LayoutMode::TwoLine => {
            let mut line1_req = Vec::with_capacity(3);
            if let Some(s) = state_seg {
                line1_req.push(s);
            }
            if let Some(c) = confirm_seg {
                line1_req.push(c);
            }
            line1_req.push(model_seg);
            let line1_opt: Vec<String> = [badge_seg, vcs_seg].into_iter().flatten().collect();

            let mut line2_req = Vec::with_capacity(2);
            line2_req.push(ctx_seg);
            let mut line2_opt = Vec::with_capacity(6);
            if width.is_none_or(|w| w >= 55) {
                line2_opt.push(tokens_seg);
            }
            line2_opt.push(bar_seg);
            line2_opt.extend(
                [quota_seg, speed_seg, activity_seg, cost_seg]
                    .into_iter()
                    .flatten(),
            );

            let line1 = join_within_width(&line1_req, &line1_opt, width, color);
            let line2 = join_within_width(&line2_req, &line2_opt, width, color);
            format!("{line1}\n{line2}")
        }
    }
}

fn adaptive_bar_width(base: usize, terminal_width: Option<usize>, layout: LayoutMode) -> usize {
    let Some(w) = terminal_width else {
        return base;
    };
    match layout {
        LayoutMode::Single => {
            if w < 75 {
                base.min(8)
            } else if w < 105 {
                base.min(10)
            } else if w < 130 {
                base.min(12)
            } else {
                base
            }
        }
        LayoutMode::TwoLine => {
            if w < 70 {
                base.min(10)
            } else if w < 95 {
                base.min(14)
            } else {
                base
            }
        }
    }
}

fn format_agent_state(raw_state: &str, color: ColorMode) -> String {
    let (label, ansi) = match raw_state.to_ascii_lowercase().as_str() {
        "idle" => ("READY".to_string(), format!("{FG_GREEN}{BOLD}")),
        "thinking" => ("THINKING".to_string(), format!("{FG_YELLOW}{BOLD}")),
        "working" => ("WORKING".to_string(), format!("{FG_CYAN}{BOLD}")),
        "tool_use" => ("TOOL".to_string(), format!("{FG_MAGENTA}{BOLD}")),
        "reviewing" => ("REVIEW".to_string(), format!("{FG_YELLOW}{BOLD}")),
        "authenticating" => ("AUTH".to_string(), format!("{FG_YELLOW}{BOLD}")),
        "initializing" => ("INIT".to_string(), FG_GRAY.to_string()),
        "error" => ("ERROR".to_string(), format!("{FG_RED}{BOLD}")),
        _ => (
            sanitize_utf8_text(raw_state, 16).to_ascii_uppercase(),
            format!("{FG_WHITE}{BOLD}"),
        ),
    };
    paint(&label, &ansi, color)
}

fn format_antigravity_model(model: &str, effort: Option<&str>, color: ColorMode) -> String {
    let safe_model = sanitize_model_text(model);
    let label = match effort {
        Some(eff) => {
            let safe_eff = sanitize_utf8_text(eff, 16);
            if safe_eff.is_empty()
                || safe_model
                    .to_ascii_lowercase()
                    .contains(&safe_eff.to_ascii_lowercase())
            {
                safe_model
            } else {
                format!("{safe_model} [{safe_eff}]")
            }
        }
        None => safe_model,
    };
    paint(&label, &format!("{FG_WHITE}{BOLD}"), color)
}

fn format_vcs(vcs: &VcsInfo, color: ColorMode) -> Option<String> {
    let branch = vcs.branch.as_deref()?;
    let safe_branch = sanitize_utf8_text(branch, MAX_BADGE_TEXT_BYTES);
    if safe_branch.is_empty() {
        return None;
    }
    if vcs.dirty {
        if color == ColorMode::Always {
            Some(format!("{FG_RED}{safe_branch}{FG_YELLOW}*{RESET}"))
        } else {
            Some(format!("{safe_branch}*"))
        }
    } else {
        Some(paint(&safe_branch, FG_BLUE, color))
    }
}

fn format_modes(ag: &AntigravityInfo, color: ColorMode) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(cycle) = ag.cycle_mode.as_deref() {
        let safe = sanitize_utf8_text(cycle, 20);
        if !safe.is_empty() {
            parts.push(paint(&safe, FG_CYAN, color));
        }
    }
    if ag.sandbox_enabled == Some(true) {
        parts.push(paint("sandbox", FG_GREEN, color));
    }
    if let Some(vim) = ag.vim_mode.as_deref() {
        let safe = sanitize_utf8_text(vim, 16);
        if !safe.is_empty() {
            parts.push(paint(&safe, FG_MAGENTA, color));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn format_quota(quota: &QuotaEntry, color: ColorMode) -> Option<String> {
    let (core, ansi) = if let Some(frac) = quota.remaining_fraction {
        let pct_int = clamp_percent(frac * 100.0).round() as u64;
        let c = if pct_int < 15 {
            FG_RED
        } else if pct_int <= 40 {
            FG_YELLOW
        } else {
            FG_GREEN
        };
        (format!("quota {pct_int}%"), c)
    } else {
        let amount = quota.remaining_amount?;
        if !amount.is_finite() || !(0.0..=1_000_000_000.0).contains(&amount) {
            return None;
        }
        (format!("quota {amount:.0}"), FG_CYAN)
    };

    let full = match quota.reset_in_seconds {
        Some(secs) => format!("{core} ({})", format_reset_duration(secs)),
        None => core,
    };
    Some(paint(&full, ansi, color))
}

fn format_activity(ag: &AntigravityInfo, color: ColorMode) -> Option<String> {
    let mut items = Vec::new();
    if let Some(sub) = format_subagents(ag.subagents) {
        items.push(sub);
    }
    if ag.task_count > 0 {
        items.push(format!("tasks {}", ag.task_count));
    }
    if ag.artifact_count > 0 {
        items.push(format!("art {}", ag.artifact_count));
    }
    if ag.pending_input_count > 0 {
        items.push(format!("queued {}", ag.pending_input_count));
    }
    if items.is_empty() {
        None
    } else {
        Some(paint(&items.join(" · "), FG_WHITE, color))
    }
}

fn format_subagents(sub: SubagentSummary) -> Option<String> {
    if sub.total == 0 {
        return None;
    }
    if sub.running > 0 {
        Some(format!("sub {}/{}", sub.running, sub.total))
    } else {
        Some(format!("sub {}", sub.total))
    }
}

fn format_cost(cost: &CostInfo, color: ColorMode) -> Option<String> {
    if cost.total_usd <= 0.0 || !cost.total_usd.is_finite() || cost.total_usd > 1_000_000.0 {
        return None;
    }
    let prefix = if cost.estimated { "~" } else { "" };
    let text = if cost.total_usd < 0.01 {
        format!("{prefix}<$0.01")
    } else {
        format!("{prefix}${:.2}", cost.total_usd)
    };
    Some(paint(&text, FG_GRAY, color))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn format_speed_value(tok_per_sec: f64) -> Option<String> {
    if !tok_per_sec.is_finite() || tok_per_sec <= 0.0 || tok_per_sec > 10_000.0 {
        return None;
    }
    let tenths = (tok_per_sec * 10.0).round() as u64;
    if tenths == 0 {
        return None;
    }
    if tenths >= 1_000 || tenths % 10 == 0 {
        Some(format!("{} tok/s", (tenths + 5) / 10))
    } else {
        Some(format!("{}.{} tok/s", tenths / 10, tenths % 10))
    }
}

fn format_speed(tok_per_sec: f64, color: ColorMode) -> Option<String> {
    let text = format_speed_value(tok_per_sec)?;
    Some(paint(&text, FG_CYAN, color))
}

fn usage_color(percent: f64) -> &'static str {
    let tenths = displayed_tenths(percent);
    if tenths >= 850 {
        FG_RED
    } else if tenths >= 600 {
        FG_YELLOW
    } else {
        FG_GREEN
    }
}

fn paint(text: &str, ansi: &str, color: ColorMode) -> String {
    if color == ColorMode::Always {
        format!("{ansi}{text}{RESET}")
    } else {
        text.to_string()
    }
}

fn join_within_width(
    required: &[String],
    optional: &[String],
    max_width: Option<usize>,
    color: ColorMode,
) -> String {
    let sep = if color == ColorMode::Always {
        SEP_COLOR
    } else {
        SEP_PLAIN
    };
    let divider_width = 3_usize;

    let mut out = required.join(sep);
    let mut current_width = visible_display_width(&out);

    for seg in optional {
        let item_width = visible_display_width(seg);
        let candidate_width = if out.is_empty() {
            item_width
        } else {
            current_width + divider_width + item_width
        };
        if let Some(limit) = max_width {
            if candidate_width > limit {
                continue;
            }
        }
        if !out.is_empty() {
            out.push_str(sep);
        }
        out.push_str(seg);
        current_width = candidate_width;
    }

    out
}

/// Computes approximate terminal cell width, ignoring ANSI CSI escape sequences.
fn visible_display_width(text: &str) -> usize {
    let mut width = 0_usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for esc_ch in chars.by_ref() {
                if ('@'..='~').contains(&esc_ch) {
                    break;
                }
            }
            continue;
        }
        width += if is_wide_char(ch) { 2 } else { 1 };
    }
    width
}

fn is_wide_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF01..=0xFF60
            | 0x1F300..=0x1FAFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Mode;

    #[test]
    fn format_token_boundaries() {
        assert_eq!("999", format_tokens(999));
        assert_eq!("1.0K", format_tokens(1_000));
        assert_eq!("382K", format_tokens(382_000));
        assert_eq!("1.0M", format_tokens(999_950));
        assert_eq!("1.0M", format_tokens(1_000_000));
        assert_eq!("1.0M", format_tokens(1_048_576));
        assert_eq!("2M", format_tokens(2_000_000));
    }

    #[test]
    fn format_percent_handles_negative_zero_nan_and_rounding() {
        assert_eq!("0", format_percent(0.0));
        assert_eq!("0", format_percent(-0.0));
        assert_eq!("0", format_percent(f64::NAN));
        assert_eq!("0", format_percent(-5.0));
        assert_eq!("100", format_percent(150.0));
        assert_eq!("100", format_percent(99.96));
        assert_eq!("38.2", format_percent(38.2));
        assert_eq!("14.2", format_percent(14.24));
    }

    #[test]
    fn format_bar_rounds_to_nearest_cell_and_handles_nan() {
        let bar = format_bar(38.2, 18);
        assert_eq!(7, bar.matches('█').count());
        assert_eq!(11, bar.matches('░').count());

        let wide = format_bar(50.0, 32);
        assert_eq!(16, wide.matches('█').count());
        assert_eq!(16, wide.matches('░').count());

        let nan_bar = format_bar(f64::NAN, 18);
        assert_eq!(0, nan_bar.matches('█').count());
        assert_eq!(18, nan_bar.matches('░').count());
    }

    #[test]
    fn sanitize_model_preserves_utf8_and_strips_c0_c1_controls() {
        let line = format_status_line("deepseek\nv4\t\x1b[31m\rsafe", 12.5, 1_000, 2_000, 18);
        assert!(!line.contains('\n'));
        assert!(!line.contains('\r'));
        assert!(!line.contains('\t'));
        assert!(!line.contains('\x1b'));
        let model_part = line.split(" │").next().unwrap();
        assert!(model_part.len() <= MAX_MODEL_TEXT_BYTES);

        assert_eq!("中文模型—Gemini", sanitize_model_text("中文模型—Gemini"));
        assert_eq!("?31m", sanitize_model_text("\u{009b}31m"));
        assert_eq!("a?b?c", sanitize_model_text("a\u{2028}b\u{202e}c"));

        let long_cjk = "模型".repeat(20);
        let truncated = sanitize_model_text(&long_cjk);
        assert!(truncated.len() <= MAX_MODEL_TEXT_BYTES);
        assert!(!truncated.contains('\u{FFFD}'));
    }

    #[test]
    fn rounding_matches_color_thresholds_and_bar_cells() {
        assert_eq!("60", format_percent(59.96));
        assert_eq!(FG_YELLOW, usage_color(59.96));
        assert_eq!("85", format_percent(84.96));
        assert_eq!(FG_RED, usage_color(84.96));
        assert_eq!(format_bar(25.0, 18), format_bar(24.96, 18));

        let quota = QuotaEntry {
            bucket: "gemini".to_string(),
            remaining_fraction: Some(0.146),
            remaining_amount: None,
            reset_in_seconds: None,
        };
        let rendered = format_quota(&quota, ColorMode::Always).unwrap();
        assert!(rendered.contains("quota 15%"));
        assert!(rendered.starts_with(FG_YELLOW));
    }

    #[test]
    fn ultra_narrow_terminal_omits_bar_before_overflowing() {
        let usage = ContextUsage {
            product: Product::Antigravity,
            model: "Gemini 4 Neon (XHigh)".to_string(),
            used_tokens: 262_000,
            max_tokens: 1_048_576,
            percent: 25.0,
            mode: Mode::Native,
            speed_tok_per_sec: None,
            antigravity: AntigravityInfo {
                agent_state: Some("working".to_string()),
                terminal_width: Some(48),
                ..AntigravityInfo::default()
            },
        };
        let line = format_context_line(&usage, &Options::default());
        assert!(line.contains("WORKING"));
        assert!(line.contains("ctx 25%"));
        assert!(visible_display_width(&line) <= 48);
    }

    #[test]
    fn formats_speed_values_cleanly() {
        assert_eq!(Some("68.4 tok/s".to_string()), format_speed_value(68.42));
        assert_eq!(Some("68 tok/s".to_string()), format_speed_value(68.0));
        assert_eq!(Some("142 tok/s".to_string()), format_speed_value(142.4));
        assert_eq!(None, format_speed_value(0.0));
        assert_eq!(None, format_speed_value(f64::NAN));
    }

    #[test]
    fn reset_duration_formats_human_readable_intervals() {
        assert_eq!("now", format_reset_duration(0));
        assert_eq!("<1m", format_reset_duration(42));
        assert_eq!("45m", format_reset_duration(45 * 60));
        assert_eq!("2h", format_reset_duration(7_200));
        assert_eq!("3h20m", format_reset_duration(3 * 3600 + 20 * 60));
        assert_eq!("6d11h", format_reset_duration(560_580));
    }

    #[test]
    fn antigravity_single_line_adapts_to_narrow_width() {
        let usage = ContextUsage {
            product: Product::Antigravity,
            model: "Gemini 4 Argon (Medium)".to_string(),
            used_tokens: 149_318,
            max_tokens: 1_048_576,
            percent: 14.24,
            mode: Mode::Native,
            speed_tok_per_sec: Some(74.2),
            antigravity: AntigravityInfo {
                agent_state: Some("idle".to_string()),
                model_effort: Some("medium".to_string()),
                cycle_mode: Some("plan".to_string()),
                sandbox_enabled: Some(true),
                vcs: Some(VcsInfo {
                    vcs_type: Some("git".to_string()),
                    branch: Some("develop".to_string()),
                    dirty: true,
                }),
                artifact_count: 2,
                task_count: 1,
                quota: Some(QuotaEntry {
                    bucket: "gemini-weekly".to_string(),
                    remaining_fraction: Some(0.9378),
                    remaining_amount: None,
                    reset_in_seconds: Some(560_580),
                }),
                cost: Some(CostInfo {
                    total_usd: 0.4213,
                    estimated: false,
                }),
                terminal_width: Some(111),
                ..AntigravityInfo::default()
            },
        };

        let line = format_context_line(&usage, &Options::default());
        assert!(line.contains("READY"));
        assert!(line.contains("Gemini 4 Argon (Medium)"));
        assert!(!line.contains("[medium]"));
        assert!(line.contains("ctx 14.2%"));
        assert!(line.contains("149.3K/1.0M"));
        assert!(visible_display_width(&line) <= 111);
    }

    #[test]
    fn antigravity_two_line_layout_and_ansi_color() {
        let usage = ContextUsage {
            product: Product::Antigravity,
            model: "Gemini 4 Neon".to_string(),
            used_tokens: 500_000,
            max_tokens: 1_000_000,
            percent: 50.0,
            mode: Mode::Native,
            speed_tok_per_sec: Some(88.5),
            antigravity: AntigravityInfo {
                agent_state: Some("working".to_string()),
                model_effort: Some("high".to_string()),
                cycle_mode: Some("auto".to_string()),
                quota: Some(QuotaEntry {
                    bucket: "gemini-weekly".to_string(),
                    remaining_fraction: Some(0.8),
                    remaining_amount: None,
                    reset_in_seconds: Some(3_600),
                }),
                ..AntigravityInfo::default()
            },
        };

        let opts = Options {
            color_mode: ColorMode::Always,
            layout_mode: LayoutMode::TwoLine,
            ..Options::default()
        };
        let rendered = format_context_line(&usage, &opts);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(2, lines.len());
        assert!(lines[0].contains("WORKING"));
        assert!(lines[0].contains("Gemini 4 Neon [high]"));
        assert!(lines[0].contains("\x1b["));
        assert!(lines[1].contains("ctx 50%"));
        assert!(lines[1].contains("quota 80% (1h)"));
    }
}
