use serde::Deserializer;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EstimateOptions {
    pub max_transcript_bytes: usize,
    pub transcript_bytes_per_token: usize,
}

impl Default for EstimateOptions {
    fn default() -> Self {
        Self {
            max_transcript_bytes: 4 * 1024 * 1024,
            transcript_bytes_per_token: 3,
        }
    }
}

pub fn estimate_from_jsonl_file(path: &Path, opts: EstimateOptions) -> u64 {
    if opts.max_transcript_bytes == 0 || opts.transcript_bytes_per_token == 0 {
        return 0;
    }
    let Some(file) = open_regular_file(path) else {
        return 0;
    };
    estimate_from_jsonl_reader(file, opts)
}

pub fn estimate_from_jsonl_bytes(bytes: &[u8], opts: EstimateOptions) -> u64 {
    if opts.max_transcript_bytes == 0 || opts.transcript_bytes_per_token == 0 {
        return 0;
    }
    estimate_from_jsonl_reader(bytes, opts)
}

pub fn estimate_from_jsonl_reader<R: Read>(reader: R, opts: EstimateOptions) -> u64 {
    if opts.max_transcript_bytes == 0 || opts.transcript_bytes_per_token == 0 {
        return 0;
    }

    let limited = reader.take(opts.max_transcript_bytes as u64);
    let mut buf_reader = BufReader::with_capacity(opts.max_transcript_bytes.min(8192), limited);
    let mut line_buf = Vec::new();
    let mut visible_bytes = 0_u64;
    let mut first_line = true;

    loop {
        line_buf.clear();
        let Ok(bytes_read) = buf_reader.read_until(b'\n', &mut line_buf) else {
            return 0;
        };
        if bytes_read == 0 {
            break;
        }
        let slice = if first_line {
            first_line = false;
            line_buf
                .strip_prefix(&[0xEF, 0xBB, 0xBF])
                .unwrap_or(&line_buf)
        } else {
            &line_buf
        };
        let trimmed = trim_ascii(slice);
        if trimmed.is_empty() {
            continue;
        }
        if let Some(count) = count_visible_bytes_in_json_line(trimmed) {
            visible_bytes = visible_bytes.saturating_add(count);
        }
    }

    if visible_bytes == 0 {
        return 0;
    }
    visible_bytes.div_ceil(opts.transcript_bytes_per_token as u64)
}

/// Windows reserved DOS device names (before any extension).
#[cfg(any(windows, test))]
fn is_reserved_dos_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Platform-independent validation for Windows transcript paths.
///
/// Rejects empty paths, UNC network paths, Win32/NT device namespace paths, and
/// Windows reserved DOS device names (including names with extensions).
#[cfg(any(windows, test))]
fn is_unsafe_windows_transcript_path(raw: &str) -> bool {
    const UNSAFE_PREFIXES: [&str; 7] = [r"\\", r"//", r"\??\", r"\\?\", r"\\.\", r"//?/", r"//./"];
    if raw.is_empty() {
        return true;
    }
    if UNSAFE_PREFIXES.iter().any(|prefix| raw.starts_with(prefix)) {
        return true;
    }
    let final_component = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let stem = final_component
        .split('.')
        .next()
        .unwrap_or(final_component)
        .trim_end_matches([' ', '.']);
    !stem.is_empty() && is_reserved_dos_device_name(stem)
}

#[cfg(unix)]
const TRANSCRIPT_READ_TIMEOUT: Duration = Duration::from_millis(500);

/// Non-blocking transcript reader with a bounded read deadline.
///
/// Leaves `O_NONBLOCK` set on the underlying descriptor so reads on
/// regular-file-like streams (such as Linux `tracefs/trace_pipe`) never block
/// indefinitely.
#[cfg(unix)]
struct UnixDeadlineReader {
    inner: File,
    deadline: Instant,
}

#[cfg(unix)]
impl UnixDeadlineReader {
    fn new(file: File, timeout: Duration) -> Self {
        let start = Instant::now();
        let deadline = start.checked_add(timeout).unwrap_or(start);
        Self {
            inner: file,
            deadline,
        }
    }

    fn remaining(&self) -> Option<Duration> {
        let now = Instant::now();
        (now < self.deadline).then(|| self.deadline.saturating_duration_since(now))
    }
}

#[cfg(unix)]
fn read_with_deadline(file: File, timeout: Duration) -> UnixDeadlineReader {
    UnixDeadlineReader::new(file, timeout)
}

#[cfg(unix)]
fn poll_timeout_ms(remaining: Duration) -> libc::c_int {
    let millis = remaining.as_millis();
    let extra = u128::from(remaining.subsec_nanos() % 1_000_000 != 0);
    let rounded = millis.saturating_add(extra);
    let capped = rounded.min(u128::try_from(libc::c_int::MAX).unwrap_or(u128::MAX));
    libc::c_int::try_from(capped)
        .unwrap_or(libc::c_int::MAX)
        .max(1)
}

#[cfg(unix)]
impl Read for UnixDeadlineReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::ErrorKind;
        use std::os::unix::io::AsRawFd;

        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let Some(remaining) = self.remaining() else {
                return Ok(0);
            };
            match self.inner.read(buf) {
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    let timeout_ms = poll_timeout_ms(remaining);
                    let mut pfd = libc::pollfd {
                        fd: self.inner.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` is a valid pollfd entry for the duration of the call.
                    let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
                    if rc < 0 {
                        let poll_err = std::io::Error::last_os_error();
                        if poll_err.kind() == ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(poll_err);
                    }
                    if rc == 0 {
                        return Ok(0);
                    }
                    if pfd.revents & libc::POLLNVAL != 0 {
                        return Err(std::io::Error::new(
                            ErrorKind::InvalidInput,
                            "invalid transcript file descriptor",
                        ));
                    }
                    if pfd.revents & libc::POLLERR != 0 {
                        return Err(std::io::Error::other("transcript poll error"));
                    }
                    // Ready (or EINTR on the previous iteration): retry while time remains.
                }
                Err(err) => return Err(err),
            }
        }
    }
}

#[cfg(unix)]
fn open_regular_file(path: &Path) -> Option<UnixDeadlineReader> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // Keep O_NONBLOCK set; reads are bounded by `UnixDeadlineReader`'s deadline.
    Some(read_with_deadline(file, TRANSCRIPT_READ_TIMEOUT))
}

#[cfg(not(unix))]
fn open_regular_file(path: &Path) -> Option<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        if path.to_str().is_none_or(is_unsafe_windows_transcript_path) {
            return None;
        }
        let meta = std::fs::symlink_metadata(path).ok()?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !meta.is_file() {
            return None;
        }
        let file = File::open(path).ok()?;
        let file_meta = file.metadata().ok()?;
        if !file_meta.is_file() || (file_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return None;
        }
        Some(file)
    }
    #[cfg(not(windows))]
    {
        let metadata = std::fs::metadata(path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let file = File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        Some(file)
    }
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while matches!(bytes.first(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        bytes = &bytes[1..];
    }
    while matches!(bytes.last(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn count_visible_bytes_in_json_line(line: &[u8]) -> Option<u64> {
    let mut de = serde_json::Deserializer::from_slice(line);
    let count = de
        .deserialize_any(VisibleBytesVisitor {
            visible_context: false,
        })
        .ok()?;
    de.end().ok()?;
    Some(count)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Metadata,
    Visible,
    Other,
}

struct KeyKindSeed;

impl<'de> DeserializeSeed<'de> for KeyKindSeed {
    type Value = KeyKind;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(KeyKindVisitor)
    }
}

struct KeyKindVisitor;

impl Visitor<'_> for KeyKindVisitor {
    type Value = KeyKind;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object key")
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        if is_metadata_key(v) {
            Ok(KeyKind::Metadata)
        } else if is_visible_key(v) {
            Ok(KeyKind::Visible)
        } else {
            Ok(KeyKind::Other)
        }
    }
}

struct VisibleBytesSeed {
    visible_context: bool,
}

impl<'de> DeserializeSeed<'de> for VisibleBytesSeed {
    type Value = u64;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(VisibleBytesVisitor {
            visible_context: self.visible_context,
        })
    }
}

struct VisibleBytesVisitor {
    visible_context: bool,
}

impl<'de> Visitor<'de> for VisibleBytesVisitor {
    type Value = u64;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
        Ok(0)
    }

    fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
        Ok(0)
    }

    fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
        Ok(0)
    }

    fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
        Ok(0)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(0)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(0)
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(if self.visible_context {
            v.len() as u64
        } else {
            0
        })
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(if self.visible_context {
            v.len() as u64
        } else {
            0
        })
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut total = 0_u64;
        while let Some(child) = seq.next_element_seed(VisibleBytesSeed {
            visible_context: self.visible_context,
        })? {
            total = total.saturating_add(child);
        }
        Ok(total)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut total = 0_u64;
        while let Some(key_kind) = map.next_key_seed(KeyKindSeed)? {
            if key_kind == KeyKind::Metadata {
                let _ = map.next_value::<IgnoredAny>()?;
                continue;
            }
            let child_visible = self.visible_context || key_kind == KeyKind::Visible;
            let child = map.next_value_seed(VisibleBytesSeed {
                visible_context: child_visible,
            })?;
            total = total.saturating_add(child);
        }
        Ok(total)
    }
}

fn is_visible_key(key: &str) -> bool {
    matches!(key, "content" | "text" | "tool_result" | "message")
}

fn is_metadata_key(key: &str) -> bool {
    matches!(
        key,
        "id" | "uuid"
            | "timestamp"
            | "session_id"
            | "parent_uuid"
            | "role"
            | "type"
            | "model"
            | "usage"
            | "metadata"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDirGuard(PathBuf, bool);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            for _ in 0..64 {
                let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.subsec_nanos());
                let path = std::env::temp_dir().join(format!(
                    "ctxline-test-{label}-{}-{seq}-{nanos}",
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
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => panic!("failed to create temp dir: {err}"),
                }
            }
            panic!("exhausted temp dir creation attempts");
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if self.1 {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn estimate_visible_transcript_bytes_from_jsonl() {
        let lines = br#"{"message":{"content":[{"type":"text","text":"hello"},{"text":"world"}]},"uuid":"x"}
{"tool_result":{"output":{"message":{"content":"from"}}}}
not-json
{"metadata":{"text":"secret"},"content":"ok"}
{"id":"m","type":"text"}"#;
        let estimate = estimate_from_jsonl_bytes(
            lines,
            EstimateOptions {
                max_transcript_bytes: 10_000,
                transcript_bytes_per_token: 3,
            },
        );
        // visible bytes: "hello"(5) + "world"(5) + "from"(4) + "ok"(2) = 16 => ceil(16/3)=6
        assert_eq!(6, estimate);
    }

    #[test]
    fn file_estimator_keeps_bounded_prefix_for_oversized_transcripts() {
        let dir = TempDirGuard::new("oversized");
        let path = dir.0.join("transcript.jsonl");
        let first_line = "{\"content\":\"alpha\"}\n";
        let content = format!("{first_line}{{\"content\":\"this part is beyond the read cap\"}}\n");
        fs::write(&path, content).unwrap();

        let estimate = estimate_from_jsonl_file(
            &path,
            EstimateOptions {
                max_transcript_bytes: first_line.len(),
                transcript_bytes_per_token: 1,
            },
        );
        assert_eq!(5, estimate);
    }

    #[test]
    fn handles_huge_bytes_per_token_values() {
        let estimate = estimate_from_jsonl_bytes(
            br#"{"content":"hi"}"#,
            EstimateOptions {
                max_transcript_bytes: 1024,
                transcript_bytes_per_token: usize::MAX,
            },
        );
        assert_eq!(1, estimate);
    }

    #[test]
    fn ignores_trailing_garbage_after_json_value_on_line() {
        let estimate = estimate_from_jsonl_bytes(
            br#"{"content":"hello"} trailing"#,
            EstimateOptions {
                max_transcript_bytes: 1024,
                transcript_bytes_per_token: 1,
            },
        );
        assert_eq!(0, estimate);
    }

    #[test]
    fn handles_escaped_strings_and_keys() {
        let estimate = estimate_from_jsonl_bytes(
            br#"{"con\u0074ent":"a\nb"}"#,
            EstimateOptions {
                max_transcript_bytes: 1024,
                transcript_bytes_per_token: 1,
            },
        );
        // "a\nb" is 3 UTF-8 bytes
        assert_eq!(3, estimate);
    }

    #[test]
    fn handles_utf8_bom_on_first_line() {
        let mut lines = vec![0xEF, 0xBB, 0xBF];
        lines.extend_from_slice(b"{\"content\":\"hello\"}\n{\"content\":\"world\"}\n");
        let estimate = estimate_from_jsonl_bytes(
            &lines,
            EstimateOptions {
                max_transcript_bytes: 1024,
                transcript_bytes_per_token: 1,
            },
        );
        assert_eq!(10, estimate);
    }

    #[test]
    fn file_estimator_ignores_non_regular_paths() {
        let dir = TempDirGuard::new("dir");
        let estimate = estimate_from_jsonl_file(
            &dir.0,
            EstimateOptions {
                max_transcript_bytes: 1024,
                transcript_bytes_per_token: 1,
            },
        );
        assert_eq!(0, estimate);
    }

    #[test]
    fn rejects_unsafe_windows_transcript_paths() {
        for raw in [
            "",
            r"\\server\share\t.jsonl",
            r"//server/share/t.jsonl",
            r"\\.\pipe\x",
            r"\\?\UNC\a\b",
            r"\??\C:\x",
            r"\\?\C:\Users\me\t.jsonl",
            r"//./pipe/foo",
            r"//?/UNC/a/b",
            "CON",
            "NUL",
            "com1.jsonl",
            r"C:\dir\prn.txt",
            r"C:\dir\LPT9.log",
            "CON .txt",
        ] {
            assert!(
                is_unsafe_windows_transcript_path(raw),
                "expected unsafe: {raw:?}"
            );
        }
        for raw in [
            r"C:\Users\me\transcript.jsonl",
            r"D:\work\session-1.jsonl",
            "relative/path/transcript.jsonl",
            "console.txt",
            "null.json",
            "auxiliary.jsonl",
        ] {
            assert!(
                !is_unsafe_windows_transcript_path(raw),
                "expected safe: {raw:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_nonblocking_stream_read_returns_eof_within_deadline() {
        use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid array of two descriptors.
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(0, rc);
        // SAFETY: `pipe` initialized both descriptors; ownership moves into `OwnedFd`.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `pipe` initialized both descriptors; ownership moves into `OwnedFd`.
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        // SAFETY: `read_fd` is a live descriptor.
        let flags = unsafe { libc::fcntl(read_fd.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        // SAFETY: `read_fd` is a live descriptor.
        let rc =
            unsafe { libc::fcntl(read_fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        assert_eq!(0, rc);

        let mut reader = read_with_deadline(File::from(read_fd), Duration::from_millis(50));
        let start = Instant::now();
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(0, out.len());
        assert!(
            elapsed < Duration::from_millis(500),
            "deadline read took too long: {elapsed:?}"
        );
        // Keep the simulated producer open until after the read so only the deadline ends it.
        drop(write_fd);
    }
}
