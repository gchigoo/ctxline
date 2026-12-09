use super::{JsonFramer, read_bounded_reader};
use crate::status::StatusError;
use std::io::Error as IoError;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF, ERROR_NO_DATA, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType, ReadFile,
};
use windows_sys::Win32::System::Pipes::PeekNamedPipe;

const FILE_TYPE_MASK: u32 = 0x000f;
const STDIN_PIPE_TIMEOUT: Duration = Duration::from_secs(3);
const STDIN_PIPE_POLL: Duration = Duration::from_millis(10);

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
    let mut deadline = Instant::now() + STDIN_PIPE_TIMEOUT;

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
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(STDIN_PIPE_POLL);
            continue;
        }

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
            if is_expected_end(last_win32_error()) {
                break;
            }
            return Err(StatusError::IoError);
        }
        if bytes_read == 0 {
            break;
        }

        let slice = &chunk[..bytes_read as usize];
        output.extend_from_slice(slice);
        if framer.feed(slice) {
            break;
        }
        deadline = Instant::now() + STDIN_PIPE_TIMEOUT;
    }

    if output.len() >= max_bytes && !framer.is_complete() {
        return Err(StatusError::PayloadTooLarge);
    }
    Ok(output)
}

fn last_win32_error() -> u32 {
    IoError::last_os_error()
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
        .unwrap_or(0)
}

fn is_expected_end(err: u32) -> bool {
    matches!(err, ERROR_BROKEN_PIPE | ERROR_HANDLE_EOF | ERROR_NO_DATA)
}
