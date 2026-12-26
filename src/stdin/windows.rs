use super::{JsonFramer, read_bounded_reader};
use crate::status::StatusError;
use std::io::Error as IoError;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF, ERROR_MORE_DATA, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED,
    HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType, ReadFile,
};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;

const FILE_TYPE_MASK: u32 = 0x000f;
const STDIN_PIPE_TIMEOUT: Duration = Duration::from_secs(3);
const STDIN_PIPE_YIELD_POLLS: u32 = 4;
const STDIN_PIPE_POLL_MAX: Duration = Duration::from_millis(10);

pub fn read_bounded(max_bytes: usize) -> Result<Vec<u8>, StatusError> {
    let stdin = std::io::stdin();
    let handle: HANDLE = stdin.as_raw_handle();
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(StatusError::IoError);
    }

    // SAFETY: `handle` is the live standard input handle obtained from `std::io::stdin()`.
    let file_type = unsafe { GetFileType(handle) } & FILE_TYPE_MASK;
    match file_type {
        FILE_TYPE_DISK => read_bounded_reader(stdin.lock(), max_bytes),
        FILE_TYPE_PIPE => read_pipe(handle, max_bytes),
        _ => Ok(Vec::new()),
    }
}

fn read_pipe(handle: HANDLE, max_bytes: usize) -> Result<Vec<u8>, StatusError> {
    let mut output = Vec::with_capacity(max_bytes.min(4096));
    let mut chunk = [0_u8; 4096];
    let mut framer = JsonFramer::new();
    let deadline = Instant::now() + STDIN_PIPE_TIMEOUT;
    let mut empty_polls = 0_u32;

    while output.len() < max_bytes {
        let mut available = 0_u32;
        // SAFETY: `handle` is a validated pipe handle; `available` is a valid out-pointer.
        let peek_ok = unsafe {
            PeekNamedPipe(
                handle,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &raw mut available,
                ptr::null_mut(),
            )
        };
        if peek_ok == 0 {
            if is_expected_end(last_win32_error()) {
                break;
            }
            return Err(StatusError::IoError);
        }

        if available == 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            if let Some(delay) = poll_backoff(empty_polls) {
                thread::sleep(delay.min(deadline.saturating_duration_since(now)));
            } else {
                thread::yield_now();
            }
            empty_polls = empty_polls.saturating_add(1);
            continue;
        }
        empty_polls = 0;

        let to_read = (max_bytes - output.len())
            .min(chunk.len())
            .min(available as usize);
        let Ok(read_len) = u32::try_from(to_read) else {
            return Err(StatusError::IoError);
        };

        let mut bytes_read = 0_u32;
        // SAFETY: `chunk` has at least `read_len` writable bytes and `bytes_read` is a valid out-pointer.
        let read_ok = unsafe {
            ReadFile(
                handle,
                chunk.as_mut_ptr(),
                read_len,
                &raw mut bytes_read,
                ptr::null_mut(),
            )
        };
        if read_ok == 0 {
            let err = last_win32_error();
            if is_more_data_error(err) {
                // Message-mode named pipes return FALSE + ERROR_MORE_DATA while still
                // populating `chunk[..bytes_read]` with valid bytes; process them below
                // and continue reading the rest of the message.
            } else if is_expected_end(err) {
                break;
            } else {
                return Err(StatusError::IoError);
            }
        }
        if bytes_read == 0 {
            break;
        }

        let slice = &chunk[..bytes_read as usize];
        if let Some(consumed) = framer.feed_offset(slice) {
            output.extend_from_slice(&slice[..consumed]);
            break;
        }
        output.extend_from_slice(slice);
        if Instant::now() >= deadline {
            break;
        }
    }

    if output.len() >= max_bytes && !framer.is_complete() {
        return Err(StatusError::PayloadTooLarge);
    }
    Ok(output)
}

fn poll_backoff(empty_polls: u32) -> Option<Duration> {
    if empty_polls < STDIN_PIPE_YIELD_POLLS {
        None
    } else if empty_polls < STDIN_PIPE_YIELD_POLLS + 2 {
        Some(Duration::from_millis(1))
    } else if empty_polls < STDIN_PIPE_YIELD_POLLS + 4 {
        Some(Duration::from_millis(2))
    } else if empty_polls < STDIN_PIPE_YIELD_POLLS + 6 {
        Some(Duration::from_millis(5))
    } else {
        Some(STDIN_PIPE_POLL_MAX)
    }
}

fn last_win32_error() -> u32 {
    IoError::last_os_error()
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
        .unwrap_or(0)
}

fn is_expected_end(err: u32) -> bool {
    matches!(
        err,
        ERROR_BROKEN_PIPE | ERROR_HANDLE_EOF | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED
    )
}

fn is_more_data_error(err: u32) -> bool {
    err == ERROR_MORE_DATA
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_backoff_starts_with_yield_and_caps_at_max() {
        assert_eq!(None, poll_backoff(0));
        assert_eq!(None, poll_backoff(STDIN_PIPE_YIELD_POLLS - 1));
        assert_eq!(
            Some(Duration::from_millis(1)),
            poll_backoff(STDIN_PIPE_YIELD_POLLS)
        );
        assert_eq!(
            Some(Duration::from_millis(2)),
            poll_backoff(STDIN_PIPE_YIELD_POLLS + 2)
        );
        assert_eq!(
            Some(Duration::from_millis(5)),
            poll_backoff(STDIN_PIPE_YIELD_POLLS + 4)
        );
        assert_eq!(
            Some(STDIN_PIPE_POLL_MAX),
            poll_backoff(STDIN_PIPE_YIELD_POLLS + 6)
        );
        assert_eq!(Some(STDIN_PIPE_POLL_MAX), poll_backoff(u32::MAX));
    }

    #[test]
    fn expected_pipe_end_codes_are_recognized() {
        assert!(is_expected_end(ERROR_BROKEN_PIPE));
        assert!(is_expected_end(ERROR_HANDLE_EOF));
        assert!(is_expected_end(ERROR_NO_DATA));
        assert!(is_expected_end(ERROR_PIPE_NOT_CONNECTED));
        assert!(!is_expected_end(0));
    }

    #[test]
    fn more_data_error_is_not_treated_as_pipe_end() {
        assert!(is_more_data_error(ERROR_MORE_DATA));
        assert!(!is_more_data_error(ERROR_BROKEN_PIPE));
        assert!(!is_more_data_error(0));
    }
}
