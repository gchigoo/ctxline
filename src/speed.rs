use crate::status::{Product, StatusInfo};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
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
const STALE_FILE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const STALE_TMP_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_CLEANUP_SCAN_ENTRIES: usize = 64;
const MAX_TMP_CREATE_ATTEMPTS: usize = 8;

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
    let (speed, _) = update_speed_in_dir_with_hooks(
        cache_dir,
        session_id,
        status,
        output_tokens,
        now_ms,
        config,
        || {},
        rename_path,
    );
    speed
}

fn rename_path(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

#[allow(clippy::too_many_arguments)]
fn update_speed_in_dir_with_hooks<F, R>(
    cache_dir: &Path,
    session_id: &str,
    status: &StatusInfo,
    output_tokens: u64,
    now_ms: u64,
    config: SpeedConfig,
    before_lock: F,
    replace_fn: R,
) -> (Option<f64>, PersistStats)
where
    F: FnOnce(),
    R: FnOnce(&Path, &Path) -> io::Result<()>,
{
    let hash = format!("{:016x}", fnv1a64(session_id.as_bytes()));
    let state_path = cache_dir.join(format!("{hash}.json"));
    let lock_path = cache_dir.join(format!("{hash}.lock"));
    let mut persist = PersistStats::default();

    // Phase 1: Lock-free pre-check (0 lock/disk writes on suppressed ticks).
    let (fallback_result, initial_missing) = match load_state(&state_path) {
        LoadStateResult::TransientError => return (None, persist),
        LoadStateResult::MissingOrCorrupt => (None, true),
        LoadStateResult::Loaded(mut preview) => {
            let decision = advance_state(&mut preview, status, output_tokens, now_ms, config);
            let speed = sanitize_speed(preview.last_tok_per_sec);
            if decision == AdvanceDecision::SkipSave {
                return (speed, persist);
            }
            (speed, false)
        }
    };

    before_lock();

    // Phase 2: Acquire non-blocking per-session lock, revalidate under lock, and publish.
    persist.lock_attempts += 1;
    let lock_guard = match SessionLock::try_acquire(cache_dir, &lock_path, initial_missing) {
        LockOutcome::Acquired(guard) => guard,
        LockOutcome::Contended => {
            persist.lock_contended = true;
            return (fallback_result, persist);
        }
        LockOutcome::IoError => return (fallback_result, persist),
    };

    let (state_to_save, is_new_session) = match load_state(&state_path) {
        LoadStateResult::TransientError => return (fallback_result, persist),
        LoadStateResult::MissingOrCorrupt => (
            SpeedState::new_initial(now_ms, output_tokens, is_active_generation(status)),
            true,
        ),
        LoadStateResult::Loaded(mut fresh) => {
            let decision = advance_state(&mut fresh, status, output_tokens, now_ms, config);
            if decision == AdvanceDecision::SkipSave {
                return (sanitize_speed(fresh.last_tok_per_sec), persist);
            }
            (fresh, false)
        }
    };

    let result = sanitize_speed(state_to_save.last_tok_per_sec);
    persist.save_attempts += 1;
    let save_ok = save_state_atomic_with(
        cache_dir,
        &state_path,
        &state_to_save,
        is_new_session,
        replace_fn,
    )
    .is_ok();
    if save_ok {
        persist.save_successes += 1;
    }

    drop(lock_guard);

    if is_new_session && save_ok {
        persist.cleanup_ran = true;
        cleanup_stale_files(cache_dir);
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

    if let Some(rate) = compute_rolling_rate(&state.samples, output_tokens, now_ms) {
        state.last_tok_per_sec = Some(rate);
    }

    state.last_ts_ms = now_ms;
    state.last_output_tokens = output_tokens;
    state.was_generating = generating_now;
    state.active_gen_ms = 0;
    AdvanceDecision::Save
}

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
    }

    if delta_tokens > 0 && !state.was_generating && !generating_now {
        // Missed the active window completely; advance baseline without polluting speed.
        state.last_output_tokens = output_tokens;
        state.active_gen_ms = 0;
        state.last_ts_ms = now_ms;
        record_rolling_sample(
            &mut state.samples,
            now_ms,
            output_tokens,
            DEFAULT_ROLLING_WINDOW_SECS,
        );
        return AdvanceDecision::Save;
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

fn load_state(path: &Path) -> LoadStateResult {
    match fs::read(path) {
        Ok(bytes) => match SpeedState::from_json_bytes(&bytes) {
            Some(state) => LoadStateResult::Loaded(state),
            None => LoadStateResult::MissingOrCorrupt,
        },
        Err(err) if err.kind() == ErrorKind::NotFound => LoadStateResult::MissingOrCorrupt,
        Err(_) => LoadStateResult::TransientError,
    }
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
    fn try_acquire(dir: &Path, lock_path: &Path, ensure_dir: bool) -> LockOutcome {
        let mut created_dir = false;
        if ensure_dir {
            if fs::create_dir_all(dir).is_err() {
                return LockOutcome::IoError;
            }
            created_dir = true;
        }

        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound && !created_dir => {
                if fs::create_dir_all(dir).is_err() {
                    return LockOutcome::IoError;
                }
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(lock_path)
                {
                    Ok(file) => file,
                    Err(retry_err) => return classify_lock_open_error(&retry_err),
                }
            }
            Err(err) => return classify_lock_open_error(&err),
        };

        match try_lock_file(&file, lock_path) {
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
fn try_lock_file(file: &File, _lock_path: &Path) -> io::Result<bool> {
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
fn try_lock_file(file: &File, lock_path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;

    // SAFETY: `file` holds a live file descriptor.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::WouldBlock {
            return Ok(false);
        }
        return Err(err);
    }

    // Confirm the locked fd still corresponds to `lock_path` on disk (guards against unlink race).
    let fd_meta = file.metadata()?;
    let Ok(path_meta) = fs::symlink_metadata(lock_path) else {
        // SAFETY: `file` holds the file descriptor we just locked.
        let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return Ok(false);
    };
    if fd_meta.dev() != path_meta.dev() || fd_meta.ino() != path_meta.ino() {
        // SAFETY: `file` holds the file descriptor we just locked.
        let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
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
fn try_lock_file(_file: &File, _lock_path: &Path) -> io::Result<bool> {
    Ok(true)
}

fn save_state_atomic_with<R>(
    dir: &Path,
    path: &Path,
    state: &SpeedState,
    ensure_dir: bool,
    replace_fn: R,
) -> io::Result<()>
where
    R: FnOnce(&Path, &Path) -> io::Result<()>,
{
    let encoded = state.to_json_bytes().map_err(io::Error::other)?;
    save_bytes_atomic_with(dir, path, &encoded, ensure_dir, replace_fn)
}

fn save_bytes_atomic_with<R>(
    dir: &Path,
    path: &Path,
    encoded: &[u8],
    ensure_dir: bool,
    replace_fn: R,
) -> io::Result<()>
where
    R: FnOnce(&Path, &Path) -> io::Result<()>,
{
    let mut created_dir = false;
    if ensure_dir {
        fs::create_dir_all(dir)?;
        created_dir = true;
    }

    let base_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let pid = std::process::id();

    let (mut tmp_file, tmp_path) = create_exclusive_temp_file(dir, base_name, pid, created_dir)?;

    if let Err(err) = tmp_file.write_all(encoded) {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(tmp_file);

    if let Err(err) = replace_fn(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn create_exclusive_temp_file(
    dir: &Path,
    base_name: &str,
    pid: u32,
    mut created_dir: bool,
) -> io::Result<(File, PathBuf)> {
    let mut last_err = None;
    for _ in 0..MAX_TMP_CREATE_ATTEMPTS {
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{base_name}.{pid}.{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) if err.kind() == ErrorKind::NotFound && !created_dir => {
                fs::create_dir_all(dir)?;
                created_dir = true;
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

fn cleanup_stale_files(dir: &Path) {
    cleanup_stale_files_at(dir, SystemTime::now());
}

fn cleanup_stale_files_at(dir: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    // Apply `.take(...)` directly on raw `ReadDir` before flattening/filtering so cleanup
    // remains strictly bounded even in crowded directories (opportunistic cleanup).
    for entry_res in entries.take(MAX_CLEANUP_SCAN_ENTRIES) {
        let Ok(entry) = entry_res else {
            continue;
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(kind) = parse_cache_filename(name_str) else {
            continue;
        };
        let path = entry.path();
        match kind {
            CacheFileKind::TempFile => {
                if is_regular_file_older_than(&path, now, STALE_TMP_TTL) {
                    let _ = fs::remove_file(&path);
                }
            }
            CacheFileKind::StateJson(hex16) => {
                if !is_regular_file_older_than(&path, now, STALE_FILE_TTL) {
                    continue;
                }
                let lock_path = dir.join(format!("{hex16}.lock"));
                if let LockOutcome::Acquired(_guard) =
                    SessionLock::try_acquire(dir, &lock_path, false)
                {
                    if is_regular_file_older_than(&path, now, STALE_FILE_TTL)
                        && fs::remove_file(&path).is_ok()
                    {
                        let _ = fs::remove_file(&lock_path);
                    }
                }
            }
            CacheFileKind::LockFile(hex16) => {
                if !is_regular_file_older_than(&path, now, STALE_FILE_TTL) {
                    continue;
                }
                let json_path = dir.join(format!("{hex16}.json"));
                if !is_path_missing(&json_path) {
                    continue;
                }
                if let LockOutcome::Acquired(_guard) = SessionLock::try_acquire(dir, &path, false) {
                    if is_path_missing(&json_path)
                        && is_regular_file_older_than(&path, now, STALE_FILE_TTL)
                    {
                        let _ = fs::remove_file(&path);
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

fn is_regular_file_older_than(path: &Path, now: SystemTime, ttl: Duration) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(modified) = meta.modified() else {
        return false;
    };
    now.duration_since(modified).is_ok_and(|age| age > ttl)
}

fn is_path_missing(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(err) if err.kind() == ErrorKind::NotFound)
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

        // Implausible rate (>10_000 tok/s): +50_000 tokens in 1s => rejected, preserves 160.0.
        let (r_imp, s_imp) = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            51_300,
            3_000,
            cfg,
        );
        assert!((r_imp.unwrap() - 160.0).abs() < 0.01);
        assert_eq!(0, s_imp.save_attempts);

        // tool_confirmation_pending pauses generation even if agent_state == "working".
        let (r_confirm, s_confirm) =
            tracked_update(&dir.0, sid, &ag_status("working", true), 1_300, 2_500, cfg);
        assert!((r_confirm.unwrap() - 160.0).abs() < 0.01);
        assert_eq!(1, s_confirm.save_successes);
        let confirm_state = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert!(!confirm_state.was_generating);
        assert_eq!(500, confirm_state.active_gen_ms);

        // Resume working, then long sleep gap (>120s) while still working: sleep is excluded.
        let _ = tracked_update(&dir.0, sid, &ag_status("working", false), 1_300, 3_000, cfg);
        let (_, s_sleep) = tracked_update(
            &dir.0,
            sid,
            &ag_status("working", false),
            1_300,
            3_000 + MAX_STEP_GAP_MS + 60_000,
            cfg,
        );
        assert_eq!(1, s_sleep.save_successes);
        let sleep_state = match load_state(&dir.0.join(format!("{}.json", session_hash(sid)))) {
            LoadStateResult::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        assert_eq!(500, sleep_state.active_gen_ms);
        assert_eq!(3_000 + MAX_STEP_GAP_MS + 60_000, sleep_state.last_ts_ms);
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
        let lock_path = dir.0.join(format!("{hash}.lock"));

        let _ = tracked_update(&dir.0, sid, &ag_status("working", false), 1_000, 1_000, cfg);
        let bytes_before = fs::read(dir.0.join(format!("{hash}.json"))).unwrap();

        let LockOutcome::Acquired(held) = SessionLock::try_acquire(&dir.0, &lock_path, false)
        else {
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

        // 3. Warm cache directory disappearing mid-session is lazily recreated.
        let nested_dir = dir.0.join("nested-warm");
        let nested_state = nested_dir.join(format!("{hash}.json"));
        let st = SpeedState::new_initial(5_000, 1_200, false);
        assert!(
            save_state_atomic_with(&nested_dir, &nested_state, &st, false, rename_path).is_ok()
        );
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
        assert!(loaded.samples.is_empty());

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
            &orphan_lock,
            &paired_lock_json,
            &paired_lock,
        ] {
            fs::write(p, b"{}").unwrap();
        }

        let now = SystemTime::now();
        // At +4m: nothing deleted.
        cleanup_stale_files_at(&dir.0, now + Duration::from_secs(4 * 60));
        assert!(owned_tmp.exists());
        assert!(owned_json.exists());

        // At +5m + 5s: owned `.tmp` removed; `.json`, `.lock`, and unrelated files preserved.
        cleanup_stale_files_at(&dir.0, now + STALE_TMP_TTL + Duration::from_secs(5));
        assert!(!owned_tmp.exists());
        assert!(owned_json.exists());
        assert!(unrelated_tmp.exists());

        // Hold lock on `3333...` while running +25h cleanup.
        let LockOutcome::Acquired(held) =
            SessionLock::try_acquire(&dir.0, &locked_json_lock, false)
        else {
            panic!("expected lock");
        };
        cleanup_stale_files_at(&dir.0, now + STALE_FILE_TTL + Duration::from_secs(60));
        drop(held);

        assert!(!owned_json.exists());
        assert!(!owned_json_lock.exists());
        assert!(locked_json.exists(), "locked json must not be deleted");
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
        cleanup_stale_files_at(
            &cap_dir.0,
            SystemTime::now() + STALE_TMP_TTL + Duration::from_secs(60),
        );
        let remaining = fs::read_dir(&cap_dir.0).unwrap().count();
        assert!(
            remaining >= 80 - MAX_CLEANUP_SCAN_ENTRIES,
            "expected at least {} entries left due to scan cap, got {remaining}",
            80 - MAX_CLEANUP_SCAN_ENTRIES
        );
    }
}
