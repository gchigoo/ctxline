use crate::status::{Product, StatusInfo};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MIN_DELTA_TOKENS: u64 = 15;
const MIN_DURATION_MS: u64 = 500;
const MAX_STEP_GAP_MS: u64 = 120_000;
const MAX_PLAUSIBLE_TOK_PER_SEC: f64 = 10_000.0;
const DEFAULT_ROLLING_WINDOW_SECS: u64 = 30;
const MAX_STORED_SAMPLES: usize = 128;
const STALE_FILE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeedConfig {
    /// If `Some(secs)`, compute rolling-window speed over the last `secs` seconds.
    /// If `None`, use active generation state tracking on Antigravity CLI and a
    /// default 30-second rolling window when `agent_state` is unavailable.
    pub window_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SpeedSample {
    ts_ms: u64,
    output_tokens: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct SpeedState {
    last_ts_ms: u64,
    last_output_tokens: u64,
    was_generating: bool,
    active_gen_ms: u64,
    last_tok_per_sec: Option<f64>,
    samples: Vec<SpeedSample>,
}

impl SpeedState {
    fn to_json_bytes(&self) -> Result<Vec<u8>, serde_json::Error> {
        let samples: Vec<Value> = self
            .samples
            .iter()
            .map(|s| json!([s.ts_ms, s.output_tokens]))
            .collect();
        let value = json!({
            "last_ts_ms": self.last_ts_ms,
            "last_output_tokens": self.last_output_tokens,
            "was_generating": self.was_generating,
            "active_gen_ms": self.active_gen_ms,
            "last_tok_per_sec": self.last_tok_per_sec,
            "samples": samples,
        });
        serde_json::to_vec(&value)
    }

    fn from_json_bytes(bytes: &[u8]) -> Option<Self> {
        let root: Value = serde_json::from_slice(bytes).ok()?;
        let obj = root.as_object()?;
        let last_ts_ms = obj.get("last_ts_ms")?.as_u64()?;
        let last_output_tokens = obj.get("last_output_tokens")?.as_u64()?;
        let was_generating = obj
            .get("was_generating")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let active_gen_ms = obj
            .get("active_gen_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let last_tok_per_sec = obj
            .get("last_tok_per_sec")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= MAX_PLAUSIBLE_TOK_PER_SEC);
        let mut samples = Vec::new();
        if let Some(arr) = obj.get("samples").and_then(Value::as_array) {
            for item in arr {
                if let Some(pair) = item.as_array() {
                    if let (Some(ts), Some(toks)) = (
                        pair.first().and_then(Value::as_u64),
                        pair.get(1).and_then(Value::as_u64),
                    ) {
                        samples.push(SpeedSample {
                            ts_ms: ts,
                            output_tokens: toks,
                        });
                    }
                }
            }
        }
        Some(Self {
            last_ts_ms,
            last_output_tokens,
            was_generating,
            active_gen_ms,
            last_tok_per_sec,
            samples,
        })
    }
}

/// Updates the local per-session speed state in the OS temporary directory and
/// returns the estimated output token throughput (`tok/s`), if enough valid
/// samples have been observed.
pub fn update_speed_for_status(status: &StatusInfo, config: SpeedConfig) -> Option<f64> {
    let session_id = status.session_id.as_deref()?;
    let output_tokens = status.total_output_tokens?;
    let now_ms = current_unix_ms()?;
    let cache_dir = default_cache_dir();
    update_speed_in_dir(
        &cache_dir,
        session_id,
        status,
        output_tokens,
        now_ms,
        config,
    )
}

pub(crate) fn update_speed_in_dir(
    cache_dir: &Path,
    session_id: &str,
    status: &StatusInfo,
    output_tokens: u64,
    now_ms: u64,
    config: SpeedConfig,
) -> Option<f64> {
    let state_path = cache_dir.join(format!("{:016x}.json", fnv1a64(session_id.as_bytes())));
    let mut is_new_session = false;
    let mut state = load_state(&state_path).unwrap_or_else(|| {
        is_new_session = true;
        SpeedState {
            last_ts_ms: now_ms,
            last_output_tokens: output_tokens,
            was_generating: is_active_generation(status),
            active_gen_ms: 0,
            last_tok_per_sec: None,
            samples: vec![SpeedSample {
                ts_ms: now_ms,
                output_tokens,
            }],
        }
    });

    if !is_new_session {
        advance_state(&mut state, status, output_tokens, now_ms, config);
    }

    let result = sanitize_speed(state.last_tok_per_sec);
    let _ = save_state_atomic(cache_dir, &state_path, &state);
    if is_new_session {
        cleanup_stale_files(cache_dir);
    }
    result
}

fn advance_state(
    state: &mut SpeedState,
    status: &StatusInfo,
    output_tokens: u64,
    now_ms: u64,
    config: SpeedConfig,
) {
    // Handle session rewind / counter reset cleanly.
    if output_tokens < state.last_output_tokens {
        state.last_ts_ms = now_ms;
        state.last_output_tokens = output_tokens;
        state.was_generating = is_active_generation(status);
        state.active_gen_ms = 0;
        state.last_tok_per_sec = None;
        state.samples.clear();
        state.samples.push(SpeedSample {
            ts_ms: now_ms,
            output_tokens,
        });
        return;
    }

    let dt_ms = now_ms.saturating_sub(state.last_ts_ms);
    let generating_now = is_active_generation(status);
    let use_active_gen = config.window_secs.is_none()
        && status.product == Product::Antigravity
        && status.antigravity.agent_state.is_some();

    if use_active_gen {
        if state.was_generating && dt_ms <= MAX_STEP_GAP_MS {
            state.active_gen_ms = state.active_gen_ms.saturating_add(dt_ms);
        }

        let delta_tokens = output_tokens.saturating_sub(state.last_output_tokens);
        if delta_tokens >= MIN_DELTA_TOKENS && state.active_gen_ms >= MIN_DURATION_MS {
            if let Some(instant_speed) = compute_rate(delta_tokens, state.active_gen_ms) {
                state.last_tok_per_sec = Some(match state.last_tok_per_sec {
                    Some(prev) if generating_now && state.was_generating => {
                        // Smooth streaming updates within the same active generation burst.
                        0.6 * instant_speed + 0.4 * prev
                    }
                    _ => instant_speed,
                });
                state.last_output_tokens = output_tokens;
                state.active_gen_ms = 0;
            }
        } else if delta_tokens > 0 && !state.was_generating && !generating_now {
            // Missed the active window completely; advance baseline without polluting speed.
            state.last_output_tokens = output_tokens;
            state.active_gen_ms = 0;
        } else if !generating_now && delta_tokens == 0 && dt_ms > MAX_STEP_GAP_MS {
            state.active_gen_ms = 0;
        }

        state.was_generating = generating_now;
        state.last_ts_ms = now_ms;
        record_rolling_sample(
            &mut state.samples,
            now_ms,
            output_tokens,
            DEFAULT_ROLLING_WINDOW_SECS,
        );
        return;
    }

    // Rolling-window mode (explicit `--speed-window` or Claude Code without `agent_state`).
    let window_secs = config.window_secs.unwrap_or(DEFAULT_ROLLING_WINDOW_SECS);
    record_rolling_sample(&mut state.samples, now_ms, output_tokens, window_secs);

    if let Some(rate) = compute_rolling_rate(&state.samples, output_tokens, now_ms) {
        state.last_tok_per_sec = Some(rate);
    }

    state.last_ts_ms = now_ms;
    state.last_output_tokens = output_tokens;
    state.was_generating = generating_now;
    state.active_gen_ms = 0;
}

fn record_rolling_sample(
    samples: &mut Vec<SpeedSample>,
    now_ms: u64,
    output_tokens: u64,
    window_secs: u64,
) {
    let window_ms = window_secs.saturating_mul(1_000);
    let cutoff = now_ms.saturating_sub(window_ms);

    if let Some(last) = samples.last_mut() {
        if last.ts_ms == now_ms {
            last.output_tokens = output_tokens;
        } else {
            samples.push(SpeedSample {
                ts_ms: now_ms,
                output_tokens,
            });
        }
    } else {
        samples.push(SpeedSample {
            ts_ms: now_ms,
            output_tokens,
        });
    }

    // Keep samples within the rolling window while preserving one boundary sample if helpful.
    samples.retain(|sample| sample.ts_ms >= cutoff);
    if samples.len() > MAX_STORED_SAMPLES {
        let excess = samples.len() - MAX_STORED_SAMPLES;
        samples.drain(..excess);
    }
}

fn compute_rolling_rate(
    samples: &[SpeedSample],
    latest_tokens: u64,
    latest_ts_ms: u64,
) -> Option<f64> {
    let first = samples.first()?;
    if latest_tokens <= first.output_tokens {
        return None;
    }
    let baseline_tokens = first.output_tokens;
    // Anchor at the last idle sample before tokens began increasing so pre-turn idle
    // time inside the window does not dilute throughput.
    let anchor = samples
        .iter()
        .rfind(|s| s.output_tokens == baseline_tokens)
        .unwrap_or(first);
    let delta_tokens = latest_tokens.saturating_sub(anchor.output_tokens);
    let dt_ms = latest_ts_ms.saturating_sub(anchor.ts_ms);
    if delta_tokens < MIN_DELTA_TOKENS || dt_ms < MIN_DURATION_MS {
        return None;
    }
    compute_rate(delta_tokens, dt_ms)
}

#[allow(clippy::cast_precision_loss)]
fn compute_rate(delta_tokens: u64, dt_ms: u64) -> Option<f64> {
    if delta_tokens < MIN_DELTA_TOKENS || dt_ms < MIN_DURATION_MS {
        return None;
    }
    let rate = (delta_tokens as f64) * 1_000.0 / (dt_ms as f64);
    sanitize_speed(Some(rate))
}

fn sanitize_speed(speed: Option<f64>) -> Option<f64> {
    speed.filter(|v| v.is_finite() && *v > 0.0 && *v <= MAX_PLAUSIBLE_TOK_PER_SEC)
}

fn is_active_generation(status: &StatusInfo) -> bool {
    if status.antigravity.tool_confirmation_pending {
        return false;
    }
    let Some(state) = status.antigravity.agent_state.as_deref() else {
        return false;
    };
    state.eq_ignore_ascii_case("working") || state.eq_ignore_ascii_case("thinking")
}

fn default_cache_dir() -> PathBuf {
    std::env::temp_dir().join("ctxline-speed")
}

fn load_state(path: &Path) -> Option<SpeedState> {
    let bytes = fs::read(path).ok()?;
    SpeedState::from_json_bytes(&bytes)
}

fn save_state_atomic(dir: &Path, path: &Path, state: &SpeedState) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let encoded = state.to_json_bytes().map_err(std::io::Error::other)?;
    let tmp_name = format!(
        "{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("state"),
        std::process::id()
    );
    let tmp_path = dir.join(tmp_name);
    fs::write(&tmp_path, encoded)?;
    if fs::rename(&tmp_path, path).is_err() {
        // On Windows, rename over an existing file can fail if the target exists.
        let _ = fs::remove_file(path);
        if fs::rename(&tmp_path, path).is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
    }
    Ok(())
}

fn cleanup_stale_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if let Ok(age) = now.duration_since(modified) {
            if age > STALE_FILE_TTL {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn current_unix_ms() -> Option<u64> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::AntigravityInfo;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ctxline-speed-test-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ag_status(state: &str, tool_confirm: bool) -> StatusInfo {
        StatusInfo {
            product: Product::Antigravity,
            session_id: Some("conv-123".to_string()),
            antigravity: AntigravityInfo {
                agent_state: Some(state.to_string()),
                tool_confirmation_pending: tool_confirm,
                ..AntigravityInfo::default()
            },
            ..StatusInfo::default()
        }
    }

    #[test]
    fn antigravity_active_speed_excludes_idle_and_tool_time() {
        let dir = TempDirGuard::new("ag-active");
        let cfg = SpeedConfig { window_secs: None };

        // Start idle with 1000 output tokens.
        assert!(
            update_speed_in_dir(&dir.0, "conv-123", &ag_status("idle", false), 1_000, 0, cfg)
                .is_none()
        );
        // 30s idle -> enter working (idle time must NOT be counted).
        assert!(
            update_speed_in_dir(
                &dir.0,
                "conv-123",
                &ag_status("working", false),
                1_000,
                30_000,
                cfg
            )
            .is_none()
        );
        // 2s later still working, then 2s later finishes with +400 tokens into tool_use.
        assert!(
            update_speed_in_dir(
                &dir.0,
                "conv-123",
                &ag_status("working", false),
                1_000,
                32_000,
                cfg
            )
            .is_none()
        );
        let speed = update_speed_in_dir(
            &dir.0,
            "conv-123",
            &ag_status("tool_use", false),
            1_400,
            34_000,
            cfg,
        )
        .unwrap();
        // 400 tokens / 4.0s = 100.0 tok/s
        assert!((speed - 100.0).abs() < 0.01);

        // 20s spent running a tool should preserve previous speed and not dilute next turn.
        let preserved = update_speed_in_dir(
            &dir.0,
            "conv-123",
            &ag_status("working", false),
            1_400,
            54_000,
            cfg,
        )
        .unwrap();
        assert!((preserved - 100.0).abs() < 0.01);

        // Next turn takes 2.0s and generates 160 tokens -> 80.0 tok/s.
        let next = update_speed_in_dir(
            &dir.0,
            "conv-123",
            &ag_status("idle", false),
            1_560,
            56_000,
            cfg,
        )
        .unwrap();
        assert!((next - 80.0).abs() < 0.01);
    }

    #[test]
    fn rolling_window_trims_leading_idle_time_for_claude_code() {
        let dir = TempDirGuard::new("claude-rolling");
        let cfg = SpeedConfig {
            window_secs: Some(30),
        };
        let status = StatusInfo {
            product: Product::ClaudeCode,
            session_id: Some("sess-1".to_string()),
            ..StatusInfo::default()
        };

        assert!(update_speed_in_dir(&dir.0, "sess-1", &status, 500, 1_000, cfg).is_none());
        // Still idle 10s later.
        assert!(update_speed_in_dir(&dir.0, "sess-1", &status, 500, 11_000, cfg).is_none());
        // 2s later +150 tokens -> anchored at t=11_000 => 150 / 2.0s = 75.0 tok/s.
        let speed = update_speed_in_dir(&dir.0, "sess-1", &status, 650, 13_000, cfg).unwrap();
        assert!((speed - 75.0).abs() < 0.01);
    }

    #[test]
    fn resets_cleanly_when_output_tokens_decrease() {
        let dir = TempDirGuard::new("reset");
        let cfg = SpeedConfig {
            window_secs: Some(30),
        };
        let status = StatusInfo {
            product: Product::ClaudeCode,
            session_id: Some("sess-2".to_string()),
            ..StatusInfo::default()
        };

        assert!(update_speed_in_dir(&dir.0, "sess-2", &status, 1_000, 1_000, cfg).is_none());
        assert!(update_speed_in_dir(&dir.0, "sess-2", &status, 1_200, 3_000, cfg).is_some());
        // Counter drops -> resets state cleanly.
        assert!(update_speed_in_dir(&dir.0, "sess-2", &status, 100, 4_000, cfg).is_none());
    }

    #[test]
    fn filters_tiny_token_bursts_and_short_intervals() {
        let dir = TempDirGuard::new("jitter");
        let cfg = SpeedConfig {
            window_secs: Some(30),
        };
        let status = StatusInfo {
            product: Product::ClaudeCode,
            session_id: Some("sess-3".to_string()),
            ..StatusInfo::default()
        };

        assert!(update_speed_in_dir(&dir.0, "sess-3", &status, 1_000, 1_000, cfg).is_none());
        // Too short (100ms) -> ignored.
        assert!(update_speed_in_dir(&dir.0, "sess-3", &status, 1_050, 1_100, cfg).is_none());
        // Too few tokens (+5) -> ignored.
        assert!(update_speed_in_dir(&dir.0, "sess-3", &status, 1_005, 5_000, cfg).is_none());
    }
}
