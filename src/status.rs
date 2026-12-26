use serde_json::{Map, Value};
use std::fmt;

pub const MAX_NATIVE_CONTEXT_WINDOW_SIZE: u64 = 100_000_000;
const MAX_COST_USD: f64 = 1_000_000.0;
const MAX_QUOTA_AMOUNT: f64 = 1_000_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusError {
    InvalidPayload,
    PayloadTooLarge,
    IoError,
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPayload => f.write_str("invalid status JSON payload"),
            Self::PayloadTooLarge => f.write_str("status JSON payload exceeded size limit"),
            Self::IoError => f.write_str("failed to read status JSON from stdin"),
        }
    }
}

impl std::error::Error for StatusError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Product {
    #[default]
    ClaudeCode,
    Antigravity,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CurrentUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
}

impl CurrentUsage {
    /// Returns the total current context tokens (`input + cache_creation + cache_read`),
    /// returning `None` if no input-side fields are present or if addition overflows.
    pub fn context_tokens(&self) -> Option<u64> {
        if self.input_tokens.is_none()
            && self.cache_creation_input_tokens.is_none()
            && self.cache_read_input_tokens.is_none()
        {
            return None;
        }
        self.input_tokens
            .unwrap_or(0)
            .checked_add(self.cache_creation_input_tokens.unwrap_or(0))?
            .checked_add(self.cache_read_input_tokens.unwrap_or(0))
    }

    /// Returns `context_tokens() + output_tokens` when `output_tokens` is also present.
    pub fn total_tokens(&self) -> Option<u64> {
        let context = self.context_tokens()?;
        let output = self.output_tokens?;
        context.checked_add(output)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaEntry {
    pub bucket: String,
    pub remaining_fraction: Option<f64>,
    pub remaining_amount: Option<f64>,
    pub reset_in_seconds: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SubagentSummary {
    pub running: usize,
    pub completed: usize,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VcsInfo {
    pub vcs_type: Option<String>,
    pub branch: Option<String>,
    pub dirty: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CostInfo {
    pub total_usd: f64,
    pub estimated: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AntigravityInfo {
    pub agent_state: Option<String>,
    pub model_effort: Option<String>,
    pub cycle_mode: Option<String>,
    pub vim_mode: Option<String>,
    pub sandbox_enabled: Option<bool>,
    pub vcs: Option<VcsInfo>,
    pub subagents: SubagentSummary,
    pub artifact_count: u64,
    pub task_count: u64,
    pub pending_input_count: u64,
    pub tool_confirmation_pending: bool,
    pub quota: Option<QuotaEntry>,
    pub cost: Option<CostInfo>,
    pub terminal_width: Option<usize>,
    pub plan_tier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StatusInfo {
    pub product: Product,
    pub session_id: Option<String>,
    pub model_display_name: Option<String>,
    pub model_id: Option<String>,
    pub used_percentage: Option<f64>,
    pub total_input_tokens: Option<u64>,
    pub total_output_tokens: Option<u64>,
    pub current_usage: Option<CurrentUsage>,
    pub context_window_size: Option<u64>,
    pub transcript_path: Option<String>,
    pub invalid_context_window: bool,
    pub antigravity: AntigravityInfo,
}

impl StatusInfo {
    pub fn preferred_model_name(&self) -> Option<&str> {
        self.model_display_name
            .as_deref()
            .or(self.model_id.as_deref())
    }
}

pub fn parse_status_input(bytes: &[u8]) -> Result<StatusInfo, StatusError> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let root: Value = serde_json::from_slice(bytes).map_err(|_| StatusError::InvalidPayload)?;
    let obj = root.as_object().ok_or(StatusError::InvalidPayload)?;
    let mut info = StatusInfo::default();

    if let Some(product) = non_empty_str(obj.get("product")) {
        if product.eq_ignore_ascii_case("antigravity") {
            info.product = Product::Antigravity;
        }
    }

    info.session_id =
        non_empty_str(obj.get("conversation_id")).or_else(|| non_empty_str(obj.get("session_id")));

    if let Some(model_obj) = obj.get("model").and_then(Value::as_object) {
        info.model_display_name = non_empty_str(model_obj.get("display_name"));
        info.model_id = non_empty_str(model_obj.get("id"));
        info.antigravity.model_effort = non_empty_str(model_obj.get("effort"));
    }

    if let Some(context_window) = obj.get("context_window").and_then(Value::as_object) {
        parse_context_window(context_window, &mut info);
    }

    info.transcript_path = non_empty_str(obj.get("transcript_path"));
    let model_hint = info.preferred_model_name().map(ToOwned::to_owned);
    let model_id_hint = info.model_id.clone();
    parse_antigravity_fields(
        obj,
        &mut info.antigravity,
        model_id_hint.as_deref(),
        model_hint.as_deref(),
    );

    Ok(info)
}

fn parse_context_window(context_window: &Map<String, Value>, info: &mut StatusInfo) {
    if let Some(value) = context_window.get("used_percentage") {
        if !value.is_null() {
            match number_to_f64(value).and_then(sanitize_native_percent) {
                Some(percent) => info.used_percentage = Some(percent),
                None => info.invalid_context_window = true,
            }
        }
    }

    parse_native_u64(
        context_window.get("total_input_tokens"),
        &mut info.total_input_tokens,
        &mut info.invalid_context_window,
        false,
        false,
    );
    parse_native_u64(
        context_window.get("total_output_tokens"),
        &mut info.total_output_tokens,
        &mut info.invalid_context_window,
        false,
        false,
    );
    parse_native_u64(
        context_window.get("context_window_size"),
        &mut info.context_window_size,
        &mut info.invalid_context_window,
        true,
        info.product == Product::Antigravity,
    );

    if let Some(current_obj) = context_window
        .get("current_usage")
        .and_then(Value::as_object)
    {
        info.current_usage = parse_current_usage(current_obj);
    }
}

fn parse_current_usage(obj: &Map<String, Value>) -> Option<CurrentUsage> {
    let mut invalid = false;
    let mut usage = CurrentUsage::default();
    parse_native_u64(
        obj.get("input_tokens"),
        &mut usage.input_tokens,
        &mut invalid,
        false,
        false,
    );
    parse_native_u64(
        obj.get("output_tokens"),
        &mut usage.output_tokens,
        &mut invalid,
        false,
        false,
    );
    parse_native_u64(
        obj.get("cache_creation_input_tokens"),
        &mut usage.cache_creation_input_tokens,
        &mut invalid,
        false,
        false,
    );
    parse_native_u64(
        obj.get("cache_read_input_tokens"),
        &mut usage.cache_read_input_tokens,
        &mut invalid,
        false,
        false,
    );
    if invalid { None } else { Some(usage) }
}

fn parse_antigravity_fields(
    obj: &Map<String, Value>,
    ag: &mut AntigravityInfo,
    model_id: Option<&str>,
    model_display: Option<&str>,
) {
    ag.agent_state = non_empty_str(obj.get("agent_state"));
    ag.cycle_mode = non_empty_str(obj.get("cycle_mode"));
    ag.plan_tier = non_empty_str(obj.get("plan_tier"));

    if let Some(vim) = obj.get("vim").and_then(Value::as_object) {
        ag.vim_mode = non_empty_str(vim.get("mode"));
    }

    if let Some(sandbox) = obj.get("sandbox").and_then(Value::as_object) {
        ag.sandbox_enabled = sandbox.get("enabled").and_then(Value::as_bool);
    }

    if let Some(vcs) = obj.get("vcs").and_then(Value::as_object) {
        let vcs_type = non_empty_str(vcs.get("type"));
        let branch = non_empty_str(vcs.get("branch"));
        let dirty = vcs.get("dirty").and_then(Value::as_bool).unwrap_or(false);
        if vcs_type.is_some() || branch.is_some() {
            ag.vcs = Some(VcsInfo {
                vcs_type,
                branch,
                dirty,
            });
        }
    }

    if let Some(subagents) = obj.get("subagents").and_then(Value::as_array) {
        let mut summary = SubagentSummary::default();
        for item in subagents {
            let Some(sub_obj) = item.as_object() else {
                continue;
            };
            summary.total += 1;
            match sub_obj.get("status").and_then(Value::as_str) {
                Some("running") => summary.running += 1,
                Some("completed") => summary.completed += 1,
                _ => {}
            }
        }
        ag.subagents = summary;
    }

    ag.artifact_count = obj
        .get("artifact_count")
        .and_then(number_to_u64)
        .unwrap_or(0);
    ag.task_count = obj.get("task_count").and_then(number_to_u64).unwrap_or(0);
    ag.pending_input_count = obj
        .get("pending_input_count")
        .and_then(number_to_u64)
        .unwrap_or(0);
    ag.tool_confirmation_pending = obj
        .get("tool_confirmation_pending")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(width) = obj
        .get("terminal_width")
        .and_then(number_to_u64)
        .and_then(|v| usize::try_from(v).ok())
    {
        if width > 0 {
            ag.terminal_width = Some(width);
        }
    }

    if let Some(quota_map) = obj.get("quota").and_then(Value::as_object) {
        ag.quota = select_primary_quota(quota_map, model_id, model_display);
    }

    if let Some(cost_obj) = obj.get("cost").and_then(Value::as_object) {
        if let Some(total_usd) = cost_obj
            .get("total_usd")
            .and_then(number_to_f64)
            .filter(|v| v.is_finite() && (0.0..=MAX_COST_USD).contains(v))
        {
            let estimated = cost_obj
                .get("estimated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            ag.cost = Some(CostInfo {
                total_usd,
                estimated,
            });
        }
    }
}

const QUOTA_FAMILIES: [&str; 4] = ["gemini", "claude", "deepseek", "gpt"];
const QUOTA_TIERS: [&str; 10] = [
    "flash", "pro", "opus", "sonnet", "haiku", "argon", "neon", "hydrogen", "carbon", "helium",
];

#[derive(Debug, Clone, Copy, Default)]
struct ModelQuotaHints {
    families: u16,
    tiers: u16,
}

impl ModelQuotaHints {
    fn from_model(model_id: Option<&str>, model_display: Option<&str>) -> Self {
        let id_lower = model_id.map(str::to_ascii_lowercase);
        let display_lower = match (model_display, model_id) {
            (Some(display), Some(id)) if display == id => None,
            (Some(display), _) => Some(display.to_ascii_lowercase()),
            (None, _) => None,
        };
        let mut hints = Self::default();
        for text in [id_lower.as_deref(), display_lower.as_deref()]
            .into_iter()
            .flatten()
        {
            if text.trim().is_empty() {
                continue;
            }
            for (index, keyword) in QUOTA_FAMILIES.iter().enumerate() {
                if text.contains(keyword) {
                    hints.families |= 1_u16 << index;
                }
            }
            for (index, keyword) in QUOTA_TIERS.iter().enumerate() {
                if text.contains(keyword) {
                    hints.tiers |= 1_u16 << index;
                }
            }
        }
        hints
    }

    fn matches(self, bucket_lower: &str) -> (bool, bool) {
        let family_hit = QUOTA_FAMILIES.iter().enumerate().any(|(index, keyword)| {
            self.families & (1_u16 << index) != 0 && bucket_lower.contains(keyword)
        });
        let tier_hit = QUOTA_TIERS.iter().enumerate().any(|(index, keyword)| {
            self.tiers & (1_u16 << index) != 0 && bucket_lower.contains(keyword)
        });
        (family_hit, tier_hit)
    }
}

fn select_primary_quota(
    quota_map: &Map<String, Value>,
    model_id: Option<&str>,
    model_display: Option<&str>,
) -> Option<QuotaEntry> {
    let hints = ModelQuotaHints::from_model(model_id, model_display);
    let mut candidates = Vec::new();
    for (bucket, raw) in quota_map {
        let Some(entry) = raw.as_object() else {
            continue;
        };
        if entry
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let remaining_fraction = entry
            .get("remaining_fraction")
            .and_then(number_to_f64)
            .filter(|v| v.is_finite() && (0.0..=1.0).contains(v));
        let remaining_amount = entry
            .get("remaining_amount")
            .and_then(number_to_f64)
            .filter(|v| v.is_finite() && (0.0..=MAX_QUOTA_AMOUNT).contains(v));
        if remaining_fraction.is_none() && remaining_amount.is_none() {
            continue;
        }
        let reset_in_seconds = entry
            .get("reset_in_seconds")
            .and_then(number_to_u64_rounded);
        let bucket_lower = bucket.to_ascii_lowercase();
        let score = quota_bucket_affinity(&bucket_lower, hints);
        candidates.push((
            score,
            QuotaEntry {
                bucket: bucket.clone(),
                remaining_fraction,
                remaining_amount,
                reset_in_seconds,
            },
        ));
    }

    let max_score = candidates.iter().map(|(score, _)| *score).max()?;
    let mut best_fraction: Option<QuotaEntry> = None;
    let mut best_amount: Option<QuotaEntry> = None;

    for (score, entry) in candidates {
        if score != max_score {
            continue;
        }
        if let Some(frac) = entry.remaining_fraction {
            let replace = match &best_fraction {
                None => true,
                Some(current) => current.remaining_fraction.is_none_or(|c| frac < c),
            };
            if replace {
                best_fraction = Some(entry);
            }
        } else if let Some(amount) = entry.remaining_amount {
            let replace = match &best_amount {
                None => true,
                Some(current) => {
                    current
                        .remaining_amount
                        .is_some_and(|c| match amount.total_cmp(&c) {
                            std::cmp::Ordering::Less => true,
                            std::cmp::Ordering::Equal => entry.bucket < current.bucket,
                            std::cmp::Ordering::Greater => false,
                        })
                }
            };
            if replace {
                best_amount = Some(entry);
            }
        }
    }

    best_fraction.or(best_amount)
}

fn quota_bucket_affinity(bucket_lower: &str, hints: ModelQuotaHints) -> u8 {
    let (family_hit, tier_hit) = hints.matches(bucket_lower);
    match (family_hit, tier_hit) {
        (true, true) => 3,
        (true, false) => 2,
        (false, true) => 1,
        (false, false) => 0,
    }
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(ToOwned::to_owned)
}

fn parse_native_u64(
    value: Option<&Value>,
    target: &mut Option<u64>,
    invalid_context_window: &mut bool,
    require_non_zero: bool,
    zero_means_unknown: bool,
) {
    let Some(value) = value else { return };
    if value.is_null() {
        return;
    }
    let Some(parsed) = number_to_u64(value) else {
        *invalid_context_window = true;
        return;
    };
    if require_non_zero {
        if parsed == 0 {
            if !zero_means_unknown {
                *invalid_context_window = true;
            }
            return;
        }
        if parsed > MAX_NATIVE_CONTEXT_WINDOW_SIZE {
            *invalid_context_window = true;
            return;
        }
    }
    *target = Some(parsed);
}

fn number_to_f64(value: &Value) -> Option<f64> {
    value.as_number()?.as_f64()
}

fn number_to_u64(value: &Value) -> Option<u64> {
    let number = value.as_number()?;
    if let Some(unsigned) = number.as_u64() {
        return Some(unsigned);
    }
    exact_u64_from_float(number.as_f64()?)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn number_to_u64_rounded(value: &Value) -> Option<u64> {
    const MAX_EXACT_FLOAT_INTEGER: f64 = 9_007_199_254_740_992.0;
    let number = value.as_number()?;
    if let Some(unsigned) = number.as_u64() {
        return Some(unsigned);
    }
    let raw = number.as_f64()?;
    if !raw.is_finite() || !(0.0..=MAX_EXACT_FLOAT_INTEGER).contains(&raw) {
        return None;
    }
    Some(raw.round() as u64)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn exact_u64_from_float(raw: f64) -> Option<u64> {
    const MAX_EXACT_FLOAT_INTEGER: f64 = 9_007_199_254_740_992.0;
    if !raw.is_finite() || !(0.0..=MAX_EXACT_FLOAT_INTEGER).contains(&raw) || raw.fract() != 0.0 {
        return None;
    }
    Some(raw as u64)
}

fn sanitize_native_percent(percent: f64) -> Option<f64> {
    if percent.is_finite() && (0.0..=100.0).contains(&percent) {
        Some(if percent == 0.0 { 0.0 } else { percent })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_native_status_payload() {
        let raw = br#"{"model":{"display_name":"deepseek-v4-pro[1m]"},"context_window":{"used_percentage":38.2,"total_input_tokens":380000,"total_output_tokens":2000,"context_window_size":1000000}}"#;
        let status = parse_status_input(raw).unwrap();

        assert_eq!(Product::ClaudeCode, status.product);
        assert_eq!(Some("deepseek-v4-pro[1m]"), status.preferred_model_name());
        assert!((status.used_percentage.unwrap() - 38.2).abs() < 0.0001);
        assert_eq!(Some(380_000), status.total_input_tokens);
        assert_eq!(Some(2_000), status.total_output_tokens);
        assert_eq!(Some(1_000_000), status.context_window_size);
        assert!(status.transcript_path.is_none());
        assert!(!status.invalid_context_window);
    }

    #[test]
    fn parse_context_window_ignores_invalid_numeric_fields() {
        let raw = br#"{"model":{"id":"x"},"context_window":{"used_percentage":150.1,"total_input_tokens":1.5,"total_output_tokens":-1,"context_window_size":0}}"#;
        let status = parse_status_input(raw).unwrap();

        assert!(status.used_percentage.is_none());
        assert!(status.total_input_tokens.is_none());
        assert!(status.total_output_tokens.is_none());
        assert!(status.context_window_size.is_none());
        assert!(status.invalid_context_window);
    }

    #[test]
    fn null_context_fields_do_not_invalidate_valid_siblings() {
        let raw = br#"{"model":{"id":"claude-sonnet-4"},"context_window":{"used_percentage":null,"total_input_tokens":1200,"total_output_tokens":300,"context_window_size":200000,"current_usage":null}}"#;
        let status = parse_status_input(raw).unwrap();

        assert!(!status.invalid_context_window);
        assert!(status.used_percentage.is_none());
        assert_eq!(Some(1_200), status.total_input_tokens);
        assert_eq!(Some(300), status.total_output_tokens);
        assert_eq!(Some(200_000), status.context_window_size);
    }

    #[test]
    fn empty_display_name_falls_back_to_model_id() {
        let raw = br#"{"model":{"display_name":"  ","id":"deepseek-v4-pro[1m]"}}"#;
        let status = parse_status_input(raw).unwrap();

        assert!(status.model_display_name.is_none());
        assert_eq!(Some("deepseek-v4-pro[1m]"), status.preferred_model_name());
    }

    #[test]
    fn strips_utf8_bom() {
        let mut raw = vec![0xEF, 0xBB, 0xBF];
        raw.extend_from_slice(br#"{"model":{"id":"deepseek-v4-flash"}}"#);
        let status = parse_status_input(&raw).unwrap();

        assert_eq!(Some("deepseek-v4-flash"), status.preferred_model_name());
    }

    #[test]
    fn parses_antigravity_payload_and_selects_lowest_enabled_quota() {
        let raw = br#"{
            "product": "antigravity",
            "model": {"id": "Gemini 4 Argon (Medium)", "display_name": "Gemini 4 Argon (Medium)", "effort": "medium"},
            "context_window": {
                "total_input_tokens": 88244,
                "total_output_tokens": 61074,
                "context_window_size": 0,
                "used_percentage": 14.24,
                "current_usage": {
                    "input_tokens": 63382,
                    "output_tokens": 346,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 20857
                }
            },
            "agent_state": "tool_use",
            "cycle_mode": "plan",
            "sandbox": {"enabled": true},
            "vcs": {"type": "git", "branch": "develop", "dirty": true},
            "subagents": [
                {"name": "a", "role": "research", "status": "running"},
                {"name": "b", "role": "review", "status": "completed"}
            ],
            "artifact_count": 2,
            "task_count": 1,
            "pending_input_count": 3,
            "tool_confirmation_pending": true,
            "terminal_width": 111,
            "quota": {
                "disabled-bucket": {"remaining_fraction": 0.01, "disabled": true},
                "gemini-weekly": {"remaining_fraction": 0.9378, "reset_in_seconds": 560580},
                "gemini-daily": {"remaining_fraction": 0.42, "reset_in_seconds": 7200}
            },
            "cost": {"total_usd": 0.4213, "estimated": true}
        }"#;
        let status = parse_status_input(raw).unwrap();

        assert_eq!(Product::Antigravity, status.product);
        assert!(!status.invalid_context_window);
        assert!(status.context_window_size.is_none());
        assert_eq!(
            Some(84_239),
            status
                .current_usage
                .as_ref()
                .and_then(CurrentUsage::context_tokens)
        );
        assert_eq!(Some("tool_use"), status.antigravity.agent_state.as_deref());
        assert_eq!(Some("plan"), status.antigravity.cycle_mode.as_deref());
        assert_eq!(Some(true), status.antigravity.sandbox_enabled);
        assert_eq!(
            Some("develop"),
            status
                .antigravity
                .vcs
                .as_ref()
                .and_then(|v| v.branch.as_deref())
        );
        assert!(status.antigravity.vcs.as_ref().is_some_and(|v| v.dirty));
        assert_eq!(1, status.antigravity.subagents.running);
        assert_eq!(1, status.antigravity.subagents.completed);
        assert_eq!(2, status.antigravity.subagents.total);
        assert_eq!(2, status.antigravity.artifact_count);
        assert_eq!(1, status.antigravity.task_count);
        assert_eq!(3, status.antigravity.pending_input_count);
        assert!(status.antigravity.tool_confirmation_pending);
        assert_eq!(Some(111), status.antigravity.terminal_width);
        let quota = status.antigravity.quota.as_ref().unwrap();
        assert_eq!("gemini-daily", quota.bucket);
        assert!((quota.remaining_fraction.unwrap() - 0.42).abs() < 0.0001);
        assert_eq!(Some(7_200), quota.reset_in_seconds);
        let cost = status.antigravity.cost.as_ref().unwrap();
        assert!((cost.total_usd - 0.4213).abs() < 0.0001);
        assert!(cost.estimated);
    }

    #[test]
    fn quota_prefers_active_model_family_and_accepts_float_reset_seconds() {
        let raw = br#"{
            "product": "antigravity",
            "model": {"id": "Gemini 4 Neon (XHigh)"},
            "quota": {
                "claude-weekly": {"remaining_fraction": 0.0, "reset_in_seconds": 3600},
                "gemini-weekly": {"remaining_fraction": 0.85, "reset_in_seconds": 7200.4}
            },
            "cost": {"total_usd": 1e300}
        }"#;
        let status = parse_status_input(raw).unwrap();
        let quota = status.antigravity.quota.as_ref().unwrap();
        assert_eq!("gemini-weekly", quota.bucket);
        assert!((quota.remaining_fraction.unwrap() - 0.85).abs() < 0.0001);
        assert_eq!(Some(7_200), quota.reset_in_seconds);
        assert!(status.antigravity.cost.is_none());
    }

    #[test]
    fn quota_ranks_family_match_above_tier_only_match() {
        let raw = br#"{
            "product": "antigravity",
            "model": {"id": "gemini-pro"},
            "quota": {
                "gemini-weekly": {"remaining_fraction": 0.90},
                "deepseek-pro": {"remaining_fraction": 0.01}
            }
        }"#;
        let status = parse_status_input(raw).unwrap();
        let quota = status.antigravity.quota.as_ref().unwrap();
        assert_eq!("gemini-weekly", quota.bucket);
        assert!((quota.remaining_fraction.unwrap() - 0.90).abs() < 0.0001);
    }

    #[test]
    fn quota_amount_only_selects_lowest_remaining_amount() {
        let raw = br#"{
            "product": "antigravity",
            "model": {"id": "unknown-model"},
            "quota": {
                "a-bucket": {"remaining_amount": 900},
                "b-bucket": {"remaining_amount": 1}
            }
        }"#;
        let status = parse_status_input(raw).unwrap();
        let quota = status.antigravity.quota.as_ref().unwrap();
        assert_eq!("b-bucket", quota.bucket);
        assert_eq!(Some(1.0), quota.remaining_amount);
    }

    #[test]
    fn quota_selection_scales_with_large_model_id_and_many_buckets() {
        let filler = "x".repeat(64 * 1024);
        let mut quota = Map::new();
        for index in 0..500 {
            quota.insert(
                format!("bucket-{index:03}"),
                serde_json::json!({"remaining_fraction": 0.01}),
            );
        }
        quota.insert(
            "gemini-weekly".to_string(),
            serde_json::json!({"remaining_fraction": 0.90}),
        );
        let payload = serde_json::json!({
            "product": "antigravity",
            "model": {"id": format!("gemini-pro-{filler}")},
            "quota": Value::Object(quota),
        });
        let started = std::time::Instant::now();
        let status = parse_status_input(payload.to_string().as_bytes()).unwrap();
        let elapsed = started.elapsed();
        let quota = status.antigravity.quota.as_ref().unwrap();
        assert_eq!("gemini-weekly", quota.bucket);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "quota selection took too long: {elapsed:?}"
        );
    }
}
