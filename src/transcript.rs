use serde::Deserializer;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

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

#[cfg(unix)]
fn open_regular_file(path: &Path) -> Option<File> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    Some(file)
}

#[cfg(not(unix))]
fn open_regular_file(path: &Path) -> Option<File> {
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

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("ctxline-test-{label}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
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
}
