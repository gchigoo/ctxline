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
        "{BOLD}{model_text}{RESET}{SEP_COLOR}ctx {pct_color}{pct_text}%{RESET}{SEP_COLOR}{used_text}/{max_text}{SEP_COLOR}{pct_color}{bar_text}{RESET}"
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
    let mut truncated = false;
    for ch in input.chars() {
        let safe_ch = if ch.is_control() || is_unsafe_unicode_format(ch) {
            '?'
        } else {
            ch
        };
        let needed = safe_ch.len_utf8();
        if out.len() + needed > max_bytes {
            truncated = true;
            if is_combining_tail(safe_ch) {
                trim_last_cluster(&mut out);
            }
            break;
        }
        out.push(safe_ch);
    }
    if truncated {
        while out.ends_with('\u{200D}') {
            out.pop();
        }
    }
    out
}

fn is_unsafe_unicode_format(ch: char) -> bool {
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

#[allow(clippy::too_many_lines)]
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
    let model_label = format_antigravity_model_label(&usage.model, ag.model_effort.as_deref());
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
    let activity_seg = format_activity(ag);
    let cost_seg = ag.cost.as_ref().and_then(|c| format_cost(c, color));

    match options.layout_mode {
        LayoutMode::Single => {
            let mut other_required: Vec<&str> = vec![ctx_seg.as_str()];
            if let Some(s) = state_seg.as_deref() {
                other_required.push(s);
            }
            if let Some(c) = confirm_seg.as_deref() {
                other_required.push(c);
            }
            let model_seg = model_segment_for_width(&model_label, width, &other_required, color);
            let required = single_required_segments(
                state_seg.as_ref(),
                confirm_seg.as_ref(),
                model_seg.as_ref(),
                &ctx_seg,
                width,
                color,
            );

            let optional = single_optional_segments(
                width,
                tokens_seg,
                bar_seg,
                [
                    badge_seg,
                    quota_seg,
                    speed_seg,
                    vcs_seg,
                    activity_seg,
                    cost_seg,
                ],
            );

            let line = join_within_width(&required, &optional, width, color);
            match width {
                Some(limit) => truncate_ansi_to_width(&line, limit),
                None => line,
            }
        }
        LayoutMode::TwoLine => {
            let line1_other: Vec<&str> = [state_seg.as_deref(), confirm_seg.as_deref()]
                .into_iter()
                .flatten()
                .collect();
            let model_seg = model_segment_for_width(&model_label, width, &line1_other, color);
            let mut line1_req = Vec::with_capacity(3);
            line1_req.extend(state_seg);
            line1_req.extend(confirm_seg);
            line1_req.extend(model_seg);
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
            let (line1, line2) = match width {
                Some(limit) => (
                    truncate_ansi_to_width(&line1, limit),
                    truncate_ansi_to_width(&line2, limit),
                ),
                None => (line1, line2),
            };
            format!("{line1}\n{line2}")
        }
    }
}

fn single_optional_segments(
    width: Option<usize>,
    tokens_seg: String,
    bar_seg: String,
    extras: [Option<String>; 6],
) -> Vec<String> {
    let mut optional = Vec::with_capacity(8);
    if width.is_none_or(|w| w >= 68) {
        optional.push(tokens_seg);
    }
    optional.push(bar_seg);
    optional.extend(extras.into_iter().flatten());
    optional
}

fn single_required_segments(
    state_seg: Option<&String>,
    confirm_seg: Option<&String>,
    model_seg: Option<&String>,
    ctx_seg: &String,
    width: Option<usize>,
    color: ColorMode,
) -> Vec<String> {
    let mut required: Vec<String> = Vec::with_capacity(4);
    if let Some(state) = state_seg {
        required.push(state.clone());
    }
    if let Some(confirm) = confirm_seg {
        required.push(confirm.clone());
    }
    if let Some(model) = model_seg {
        required.push(model.clone());
    }
    required.push(ctx_seg.clone());

    let Some(limit) = width else {
        return required;
    };
    if segments_display_width(&required) <= limit {
        return required;
    }

    if let Some(model) = model_seg {
        if let Some(index) = required.iter().position(|segment| segment == model) {
            required.remove(index);
        }
    }
    if segments_display_width(&required) <= limit {
        return required;
    }

    if state_seg.is_some() && !required.is_empty() {
        required.remove(0);
    }
    if segments_display_width(&required) <= limit {
        return required;
    }

    if let Some(confirm) = confirm_seg {
        let combined = format!("{confirm}{}{ctx_seg}", separator_for_color(color));
        vec![truncate_ansi_to_width(&combined, limit)]
    } else if visible_display_width(ctx_seg) > limit {
        vec![truncate_ansi_to_width(ctx_seg, limit)]
    } else {
        vec![ctx_seg.clone()]
    }
}

fn separator_for_color(color: ColorMode) -> &'static str {
    if color == ColorMode::Always {
        SEP_COLOR
    } else {
        SEP_PLAIN
    }
}

fn segments_display_width(segments: &[String]) -> usize {
    if segments.is_empty() {
        return 0;
    }
    let content_width: usize = segments
        .iter()
        .map(|segment| visible_display_width(segment))
        .sum();
    content_width + (segments.len() - 1) * 3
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
            BOLD.to_string(),
        ),
    };
    paint(&label, &ansi, color)
}

fn format_antigravity_model_label(model: &str, effort: Option<&str>) -> String {
    let safe_model = sanitize_model_text(model);
    match effort {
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
    }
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

fn format_activity(ag: &AntigravityInfo) -> Option<String> {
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
        Some(items.join(" · "))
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

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
pub fn format_speed_value(tok_per_sec: f64) -> Option<String> {
    if !tok_per_sec.is_finite() || tok_per_sec <= 0.0 || tok_per_sec > 10_000.0 {
        return None;
    }
    if tok_per_sec >= 99.95 {
        return Some(format!("{} tok/s", tok_per_sec.round() as u64));
    }
    let tenths = (tok_per_sec * 10.0).round() as u64;
    if tenths == 0 {
        return None;
    }
    if tenths % 10 == 0 {
        Some(format!("{} tok/s", tenths / 10))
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

fn model_segment_for_width(
    model_label: &str,
    width: Option<usize>,
    other_required: &[&str],
    color: ColorMode,
) -> Option<String> {
    let other_width: usize = other_required
        .iter()
        .map(|segment| visible_display_width(segment))
        .sum();
    let fitted = fit_model_label(model_label, width, other_width, other_required.len());
    if fitted.is_empty() {
        None
    } else {
        Some(paint(&fitted, BOLD, color))
    }
}

fn fit_model_label(
    label: &str,
    max_width: Option<usize>,
    other_required_width: usize,
    separator_count: usize,
) -> String {
    let Some(limit) = max_width else {
        return label.to_string();
    };
    let reserved = other_required_width.saturating_add(separator_count.saturating_mul(3));
    let budget = limit.saturating_sub(reserved);
    truncate_label_to_width(label, budget)
}

fn truncate_label_to_width(label: &str, max_width: usize) -> String {
    truncate_ansi_to_width(label, max_width)
}

fn truncate_ansi_to_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if visible_display_width(text) <= max_width {
        return text.to_string();
    }
    let had_ansi = text.contains('\x1b');
    let budget = max_width - 1;
    let mut out = String::new();
    let mut used = 0_usize;
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(stripped) = skip_ansi_csi(rest) {
            let consumed = rest.len() - stripped.len();
            out.push_str(&rest[..consumed]);
            rest = stripped;
            continue;
        }
        let (cluster, next) = next_cluster(rest);
        if cluster.is_empty() {
            break;
        }
        let cluster_width = cluster_display_width(cluster);
        if used + cluster_width > budget {
            break;
        }
        out.push_str(cluster);
        used += cluster_width;
        rest = next;
    }
    out.push('…');
    if had_ansi {
        out.push_str(RESET);
    }
    out
}

/// Splits the first grapheme cluster off `input`, returning `(cluster, rest)`.
fn next_cluster(input: &str) -> (&str, &str) {
    let mut chars = input.char_indices();
    let Some((_, first)) = chars.next() else {
        return ("", "");
    };
    let mut end = first.len_utf8();
    while let Some((index, ch)) = chars.next() {
        if ch == '\u{200D}' {
            end = index + ch.len_utf8();
            if let Some((_, joined)) = chars.next() {
                end += joined.len_utf8();
            }
            continue;
        }
        if is_cluster_trailing_mark(ch) {
            end = index + ch.len_utf8();
            continue;
        }
        return (&input[..end], &input[index..]);
    }
    (&input[..end], "")
}

fn is_cluster_trailing_mark(ch: char) -> bool {
    is_zero_width_char(ch)
}

fn is_combining_tail(ch: char) -> bool {
    !matches!(ch, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}') && is_zero_width_char(ch)
}

fn trim_last_cluster(out: &mut String) {
    let len = out.len();
    let mut rest = out.as_str();
    let mut cut = None;
    while !rest.is_empty() {
        let start = len - rest.len();
        let (cluster, next) = next_cluster(rest);
        if cluster.is_empty() {
            break;
        }
        if next.is_empty() {
            cut = Some(start);
            break;
        }
        rest = next;
    }
    if let Some(start) = cut {
        out.truncate(start);
    }
}

/// Skips one ANSI CSI escape sequence at the start of `text`, if present.
fn skip_ansi_csi(text: &str) -> Option<&str> {
    let mut chars = text.chars();
    if chars.next()? != '\x1b' || chars.next()? != '[' {
        return None;
    }
    let mut consumed = 2_usize;
    for ch in chars {
        consumed += ch.len_utf8();
        if ('@'..='~').contains(&ch) {
            return Some(&text[consumed..]);
        }
    }
    Some("")
}

fn cluster_display_width(cluster: &str) -> usize {
    let mut chars = cluster.chars();
    let Some(base) = chars.next() else {
        return 0;
    };
    let mut has_zwj = base == '\u{200D}';
    let mut has_keycap = base == '\u{20E3}';
    let mut has_vs16 = base == '\u{FE0F}';
    let mut all_zero_width = is_zero_width_char(base);
    for ch in chars {
        match ch {
            '\u{200D}' => has_zwj = true,
            '\u{20E3}' => has_keycap = true,
            '\u{FE0F}' => has_vs16 = true,
            _ => {}
        }
        if !is_zero_width_char(ch) {
            all_zero_width = false;
        }
    }
    if has_zwj || has_keycap || (has_vs16 && is_symbol_or_emoji(base)) || is_wide_char(base) {
        2
    } else {
        usize::from(!all_zero_width)
    }
}

fn is_symbol_or_emoji(ch: char) -> bool {
    if is_wide_char(ch) {
        return true;
    }
    let cp = ch as u32;
    matches!(
        cp,
        0x00A9 | 0x00AE
            | 0x203C
            | 0x2049
            | 0x2122
            | 0x2139
            | 0x2190..=0x21FF
            | 0x2300..=0x23FF
            | 0x24C2
            | 0x25AA..=0x25FE
            | 0x2934..=0x2935
            | 0x2B00..=0x2BFF
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
    )
}

/// Computes approximate terminal cell width, ignoring ANSI CSI escape sequences.
fn visible_display_width(text: &str) -> usize {
    let mut width = 0_usize;
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(stripped) = skip_ansi_csi(rest) {
            rest = stripped;
            continue;
        }
        let (cluster, next) = next_cluster(rest);
        if cluster.is_empty() {
            break;
        }
        width += cluster_display_width(cluster);
        rest = next;
    }
    width
}

fn is_zero_width_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F
            | 0x1160..=0x11FF
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200D
            | 0x20D0..=0x20FF
            | 0x3099..=0x309A
            | 0xD7B0..=0xD7FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFEFF
            | 0x1F3FB..=0x1F3FF
            | 0xE0100..=0xE01EF
    )
}

fn is_wide_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1100..=0x115F
            | 0x231A..=0x231B
            | 0x23E9..=0x23F3
            | 0x2600..=0x27BF
            | 0x2B50
            | 0x2B55
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF01..=0xFF60
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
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
        assert_eq!(Some("100 tok/s".to_string()), format_speed_value(100.46));
        assert_eq!(Some("100 tok/s".to_string()), format_speed_value(99.96));
        assert_eq!(Some("99.9 tok/s".to_string()), format_speed_value(99.94));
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
        assert!(
            !rendered.contains("\x1b[97m"),
            "bright white must not be emitted for light terminals"
        );
    }

    #[test]
    fn display_width_handles_combining_zero_width_and_emoji() {
        assert_eq!(1, visible_display_width("e\u{0301}"));
        assert_eq!(2, visible_display_width("✨"));
        assert_eq!(3, visible_display_width("e\u{0301}✨"));
        assert_eq!(0, visible_display_width("\u{200B}\u{FEFF}"));
        assert_eq!(2, visible_display_width("\x1b[1m✨\x1b[0m"));
        assert_eq!("ab", sanitize_utf8_text("ab\u{200D}cd", 5));
        assert_eq!(2, visible_display_width("か\u{3099}"));
        assert_eq!("か\u{3099}", truncate_label_to_width("か\u{3099}", 2));
        assert_eq!(4, visible_display_width("A👩\u{200D}💻B"));
        assert_eq!(
            "A👩\u{200D}💻B",
            truncate_label_to_width("A👩\u{200D}💻B", 4)
        );
        assert_eq!("A…", truncate_label_to_width("A👩\u{200D}💻B", 3));
        assert_eq!(
            "a?b?c?d",
            sanitize_model_text("a\u{200E}b\u{200F}c\u{061C}d")
        );
        assert_eq!(2, visible_display_width("👍🏽"));
    }

    #[test]
    fn antigravity_narrow_terminal_truncates_long_model_with_confirm() {
        let usage = ContextUsage {
            product: Product::Antigravity,
            model: "Gemini 4 Super Long Experimental Preview Model Name".to_string(),
            used_tokens: 100_000,
            max_tokens: 1_000_000,
            percent: 10.0,
            mode: Mode::Native,
            speed_tok_per_sec: None,
            antigravity: AntigravityInfo {
                agent_state: Some("working".to_string()),
                tool_confirmation_pending: true,
                terminal_width: Some(45),
                ..AntigravityInfo::default()
            },
        };

        let single = format_context_line(&usage, &Options::default());
        assert!(single.contains("!CONFIRM"));
        assert!(single.contains('…'));
        assert!(single.contains("ctx 10%"));
        assert!(
            visible_display_width(&single) <= 45,
            "single line overflowed: width {} > 45: {single:?}",
            visible_display_width(&single)
        );

        let two_line_opts = Options {
            layout_mode: LayoutMode::TwoLine,
            color_mode: ColorMode::Always,
            ..Options::default()
        };
        let two_line = format_context_line(&usage, &two_line_opts);
        assert!(!two_line.contains("\x1b[97m"));
        for line in two_line.lines() {
            assert!(
                visible_display_width(line) <= 45,
                "two-line overflowed: width {} > 45: {line:?}",
                visible_display_width(line)
            );
        }
    }

    #[test]
    fn antigravity_ultra_narrow_omits_empty_model_separator() {
        let usage = ContextUsage {
            product: Product::Antigravity,
            model: "Gemini 4 Super Long Experimental Preview Model Name".to_string(),
            used_tokens: 100_000,
            max_tokens: 1_000_000,
            percent: 10.0,
            mode: Mode::Native,
            speed_tok_per_sec: None,
            antigravity: AntigravityInfo {
                agent_state: Some("working".to_string()),
                tool_confirmation_pending: true,
                terminal_width: Some(25),
                ..AntigravityInfo::default()
            },
        };

        let single = format_context_line(&usage, &Options::default());
        assert!(!single.contains("│  │"), "empty separator in {single:?}");
        assert!(!single.contains("│ │"), "empty separator in {single:?}");
        assert!(
            !single.contains("WORKING"),
            "state should be dropped at 25 cols: {single:?}"
        );
        assert!(single.contains("!CONFIRM"));
        assert!(single.contains("ctx 10%"));
        assert!(
            visible_display_width(&single) <= 25,
            "single line overflowed: width {} > 25: {single:?}",
            visible_display_width(&single)
        );

        let two_line_opts = Options {
            layout_mode: LayoutMode::TwoLine,
            color_mode: ColorMode::Always,
            ..Options::default()
        };
        let two_line = format_context_line(&usage, &two_line_opts);
        assert!(
            !two_line.contains("│  │"),
            "empty separator in {two_line:?}"
        );
        assert!(!two_line.contains("│ │"), "empty separator in {two_line:?}");
        for line in two_line.lines() {
            assert!(
                visible_display_width(line) <= 25,
                "two-line overflowed: width {} > 25: {line:?}",
                visible_display_width(line)
            );
            if line.contains('\x1b') {
                assert!(
                    line.ends_with(RESET),
                    "colored truncated line missing reset: {line:?}"
                );
            }
        }
    }

    #[test]
    fn antigravity_extremely_narrow_width_stays_within_limit() {
        let usage = ContextUsage {
            product: Product::Antigravity,
            model: "Gemini 4 Super Long Experimental Preview Model Name".to_string(),
            used_tokens: 100_000,
            max_tokens: 1_000_000,
            percent: 10.0,
            mode: Mode::Native,
            speed_tok_per_sec: None,
            antigravity: AntigravityInfo {
                agent_state: Some("working".to_string()),
                tool_confirmation_pending: true,
                terminal_width: Some(6),
                ..AntigravityInfo::default()
            },
        };
        for layout_mode in [LayoutMode::Single, LayoutMode::TwoLine] {
            let opts = Options {
                layout_mode,
                color_mode: ColorMode::Always,
                ..Options::default()
            };
            let rendered = format_context_line(&usage, &opts);
            for line in rendered.lines() {
                assert!(
                    visible_display_width(line) <= 6,
                    "overflowed: width {} > 6: {line:?}",
                    visible_display_width(line)
                );
                if line.contains('\x1b') {
                    assert!(
                        line.ends_with(RESET),
                        "colored truncated line missing reset: {line:?}"
                    );
                }
            }
        }
    }
}
