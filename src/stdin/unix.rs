use super::{JsonFramer, read_bounded_reader};
use crate::status::StatusError;
use std::io::{ErrorKind, Read};
use std::time::{Duration, Instant};

const STDIN_PIPE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FdKind {
    Regular,
    Socket,
    Other,
}

fn classify_fd(fd: libc::c_int) -> Option<FdKind> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is a descriptor and `stat` is writable storage.
    let rc = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `fstat` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    Some(match stat.st_mode & libc::S_IFMT {
        libc::S_IFREG => FdKind::Regular,
        libc::S_IFSOCK => FdKind::Socket,
        _ => FdKind::Other,
    })
}

struct FdReader {
    fd: libc::c_int,
}

impl Read for FdReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            // SAFETY: `self.fd` is a live descriptor and `buf` is writable.
            let rc =
                unsafe { libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if rc >= 0 {
                return usize::try_from(rc)
                    .map_err(|_| std::io::Error::other("negative read length"));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
}

pub fn read_bounded(max_bytes: usize) -> Result<Vec<u8>, StatusError> {
    if max_bytes == 0 {
        return Ok(Vec::new());
    }
    if matches!(classify_fd(libc::STDIN_FILENO), Some(FdKind::Regular)) {
        let stdin = std::io::stdin();
        let lock = stdin.lock();
        return read_bounded_reader(lock, max_bytes);
    }
    read_bounded_fd_with_timeout(libc::STDIN_FILENO, max_bytes, STDIN_PIPE_TIMEOUT)
}

fn read_bounded_fd_with_timeout(
    fd: libc::c_int,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, StatusError> {
    if max_bytes == 0 {
        return Ok(Vec::new());
    }
    match classify_fd(fd) {
        Some(FdKind::Regular) => read_bounded_reader(FdReader { fd }, max_bytes),
        Some(FdKind::Socket) => {
            if is_message_oriented_socket(fd) {
                read_message_socket_with_timeout(fd, max_bytes, timeout)
            } else {
                read_stream_socket_with_timeout(fd, max_bytes, timeout)
            }
        }
        _ => read_pipe_fd_with_timeout(fd, max_bytes, timeout),
    }
}

fn is_message_oriented_socket(fd: libc::c_int) -> bool {
    let mut sock_type: libc::c_int = 0;
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).unwrap_or(0);
    // SAFETY: `sock_type` and `len` are valid out-pointers for `getsockopt`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&raw mut sock_type).cast::<libc::c_void>(),
            &raw mut len,
        )
    };
    rc == 0 && matches!(sock_type, libc::SOCK_DGRAM | libc::SOCK_SEQPACKET)
}

fn read_pipe_fd_with_timeout(
    fd: libc::c_int,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, StatusError> {
    let mut output = Vec::with_capacity(max_bytes.min(4096));
    let mut chunk = [0_u8; 4096];
    let mut framer = JsonFramer::new();
    let deadline = Instant::now() + timeout;

    while output.len() < max_bytes {
        let Some(remaining) = remaining_until(deadline) else {
            break;
        };
        let has_hup = match wait_readable(fd, remaining) {
            PollOutcome::Ready { has_hup, .. } => has_hup,
            PollOutcome::Timeout => break,
            PollOutcome::Interrupted => continue,
            PollOutcome::Error => return Err(StatusError::IoError),
        };

        let mut to_read = (max_bytes - output.len()).min(chunk.len());
        match fionread_bytes(fd) {
            Some(0) if has_hup => break,
            Some(0) => {
                // No bytes are actually buffered (e.g. competing consumer); never call
                // blocking `read` here.
                std::thread::sleep(Duration::from_millis(1).min(remaining));
                continue;
            }
            Some(available) => {
                to_read = to_read.min(available);
            }
            None => {}
        }
        if to_read == 0 {
            continue;
        }

        // SAFETY: `fd` is the live stdin descriptor and `chunk[..to_read]` is writable.
        let rc = unsafe { libc::read(fd, chunk.as_mut_ptr().cast::<libc::c_void>(), to_read) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            match err.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1).min(remaining));
                    continue;
                }
                _ => return Err(StatusError::IoError),
            }
        }
        if rc == 0 {
            break;
        }
        let bytes_read = usize::try_from(rc).map_err(|_| StatusError::IoError)?;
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

fn read_stream_socket_with_timeout(
    fd: libc::c_int,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, StatusError> {
    let mut output = Vec::with_capacity(max_bytes.min(4096));
    let mut chunk = [0_u8; 4096];
    let mut framer = JsonFramer::new();
    let deadline = Instant::now() + timeout;

    while output.len() < max_bytes {
        let to_read = (max_bytes - output.len()).min(chunk.len());
        // SAFETY: `fd` is a live socket and `chunk[..to_read]` is writable.
        let rc = unsafe {
            libc::recv(
                fd,
                chunk.as_mut_ptr().cast::<libc::c_void>(),
                to_read,
                libc::MSG_DONTWAIT,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            match err.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => {
                    let Some(remaining) = remaining_until(deadline) else {
                        break;
                    };
                    match wait_readable(fd, remaining) {
                        PollOutcome::Ready { has_in, has_hup } => {
                            if has_hup && !has_in {
                                break;
                            }
                            continue;
                        }
                        PollOutcome::Timeout => break,
                        PollOutcome::Interrupted => continue,
                        PollOutcome::Error => return Err(StatusError::IoError),
                    }
                }
                _ => return Err(StatusError::IoError),
            }
        }
        if rc == 0 {
            break;
        }
        let bytes_read = usize::try_from(rc).map_err(|_| StatusError::IoError)?;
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

fn read_message_socket_with_timeout(
    fd: libc::c_int,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, StatusError> {
    let mut output = Vec::with_capacity(max_bytes.min(4096));
    let mut framer = JsonFramer::new();
    let deadline = Instant::now() + timeout;

    while output.len() < max_bytes {
        let remaining_cap = max_bytes - output.len();
        let buf_len = remaining_cap.saturating_add(1);
        let mut buf = vec![0_u8; buf_len];
        // SAFETY: `fd` is a live socket and `buf` is writable.
        let rc = unsafe {
            libc::recv(
                fd,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            match err.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => {
                    let Some(remaining) = remaining_until(deadline) else {
                        break;
                    };
                    match wait_readable(fd, remaining) {
                        PollOutcome::Ready { has_in, has_hup } => {
                            if has_hup && !has_in {
                                break;
                            }
                            continue;
                        }
                        PollOutcome::Timeout => break,
                        PollOutcome::Interrupted => continue,
                        PollOutcome::Error => return Err(StatusError::IoError),
                    }
                }
                _ => return Err(StatusError::IoError),
            }
        }
        let bytes_read = usize::try_from(rc).map_err(|_| StatusError::IoError)?;
        if bytes_read > remaining_cap {
            return Err(StatusError::PayloadTooLarge);
        }
        if bytes_read == 0 {
            break;
        }
        let slice = &buf[..bytes_read];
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

fn fionread_bytes(fd: libc::c_int) -> Option<usize> {
    let mut available: libc::c_int = 0;
    // SAFETY: `fd` is a live descriptor and `available` is a valid out-pointer for FIONREAD.
    let rc = unsafe { libc::ioctl(fd, libc::FIONREAD, &raw mut available) };
    if rc != 0 || available < 0 {
        return None;
    }
    usize::try_from(available).ok()
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    let now = Instant::now();
    if now >= deadline {
        None
    } else {
        Some(deadline.saturating_duration_since(now))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollOutcome {
    Ready { has_in: bool, has_hup: bool },
    Timeout,
    Interrupted,
    Error,
}

fn wait_readable(fd: libc::c_int, remaining: Duration) -> PollOutcome {
    let timeout_ms = poll_timeout_ms(remaining);
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a single valid pollfd entry for the duration of the call.
    let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        return if err.kind() == ErrorKind::Interrupted {
            PollOutcome::Interrupted
        } else {
            PollOutcome::Error
        };
    }
    if rc == 0 {
        return PollOutcome::Timeout;
    }
    if pfd.revents & libc::POLLNVAL != 0 {
        return PollOutcome::Error;
    }
    let has_in = pfd.revents & libc::POLLIN != 0;
    let has_hup = pfd.revents & libc::POLLHUP != 0;
    if pfd.revents & libc::POLLERR != 0 && !has_in {
        return PollOutcome::Error;
    }
    PollOutcome::Ready { has_in, has_hup }
}

fn poll_timeout_ms(remaining: Duration) -> libc::c_int {
    let millis = remaining.as_millis();
    let extra = u128::from(remaining.subsec_nanos() % 1_000_000 != 0);
    let rounded = millis.saturating_add(extra);
    let capped = rounded.min(u128::try_from(libc::c_int::MAX).unwrap_or(u128::MAX));
    libc::c_int::try_from(capped)
        .unwrap_or(libc::c_int::MAX)
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct PipeFds {
        read: OwnedFd,
        write: OwnedFd,
    }

    fn make_pipe() -> PipeFds {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid array of two descriptors.
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(0, rc);
        // SAFETY: `pipe` initialized both descriptors and ownership moves into `OwnedFd`.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `pipe` initialized both descriptors and ownership moves into `OwnedFd`.
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        PipeFds { read, write }
    }

    fn make_socketpair(kind: libc::c_int) -> PipeFds {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid array of two descriptors.
        let rc = unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()) };
        assert_eq!(0, rc);
        // SAFETY: `socketpair` initialized both descriptors and ownership moves into `OwnedFd`.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `socketpair` initialized both descriptors and ownership moves into `OwnedFd`.
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        PipeFds { read, write }
    }

    fn raise_socket_buffers(pair: &PipeFds) {
        let size = 16_384 as libc::c_int;
        for fd in [pair.read.as_raw_fd(), pair.write.as_raw_fd()] {
            for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
                // SAFETY: `fd` is a live socket and `size` is valid for the call.
                let rc = unsafe {
                    libc::setsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        opt,
                        (&raw const size).cast::<libc::c_void>(),
                        libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>())
                            .unwrap_or_default(),
                    )
                };
                assert_eq!(0, rc);
            }
        }
    }

    fn write_all_fd(fd: libc::c_int, bytes: &[u8]) {
        let mut written = 0_usize;
        while written < bytes.len() {
            // SAFETY: the remaining slice is valid and `fd` is a live descriptor.
            let rc = unsafe {
                libc::write(
                    fd,
                    bytes[written..].as_ptr().cast::<libc::c_void>(),
                    bytes.len() - written,
                )
            };
            assert!(rc > 0);
            written += usize::try_from(rc).unwrap();
        }
    }

    fn set_nonblocking(fd: libc::c_int) {
        // SAFETY: `fd` is a live descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0);
        // SAFETY: `fd` is a live descriptor.
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        assert_eq!(0, rc);
    }

    fn make_fifo(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let path = std::env::temp_dir().join(format!(
            "ctxline-stdin-fifo-{label}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path string.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(0, rc);
        path
    }

    fn open_fifo(path: &Path, flags: libc::c_int) -> OwnedFd {
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path string.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags | libc::O_CLOEXEC) };
        assert!(
            fd >= 0,
            "open FIFO failed: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `open` returned a new owned descriptor.
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    #[test]
    fn pipe_timeout_returns_empty_without_hanging() {
        let pipe = make_pipe();
        let start = Instant::now();
        let out =
            read_bounded_fd_with_timeout(pipe.read.as_raw_fd(), 64, Duration::from_millis(40))
                .unwrap();
        assert_eq!(0, out.len());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn pipe_timeout_returns_incomplete_json_after_deadline() {
        let pipe = make_pipe();
        write_all_fd(pipe.write.as_raw_fd(), br#"{"model":"#);
        let start = Instant::now();
        let out =
            read_bounded_fd_with_timeout(pipe.read.as_raw_fd(), 64, Duration::from_millis(40))
                .unwrap();
        assert_eq!(br#"{"model":"#.as_slice(), out.as_slice());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn nonblocking_pipe_waits_for_delayed_write() {
        let PipeFds { read, write } = make_pipe();
        let read_fd = read.as_raw_fd();
        set_nonblocking(read_fd);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            write_all_fd(write.as_raw_fd(), br#"{"ok":true}"#);
            drop(write);
        });
        let out = read_bounded_fd_with_timeout(read_fd, 64, Duration::from_secs(2)).unwrap();
        writer.join().unwrap();
        assert_eq!(br#"{"ok":true}"#.as_slice(), out.as_slice());
    }

    #[test]
    fn nonblocking_pipe_timeout_is_clean() {
        let pipe = make_pipe();
        set_nonblocking(pipe.read.as_raw_fd());
        let out =
            read_bounded_fd_with_timeout(pipe.read.as_raw_fd(), 64, Duration::from_millis(40))
                .unwrap();
        assert_eq!(0, out.len());
    }

    #[test]
    fn pipe_trims_concatenated_json_after_first_value() {
        let PipeFds { read, write } = make_pipe();
        write_all_fd(write.as_raw_fd(), b"{\"a\":1}\n{\"b\":2}\n");
        drop(write);
        let out =
            read_bounded_fd_with_timeout(read.as_raw_fd(), 64, Duration::from_secs(1)).unwrap();
        assert_eq!(b"{\"a\":1}".as_slice(), out.as_slice());
    }

    #[test]
    fn poll_timeout_rounds_up_and_caps() {
        assert_eq!(1, poll_timeout_ms(Duration::from_nanos(1)));
        assert_eq!(2, poll_timeout_ms(Duration::from_millis(2)));
        assert_eq!(
            libc::c_int::MAX,
            poll_timeout_ms(Duration::from_secs(u64::MAX))
        );
    }

    #[test]
    fn dgram_socket_message_over_4096_bytes_is_read_completely() {
        let pair = make_socketpair(libc::SOCK_DGRAM);
        raise_socket_buffers(&pair);
        let payload = format!("{{\"content\":\"{}\"}}", "a".repeat(5_000));
        // SAFETY: `pair.write` is a live socket and `payload` is valid for the call.
        let rc = unsafe {
            libc::send(
                pair.write.as_raw_fd(),
                payload.as_ptr().cast::<libc::c_void>(),
                payload.len(),
                0,
            )
        };
        assert_eq!(isize::try_from(payload.len()).unwrap(), rc);

        let out =
            read_bounded_fd_with_timeout(pair.read.as_raw_fd(), 16 * 1024, Duration::from_secs(1))
                .unwrap();
        assert_eq!(payload.as_bytes(), out.as_slice());
    }

    #[test]
    fn dgram_socket_message_over_max_is_rejected_as_too_large() {
        let pair = make_socketpair(libc::SOCK_DGRAM);
        raise_socket_buffers(&pair);
        let payload = format!("{{\"content\":\"{}\"}}", "b".repeat(5_000));
        // SAFETY: `pair.write` is a live socket and `payload` is valid for the call.
        let rc = unsafe {
            libc::send(
                pair.write.as_raw_fd(),
                payload.as_ptr().cast::<libc::c_void>(),
                payload.len(),
                0,
            )
        };
        assert_eq!(isize::try_from(payload.len()).unwrap(), rc);

        let err = read_bounded_fd_with_timeout(pair.read.as_raw_fd(), 4096, Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(StatusError::PayloadTooLarge, err);
    }

    #[test]
    fn fifo_hup_and_reconnected_writer_returns_without_hanging() {
        let path = make_fifo("hup-reconnect");
        let reader = open_fifo(&path, libc::O_RDONLY | libc::O_NONBLOCK);

        // No writer at all: POLLHUP + FIONREAD==0 must be treated as immediate EOF.
        let start = Instant::now();
        let out = read_bounded_fd_with_timeout(reader.as_raw_fd(), 64, Duration::from_millis(120))
            .unwrap();
        assert_eq!(0, out.len());
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "FIFO HUP read took too long: {:?}",
            start.elapsed()
        );

        // Writer 1 connects and closes; writer 2 reconnects without writing.
        let writer1 = open_fifo(&path, libc::O_WRONLY | libc::O_NONBLOCK);
        drop(writer1);
        let writer2 = open_fifo(&path, libc::O_WRONLY | libc::O_NONBLOCK);
        let start = Instant::now();
        let out = read_bounded_fd_with_timeout(reader.as_raw_fd(), 64, Duration::from_millis(120))
            .unwrap();
        assert_eq!(0, out.len());
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "FIFO reconnect read took too long: {:?}",
            start.elapsed()
        );

        drop(writer2);
        drop(reader);
        let _ = std::fs::remove_file(&path);
    }
}
