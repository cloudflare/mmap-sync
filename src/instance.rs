use std::ffi::{OsStr, OsString};

use crate::synchronizer::SynchronizerError;
use crate::synchronizer::SynchronizerError::*;

/// `InstanceVersion` represents data instance and consists of the following components:
/// - data idx (0 or 1)   - 1 bit
/// - data size (<549 GB) - 39 bits
/// - data checksum       - 24 bits
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InstanceVersion(pub(crate) u64);

const DATA_SIZE_BITS: usize = 39;
pub(crate) const DATA_CHECKSUM_BITS: usize = 24;
const DATA_SIZE_MASK: u64 = (1u64 << DATA_SIZE_BITS) - 1;
const DATA_CHECKSUM_MASK: u64 = (1u64 << DATA_CHECKSUM_BITS) - 1;

impl InstanceVersion {
    /// Create new `InstanceVersion` from data instance `idx`, `size` and `checksum`
    #[inline]
    pub(crate) fn new(
        idx: usize,
        size: usize,
        checksum: u64,
    ) -> Result<InstanceVersion, SynchronizerError> {
        let mut res: u64 = 0;

        if idx > 1 || (size as u64) >= (1u64 << DATA_SIZE_BITS) {
            return Err(InvalidInstanceVersionParams);
        }

        res |= (idx as u64) & 1;
        res |= ((size as u64) & DATA_SIZE_MASK) << 1;
        res |= (checksum & DATA_CHECKSUM_MASK) << (DATA_SIZE_BITS + 1);

        Ok(InstanceVersion(res))
    }

    /// Get data instance `idx` (0 or 1)
    #[inline]
    pub(crate) fn idx(&self) -> usize {
        (self.0 & 1) as usize
    }

    /// Get data instance `size`
    #[inline]
    pub(crate) fn size(&self) -> usize {
        // Compute in u64: the 39-bit size field overflows usize on 32-bit
        // targets, where a forged/huge size must saturate (and then fail
        // length checks) instead of wrapping or panicking on shift.
        usize::try_from((self.0 >> 1) & DATA_SIZE_MASK).unwrap_or(usize::MAX)
    }

    /// Get data instance `checksum` (24-bit truncated hash of the data)
    #[inline]
    pub(crate) fn checksum(&self) -> u64 {
        (self.0 >> (DATA_SIZE_BITS + 1)) & DATA_CHECKSUM_MASK
    }

    /// Get data instance `path`
    #[inline]
    pub(crate) fn path(&self, path_prefix: &OsStr) -> OsString {
        let mut path = path_prefix.to_os_string();
        path.push(format!("_data_{}", self.idx()));
        path
    }
}

impl TryFrom<u64> for InstanceVersion {
    type Error = SynchronizerError;

    /// Convert from `u64` to `InstanceVersion`
    #[inline]
    fn try_from(v: u64) -> Result<InstanceVersion, Self::Error> {
        if v == 0 {
            Err(UninitializedState)
        } else if (v >> 1) & DATA_SIZE_MASK == 0 {
            // A published version always has non-zero data size: a serialized
            // entity (and any bytes passing `check_archived_root`) is never
            // empty. Size 0 here means uninitialized/forged/torn state and
            // must not reach slicing or `archived_root`.
            Err(InvalidInstanceVersionParams)
        } else {
            Ok(InstanceVersion(v))
        }
    }
}

impl From<InstanceVersion> for u64 {
    /// Convert from `InstanceVersion` to `u64`
    #[inline]
    fn from(v: InstanceVersion) -> Self {
        v.0
    }
}

#[cfg(test)]
mod tests {
    use crate::instance::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn test_new(idx in 0..2usize, size in 0..1usize << DATA_SIZE_BITS, checksum in 0..u64::MAX) {
            let v = InstanceVersion::new(idx, size, checksum).unwrap();

            assert_eq!(idx, v.idx());
            assert_eq!(size, v.size());
            assert_eq!(checksum & ((1 << DATA_CHECKSUM_BITS) - 1), v.checksum());
        }
    }

    #[test]
    fn try_from_rejects_zero_size() {
        assert!(InstanceVersion::try_from(0).is_err());
        // idx=1, size=0, checksum=123: non-zero word, but no data.
        let raw = InstanceVersion::new(1, 0, 123).unwrap();
        assert!(InstanceVersion::try_from(raw.0).is_err());
        let ok = InstanceVersion::new(0, 1, 123).unwrap();
        assert!(InstanceVersion::try_from(ok.0).is_ok());
    }
}
