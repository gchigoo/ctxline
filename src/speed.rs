#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::fd::OwnedFd;

use crate::status::{Product, StatusInfo};
use serde_json::{Value, json};
#[cfg(any(not(unix), test))]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MIN_DELTA_TOKENS: u64 = 15;
const MIN_DURATION_MS: u64 = 500;
const MAX_STEP_GAP_MS: u64 = 120_000;
const ACTIVE_HEARTBEAT_MS: u64 = 10_000;
const MAX_PLAUSIBLE_TOK_PER_SEC: f64 = 10_000.0;
const DEFAULT_ROLLING_WINDOW_SECS: u64 = 30;
const MAX_STORED_SAMPLES: usize = 128;
const STALE_FILE_TTL_MS: u64 = 24 * 60 * 60 * 1_000;
const STALE_FILE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const STALE_TMP_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_CLEANUP_ENUM_ENTRIES: usize = 16_384;
const MAX_CLEANUP_SCAN_ENTRIES: usize = 64;
const MAX_STATE_FILE_BYTES: usize = 64 * 1024;
const MAX_TMP_CREATE_ATTEMPTS: usize = 8;

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdvanceDecision {
    SkipSave,
    Save,
}

#[derive(Debug)]
enum LoadStateResult {
    Loaded(SpeedState),
    MissingOrCorrupt,
    TransientError,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PersistStats {
    save_attempts: u32,
    save_successes: u32,
    lock_attempts: u32,
    lock_contended: bool,
    cleanup_ran: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum CacheFileKind {
    StateJson(String),
    LockFile(String),
    TempFile,
}

impl SpeedState {
    fn new_initial(now_ms: u64, output_tokens: u64, generating: bool) -> Self {
        Self {
            last_ts_ms: now_ms,
            last_output_tokens: output_tokens,
            was_generating: generating,
            active_gen_ms: 0,
            last_tok_per_sec: None,
            samples: vec![SpeedSample {
                ts_ms: now_ms,
                output_tokens,
            }],
        }
    }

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
    let (speed, _) = update_speed_in_dir_impl(
        cache_dir,
        session_id,
        status,
        output_tokens,
        now_ms,
        config,
        || {},
        rename_path,
        true,
        || current_unix_ms().unwrap_or(now_ms),
    );
    speed
}

fn rename_path(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn update_speed_in_dir_with_hooks<F, R, N>(
    cache_dir: &Path,
    session_id: &str,
    status: &StatusInfo,
    output_tokens: u64,
    now_ms: u64,
    config: SpeedConfig,
    before_lock: F,
    replace_fn: R,
    now_fn: N,
) -> (Option<f64>, PersistStats)
where
    F: FnOnce(),
    R: FnOnce(&Path, &Path) -> io::Result<()>,
    N: Fn() -> u64,
{
    update_speed_in_dir_impl(
        cache_dir,
        session_id,
        status,
        output_tokens,
        now_ms,
        config,
        before_lock,
        replace_fn,
        false,
        now_fn,
    )
}

#[allow(clippy::too_many_arguments)]
fn update_speed_in_dir_impl<F, R, N>(
    cache_dir: &Path,
    session_id: &str,
    status: &StatusInfo,
    output_tokens: u64,
    now_ms: u64,
    config: SpeedConfig,
    before_lock: F,
    replace_fn: R,
    use_anchored_rename: bool,
    now_fn: N,
) -> (Option<f64>, PersistStats)
where
    F: FnOnce(),
    R: FnOnce(&Path, &Path) -> io::Result<()>,
    N: Fn() -> u64,
{
    let hash = format!("{:016x}", fnv1a64(session_id.as_bytes()));
    let state_name = format!("{hash}.json");
    let lock_name = format!("{hash}.lock");
    let mut persist = PersistStats::default();

    let Ok(verified_dir) = VerifiedCacheDir::open_existing(cache_dir) else {
        return (None, persist);
    };

    // Phase 1: Lock-free pre-check (0 lock/disk writes on suppressed ticks).
    let fallback_result = match verified_dir
        .as_ref()
        .map_or(LoadStateResult::MissingOrCorrupt, |dir| {
            dir.load_state_file(&state_name)
        }) {
        LoadStateResult::TransientError => return (None, persist),
        LoadStateResult::MissingOrCorrupt => None,
        LoadStateResult::Loaded(mut preview) => {
            let decision = advance_state(&mut preview, status, output_tokens, now_ms, config);
            let speed = sanitize_speed(preview.last_tok_per_sec);
            if decision == AdvanceDecision::SkipSave {
                return (speed, persist);
            }
            speed
        }
    };

    before_lock();

    // Phase 2: Acquire non-blocking per-session lock, revalidate under lock, and publish.
    let dir = match verified_dir {
        Some(dir) => dir,
        None => match VerifiedCacheDir::open_or_create(cache_dir) {
            Ok(dir) => dir,
            Err(_) => return (fallback_result, persist),
        },
    };

    persist.lock_attempts += 1;
    let lock_guard = match SessionLock::try_acquire_in(&dir, &lock_name) {
        LockOutcome::Acquired(guard) => guard,
        LockOutcome::Contended => {
            persist.lock_contended = true;
            return (fallback_result, persist);
        }
        LockOutcome::IoError => return (fallback_result, persist),
    };

    let (state_to_save, is_new_session) = match dir.load_state_file(&state_name) {
        LoadStateResult::TransientError => return (fallback_result, persist),
        LoadStateResult::MissingOrCorrupt => (
            SpeedState::new_initial(now_ms, output_tokens, is_active_generation(status)),
            true,
        ),
        LoadStateResult::Loaded(mut fresh) => {
            // A suspended writer can wake up and try to publish a snapshot whose
            // timestamp is older than the state another writer just saved. Re-read
            // the live clock under the lock to distinguish suspension from a real
            // backward clock rollback (M10).
            let effective_now_ms =
                if now_ms < fresh.last_ts_ms && fresh.last_ts_ms - now_ms > MAX_STEP_GAP_MS {
                    let current_clock = now_fn();
                    if current_clock >= fresh.last_ts_ms
                        || fresh.last_ts_ms.saturating_sub(current_clock) <= MAX_STEP_GAP_MS
                    {
                        return (sanitize_speed(fresh.last_tok_per_sec), persist);
                    }
                    current_clock
                } else {
                    now_ms
                };
            let decision =
                advance_state(&mut fresh, status, output_tokens, effective_now_ms, config);
            if decision == AdvanceDecision::SkipSave {
                return (sanitize_speed(fresh.last_tok_per_sec), persist);
            }
            (fresh, false)
        }
    };

    let result = sanitize_speed(state_to_save.last_tok_per_sec);
    persist.save_attempts += 1;
    let save_ok = if use_anchored_rename {
        save_state_atomic_anchored(&dir, &state_name, &state_to_save).is_ok()
    } else {
        save_state_atomic_in_with_hook(
            &dir,
            cache_dir,
            &state_name,
            &cache_dir.join(&state_name),
            &state_to_save,
            replace_fn,
        )
        .is_ok()
    };
    if save_ok {
        persist.save_successes += 1;
    }

    drop(lock_guard);

    if is_new_session && save_ok {
        persist.cleanup_ran = true;
        cleanup_stale_files_in(&dir);
    }

    (result, persist)
}

fn advance_state(
    state: &mut SpeedState,
    status: &StatusInfo,
    output_tokens: u64,
    now_ms: u64,
    config: SpeedConfig,
) -> AdvanceDecision {
    let generating_now = is_active_generation(status);

    // 0. Expire stale state older than the cache TTL so old samples/speed never resurface.
    if now_ms.saturating_sub(state.last_ts_ms) > STALE_FILE_TTL_MS {
        state.last_ts_ms = now_ms;
        state.last_output_tokens = output_tokens;
        state.was_generating = generating_now;
        state.active_gen_ms = 0;
        state.last_tok_per_sec = None;
        state.samples.clear();
        state.samples.push(SpeedSample {
            ts_ms: now_ms,
            output_tokens,
        });
        return AdvanceDecision::Save;
    }

    // 1. Stale-timestamp precedence vs. genuine backward clock rollback.
    if now_ms < state.last_ts_ms {
        let behind_ms = state.last_ts_ms - now_ms;
        if behind_ms <= MAX_STEP_GAP_MS {
            return AdvanceDecision::SkipSave;
        }
        if output_tokens < state.last_output_tokens {
            state.last_tok_per_sec = None;
        }
        state.last_ts_ms = now_ms;
        state.last_output_tokens = output_tokens;
        state.was_generating = generating_now;
        state.active_gen_ms = 0;
        state.samples.clear();
        state.samples.push(SpeedSample {
            ts_ms: now_ms,
            output_tokens,
        });
        return AdvanceDecision::Save;
    }

    // 2. Counter rewind / session reset (same-ms lower counter is treated as stale).
    if output_tokens < state.last_output_tokens {
        if now_ms == state.last_ts_ms {
            return AdvanceDecision::SkipSave;
        }
        state.last_ts_ms = now_ms;
        state.last_output_tokens = output_tokens;
        state.was_generating = generating_now;
        state.active_gen_ms = 0;
        state.last_tok_per_sec = None;
        state.samples.clear();
        state.samples.push(SpeedSample {
            ts_ms: now_ms,
            output_tokens,
        });
        return AdvanceDecision::Save;
    }

    let dt_ms = now_ms.saturating_sub(state.last_ts_ms);
    let use_active_gen = config.window_secs.is_none()
        && status.product == Product::Antigravity
        && status.antigravity.agent_state.is_some();

    if use_active_gen {
        return advance_active_gen_state(state, output_tokens, now_ms, dt_ms, generating_now);
    }

    // Rolling-window mode (explicit `--speed-window` or Claude Code without `agent_state`).
    // Retains existing per-tick persistence semantics and clears residual active_gen_ms.
    let window_secs = config.window_secs.unwrap_or(DEFAULT_ROLLING_WINDOW_SECS);
    record_rolling_sample(&mut state.samples, now_ms, output_tokens, window_secs);

    match compute_rolling_rate_outcome(&state.samples, output_tokens, now_ms) {
        RollingRateOutcome::Value(rate) => {
            state.last_tok_per_sec = Some(rate);
        }
        RollingRateOutcome::Implausible => {
            // A rejected spike must reset the rolling history so it does not poison
            // subsequent throughput estimates, while preserving the last displayed speed.
            state.samples.clear();
            state.samples.push(SpeedSample {
                ts_ms: now_ms,
                output_tokens,
            });
        }
        RollingRateOutcome::Insufficient => {}
    }

    state.last_ts_ms = now_ms;
    state.last_output_tokens = output_tokens;
    state.was_generating = generating_now;
    state.active_gen_ms = 0;
    AdvanceDecision::Save
}

#[allow(clippy::too_many_lines)]
fn advance_active_gen_state(
    state: &mut SpeedState,
    output_tokens: u64,
    now_ms: u64,
    dt_ms: u64,
    generating_now: bool,
) -> AdvanceDecision {
    let delta_tokens = output_tokens.saturating_sub(state.last_output_tokens);

    // Step A: Expire stale idle accumulation BEFORE evaluating transitions or deltas.
    if !state.was_generating && dt_ms > MAX_STEP_GAP_MS {
        let expired_active = state.active_gen_ms > 0;
        state.active_gen_ms = 0;
        if delta_tokens > 0 {
            state.last_output_tokens = output_tokens;
        }
        if !generating_now && delta_tokens == 0 {
            if expired_active {
                state.last_ts_ms = now_ms;
                record_rolling_sample(
                    &mut state.samples,
                    now_ms,
                    output_tokens,
                    DEFAULT_ROLLING_WINDOW_SECS,
                );
                return AdvanceDecision::Save;
            }
            return AdvanceDecision::SkipSave;
        }
        state.was_generating = generating_now;
        state.last_ts_ms = now_ms;
        record_rolling_sample(
            &mut state.samples,
            now_ms,
            output_tokens,
            DEFAULT_ROLLING_WINDOW_SECS,
        );
        return AdvanceDecision::Save;
    }

    // Step A2: Sleep gap while previously generating. Exclude the sleep duration and
    // never let tokens produced across the gap poison the post-gap rate.
    if state.was_generating && dt_ms > MAX_STEP_GAP_MS {
        if delta_tokens > 0 {
            return advance_active_baseline(state, output_tokens, now_ms, generating_now, true);
        }
        state.was_generating = generating_now;
        state.last_ts_ms = now_ms;
        record_rolling_sample(
            &mut state.samples,
            now_ms,
            output_tokens,
            DEFAULT_ROLLING_WINDOW_SECS,
        );
        return AdvanceDecision::Save;
    }

    // Step B: Idle steady state within MAX_STEP_GAP_MS -> zero disk writes, keep last_ts_ms.
    if !state.was_generating && !generating_now && delta_tokens == 0 {
        return AdvanceDecision::SkipSave;
    }

    // Step C: Active accumulation, rate calculation, transitions, and 10s heartbeat.
    let candidate_active_ms = if state.was_generating && dt_ms <= MAX_STEP_GAP_MS {
        state.active_gen_ms.saturating_add(dt_ms)
    } else {
        state.active_gen_ms
    };

    if delta_tokens >= MIN_DELTA_TOKENS && candidate_active_ms >= MIN_DURATION_MS {
        if let Some(instant_speed) = compute_rate(delta_tokens, candidate_active_ms) {
            state.last_tok_per_sec = Some(match state.last_tok_per_sec {
                Some(prev) if generating_now && state.was_generating => {
                    // Smooth streaming updates within the same active generation burst.
                    0.6 * instant_speed + 0.4 * prev
                }
                _ => instant_speed,
            });
            state.last_output_tokens = output_tokens;
            state.active_gen_ms = 0;
            state.was_generating = generating_now;
            state.last_ts_ms = now_ms;
            record_rolling_sample(
                &mut state.samples,
                now_ms,
                output_tokens,
                DEFAULT_ROLLING_WINDOW_SECS,
            );
            return AdvanceDecision::Save;
        }
        // Implausible burst (> MAX_PLAUSIBLE_TOK_PER_SEC): advance the baseline cleanly
        // and reset rolling history so subsequent normal bursts are not poisoned, while
        // preserving the last displayed speed.
        return advance_active_baseline(state, output_tokens, now_ms, generating_now, true);
    }

    if delta_tokens > 0 && !state.was_generating && !generating_now {
        // Missed the active window completely; advance baseline without polluting speed.
        return advance_active_baseline(state, output_tokens, now_ms, generating_now, false);
    }

    if state.was_generating != generating_now {
        // State transition: commit immediately while keeping last_output_tokens intact.
        state.active_gen_ms = candidate_active_ms;
        state.was_generating = generating_now;
        state.last_ts_ms = now_ms;
        record_rolling_sample(
            &mut state.samples,
            now_ms,
            output_tokens,
            DEFAULT_ROLLING_WINDOW_SECS,
        );
        return AdvanceDecision::Save;
    }

    // Continuous active generation without accepted rate: throttle disk writes to 10s heartbeats.
    if dt_ms < ACTIVE_HEARTBEAT_MS {
        return AdvanceDecision::SkipSave;
    }

    // Heartbeat updates elapsed generation time and timestamp while keeping `last_output_tokens`
    // unchanged so accumulated sub-threshold tokens are not lost before rate acceptance.
    state.active_gen_ms = candidate_active_ms;
    state.last_ts_ms = now_ms;
    record_rolling_sample(
        &mut state.samples,
        now_ms,
        output_tokens,
        DEFAULT_ROLLING_WINDOW_SECS,
    );
    AdvanceDecision::Save
}

fn advance_active_baseline(
    state: &mut SpeedState,
    output_tokens: u64,
    now_ms: u64,
    generating_now: bool,
    reset_samples: bool,
) -> AdvanceDecision {
    state.last_output_tokens = output_tokens;
    state.active_gen_ms = 0;
    state.was_generating = generating_now;
    state.last_ts_ms = now_ms;
    if reset_samples {
        state.samples.clear();
        state.samples.push(SpeedSample {
            ts_ms: now_ms,
            output_tokens,
        });
    } else {
        record_rolling_sample(
            &mut state.samples,
            now_ms,
            output_tokens,
            DEFAULT_ROLLING_WINDOW_SECS,
        );
    }
    AdvanceDecision::Save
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
        downsample_rolling_samples(samples);
    }
}

/// Halves older samples while preserving the window start, the baseline anchor
/// transition, and the newest tail so long rolling windows retain their full time
/// horizon in `O(MAX_STORED_SAMPLES)` memory.
fn downsample_rolling_samples(samples: &mut Vec<SpeedSample>) {
    let total = samples.len();
    if total <= MAX_STORED_SAMPLES {
        return;
    }
    let tail_len = MAX_STORED_SAMPLES / 2;
    let tail_start = total - tail_len;
    let older_budget = MAX_STORED_SAMPLES - tail_len;
    let baseline_tokens = samples[0].output_tokens;
    let anchor = samples
        .iter()
        .rposition(|sample| sample.output_tokens == baseline_tokens);

    let mut forced = vec![false; tail_start];
    forced[0] = true;
    if let Some(anchor_idx) = anchor {
        if anchor_idx < tail_start {
            forced[anchor_idx] = true;
            if anchor_idx + 1 < tail_start {
                forced[anchor_idx + 1] = true;
            }
        }
    }

    let mut stride = 1_usize;
    let selected = loop {
        let mut indices = Vec::with_capacity(older_budget);
        for (idx, &is_forced) in forced.iter().enumerate() {
            if is_forced || idx % stride == 0 {
                indices.push(idx);
            }
        }
        if indices.len() <= older_budget || stride >= tail_start {
            break indices;
        }
        stride = stride.saturating_mul(2);
    };

    let mut next = Vec::with_capacity(MAX_STORED_SAMPLES);
    for idx in selected {
        next.push(samples[idx].clone());
    }
    next.extend_from_slice(&samples[tail_start..]);
    *samples = next;
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum RollingRateOutcome {
    Value(f64),
    Implausible,
    Insufficient,
}

fn compute_rolling_rate_outcome(
    samples: &[SpeedSample],
    latest_tokens: u64,
    latest_ts_ms: u64,
) -> RollingRateOutcome {
    let Some(first) = samples.first() else {
        return RollingRateOutcome::Insufficient;
    };
    if latest_tokens <= first.output_tokens {
        return RollingRateOutcome::Insufficient;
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
        return RollingRateOutcome::Insufficient;
    }
    match compute_rate(delta_tokens, dt_ms) {
        Some(rate) => RollingRateOutcome::Value(rate),
        None => RollingRateOutcome::Implausible,
    }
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
    #[cfg(unix)]
    let dir_name = format!("ctxline-speed-{}", current_uid());
    #[cfg(not(unix))]
    let dir_name = "ctxline-speed".to_string();
    std::env::temp_dir().join(dir_name)
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and simply returns the effective UID.
    unsafe { libc::geteuid() }
}

#[cfg(all(test, unix))]
fn cache_dir_is_safe(dir: &Path) -> bool {
    VerifiedCacheDir::open_existing(dir).is_ok()
}

struct CacheEntryMeta {
    is_regular: bool,
    modified: Option<SystemTime>,
}

#[cfg(unix)]
struct VerifiedCacheDir {
    fd: OwnedFd,
}

#[cfg(not(unix))]
struct VerifiedCacheDir {
    path: PathBuf,
}

#[cfg(unix)]
fn path_to_cstring(path: &Path) -> io::Result<CString> {
    use std::os::unix::ffi::OsStrExt;

    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "path contains interior NUL byte"))
}

#[cfg(unix)]
fn name_to_cstring(name: &str) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidInput,
            "filename contains interior NUL byte",
        )
    })
}

#[cfg(unix)]
fn system_time_from_stat(st: &libc::stat) -> Option<SystemTime> {
    let secs = u64::try_from(st.st_mtime).ok()?;
    let nsecs = u32::try_from(st.st_mtime_nsec).ok()?;
    if nsecs >= 1_000_000_000 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::new(secs, nsecs))
}

#[cfg(not(unix))]
fn metadata_is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

#[cfg(unix)]
impl VerifiedCacheDir {
    fn open_existing(path: &Path) -> io::Result<Option<Self>> {
        use std::os::fd::{AsRawFd, FromRawFd};

        let c_path = path_to_cstring(path)?;
        // SAFETY: `c_path` is a valid NUL-terminated path string.
        let raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(err);
        }
        // SAFETY: `raw` is a freshly opened file descriptor whose ownership moves into `fd`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is a live descriptor and `st` is valid writable memory.
        if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
        if !is_dir || st.st_uid != current_uid() || (st.st_mode & 0o022) != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "refusing insecure speed cache directory",
            ));
        }
        Ok(Some(Self { fd }))
    }

    fn open_or_create(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;

        if let Some(dir) = Self::open_existing(path)? {
            return Ok(dir);
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        Self::open_existing(path)?.ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                "speed cache directory missing after create",
            )
        })
    }

    fn load_state_file(&self, name: &str) -> LoadStateResult {
        use std::io::Read;
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::MetadataExt;

        let Ok(c_name) = name_to_cstring(name) else {
            return LoadStateResult::MissingOrCorrupt;
        };
        // SAFETY: `self.fd` is a live directory descriptor and `c_name` is NUL-terminated.
        let raw = unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let err = io::Error::last_os_error();
            return if is_missing_or_unsafe_state_path(&err) {
                LoadStateResult::MissingOrCorrupt
            } else {
                LoadStateResult::TransientError
            };
        }
        // SAFETY: `raw` is a freshly opened file descriptor whose ownership moves into `file`.
        let file = unsafe { File::from_raw_fd(raw) };
        let Ok(meta) = file.metadata() else {
            return LoadStateResult::TransientError;
        };
        if !meta.is_file() || meta.uid() != current_uid() {
            return LoadStateResult::MissingOrCorrupt;
        }
        let limit = u64::try_from(MAX_STATE_FILE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
        let mut limited = file.take(limit);
        let mut bytes = Vec::new();
        if limited.read_to_end(&mut bytes).is_err() {
            return LoadStateResult::TransientError;
        }
        if bytes.len() > MAX_STATE_FILE_BYTES {
            return LoadStateResult::MissingOrCorrupt;
        }
        parse_state_bytes(&bytes)
    }

    fn open_lock_file(&self, name: &str) -> io::Result<File> {
        use std::os::fd::{AsRawFd, FromRawFd};

        let c_name = name_to_cstring(name)?;
        // SAFETY: `self.fd` is a live directory descriptor and `c_name` is NUL-terminated.
        let raw = unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDWR
                    | libc::O_CREAT
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a freshly opened file descriptor whose ownership moves into `File`.
        Ok(unsafe { File::from_raw_fd(raw) })
    }

    fn verify_locked_entry(&self, file: &File, name: &str) -> io::Result<()> {
        use std::os::fd::AsRawFd;

        let mut fd_st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `file` holds a live descriptor and `fd_st` is valid writable memory.
        if unsafe { libc::fstat(file.as_raw_fd(), &raw mut fd_st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if (fd_st.st_mode & libc::S_IFMT) != libc::S_IFREG || fd_st.st_uid != current_uid() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing non-regular lock file",
            ));
        }
        let c_name = name_to_cstring(name)?;
        let mut entry_st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `self.fd` is a live directory descriptor and `c_name` is NUL-terminated.
        if unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                c_name.as_ptr(),
                &raw mut entry_st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if (entry_st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || entry_st.st_dev != fd_st.st_dev
            || entry_st.st_ino != fd_st.st_ino
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "lock file changed on disk",
            ));
        }
        Ok(())
    }

    fn create_exclusive_temp(&self, base_name: &str, pid: u32) -> io::Result<(File, String)> {
        use std::os::fd::{AsRawFd, FromRawFd};

        let mut last_err = None;
        for _ in 0..MAX_TMP_CREATE_ATTEMPTS {
            let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("{base_name}.{pid}.{seq}.tmp");
            let c_name = name_to_cstring(&name)?;
            // SAFETY: `self.fd` is live and `c_name` is a NUL-terminated path string.
            let raw = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if raw >= 0 {
                // SAFETY: `raw` is a freshly opened file descriptor owned by `File`.
                let file = unsafe { File::from_raw_fd(raw) };
                return Ok((file, name));
            }
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::AlreadyExists {
                last_err = Some(err);
                continue;
            }
            return Err(err);
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                ErrorKind::AlreadyExists,
                "exhausted temporary filename attempts",
            )
        }))
    }

    fn rename_entry(&self, from_name: &str, to_name: &str) -> io::Result<()> {
        use std::os::fd::AsRawFd;

        let from = name_to_cstring(from_name)?;
        let to = name_to_cstring(to_name)?;
        // SAFETY: `self.fd` is live and both names are NUL-terminated.
        let rc = unsafe {
            libc::renameat(
                self.fd.as_raw_fd(),
                from.as_ptr(),
                self.fd.as_raw_fd(),
                to.as_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn unlink_entry(&self, name: &str) -> io::Result<()> {
        use std::os::fd::AsRawFd;

        let c_name = name_to_cstring(name)?;
        // SAFETY: `self.fd` is live and `c_name` is NUL-terminated.
        let rc = unsafe { libc::unlinkat(self.fd.as_raw_fd(), c_name.as_ptr(), 0) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn fstatat_entry(&self, name: &str) -> io::Result<CacheEntryMeta> {
        use std::os::fd::AsRawFd;

        let c_name = name_to_cstring(name)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `self.fd` is live, `c_name` is NUL-terminated, and `st` is writable.
        let rc = unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                c_name.as_ptr(),
                &raw mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(CacheEntryMeta {
            is_regular: (st.st_mode & libc::S_IFMT) == libc::S_IFREG,
            modified: system_time_from_stat(&st),
        })
    }

    fn read_entry_names<F>(&self, max_entries: usize, mut visit: F) -> io::Result<()>
    where
        F: FnMut(&str),
    {
        use std::ffi::CStr;
        use std::os::fd::AsRawFd;

        // SAFETY: `self.fd` is a live directory descriptor; `dup` creates an owned duplicate.
        let dup_fd = unsafe { libc::dup(self.fd.as_raw_fd()) };
        if dup_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `dup_fd` is a freshly duplicated directory descriptor owned by `dirp`.
        let dirp = unsafe { libc::fdopendir(dup_fd) };
        if dirp.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `dup_fd` has not been transferred to `fdopendir` on failure.
            unsafe { libc::close(dup_fd) };
            return Err(err);
        }
        // `dup` shares the directory offset with the original directory fd, so rewind
        // the stream to ensure repeated snapshots start from the first entry.
        // SAFETY: `dirp` is a live directory stream from `fdopendir`.
        unsafe { libc::rewinddir(dirp) };
        let mut count = 0_usize;
        while count < max_entries {
            // SAFETY: `dirp` is a live directory stream from `fdopendir`.
            let entry = unsafe { libc::readdir(dirp) };
            if entry.is_null() {
                break;
            }
            count += 1;
            // SAFETY: `readdir` returns a valid entry with a NUL-terminated `d_name`.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if let Ok(name_str) = name.to_str() {
                if name_str != "." && name_str != ".." {
                    visit(name_str);
                }
            }
        }
        // SAFETY: `dirp` is live and owns the duplicated descriptor.
        let rc = unsafe { libc::closedir(dirp) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(not(unix))]
impl VerifiedCacheDir {
    fn open_existing(path: &Path) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink()
                    || !meta.is_dir()
                    || metadata_is_reparse_point(&meta)
                {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "refusing insecure speed cache directory",
                    ));
                }
                Ok(Some(Self {
                    path: path.to_path_buf(),
                }))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn open_or_create(path: &Path) -> io::Result<Self> {
        if let Some(dir) = Self::open_existing(path)? {
            return Ok(dir);
        }
        fs::create_dir_all(path)?;
        Self::open_existing(path)?.ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                "speed cache directory missing after create",
            )
        })
    }

    fn load_state_file(&self, name: &str) -> LoadStateResult {
        use std::io::Read;

        let path = self.path.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink()
                    || metadata_is_reparse_point(&meta)
                    || !meta.is_file()
                {
                    return LoadStateResult::MissingOrCorrupt;
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return LoadStateResult::MissingOrCorrupt;
            }
            Err(_) => return LoadStateResult::TransientError,
        }
        let file = match OpenOptions::new().read(true).open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return LoadStateResult::MissingOrCorrupt;
            }
            Err(_) => return LoadStateResult::TransientError,
        };
        let Ok(meta) = file.metadata() else {
            return LoadStateResult::TransientError;
        };
        if !meta.is_file() || metadata_is_reparse_point(&meta) {
            return LoadStateResult::MissingOrCorrupt;
        }
        let limit = u64::try_from(MAX_STATE_FILE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
        let mut limited = file.take(limit);
        let mut bytes = Vec::new();
        if limited.read_to_end(&mut bytes).is_err() {
            return LoadStateResult::TransientError;
        }
        if bytes.len() > MAX_STATE_FILE_BYTES {
            return LoadStateResult::MissingOrCorrupt;
        }
        parse_state_bytes(&bytes)
    }

    fn open_lock_file(&self, name: &str) -> io::Result<File> {
        let path = self.path.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta)
                if meta.file_type().is_symlink()
                    || metadata_is_reparse_point(&meta)
                    || !meta.is_file() =>
            {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "refusing insecure lock file",
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        let file = options.open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || metadata_is_reparse_point(&meta) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing non-regular lock file",
            ));
        }
        Ok(file)
    }

    fn verify_locked_entry(&self, file: &File, name: &str) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_file() || metadata_is_reparse_point(&meta) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing non-regular lock file",
            ));
        }
        let entry = fs::symlink_metadata(self.path.join(name))?;
        if !entry.is_file() || entry.file_type().is_symlink() || metadata_is_reparse_point(&entry) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "lock file changed on disk",
            ));
        }
        Ok(())
    }

    fn create_exclusive_temp(&self, base_name: &str, pid: u32) -> io::Result<(File, String)> {
        let mut last_err = None;
        for _ in 0..MAX_TMP_CREATE_ATTEMPTS {
            let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("{base_name}.{pid}.{seq}.tmp");
            let path = self.path.join(&name);
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            match options.open(&path) {
                Ok(file) => return Ok((file, name)),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                ErrorKind::AlreadyExists,
                "exhausted temporary filename attempts",
            )
        }))
    }

    fn rename_entry(&self, from_name: &str, to_name: &str) -> io::Result<()> {
        fs::rename(self.path.join(from_name), self.path.join(to_name))
    }

    fn unlink_entry(&self, name: &str) -> io::Result<()> {
        fs::remove_file(self.path.join(name))
    }

    fn fstatat_entry(&self, name: &str) -> io::Result<CacheEntryMeta> {
        let meta = fs::symlink_metadata(self.path.join(name))?;
        Ok(CacheEntryMeta {
            is_regular: meta.is_file()
                && !meta.file_type().is_symlink()
                && !metadata_is_reparse_point(&meta),
            modified: meta.modified().ok(),
        })
    }

    fn read_entry_names<F>(&self, max_entries: usize, mut visit: F) -> io::Result<()>
    where
        F: FnMut(&str),
    {
        let entries = fs::read_dir(&self.path)?;
        let mut count = 0_usize;
        for entry_res in entries {
            if count >= max_entries {
                break;
            }
            let Ok(entry) = entry_res else {
                continue;
            };
            count += 1;
            let name = entry.file_name();
            if let Some(name_str) = name.to_str() {
                visit(name_str);
            }
        }
        Ok(())
    }
}

fn parse_state_bytes(bytes: &[u8]) -> LoadStateResult {
    match SpeedState::from_json_bytes(bytes) {
        Some(state) => LoadStateResult::Loaded(state),
        None => LoadStateResult::MissingOrCorrupt,
    }
}

#[cfg(unix)]
fn is_missing_or_unsafe_state_path(err: &io::Error) -> bool {
    if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::IsADirectory) {
        return true;
    }
    let Some(code) = err.raw_os_error() else {
        return false;
    };
    code == libc::ELOOP || code == libc::ENOTDIR
}

enum LockOutcome {
    Acquired(SessionLock),
    Contended,
    IoError,
}

struct SessionLock {
    file: File,
}

impl SessionLock {
    fn try_acquire_in(dir: &VerifiedCacheDir, lock_name: &str) -> LockOutcome {
        let file = match dir.open_lock_file(lock_name) {
            Ok(file) => file,
            Err(err) => return classify_lock_open_error(&err),
        };
        if dir.verify_locked_entry(&file, lock_name).is_err() {
            return LockOutcome::IoError;
        }
        match try_lock_file(&file, dir, lock_name) {
            Ok(true) => LockOutcome::Acquired(Self { file }),
            Ok(false) => LockOutcome::Contended,
            Err(_) => LockOutcome::IoError,
        }
    }
}

fn classify_lock_open_error(err: &io::Error) -> LockOutcome {
    if is_lock_contention_error(err) {
        LockOutcome::Contended
    } else {
        LockOutcome::IoError
    }
}

#[cfg(windows)]
fn is_lock_contention_error(err: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};

    err.raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
        .is_some_and(|code| matches!(code, ERROR_LOCK_VIOLATION | ERROR_SHARING_VIOLATION))
}

#[cfg(not(windows))]
fn is_lock_contention_error(err: &io::Error) -> bool {
    err.kind() == ErrorKind::WouldBlock
}

#[cfg(windows)]
fn try_lock_file(file: &File, _dir: &VerifiedCacheDir, _lock_name: &str) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: `OVERLAPPED` is a plain C struct; all-zero specifies file offset 0.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    // SAFETY: `file` holds a live OS handle and `overlapped` is valid for the duration of the call.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &raw mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if is_lock_contention_error(&err) {
        Ok(false)
    } else {
        Err(err)
    }
}

#[cfg(windows)]
impl Drop for SessionLock {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        use windows_sys::Win32::System::IO::OVERLAPPED;

        // SAFETY: `OVERLAPPED` is a plain C struct; all-zero specifies file offset 0.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        // SAFETY: `self.file` holds the locked OS handle.
        let _ = unsafe { UnlockFileEx(self.file.as_raw_handle(), 0, 1, 0, &raw mut overlapped) };
    }
}

#[cfg(unix)]
fn try_lock_file(file: &File, dir: &VerifiedCacheDir, lock_name: &str) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    let raw_fd = file.as_raw_fd();
    loop {
        // SAFETY: `file` holds a live file descriptor.
        let rc = unsafe { libc::flock(raw_fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            ErrorKind::Interrupted => {}
            ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(err),
        }
    }

    // Confirm the locked fd still corresponds to `lock_name` in the verified directory.
    if dir.verify_locked_entry(file, lock_name).is_err() {
        // SAFETY: `file` holds the file descriptor we just locked.
        let _ = unsafe { libc::flock(raw_fd, libc::LOCK_UN) };
        return Ok(false);
    }
    Ok(true)
}

#[cfg(unix)]
impl Drop for SessionLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;

        // SAFETY: `self.file` holds the locked file descriptor.
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(not(any(unix, windows)))]
fn try_lock_file(_file: &File, _dir: &VerifiedCacheDir, _lock_name: &str) -> io::Result<bool> {
    Ok(true)
}

fn save_state_atomic_anchored(
    dir: &VerifiedCacheDir,
    state_name: &str,
    state: &SpeedState,
) -> io::Result<()> {
    let encoded = state.to_json_bytes().map_err(io::Error::other)?;
    let pid = std::process::id();
    let (mut tmp_file, tmp_name) = dir.create_exclusive_temp(state_name, pid)?;
    if let Err(err) = tmp_file.write_all(&encoded) {
        drop(tmp_file);
        let _ = dir.unlink_entry(&tmp_name);
        return Err(err);
    }
    drop(tmp_file);
    if let Err(err) = dir.rename_entry(&tmp_name, state_name) {
        let _ = dir.unlink_entry(&tmp_name);
        return Err(err);
    }
    Ok(())
}

fn save_state_atomic_in_with_hook<R>(
    dir: &VerifiedCacheDir,
    cache_dir: &Path,
    state_name: &str,
    path: &Path,
    state: &SpeedState,
    replace_fn: R,
) -> io::Result<()>
where
    R: FnOnce(&Path, &Path) -> io::Result<()>,
{
    let encoded = state.to_json_bytes().map_err(io::Error::other)?;
    let pid = std::process::id();
    let (mut tmp_file, tmp_name) = dir.create_exclusive_temp(state_name, pid)?;
    let tmp_path = cache_dir.join(&tmp_name);
    if let Err(err) = tmp_file.write_all(&encoded) {
        drop(tmp_file);
        let _ = dir.unlink_entry(&tmp_name);
        return Err(err);
    }
    drop(tmp_file);
    if let Err(err) = replace_fn(&tmp_path, path) {
        let _ = dir.unlink_entry(&tmp_name);
        return Err(err);
    }
    Ok(())
}

fn cleanup_stale_files_in(dir: &VerifiedCacheDir) {
    let now = SystemTime::now();
    cleanup_stale_files_in_at_with_seed(dir, now, cleanup_seed(now));
}

fn cleanup_seed(now: SystemTime) -> u64 {
    let nanos = now.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    });
    nanos ^ u64::from(std::process::id())
}

struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9e37_79b9_7f4a_7c15
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }
}

fn cleanup_stale_files_in_at_with_seed(dir: &VerifiedCacheDir, now: SystemTime, seed: u64) {
    // Algorithm R reservoir sampling keeps only `MAX_CLEANUP_SCAN_ENTRIES` candidate
    // names in memory while still giving entries beyond the first 1,024 a chance.
    let mut reservoir: Vec<String> = Vec::with_capacity(MAX_CLEANUP_SCAN_ENTRIES);
    let mut seen_count: u64 = 0;
    let mut rng = XorShift64::new(seed);
    let read_result = dir.read_entry_names(MAX_CLEANUP_ENUM_ENTRIES, |name| {
        if reservoir.len() < MAX_CLEANUP_SCAN_ENTRIES {
            reservoir.push(name.to_owned());
        } else {
            let range = seen_count.saturating_add(1);
            let pick = rng.next_u64() % range;
            let idx = usize::try_from(pick).unwrap_or(usize::MAX);
            if idx < MAX_CLEANUP_SCAN_ENTRIES {
                name.clone_into(&mut reservoir[idx]);
            }
        }
        seen_count = seen_count.saturating_add(1);
    });
    if read_result.is_err() {
        return;
    }

    for name in reservoir {
        let Some(kind) = parse_cache_filename(&name) else {
            continue;
        };
        match kind {
            CacheFileKind::TempFile => {
                if is_regular_file_older_than(dir, &name, now, STALE_TMP_TTL) {
                    let _ = dir.unlink_entry(&name);
                }
            }
            CacheFileKind::StateJson(hex16) => {
                if !is_regular_file_older_than(dir, &name, now, STALE_FILE_TTL) {
                    continue;
                }
                let lock_name = format!("{hex16}.lock");
                if let LockOutcome::Acquired(_guard) = SessionLock::try_acquire_in(dir, &lock_name)
                {
                    if is_regular_file_older_than(dir, &name, now, STALE_FILE_TTL)
                        && dir.unlink_entry(&name).is_ok()
                    {
                        let _ = dir.unlink_entry(&lock_name);
                    }
                }
            }
            CacheFileKind::LockFile(hex16) => {
                if !is_regular_file_older_than(dir, &name, now, STALE_FILE_TTL) {
                    continue;
                }
                let json_name = format!("{hex16}.json");
                if !entry_is_missing(dir, &json_name) {
                    continue;
                }
                if let LockOutcome::Acquired(_guard) = SessionLock::try_acquire_in(dir, &name) {
                    if entry_is_missing(dir, &json_name)
                        && is_regular_file_older_than(dir, &name, now, STALE_FILE_TTL)
                    {
                        let _ = dir.unlink_entry(&name);
                    }
                }
            }
        }
    }
}

fn parse_cache_filename(name: &str) -> Option<CacheFileKind> {
    if let Some(stem) = name.strip_suffix(".json") {
        if is_hex16(stem) {
            return Some(CacheFileKind::StateJson(stem.to_string()));
        }
        return None;
    }
    if let Some(stem) = name.strip_suffix(".lock") {
        if is_hex16(stem) {
            return Some(CacheFileKind::LockFile(stem.to_string()));
        }
        return None;
    }
    if let Some(without_tmp) = name.strip_suffix(".tmp") {
        let (hash, rest) = without_tmp.split_once(".json.")?;
        if !is_hex16(hash) {
            return None;
        }
        let valid_suffix = if let Some((pid, seq)) = rest.split_once('.') {
            is_ascii_digits(pid) && is_ascii_digits(seq)
        } else {
            is_ascii_digits(rest)
        };
        if valid_suffix {
            return Some(CacheFileKind::TempFile);
        }
    }
    None
}

fn is_hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_regular_file_older_than(
    dir: &VerifiedCacheDir,
    name: &str,
    now: SystemTime,
    ttl: Duration,
) -> bool {
    let Ok(meta) = dir.fstatat_entry(name) else {
        return false;
    };
    if !meta.is_regular {
        return false;
    }
    let Some(modified) = meta.modified else {
        return false;
    };
    now.duration_since(modified).is_ok_and(|age| age > ttl)
}

fn entry_is_missing(dir: &VerifiedCacheDir, name: &str) -> bool {
    matches!(dir.fstatat_entry(name), Err(err) if err.kind() == ErrorKind::NotFound)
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

    fn open_test_dir(path: &Path) -> VerifiedCacheDir {
        VerifiedCacheDir::open_existing(path)
            .unwrap()
            .expect("test cache dir exists")
    }

    fn load_state(path: &Path) -> LoadStateResult {
        let Some(parent) = path.parent() else {
            return LoadStateResult::MissingOrCorrupt;
        };
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return LoadStateResult::MissingOrCorrupt;
        };
        match VerifiedCacheDir::open_existing(parent) {
            Ok(Some(dir)) => dir.load_state_file(name),
            Ok(None) => LoadStateResult::MissingOrCorrupt,
            Err(_) => LoadStateResult::TransientError,
        }
    }

    struct TempDirGuard(PathBuf, bool);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            for _ in 0..64 {
                let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.subsec_nanos());
                let path = std::env::temp_dir().join(format!(
                    "ctxline-speed-test-{label}-{}-{seq}-{nanos}",
                    std::process::id()
                ));
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                match builder.create(&path) {
                    Ok(()) => return Self(path, true),
                    Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                    Err(err) => panic!("failed to create test temp dir: {err}"),
                }
            }
            panic!("exhausted test temp dir attempts");
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if self.1 {
                let _ = fs::remove_dir_all(&self.0);
            }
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

    fn tracked_update(
        dir: &Path,
        session_id: &str,
        status: &StatusInfo,
        output_tokens: u64,
        now_ms: u64,
        config: SpeedConfig,
    ) -> (Option<f64>, PersistStats) {
        update_speed_in_dir_with_hooks(
            dir,
            session_id,
            status,
            output_tokens,
            now_ms,
            config,
            || {},
            rename_path,
            || now_ms,
        )
    }

    fn session_hash(session_id: &str) -> String {
        format!("{:016x}", fnv1a64(session_id.as_bytes()))
    }

    #[test]
    fn antigravity_idle_steady_state_performs_zero_locks_and_zero_writes() {
        let dir = TempDirGuard::new("idle-zero-write");
        let cfg = SpeedConfig { window_secs: None };
        let sid = "idle-zero";
        let hash = session_hash(sid);
        let state_path = dir.0.join(format!("{hash}.json"));
        let lock_path = dir.0.join(format!("{hash}.lock"));

        // Seed a valid idle cache file without any `.lock` file present.
        let seeded = SpeedState {
            last_ts_ms: 1_000,
            last_output_tokens: 5_000,
            was_generating: false,
            active_gen_ms: 0,
            last_tok_per_sec: Some(82.5),
            samples: vec![SpeedSample {
                ts_ms: 1_000,
                output_tokens: 5_000,
            }],
        };
        fs::write(&state_path, seeded.to_json_bytes().unwrap()).unwrap();
        let bytes_before = fs::read(&state_path).unwrap();

        for step in 1..=30_u64 {
            let (speed, stats) = tracked_update(
                &dir.0,
                sid,
                &ag_status("idle", false),
                5_000,
                1_000 + step * 300,
                cfg,
            );
            assert!((speed.unwrap() - 82.5).abs() < 0.01);
            assert_eq!(0, stats.lock_attempts);
            assert_eq!(0, stats.save_attempts);
            assert_eq!(0, stats.save_successes);
            assert!(!stats.cleanup_ran);
        }
        // Even beyond MAX_STEP_GAP_MS when active_gen_ms is already 0, idle writes remain 0.
        let (speed, stats) = tracked_update(
            &dir.0,
            sid,
            &ag_status("idle", false),
            5_000,
            1_000 + MAX_STEP_GAP_MS + 10_000,
            cfg,
        );
        assert!((speed.unwrap() - 82.5).abs() < 0.01);
        assert_eq!(0, stats.lock_attempts);
        assert_eq!(0, stats.save_attempts);
        assert!(!lock_path.exists());
        assert_eq!(bytes_before, fs::read(&state_path).unwrap());
    }

    #[test]
    fn antigravity_idle_expiry_boundaries_and_post_gap_transitions() {
        let dir = TempDirGuard::new("idle-expiry");
        let cfg = SpeedConfig { window_secs: None };

        // Case 1: Idle boundary at exactly 120_000ms (retained, 0 writes) vs 120_001ms (expires once).
        let sid1 = "expiry-boundary";
        let _ = tracked_update(&dir.0, sid1, &ag_status("working", false), 100, 0, cfg);
        let (_, s_idle) = tracked_update(&dir.0, sid1, &ag_status("idle", false), 100, 400, cfg);
        assert_eq!(1, s_idle.save_successes);

        // At dt_ms = 120_000 (400 + 120_000 = 120_400): not expired, 0 writes.
        let (_, s_at_cap) = tracked_update(
            &dir.0,
            sid1,
            &ag_status("idle", false),
            100,
            400 + MAX_STEP_GAP_MS,
            cfg,
        );
        assert_eq!(0, s_at_cap.save_attempts);
        assert_eq!(0, s_at_cap.lock_attempts);

        // At dt_ms = 120_001 (400 + 120_001): expires active_gen_ms to 0 once.
        let (_, s_expired) = tracked_update(
            &dir.0,
            sid1,
            &ag_status("idle", false),
            100,
            400 + MAX_STEP_GAP_MS + 1,
            cfg,
        );
        assert_eq!(1, s_expired.save_attempts);
        assert_eq!(1, s_expired.save_successes);
        let state_after = match load_state(&dir.0.join(format!("{}.json", session_hash(sid1)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(0, state_after.active_gen_ms);

        // Subsequent idle ticks perform 0 writes.
        let (_, s_again) = tracked_update(
            &dir.0,
            sid1,
            &ag_status("idle", false),
            100,
            400 + MAX_STEP_GAP_MS + 5_000,
            cfg,
        );
        assert_eq!(0, s_again.save_attempts);

        // Case 2: Post-gap transition (Codex H2 counterexample):
        // 0ms working(100) -> 400ms idle(100) -> 121_000ms working(100) -> 121_600ms idle(160) => 100 tok/s.
        let sid2 = "expiry-post-gap-transition";
        let _ = tracked_update(&dir.0, sid2, &ag_status("working", false), 100, 0, cfg);
        let _ = tracked_update(&dir.0, sid2, &ag_status("idle", false), 100, 400, cfg);
        let _ = tracked_update(
            &dir.0,
            sid2,
            &ag_status("working", false),
            100,
            121_000,
            cfg,
        );
        let (speed, _) = tracked_update(&dir.0, sid2, &ag_status("idle", false), 160, 121_600, cfg);
        assert!(
            (speed.unwrap() - 100.0).abs() < 0.01,
            "expected 100.0 tok/s without stale 400ms, got {speed:?}"
        );

        // Case 3: Post-gap token jump expires stale active_gen_ms and preserves prior speed.
        let sid3 = "expiry-post-gap-jump";
        let _ = tracked_update(&dir.0, sid3, &ag_status("working", false), 100, 0, cfg);
        let (initial_speed, _) =
            tracked_update(&dir.0, sid3, &ag_status("idle", false), 200, 1_000, cfg);
        assert!((initial_speed.unwrap() - 100.0).abs() < 0.01);
        let _ = tracked_update(&dir.0, sid3, &ag_status("working", false), 200, 2_000, cfg);
        let _ = tracked_update(&dir.0, sid3, &ag_status("idle", false), 200, 2_600, cfg);
        // >120s later, token counter jumped while we missed active window.
        let (preserved, s_jump) = tracked_update(
            &dir.0,
            sid3,
            &ag_status("working", false),
            500,
            2_600 + MAX_STEP_GAP_MS + 1,
            cfg,
        );
        assert_eq!(1, s_jump.save_successes);
        assert!((preserved.unwrap() - 100.0).abs() < 0.01);
        let st3 = match load_state(&dir.0.join(format!("{}.json", session_hash(sid3)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(0, st3.active_gen_ms);
        assert_eq!(500, st3.last_output_tokens);
        assert!(st3.was_generating);
    }

    #[test]
    fn antigravity_active_heartbeat_boundaries_and_subthreshold_tokens() {
        let dir = TempDirGuard::new("heartbeat");
        let cfg = SpeedConfig { window_secs: None };

        // Boundary 9_999ms (0 writes) vs 10_000ms (1 write) + multiple heartbeats over 25s.
        let sid1 = "hb-boundary";
        let _ = tracked_update(&dir.0, sid1, &ag_status("working", false), 1_000, 0, cfg);
        let (_, s_before) = tracked_update(
            &dir.0,
            sid1,
            &ag_status("working", false),
            1_000,
            ACTIVE_HEARTBEAT_MS - 1,
            cfg,
        );
        assert_eq!(0, s_before.save_attempts);
        assert_eq!(0, s_before.lock_attempts);

        let (_, s_at) = tracked_update(
            &dir.0,
            sid1,
            &ag_status("working", false),
            1_000,
            ACTIVE_HEARTBEAT_MS,
            cfg,
        );
        assert_eq!(1, s_at.save_attempts);
        assert_eq!(1, s_at.save_successes);

        let (_, s_hb2) = tracked_update(
            &dir.0,
            sid1,
            &ag_status("working", false),
            1_000,
            ACTIVE_HEARTBEAT_MS * 2,
            cfg,
        );
        assert_eq!(1, s_hb2.save_successes);

        // Complete at 25s with +2500 tokens => 100.0 tok/s.
        let (speed, _) =
            tracked_update(&dir.0, sid1, &ag_status("idle", false), 3_500, 25_000, cfg);
        assert!((speed.unwrap() - 100.0).abs() < 0.01);

        // Sub-threshold token accumulation across heartbeat (Codex M5 counterexample):
        // 0ms working(100) -> 10_000ms working(110) -> 10_300ms working(115) => 15 / 10.3s = 1.4563 tok/s.
        let sid2 = "hb-subthreshold";
        let _ = tracked_update(&dir.0, sid2, &ag_status("working", false), 100, 0, cfg);
        let (mid_speed, s_mid) =
            tracked_update(&dir.0, sid2, &ag_status("working", false), 110, 10_000, cfg);
        assert!(mid_speed.is_none());
        assert_eq!(1, s_mid.save_successes);
        let mid_state = match load_state(&dir.0.join(format!("{}.json", session_hash(sid2)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(100, mid_state.last_output_tokens);
        assert_eq!(10_000, mid_state.active_gen_ms);
        assert_eq!(Some(110), mid_state.samples.last().map(|s| s.output_tokens));

        let (final_speed, s_final) =
            tracked_update(&dir.0, sid2, &ag_status("working", false), 115, 10_300, cfg);
        assert_eq!(1, s_final.save_successes);
        let expected = 15.0 * 1_000.0 / 10_300.0;
        assert!(
            (final_speed.unwrap() - expected).abs() < 0.01,
            "expected {expected}, got {final_speed:?}"
        );
    }

    #[test]
    fn antigravity_smoothing_tool_confirm_implausible_and_sleep_gap() {
        let dir = TempDirGuard::new("ag-edges");
        let cfg = SpeedConfig { window_secs: None };
        let sid = "ag-edge-sess";

        // 0ms working(1000) -> 1000ms working(1100) => 100.0 tok/s.
        let _ = tracked_update(&dir.0, sid, &ag_status("working", false), 1_000, 0, cfg);
        let (r1, _) = tracked_update(&dir.0, sid, &ag_status("working", false), 1_100, 1_000, cfg);
        assert!((r1.unwrap() - 100.0).abs() < 0.01);

        // Continuous working smoothing: +200 tok in 1s => instant 200, smoothed 0.6*200 + 0.4*100 = 160.
        let (r2, _) = tracked_update(&dir.0, sid, &ag_status("working", false), 1_300, 2_000, cfg);
        assert!((r2.unwrap() - 160.0).abs() < 0.01);

        // Implausible rate (>10_000 tok/s): +50_000 tokens in 1s => rejected, preserves 160.0
        // but advances the baseline so later bursts are not poisoned.
        let (r_imp, s_imp) = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            51_300,
            3_000,
            cfg,
        );
        assert!((r_imp.unwrap() - 160.0).abs() < 0.01);
        assert_eq!(1, s_imp.save_successes);
        let imp_state = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(51_300, imp_state.last_output_tokens);
        assert_eq!(0, imp_state.active_gen_ms);
        assert_eq!(3_000, imp_state.last_ts_ms);
        assert!((imp_state.last_tok_per_sec.unwrap() - 160.0).abs() < 0.01);

        // Subsequent normal burst: +50 tokens in 1.5s => ~33.3 tok/s (not poisoned).
        let expected_next = 50.0 * 1_000.0 / 1_500.0;
        let (r_next, _) =
            tracked_update(&dir.0, sid, &ag_status("idle", false), 51_350, 4_500, cfg);
        assert!(
            (r_next.unwrap() - expected_next).abs() < 0.01,
            "expected ~33.3 tok/s, got {r_next:?}"
        );

        // tool_confirmation_pending pauses generation even if agent_state == "working".
        let _ = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            51_350,
            4_500,
            cfg,
        );
        let (r_confirm, s_confirm) =
            tracked_update(&dir.0, sid, &ag_status("working", true), 51_350, 5_000, cfg);
        assert!((r_confirm.unwrap() - expected_next).abs() < 0.01);
        assert_eq!(1, s_confirm.save_successes);
        let confirm_state = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert!(!confirm_state.was_generating);
        assert_eq!(500, confirm_state.active_gen_ms);

        // Resume working, then long sleep gap (>120s) while still working: sleep is excluded.
        let resume_ts = 6_000;
        let _ = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            51_350,
            resume_ts,
            cfg,
        );
        let sleep_ts = resume_ts + MAX_STEP_GAP_MS + 60_000;
        let (_, s_sleep) = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            51_350,
            sleep_ts,
            cfg,
        );
        assert_eq!(1, s_sleep.save_successes);
        let sleep_state = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(500, sleep_state.active_gen_ms);
        assert_eq!(sleep_ts, sleep_state.last_ts_ms);
    }

    #[test]
    fn rolling_window_five_second_and_thirty_second_regression_cases() {
        let dir = TempDirGuard::new("rolling-regressions");
        let claude = |sid: &str| StatusInfo {
            product: Product::ClaudeCode,
            session_id: Some(sid.to_string()),
            ..StatusInfo::default()
        };

        // Codex H3 cases for `--speed-window 5`:
        let cfg5 = SpeedConfig {
            window_secs: Some(5),
        };
        // (a) 0ms:100, 900ms:100, 1200ms:160 -> None (300ms < 500ms min duration).
        assert!(update_speed_in_dir(&dir.0, "w5-a", &claude("w5-a"), 100, 0, cfg5).is_none());
        assert!(update_speed_in_dir(&dir.0, "w5-a", &claude("w5-a"), 100, 900, cfg5).is_none());
        assert!(update_speed_in_dir(&dir.0, "w5-a", &claude("w5-a"), 160, 1_200, cfg5).is_none());

        // (b) 0ms:100, 900ms:100, 1500ms:160 -> 60 / 0.6s = 100.0 tok/s.
        assert!(update_speed_in_dir(&dir.0, "w5-b", &claude("w5-b"), 100, 0, cfg5).is_none());
        assert!(update_speed_in_dir(&dir.0, "w5-b", &claude("w5-b"), 100, 900, cfg5).is_none());
        let r_b = update_speed_in_dir(&dir.0, "w5-b", &claude("w5-b"), 160, 1_500, cfg5).unwrap();
        assert!((r_b - 100.0).abs() < 0.01);

        // (c) 0ms:100, 900ms:100, 5100ms:160 -> 0ms evicted by 5s cutoff, 900ms anchors => 60 / 4.2s = 14.2857 tok/s.
        assert!(update_speed_in_dir(&dir.0, "w5-c", &claude("w5-c"), 100, 0, cfg5).is_none());
        assert!(update_speed_in_dir(&dir.0, "w5-c", &claude("w5-c"), 100, 900, cfg5).is_none());
        let r_c = update_speed_in_dir(&dir.0, "w5-c", &claude("w5-c"), 160, 5_100, cfg5).unwrap();
        assert!((r_c - (60.0 / 4.2)).abs() < 0.01);

        // Equivalent 30s window cutoff case:
        let cfg30 = SpeedConfig {
            window_secs: Some(30),
        };
        assert!(update_speed_in_dir(&dir.0, "w30", &claude("w30"), 100, 0, cfg30).is_none());
        assert!(update_speed_in_dir(&dir.0, "w30", &claude("w30"), 100, 900, cfg30).is_none());
        let r_30 = update_speed_in_dir(&dir.0, "w30", &claude("w30"), 160, 30_100, cfg30).unwrap();
        assert!((r_30 - (60.0 / 29.2)).abs() < 0.01);
    }

    #[test]
    fn mode_switch_normalizes_residual_active_gen_ms_and_preserves_speed() {
        let dir = TempDirGuard::new("mode-switch");
        let active_cfg = SpeedConfig { window_secs: None };
        let rolling_cfg = SpeedConfig {
            window_secs: Some(5),
        };
        let sid = "mode-switch-sess";

        // Establish speed 100 tok/s, then leave residual active_gen_ms = 400 while idle.
        let _ = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            1_000,
            0,
            active_cfg,
        );
        let (s1, _) = tracked_update(
            &dir.0,
            sid,
            &ag_status("idle", false),
            1_100,
            1_000,
            active_cfg,
        );
        assert!((s1.unwrap() - 100.0).abs() < 0.01);
        let _ = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            1_100,
            2_000,
            active_cfg,
        );
        let _ = tracked_update(
            &dir.0,
            sid,
            &ag_status("idle", false),
            1_100,
            2_400,
            active_cfg,
        );
        // Suppressed idle ticks in active mode.
        let (_, sup) = tracked_update(
            &dir.0,
            sid,
            &ag_status("idle", false),
            1_100,
            10_000,
            active_cfg,
        );
        assert_eq!(0, sup.save_attempts);

        // Explicit switch to `--speed-window 5` normalizes active_gen_ms = 0 and persists immediately.
        let (preserved, sw) = tracked_update(
            &dir.0,
            sid,
            &ag_status("idle", false),
            1_100,
            10_200,
            rolling_cfg,
        );
        assert!((preserved.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(1, sw.save_successes);
        let st = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(0, st.active_gen_ms);

        // Automatic mode switch when `agent_state` disappears while active_gen_ms > 0.
        let sid2 = "auto-mode-switch";
        let _ = tracked_update(
            &dir.0,
            sid2,
            &ag_status("working", false),
            100,
            0,
            active_cfg,
        );
        let _ = tracked_update(
            &dir.0,
            sid2,
            &ag_status("idle", false),
            100,
            400,
            active_cfg,
        );
        let no_state = StatusInfo {
            product: Product::Antigravity,
            session_id: Some(sid2.to_string()),
            ..StatusInfo::default()
        };
        let (_, auto_sw) = tracked_update(&dir.0, sid2, &no_state, 100, 700, active_cfg);
        assert_eq!(1, auto_sw.save_successes);
        let st2 = match load_state(&dir.0.join(format!("{}.json", session_hash(sid2)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(0, st2.active_gen_ms);
    }

    #[test]
    fn concurrent_older_writer_revalidates_and_preserves_newer_state() {
        let dir = TempDirGuard::new("concurrent-interleave");
        let cfg = SpeedConfig { window_secs: None };
        let sid = "race-sess";

        // Seed initial working state at t = 1_000 with 1_000 tokens.
        let _ = tracked_update(&dir.0, sid, &ag_status("working", false), 1_000, 1_000, cfg);

        // Writer A loads t=1_000 and intends to publish an older update at t=10_000 (lower tokens & working).
        // Before Writer A acquires the lock, Writer B publishes a newer state at t=11_000 (idle, 2_000 tokens => 100 tok/s).
        let (speed_a, stats_a) = update_speed_in_dir_with_hooks(
            &dir.0,
            sid,
            &ag_status("working", false),
            900,
            10_000,
            cfg,
            || {
                let (speed_b, stats_b) =
                    tracked_update(&dir.0, sid, &ag_status("idle", false), 2_000, 11_000, cfg);
                assert!((speed_b.unwrap() - 100.0).abs() < 0.01);
                assert_eq!(1, stats_b.save_successes);
            },
            rename_path,
            || 10_000,
        );

        // Writer A revalidated under lock, saw 10_000 < 11_000, skipped write, and returned B's speed.
        assert!((speed_a.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(1, stats_a.lock_attempts);
        assert_eq!(0, stats_a.save_attempts);

        let on_disk = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(11_000, on_disk.last_ts_ms);
        assert_eq!(2_000, on_disk.last_output_tokens);
        assert!(!on_disk.was_generating);
        assert!((on_disk.last_tok_per_sec.unwrap() - 100.0).abs() < 0.01);
    }

    #[test]
    fn session_lock_contention_is_nonblocking_and_skips_save() {
        let dir = TempDirGuard::new("lock-contention");
        let cfg = SpeedConfig { window_secs: None };
        let sid = "contended-sess";
        let hash = session_hash(sid);
        let lock_name = format!("{hash}.lock");

        let _ = tracked_update(&dir.0, sid, &ag_status("working", false), 1_000, 1_000, cfg);
        let bytes_before = fs::read(dir.0.join(format!("{hash}.json"))).unwrap();

        let vdir = open_test_dir(&dir.0);
        let LockOutcome::Acquired(held) = SessionLock::try_acquire_in(&vdir, &lock_name) else {
            panic!("expected to acquire test lock");
        };

        let (speed, stats) =
            tracked_update(&dir.0, sid, &ag_status("idle", false), 1_200, 3_000, cfg);
        assert!((speed.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(1, stats.lock_attempts);
        assert!(stats.lock_contended);
        assert_eq!(0, stats.save_attempts);
        assert_eq!(
            bytes_before,
            fs::read(dir.0.join(format!("{hash}.json"))).unwrap()
        );

        drop(held);
    }

    #[test]
    fn stale_timestamp_and_clock_rollback_precedence() {
        let dir = TempDirGuard::new("clock-precedence");
        let cfg = SpeedConfig { window_secs: None };
        let sid = "clock-sess";

        let _ = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            1_000,
            500_000,
            cfg,
        );
        let (speed, _) =
            tracked_update(&dir.0, sid, &ag_status("idle", false), 1_200, 502_000, cfg);
        assert!((speed.unwrap() - 100.0).abs() < 0.01);

        // Stale lower counter within 120s does NOT trigger rewind reset.
        let (s1, st1) =
            tracked_update(&dir.0, sid, &ag_status("working", false), 800, 501_000, cfg);
        assert!((s1.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(0, st1.save_attempts);

        // Same-millisecond lower counter also does NOT trigger rewind reset.
        let (s2, st2) = tracked_update(&dir.0, sid, &ag_status("idle", false), 800, 502_000, cfg);
        assert!((s2.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(0, st2.save_attempts);

        // Stale conflicting generation flag does NOT reactivate generation.
        let (s3, st3) = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            1_200,
            501_500,
            cfg,
        );
        assert!((s3.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(0, st3.save_attempts);

        // Genuine backward clock rollback (> 120s) with same tokens re-anchors and preserves speed.
        let (s4, st4) = tracked_update(
            &dir.0,
            sid,
            &ag_status("idle", false),
            1_200,
            502_000 - MAX_STEP_GAP_MS - 1_000,
            cfg,
        );
        assert!((s4.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(1, st4.save_successes);

        // Genuine later rewind (`now_ms > last_ts_ms` and lower tokens) clears speed.
        let (s5, st5) = tracked_update(
            &dir.0,
            sid,
            &ag_status("idle", false),
            100,
            502_000 - MAX_STEP_GAP_MS,
            cfg,
        );
        assert!(s5.is_none());
        assert_eq!(1, st5.save_successes);
    }

    #[test]
    fn persistence_replacement_failure_preserves_existing_file_and_cleans_temp() {
        let dir = TempDirGuard::new("replace-fail");
        let cfg = SpeedConfig { window_secs: None };
        let sid = "replace-fail-sess";
        let hash = session_hash(sid);
        let state_path = dir.0.join(format!("{hash}.json"));

        let _ = tracked_update(&dir.0, sid, &ag_status("working", false), 1_000, 1_000, cfg);
        let original_bytes = fs::read(&state_path).unwrap();

        let (_, stats) = update_speed_in_dir_with_hooks(
            &dir.0,
            sid,
            &ag_status("idle", false),
            1_200,
            3_000,
            cfg,
            || {},
            |_from, _to| Err(io::Error::new(ErrorKind::PermissionDenied, "injected lock")),
            || 3_000,
        );

        assert_eq!(1, stats.save_attempts);
        assert_eq!(0, stats.save_successes);
        assert_eq!(original_bytes, fs::read(&state_path).unwrap());

        let stray_tmps: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            stray_tmps.is_empty(),
            "expected zero stray tmp files, found {stray_tmps:?}"
        );
    }

    #[test]
    fn persistence_handles_existing_target_collision_and_missing_warm_dir() {
        let dir = TempDirGuard::new("persist-edges");
        let cfg = SpeedConfig { window_secs: None };
        let sid = "persist-edges-sess";
        let hash = session_hash(sid);

        // 1. Existing regular file replacement succeeds.
        let _ = tracked_update(&dir.0, sid, &ag_status("working", false), 1_000, 1_000, cfg);
        let (speed, stats) =
            tracked_update(&dir.0, sid, &ag_status("idle", false), 1_200, 3_000, cfg);
        assert!((speed.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(1, stats.save_successes);

        // 2. Exclusive temp creation skips pre-existing colliding `.tmp` without truncating it.
        let next_seq = TMP_FILE_SEQ.load(Ordering::Relaxed);
        let colliding = dir
            .0
            .join(format!("{hash}.json.{}.{next_seq}.tmp", std::process::id()));
        fs::write(&colliding, b"sentinel").unwrap();
        let (_, stats_col) =
            tracked_update(&dir.0, sid, &ag_status("working", false), 1_200, 4_000, cfg);
        assert_eq!(1, stats_col.save_successes);
        assert_eq!(b"sentinel", fs::read(&colliding).unwrap().as_slice());

        // 3. Missing warm cache directory is created on demand before anchored saves.
        let nested_dir = dir.0.join("nested-warm");
        let nested_state = nested_dir.join(format!("{hash}.json"));
        let st = SpeedState::new_initial(5_000, 1_200, false);
        let nested_verified = VerifiedCacheDir::open_or_create(&nested_dir).unwrap();
        assert!(save_state_atomic_anchored(&nested_verified, &format!("{hash}.json"), &st).is_ok());
        assert!(nested_state.exists());
    }

    #[test]
    fn corrupt_legacy_and_transient_read_errors_behave_safely() {
        let dir = TempDirGuard::new("load-errors");
        let cfg = SpeedConfig { window_secs: None };

        // 1. Corrupt/empty JSON recovers cleanly.
        let sid_corrupt = "corrupt-sess";
        let path_corrupt = dir.0.join(format!("{}.json", session_hash(sid_corrupt)));
        fs::write(&path_corrupt, b"{broken").unwrap();
        let (speed_c, stats_c) = tracked_update(
            &dir.0,
            sid_corrupt,
            &ag_status("idle", false),
            500,
            1_000,
            cfg,
        );
        assert!(speed_c.is_none());
        assert_eq!(1, stats_c.save_successes);
        assert!(stats_c.cleanup_ran);

        // 2. Legacy JSON missing optional fields preserves defaults.
        let sid_legacy = "legacy-sess";
        let path_legacy = dir.0.join(format!("{}.json", session_hash(sid_legacy)));
        fs::write(
            &path_legacy,
            br#"{"last_ts_ms":1000,"last_output_tokens":500}"#,
        )
        .unwrap();
        let loaded = match load_state(&path_legacy) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert!(!loaded.was_generating);
        assert_eq!(0, loaded.active_gen_ms);
        assert!(loaded.last_tok_per_sec.is_none());
        assert_eq!(0, loaded.samples.len());

        // 3. Initial save failure skips stale cleanup.
        let (_, stats_fail) = update_speed_in_dir_with_hooks(
            &dir.0,
            "init-fail",
            &ag_status("idle", false),
            100,
            1_000,
            cfg,
            || {},
            |_from, _to| Err(io::Error::new(ErrorKind::PermissionDenied, "fail")),
            || 1_000,
        );
        assert_eq!(1, stats_fail.save_attempts);
        assert_eq!(0, stats_fail.save_successes);
        assert!(!stats_fail.cleanup_ran);

        // 4. Windows transient sharing violation on read returns None, skips writes & cleanup.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            let sid_share = "share-violation-sess";
            let path_share = dir.0.join(format!("{}.json", session_hash(sid_share)));
            let seeded = SpeedState::new_initial(1_000, 500, false);
            let orig_bytes = seeded.to_json_bytes().unwrap();
            fs::write(&path_share, &orig_bytes).unwrap();

            let exclusive = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&path_share)
                .unwrap();

            let (speed_s, stats_s) = tracked_update(
                &dir.0,
                sid_share,
                &ag_status("working", false),
                600,
                2_000,
                cfg,
            );
            assert!(speed_s.is_none());
            assert_eq!(0, stats_s.lock_attempts);
            assert_eq!(0, stats_s.save_attempts);
            assert!(!stats_s.cleanup_ran);

            drop(exclusive);
            assert_eq!(orig_bytes, fs::read(&path_share).unwrap());
        }
    }

    #[test]
    fn cleanup_strictly_matches_owned_filenames_ttls_locks_and_scan_cap() {
        // 1. Filename parser tests.
        let valid_hex = "0123456789abcdef";
        assert_eq!(
            Some(CacheFileKind::StateJson(valid_hex.to_string())),
            parse_cache_filename("0123456789abcdef.json")
        );
        assert_eq!(
            Some(CacheFileKind::LockFile(valid_hex.to_string())),
            parse_cache_filename("0123456789abcdef.lock")
        );
        assert_eq!(
            Some(CacheFileKind::TempFile),
            parse_cache_filename("0123456789abcdef.json.1234.tmp")
        );
        assert_eq!(
            Some(CacheFileKind::TempFile),
            parse_cache_filename("0123456789abcdef.json.1234.56.tmp")
        );
        assert_eq!(None, parse_cache_filename("other.json"));
        assert_eq!(None, parse_cache_filename("backup.tmp"));
        assert_eq!(None, parse_cache_filename("0123456789ABCDEF.json"));
        assert_eq!(
            None,
            parse_cache_filename("0123456789abcdef.json.1.2.3.tmp")
        );
        assert_eq!(None, parse_cache_filename("0123456789abcdef.json.abc.tmp"));

        // 2. TTL boundaries, unrelated files, dirs, and lock coordination.
        let dir = TempDirGuard::new("cleanup-rules");
        let unrelated_json = dir.0.join("other.json");
        let unrelated_tmp = dir.0.join("backup.tmp");
        let sub_dir = dir.0.join("0123456789abcdef.json");
        fs::write(&unrelated_json, b"{}").unwrap();
        fs::write(&unrelated_tmp, b"tmp").unwrap();
        fs::create_dir(&sub_dir).unwrap();

        let owned_tmp = dir.0.join("1111111111111111.json.42.0.tmp");
        let owned_json = dir.0.join("2222222222222222.json");
        let owned_json_lock = dir.0.join("2222222222222222.lock");
        let locked_json = dir.0.join("3333333333333333.json");
        let locked_json_lock = dir.0.join("3333333333333333.lock");
        let orphan_lock = dir.0.join("4444444444444444.lock");
        let paired_lock_json = dir.0.join("5555555555555555.json");
        let paired_lock = dir.0.join("5555555555555555.lock");

        for p in [
            &owned_tmp,
            &owned_json,
            &owned_json_lock,
            &locked_json,
            &locked_json_lock,
            &orphan_lock,
            &paired_lock_json,
            &paired_lock,
        ] {
            fs::write(p, b"{}").unwrap();
        }

        let vdir = open_test_dir(&dir.0);
        let now = SystemTime::now();
        // At +4m: nothing deleted.
        cleanup_stale_files_in_at_with_seed(&vdir, now + Duration::from_secs(4 * 60), 7);
        assert!(owned_tmp.exists());
        assert!(owned_json.exists());

        // At +5m + 5s: owned `.tmp` removed; `.json`, `.lock`, and unrelated files preserved.
        cleanup_stale_files_in_at_with_seed(&vdir, now + STALE_TMP_TTL + Duration::from_secs(5), 7);
        assert!(!owned_tmp.exists());
        assert!(owned_json.exists());
        assert!(unrelated_tmp.exists());

        // Hold lock on `3333...` while running +25h cleanup.
        let LockOutcome::Acquired(held) =
            SessionLock::try_acquire_in(&vdir, "3333333333333333.lock")
        else {
            panic!("expected lock");
        };
        cleanup_stale_files_in_at_with_seed(
            &vdir,
            now + STALE_FILE_TTL + Duration::from_secs(60),
            7,
        );
        drop(held);

        assert!(!owned_json.exists());
        assert!(!owned_json_lock.exists());
        assert!(locked_json.exists(), "locked json must not be deleted");
        assert!(
            locked_json_lock.exists(),
            "locked lock file must not be deleted"
        );
        assert!(!orphan_lock.exists());
        assert!(unrelated_json.exists());
        assert!(unrelated_tmp.exists());
        assert!(sub_dir.is_dir());

        // 3. Raw 64-entry scan cap test.
        let cap_dir = TempDirGuard::new("cleanup-cap");
        for i in 0..80_u64 {
            let p = cap_dir.0.join(format!("{i:016x}.json.1.{i}.tmp"));
            fs::write(p, b"x").unwrap();
        }
        let cap_handle = open_test_dir(&cap_dir.0);
        cleanup_stale_files_in_at_with_seed(
            &cap_handle,
            SystemTime::now() + STALE_TMP_TTL + Duration::from_secs(60),
            7,
        );
        let remaining = fs::read_dir(&cap_dir.0).unwrap().count();
        assert_eq!(
            80 - MAX_CLEANUP_SCAN_ENTRIES,
            remaining,
            "expected exactly MAX_CLEANUP_SCAN_ENTRIES deletions in one pass"
        );
    }

    fn set_file_mtime(path: &Path, time: SystemTime) {
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    #[test]
    fn cleanup_reservoir_reaches_stale_entries_past_first_thousand_entries() {
        let dir = TempDirGuard::new("cleanup-reservoir");
        let now = SystemTime::now();
        let stale_time = now
            .checked_sub(STALE_TMP_TTL + Duration::from_secs(60))
            .unwrap();

        // 1,124 entries total (>1,100): 1,024 fresh entries followed by 100 stale entries.
        let mut fresh_paths = Vec::new();
        for i in 0..1_024_u64 {
            let path = dir.0.join(format!("{i:016x}.json.1.{i}.tmp"));
            fs::write(&path, b"x").unwrap();
            set_file_mtime(&path, now);
            fresh_paths.push(path);
        }
        let mut stale_paths = Vec::new();
        for i in 1_024..1_124_u64 {
            let path = dir.0.join(format!("{i:016x}.json.1.{i}.tmp"));
            fs::write(&path, b"x").unwrap();
            set_file_mtime(&path, stale_time);
            stale_paths.push(path);
        }

        let vdir = open_test_dir(&dir.0);
        let mut previously_removed = 0_usize;
        let mut stale_tail_reached = false;
        for seed in 1..=20_000_u64 {
            cleanup_stale_files_in_at_with_seed(&vdir, now, seed);
            let removed_now = stale_paths.iter().filter(|path| !path.exists()).count();
            assert!(
                removed_now.saturating_sub(previously_removed) <= MAX_CLEANUP_SCAN_ENTRIES,
                "one cleanup pass removed more than MAX_CLEANUP_SCAN_ENTRIES entries"
            );
            if removed_now > 0 {
                stale_tail_reached = true;
            }
            previously_removed = removed_now;
            if removed_now == stale_paths.len() {
                break;
            }
        }
        assert!(
            stale_tail_reached && previously_removed == stale_paths.len(),
            "reservoir sampling failed to reach stale entries past index 1,024"
        );
        for path in &fresh_paths {
            assert!(
                path.exists(),
                "fresh entry {path:?} must not be deleted by cleanup"
            );
        }
        assert_eq!(1_024, fs::read_dir(&dir.0).unwrap().count());
    }

    #[cfg(unix)]
    #[test]
    fn unix_load_state_refuses_symlink_to_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let dir = TempDirGuard::new("symlink-fifo");
        let fifo_path = dir.0.join("target.fifo");
        let fifo_c = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_c` is a valid NUL-terminated path string.
        let rc = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(0, rc);

        let sid = "symlink-fifo-sess";
        let hash = session_hash(sid);
        let state_path = dir.0.join(format!("{hash}.json"));
        symlink(&fifo_path, &state_path).unwrap();

        let path_for_thread = state_path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(load_state(&path_for_thread));
        });
        let result = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("load_state must not block on a symlink to a FIFO");
        assert!(matches!(result, LoadStateResult::MissingOrCorrupt));

        let cfg = SpeedConfig { window_secs: None };
        let (speed, stats) =
            tracked_update(&dir.0, sid, &ag_status("idle", false), 100, 1_000, cfg);
        assert!(speed.is_none());
        assert_eq!(1, stats.save_successes);
        assert!(
            fs::symlink_metadata(&state_path)
                .unwrap()
                .file_type()
                .is_file()
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_cache_dir_and_files_use_restrictive_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let parent = TempDirGuard::new("perms");
        let cache_dir = parent.0.join("ctxline-speed-test");
        let sid = "perms-sess";
        let cfg = SpeedConfig { window_secs: None };
        let _ = tracked_update(&cache_dir, sid, &ag_status("idle", false), 100, 1_000, cfg);

        let dir_mode = fs::symlink_metadata(&cache_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(0o700, dir_mode);

        let hash = session_hash(sid);
        let state_path = cache_dir.join(format!("{hash}.json"));
        let lock_path = cache_dir.join(format!("{hash}.lock"));
        for path in [&state_path, &lock_path] {
            let mode = fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(0o600, mode, "unexpected mode for {path:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_cache_dir_rejects_group_or_world_writable() {
        use std::os::unix::fs::PermissionsExt;

        let parent = TempDirGuard::new("insecure-dir");
        let cache_dir = parent.0.join("cache");
        fs::create_dir(&cache_dir).unwrap();

        fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(cache_dir_is_safe(&cache_dir));

        fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(cache_dir_is_safe(&cache_dir));

        fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(!cache_dir_is_safe(&cache_dir));

        fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!cache_dir_is_safe(&cache_dir));

        fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn sleep_gap_while_generating_reanchors_baseline_and_resets_samples() {
        let dir = TempDirGuard::new("m8-sleep-gap");
        let cfg = SpeedConfig { window_secs: None };
        let sid = "m8-sleep-gap-sess";

        assert!(
            update_speed_in_dir(&dir.0, sid, &ag_status("working", false), 100, 0, cfg).is_none()
        );
        // 0s working(100) -> 180s working(1100): the sleep gap is excluded and the
        // baseline/samples are re-anchored at the new timestamp.
        let (mid_speed, mid_stats) = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            1_100,
            180_000,
            cfg,
        );
        assert!(mid_speed.is_none());
        assert_eq!(1, mid_stats.save_successes);
        let state_after_gap = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(180_000, state_after_gap.last_ts_ms);
        assert_eq!(1_100, state_after_gap.last_output_tokens);
        assert_eq!(0, state_after_gap.active_gen_ms);
        assert_eq!(
            vec![SpeedSample {
                ts_ms: 180_000,
                output_tokens: 1_100,
            }],
            state_after_gap.samples
        );

        // 1s later +100 tokens => 100.0 tok/s.
        let speed =
            update_speed_in_dir(&dir.0, sid, &ag_status("idle", false), 1_200, 181_000, cfg)
                .unwrap();
        assert!((speed - 100.0).abs() < 0.01, "got {speed}");
    }

    #[test]
    fn implausible_spike_resets_samples_in_active_and_rolling_modes() {
        let dir = TempDirGuard::new("m9-spike-reset");
        let active_cfg = SpeedConfig { window_secs: None };
        let rolling_cfg = SpeedConfig {
            window_secs: Some(30),
        };

        // Active mode: 0s working(0) -> 1s working(50_000) is implausible (>10_000 tok/s).
        let sid = "m9-active-sess";
        assert!(
            update_speed_in_dir(&dir.0, sid, &ag_status("working", false), 0, 0, active_cfg)
                .is_none()
        );
        assert!(
            update_speed_in_dir(
                &dir.0,
                sid,
                &ag_status("working", false),
                50_000,
                1_000,
                active_cfg
            )
            .is_none()
        );
        let active_state = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(50_000, active_state.last_output_tokens);
        assert_eq!(
            vec![SpeedSample {
                ts_ms: 1_000,
                output_tokens: 50_000,
            }],
            active_state.samples
        );

        // Switch to `--speed-window 30` at 6s with 50_250 tokens => 250 / 5.0s = 50.0 tok/s.
        let speed = update_speed_in_dir(
            &dir.0,
            sid,
            &ag_status("working", false),
            50_250,
            6_000,
            rolling_cfg,
        )
        .unwrap();
        assert!((speed - 50.0).abs() < 0.01, "got {speed}");

        // Rolling mode directly: rejected spike resets history to the current sample while
        // preserving the last displayed speed.
        let sid_rolling = "m9-rolling-sess";
        let rolling_status = StatusInfo {
            product: Product::ClaudeCode,
            session_id: Some(sid_rolling.to_string()),
            ..StatusInfo::default()
        };
        assert!(
            update_speed_in_dir(&dir.0, sid_rolling, &rolling_status, 0, 0, rolling_cfg).is_none()
        );
        let r1 = update_speed_in_dir(
            &dir.0,
            sid_rolling,
            &rolling_status,
            100,
            1_000,
            rolling_cfg,
        )
        .unwrap();
        assert!((r1 - 100.0).abs() < 0.01);
        let r_spike = update_speed_in_dir(
            &dir.0,
            sid_rolling,
            &rolling_status,
            50_250,
            2_000,
            rolling_cfg,
        )
        .unwrap();
        assert!((r_spike - 100.0).abs() < 0.01);
        let rolling_state =
            match load_state(&dir.0.join(format!("{}.json", session_hash(sid_rolling)))) {
                LoadStateResult::Loaded(s) => s,
                other => panic!("expected Loaded, got {other:?}"),
            };
        assert_eq!(
            vec![SpeedSample {
                ts_ms: 2_000,
                output_tokens: 50_250,
            }],
            rolling_state.samples
        );
        let r_after = update_speed_in_dir(
            &dir.0,
            sid_rolling,
            &rolling_status,
            50_350,
            4_000,
            rolling_cfg,
        )
        .unwrap();
        assert!((r_after - 50.0).abs() < 0.01, "got {r_after}");
    }

    #[test]
    fn suspended_writer_rechecks_live_clock_under_lock_and_preserves_newer_state() {
        let dir = TempDirGuard::new("m10-suspended-writer");
        let cfg = SpeedConfig { window_secs: None };
        let sid = "m10-suspended-sess";
        let state_path = dir.0.join(format!("{}.json", session_hash(sid)));
        let fresh = SpeedState {
            last_ts_ms: 140_000,
            last_output_tokens: 2_000,
            was_generating: false,
            active_gen_ms: 0,
            last_tok_per_sec: Some(100.0),
            samples: vec![SpeedSample {
                ts_ms: 140_000,
                output_tokens: 2_000,
            }],
        };
        fs::write(&state_path, fresh.to_json_bytes().unwrap()).unwrap();

        // Suspended writer still has now_ms = 10s, while the newer state is at 140s and
        // the live clock is 141s.
        let (speed, stats) = update_speed_in_dir_with_hooks(
            &dir.0,
            sid,
            &ag_status("idle", false),
            1_500,
            10_000,
            cfg,
            || {},
            rename_path,
            || 141_000,
        );
        assert!((speed.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(1, stats.lock_attempts);
        assert_eq!(0, stats.save_attempts);
        assert_eq!(0, stats.save_successes);

        let on_disk = match load_state(&state_path) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(140_000, on_disk.last_ts_ms);
        assert_eq!(2_000, on_disk.last_output_tokens);
        assert!((on_disk.last_tok_per_sec.unwrap() - 100.0).abs() < 0.01);
    }

    #[cfg(unix)]
    #[test]
    fn temp_dir_guard_is_private_and_only_removes_owned_directories() {
        use std::os::unix::fs::PermissionsExt;

        let guard = TempDirGuard::new("m12-guard");
        let mode = fs::symlink_metadata(&guard.0).unwrap().permissions().mode() & 0o777;
        assert_eq!(0o700, mode);

        let path = guard.0.clone();
        let unowned = TempDirGuard(path.clone(), false);
        drop(unowned);
        assert!(
            path.exists(),
            "guard must not remove directories it did not create"
        );
        drop(guard);
        assert!(!path.exists());
    }

    #[test]
    fn stale_loaded_state_older_than_ttl_is_expired_cleanly() {
        let dir = TempDirGuard::new("l2-stale-state");
        let sid = "stale-state-expire-sess";
        let state_path = dir.0.join(format!("{}.json", session_hash(sid)));
        let seeded = SpeedState {
            last_ts_ms: 1_000,
            last_output_tokens: 1_000,
            was_generating: true,
            active_gen_ms: 900,
            last_tok_per_sec: Some(88.0),
            samples: vec![
                SpeedSample {
                    ts_ms: 1_000,
                    output_tokens: 1_000,
                },
                SpeedSample {
                    ts_ms: 2_000,
                    output_tokens: 2_000,
                },
            ],
        };
        fs::write(&state_path, seeded.to_json_bytes().unwrap()).unwrap();

        let now_ms = 1_000 + STALE_FILE_TTL_MS + 1;
        let cfg = SpeedConfig { window_secs: None };
        let (speed, stats) =
            tracked_update(&dir.0, sid, &ag_status("idle", false), 1_500, now_ms, cfg);
        assert!(speed.is_none());
        assert_eq!(1, stats.save_successes);

        let reloaded = match load_state(&state_path) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(now_ms, reloaded.last_ts_ms);
        assert_eq!(1_500, reloaded.last_output_tokens);
        assert_eq!(0, reloaded.active_gen_ms);
        assert!(!reloaded.was_generating);
        assert!(reloaded.last_tok_per_sec.is_none());
        assert_eq!(
            vec![SpeedSample {
                ts_ms: now_ms,
                output_tokens: 1_500,
            }],
            reloaded.samples
        );
    }

    #[test]
    fn long_rolling_window_downsamples_without_losing_anchor_or_recent_samples() {
        let dir = TempDirGuard::new("l3-downsample");
        let cfg = SpeedConfig {
            window_secs: Some(300),
        };
        let sid = "downsample-sess";
        let status = StatusInfo {
            product: Product::ClaudeCode,
            session_id: Some(sid.to_string()),
            ..StatusInfo::default()
        };

        assert!(update_speed_in_dir(&dir.0, sid, &status, 0, 0, cfg).is_none());
        let mut last_speed = None;
        for sec in 1..=300_u64 {
            let tokens = if sec <= 150 {
                sec * 100
            } else {
                15_000 + (sec - 150) * 20
            };
            last_speed = update_speed_in_dir(&dir.0, sid, &status, tokens, sec * 1_000, cfg);
        }

        // 150s @ 100 tok/s + 150s @ 20 tok/s = 18_000 tokens / 300s = 60 tok/s.
        let speed = last_speed.expect("expected rolling speed at end of window");
        assert!(
            (speed - 60.0).abs() < 0.5,
            "expected ~60 tok/s, got {speed}"
        );
        let state = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert!(state.samples.len() <= MAX_STORED_SAMPLES);
        assert_eq!(0, state.samples.first().unwrap().ts_ms);
        assert_eq!(0, state.samples.first().unwrap().output_tokens);
        assert_eq!(300_000, state.samples.last().unwrap().ts_ms);
        assert_eq!(18_000, state.samples.last().unwrap().output_tokens);
    }
}
