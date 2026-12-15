use memmap2::{Mmap, MmapMut};
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use crate::instance::InstanceVersion;
use crate::synchronizer::SynchronizerError;
use crate::synchronizer::SynchronizerError::*;
use crate::utils;

/// Data container stores memory mapped data files allowing
/// to switch between them when data instance version is changed
pub(crate) struct DataContainer {
    /// Base data path
    path_prefix: OsString,
    /// Reader's current local instance version
    version: Option<InstanceVersion>,
    /// Read-only memory mapped files storing data
    read_mmaps: [Option<Mmap>; 2],
    /// Write-only memory mapped files storing data
    write_mmaps: [Option<MmapMut>; 2],
}

fn invalid_index() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "invalid data index")
}

impl DataContainer {
    /// Create new instance of `DataContainer`
    pub(crate) fn new(path_prefix: &OsStr) -> Self {
        DataContainer {
            path_prefix: path_prefix.into(),
            version: None,
            read_mmaps: [None, None],
            write_mmaps: [None, None],
        }
    }

    /// Write `data` into mapped data file with given `version`
    pub(crate) fn write(
        &mut self,
        data: &[u8],
        version: InstanceVersion,
    ) -> Result<usize, SynchronizerError> {
        let mmap = self
            .write_mmaps
            .get_mut(version.idx())
            .ok_or_else(|| FailedDataWrite(invalid_index()))?;
        let data_size = version.size();

        // only open and mmap data file in the following cases:
        // * if it never was opened/mapped before
        // * if current mmap size is smaller than requested data size
        if mmap.as_ref().is_none_or(|m| m.len() < data_size) {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create(true);

            // Only add mode on Unix-based systems; refuse symlink following
            #[cfg(unix)]
            opts.mode(0o640);
            #[cfg(unix)]
            opts.custom_flags(libc::O_NOFOLLOW);

            let data_file = opts
                .open(version.path(&self.path_prefix))
                .map_err(FailedDataWrite)?;

            // grow data file when its current length exceeded
            let data_len = data.len() as u64;
            if data_len > data_file.metadata().map_err(FailedDataWrite)?.len() {
                utils::set_len(&data_file, data_len).map_err(FailedDataWrite)?;
            }

            *mmap = Some(unsafe { MmapMut::map_mut(&data_file).map_err(FailedDataWrite)? });
        }

        // A missing/too-short mapping must be an error, never a reported
        // success: previously `Ok(data.len())` was returned even when
        // nothing had been written.
        let mmap = mmap.as_mut().ok_or_else(|| {
            FailedDataWrite(io::Error::new(
                io::ErrorKind::WriteZero,
                "data file not mapped",
            ))
        })?;
        {
            let dst = mmap.get_mut(..data.len()).ok_or_else(|| {
                FailedDataWrite(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "mapped data file shorter than data",
                ))
            })?;
            dst.copy_from_slice(data);
        }
        mmap.flush().map_err(FailedDataWrite)?;

        Ok(data.len())
    }

    /// Fetch data from mapped data file of given `version`
    #[inline]
    pub(crate) fn data(
        &mut self,
        version: InstanceVersion,
    ) -> Result<(&[u8], bool), SynchronizerError> {
        if version.size() == 0 {
            return Err(FailedEntityRead);
        }
        let mmap = self
            .read_mmaps
            .get_mut(version.idx())
            .ok_or(FailedEntityRead)?;
        let data_size = version.size();

        // only open and mmap data file in the following cases:
        // * if it never was opened/mapped before
        // * if current mmap size is smaller than requested data size
        if mmap.as_ref().is_none_or(|m| m.len() < data_size) {
            let mut opts = OpenOptions::new();
            opts.read(true);
            #[cfg(unix)]
            opts.custom_flags(libc::O_NOFOLLOW);
            let data_file = opts
                .open(version.path(&self.path_prefix))
                .map_err(FailedDataRead)?;
            if data_file.metadata().map_err(FailedDataRead)?.len() < data_size as u64 {
                return Err(FailedEntityRead);
            }
            *mmap = Some(unsafe { Mmap::map(&data_file).map_err(FailedDataRead)? });
        }

        let data = mmap
            .as_ref()
            .ok_or(FailedEntityRead)?
            .get(..data_size)
            .ok_or(FailedEntityRead)?;
        let new_version = Some(version);
        let switched = new_version != self.version;
        self.version = new_version;

        Ok((data, switched))
    }
}
