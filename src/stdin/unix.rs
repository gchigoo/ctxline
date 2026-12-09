use super::read_bounded_reader;
use crate::status::StatusError;

pub fn read_bounded(max_bytes: usize) -> Result<Vec<u8>, StatusError> {
    let stdin = std::io::stdin();
    let lock = stdin.lock();
    read_bounded_reader(lock, max_bytes)
}
