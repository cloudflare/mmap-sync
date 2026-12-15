use std::fs::File;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;

/// Set the length of the file to exactly `len` bytes.
///
/// On Linux, `.set_len()` may not return an error if the disk is full, so we
/// allocate the entire file with `posix_fallocate` to ensure space is
/// available. `posix_fallocate` alone never shrinks a file, so an exact
/// `set_len` follows to truncate files that are currently longer than `len`.
pub(crate) fn set_len(file: &File, len: u64) -> Result<(), io::Error> {
    #[cfg(target_os = "linux")]
    {
        let len_i64 = i64::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "length exceeds i64::MAX"))?;
        match unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, len_i64) } {
            0 => {}
            err => return Err(io::Error::from_raw_os_error(err)),
        }
    }
    file.set_len(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    #[test]
    fn set_len_truncates_longer_file() {
        let path = std::env::temp_dir().join("mmap_sync_set_len_test");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.write_all(&[0u8; 100]).unwrap();
        set_len(&file, 16).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 16);
        set_len(&file, 64).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 64);
        drop(file);
        let _ = std::fs::remove_file(&path);
    }
}
