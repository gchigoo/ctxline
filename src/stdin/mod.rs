#[cfg(not(windows))]
mod unix;
#[cfg(windows)]
mod windows;

use crate::status::StatusError;
use std::io::{ErrorKind, IsTerminal, Read};

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramerState {
    /// At start of stream, optionally skipping a UTF-8 BOM and leading ASCII whitespace.
    Start { bom_pos: usize },
    /// Inside a top-level `{...}` or `[...]` JSON value.
    Composite {
        opener: u8,
        closer: u8,
        depth: usize,
        in_string: bool,
        escaped: bool,
    },
    /// Top-level JSON value (or non-composite prefix) is complete.
    Done,
}

/// Incremental $O(N)$ scanner that detects when a complete top-level JSON
/// object or array has arrived on a stream without waiting for EOF.
#[derive(Debug, Clone)]
pub struct JsonFramer {
    state: FramerState,
}

impl Default for JsonFramer {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonFramer {
    pub fn new() -> Self {
        Self {
            state: FramerState::Start { bom_pos: 0 },
        }
    }

    pub fn is_complete(&self) -> bool {
        matches!(self.state, FramerState::Done)
    }

    /// Feeds newly read bytes into the state machine and returns `true` once
    /// a complete top-level JSON value has been seen.
    pub fn feed(&mut self, chunk: &[u8]) -> bool {
        self.feed_offset(chunk).is_some()
    }

    /// Feeds newly read bytes into the state machine and returns the number of
    /// bytes from `chunk` that belong to the completed top-level value once a
    /// complete JSON value has been seen.
    pub fn feed_offset(&mut self, chunk: &[u8]) -> Option<usize> {
        if self.is_complete() {
            return Some(0);
        }
        for (index, &byte) in chunk.iter().enumerate() {
            let consumed = index + 1;
            match &mut self.state {
                FramerState::Done => return Some(consumed),
                FramerState::Start { bom_pos } => {
                    if *bom_pos < UTF8_BOM.len() && byte == UTF8_BOM[*bom_pos] {
                        *bom_pos += 1;
                        continue;
                    }
                    if *bom_pos > 0 && *bom_pos < UTF8_BOM.len() {
                        // Partial invalid BOM prefix; let JSON parser fail immediately.
                        self.state = FramerState::Done;
                        return Some(consumed);
                    }
                    // Once we pass any BOM check, stop matching BOM bytes.
                    *bom_pos = UTF8_BOM.len();
                    if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
                        continue;
                    }
                    match byte {
                        b'{' => {
                            self.state = FramerState::Composite {
                                opener: b'{',
                                closer: b'}',
                                depth: 1,
                                in_string: false,
                                escaped: false,
                            };
                        }
                        b'[' => {
                            self.state = FramerState::Composite {
                                opener: b'[',
                                closer: b']',
                                depth: 1,
                                in_string: false,
                                escaped: false,
                            };
                        }
                        _ => {
                            self.state = FramerState::Done;
                            return Some(consumed);
                        }
                    }
                }
                FramerState::Composite {
                    opener,
                    closer,
                    depth,
                    in_string,
                    escaped,
                } => {
                    if *in_string {
                        if *escaped {
                            *escaped = false;
                        } else if byte == b'\\' {
                            *escaped = true;
                        } else if byte == b'"' {
                            *in_string = false;
                        }
                    } else if byte == b'"' {
                        *in_string = true;
                    } else if byte == *opener {
                        *depth += 1;
                    } else if byte == *closer {
                        *depth -= 1;
                        if *depth == 0 {
                            self.state = FramerState::Done;
                            return Some(consumed);
                        }
                    }
                }
            }
        }
        None
    }
}

pub fn is_complete_top_level_json_value(data: &[u8]) -> bool {
    let mut framer = JsonFramer::new();
    framer.feed(data)
}

/// Reads a bounded JSON payload directly from the OS standard input handle.
///
/// Callers that already buffered bytes via `std::io::stdin().lock()` should use
/// [`read_bounded_from_reader`] instead.
pub fn read_bounded_from_stdin(max_bytes: usize) -> Result<Vec<u8>, StatusError> {
    if max_bytes == 0 || std::io::stdin().is_terminal() {
        return Ok(Vec::new());
    }
    read_bounded_from_stdin_platform(max_bytes)
}

/// Reads a bounded JSON payload from an arbitrary reader.
pub fn read_bounded_from_reader<R: Read>(
    reader: R,
    max_bytes: usize,
) -> Result<Vec<u8>, StatusError> {
    if max_bytes == 0 {
        return Ok(Vec::new());
    }
    read_bounded_reader(reader, max_bytes)
}

pub(crate) fn read_bounded_reader<R: Read>(
    mut reader: R,
    max_bytes: usize,
) -> Result<Vec<u8>, StatusError> {
    let mut output = Vec::with_capacity(max_bytes.min(4096));
    let mut chunk = [0_u8; 4096];
    let mut framer = JsonFramer::new();

    while output.len() < max_bytes {
        let read_len = (max_bytes - output.len()).min(chunk.len());
        let bytes_read = match reader.read(&mut chunk[..read_len]) {
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(StatusError::IoError),
        };
        if bytes_read == 0 {
            break;
        }
        let slice = &chunk[..bytes_read];
        if let Some(consumed) = framer.feed_offset(slice) {
            output.extend_from_slice(&slice[..consumed]);
            break;
        }
        output.extend_from_slice(slice);
    }

    if output.len() >= max_bytes && !framer.is_complete() {
        return Err(StatusError::PayloadTooLarge);
    }
    Ok(output)
}

#[cfg(not(windows))]
fn read_bounded_from_stdin_platform(max_bytes: usize) -> Result<Vec<u8>, StatusError> {
    unix::read_bounded(max_bytes)
}

#[cfg(windows)]
fn read_bounded_from_stdin_platform(max_bytes: usize) -> Result<Vec<u8>, StatusError> {
    windows::read_bounded(max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_value_completion_handles_braces_inside_strings() {
        assert!(is_complete_top_level_json_value(br#"{"x":"}","y":[1]}"#));
        assert!(!is_complete_top_level_json_value(br#"{"x":"}","y":[1]"#));
    }

    #[test]
    fn framer_handles_leading_whitespace_and_bom_across_chunks() {
        let mut framer = JsonFramer::new();
        assert!(!framer.feed(&[0xEF, 0xBB]));
        assert!(!framer.feed(&[0xBF, b' ', b'\n', b'\t']));
        assert!(!framer.feed(br#"{"model":"#));
        assert!(!framer.feed(br#"{"id":"x\\\""}"#));
        assert!(framer.feed(b"}"));
    }

    #[test]
    fn framer_rejects_oversized_incomplete_reader() {
        let payload = b"{\"a\":\"1234567890\"}";
        let err = read_bounded_reader(&payload[..], 8).unwrap_err();
        assert_eq!(StatusError::PayloadTooLarge, err);
    }

    #[test]
    fn framer_stops_at_complete_object_even_with_trailing_bytes() {
        let payload = b"  {\"ok\":true}   ";
        let out = read_bounded_reader(&payload[..], 64).unwrap();
        assert_eq!(b"  {\"ok\":true}".as_slice(), out.as_slice());
    }

    #[test]
    fn framer_trims_concatenated_json_objects_after_first_completion() {
        let payload = b"{\"model\":{\"id\":\"a\"},\"context_window\":{\"used_percentage\":10,\"context_window_size\":100000}}\n{\"second\":2}\n";
        let expected = b"{\"model\":{\"id\":\"a\"},\"context_window\":{\"used_percentage\":10,\"context_window_size\":100000}}";
        let out = read_bounded_reader(&payload[..], 1024).unwrap();
        assert_eq!(expected.as_slice(), out.as_slice());
    }

    #[test]
    fn reader_retries_on_interrupted_error() {
        struct FlakyReader<'a> {
            data: &'a [u8],
            interrupted_once: bool,
        }

        impl Read for FlakyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.interrupted_once {
                    self.interrupted_once = true;
                    return Err(std::io::Error::new(ErrorKind::Interrupted, "EINTR"));
                }
                let n = self.data.len().min(buf.len());
                buf[..n].copy_from_slice(&self.data[..n]);
                self.data = &self.data[n..];
                Ok(n)
            }
        }

        let payload = br#"{"ok":true}"#;
        let reader = FlakyReader {
            data: payload,
            interrupted_once: false,
        };
        let out = read_bounded_reader(reader, 64).unwrap();
        assert_eq!(payload, out.as_slice());
    }
}
