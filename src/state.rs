use memmap2::MmapMut;
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use std::{mem, thread};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use crate::instance::InstanceVersion;
use crate::locks::WriteLockStrategy;
use crate::synchronizer::SynchronizerError;
use crate::synchronizer::SynchronizerError::*;
use crate::utils;

const STATE_SIZE: usize = mem::size_of::<State>();

/// State stored in memory for synchronization using atomics
#[repr(C)]
pub(crate) struct State<const SD: usize = 1_000_000_000> {
    /// Current data instance version
    version: AtomicU64,
    /// Current number of readers for each data instance
    idx_readers: [AtomicU32; 2],
}

impl State {
    /// Initialize new state with zero values
    pub(crate) fn new() -> State {
        State {
            version: AtomicU64::new(0),
            idx_readers: [AtomicU32::new(0), AtomicU32::new(0)],
        }
    }

    /// Return state's current instance version
    #[inline]
    pub(crate) fn version(&self) -> Result<InstanceVersion, SynchronizerError> {
        self.version.load(Ordering::SeqCst).try_into()
    }

    /// Locks given `version` of the state for reading, but only if it is
    /// still the current version. Returns `false` (after undoing the
    /// registration) if the writer has switched versions in the meantime;
    /// the caller must re-read the version and retry. Saturating arithmetic
    /// prevents a corrupted/wrapped counter from aliasing a live slot.
    #[inline]
    pub(crate) fn try_rlock(&self, version: InstanceVersion) -> bool {
        saturating_update(&self.idx_readers[version.idx()], |n| n.saturating_add(1));
        match self.version() {
            Ok(current) if current == version => true,
            _ => {
                self.runlock(version);
                false
            }
        }
    }

    /// Acquire next `idx` of the state for writing
    #[inline]
    pub(crate) fn acquire_next_idx(
        &self,
        grace_duration: Duration,
        sleep_duration: Duration,
    ) -> Result<(usize, bool), SynchronizerError> {
        // calculate `next_idx` to acquire, in case of uninitialized version use 0
        let next_idx = match InstanceVersion::try_from(self.version.load(Ordering::SeqCst)) {
            Ok(version) => (version.idx() + 1) % 2,
            Err(_) => 0,
        };

        // check number of readers using `next_idx`
        let num_readers = &self.idx_readers[next_idx];

        // `Instant::add` panics on overflow even in release builds, and
        // `grace_duration` is caller-supplied to a safe API: never panic.
        let grace_expiring_at = Instant::now()
            .checked_add(grace_duration)
            .ok_or(InvalidGraceDuration)?;
        let mut reset = false;
        while num_readers.load(Ordering::SeqCst) > 0 {
            // Grace period expired: assume a reader died without decrementing
            // and forcibly reset the counter (its later `runlock` saturates
            // at 0 instead of wrapping, see `runlock`).
            let Some(remaining) = grace_expiring_at.checked_duration_since(Instant::now()) else {
                num_readers.store(0, Ordering::SeqCst);
                reset = true;
                break;
            };
            // Sleep at most until the deadline (a full `sleep_duration`
            // overshoots short grace periods) and never busy-spin on SD=0.
            if sleep_duration.is_zero() {
                thread::yield_now();
            } else {
                thread::sleep(sleep_duration.min(remaining));
            }
        }

        Ok((next_idx, reset))
    }

    /// Unlocks given `version` from reading. Saturating: if the writer
    /// already grace-reset this slot to 0 while this reader was still live,
    /// a plain `fetch_sub` would wrap the counter to `u32::MAX` and stall
    /// every subsequent writer for a full grace period.
    #[inline]
    pub(crate) fn runlock(&self, version: InstanceVersion) {
        saturating_update(&self.idx_readers[version.idx()], |n| n.saturating_sub(1));
    }

    /// Switch state to given `version`
    #[inline]
    pub(crate) fn switch_version(&self, version: InstanceVersion) {
        // actually change current data file index in memory mapped state
        // so new readers can switch to it when calling `read`
        self.version.swap(version.into(), Ordering::SeqCst);
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

/// State container stores memory mapped state file, which is used for
/// synchronization purposes with a help of atomics
pub(crate) struct StateContainer<WL> {
    /// State file path
    state_path: OsString,
    /// Modifiable memory mapped file storing state.
    ///
    /// The [`MmapMut`] type is wrapped in a [`WriteLockStrategy`] to require lock acquisition
    /// prior to writing.
    mmap: Option<WL>,
}

const STATE_SUFFIX: &str = "_state";

/// Reinterpret the first `STATE_SIZE` bytes of the state mapping as `State`.
///
/// This is the single unavoidable bytes-to-`State` cast: the mapping is
/// owned by the container for the borrow's lifetime, `State` is
/// `#[repr(C)]` over atomics (initialised in place on creation), and every
/// access goes through atomic operations on a shared reference — readers in
/// other processes legitimately hold references into the same pages, so an
/// exclusive `&mut State` here would be aliasing UB. Length and alignment
/// are checked first instead of trusting the mapping snapshot.
/// Saturating CAS update of a shared-mapping counter (avoids both the
/// wrapping `fetch_add`/`fetch_sub` and the deprecated `fetch_update`).
fn saturating_update(slot: &AtomicU32, f: impl Fn(u32) -> u32) {
    let mut cur = slot.load(Ordering::SeqCst);
    loop {
        match slot.compare_exchange_weak(cur, f(cur), Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

/// Validates `bytes` as a `State` mapping and returns its pointer.
fn as_state_ptr(bytes: &[u8]) -> Result<*const State, SynchronizerError> {
    if bytes.len() < STATE_SIZE {
        return Err(FailedStateRead(io::Error::new(
            io::ErrorKind::InvalidData,
            "state mapping shorter than state",
        )));
    }
    let ptr = bytes.as_ptr();
    if !ptr.is_aligned() {
        return Err(FailedStateRead(io::Error::new(
            io::ErrorKind::InvalidData,
            "state mapping not aligned for State",
        )));
    }
    Ok(ptr as *const State)
}

fn as_state(bytes: &[u8]) -> Result<&State, SynchronizerError> {
    let ptr = as_state_ptr(bytes)?;
    // SAFETY: length and alignment checked in `as_state_ptr`; `State`
    // contains only atomics and is never accessed except through atomic
    // operations on a shared reference.
    Ok(unsafe { &*ptr })
}

impl<'a, WL: WriteLockStrategy<'a>> StateContainer<WL> {
    /// Create new instance of `StateContainer`
    pub(crate) fn new(path_prefix: &OsStr) -> Self {
        let mut state_path = path_prefix.to_os_string();
        state_path.push(STATE_SUFFIX);
        StateContainer {
            state_path,
            mmap: None,
        }
    }

    /// Fetch state from existing memory mapped file or create new one.
    ///
    /// If this is a write, call the configured write lock strategy and return a lock conflict
    /// error if the lock cannot be acquired.
    #[inline]
    pub(crate) fn state<const WRITE: bool>(
        &'a mut self,
        create: bool,
    ) -> Result<&'a State, SynchronizerError> {
        if self.mmap.is_none() {
            self.prepare_mmap(create)?;
        }

        if WRITE {
            // Acquire the write lock, validate the mapping through the
            // guard, then return a shared reference tied to `&'a mut self`
            // (which owns the mapping). The guard is dropped at return:
            // shipped strategies hold the lock in the container itself
            // (`SingleWriter` via its open fd + `locked` flag,
            // `LockDisabled` is a no-op), so guard drop must never release
            // such a lock (see the `WriteLockStrategySealed::lock` contract
            // in `locks.rs`).
            let guard = self.mmap.as_mut().ok_or(UninitializedState)?.lock()?;
            let ptr = as_state_ptr(&guard)?;
            // SAFETY: `ptr` was length/alignment-validated above and points
            // into the mapping owned by `self` for `'a`; access is only
            // through the atomics in `State`.
            return Ok(unsafe { &*ptr });
        }
        let mmap = self.mmap.as_ref().ok_or(UninitializedState)?;
        as_state(mmap.read())
    }

    /// Initialize mmaped memory from the state file.
    #[inline]
    pub(crate) fn prepare_mmap(&mut self, create: bool) -> Result<(), SynchronizerError> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(create);

        // Only add mode on Unix-based systems to allow read/write from owner/group only,
        // and refuse to follow a pre-planted symlink at the state path.
        #[cfg(unix)]
        opts.mode(0o660);
        #[cfg(unix)]
        opts.custom_flags(libc::O_NOFOLLOW);

        let state_file = opts.open(&self.state_path).map_err(FailedStateRead)?;

        // Reset state file size to match exactly `STATE_SIZE`.
        // Only the creator (write path) may initialise/resize the file: a
        // reader opening a 0-byte pre-created or corrupt state file must
        // fail instead of zeroing version/counters under a live writer.
        let mut need_init = false;
        if state_file.metadata().map_err(FailedStateRead)?.len() != STATE_SIZE as u64 {
            if !create {
                return Err(UninitializedState);
            }
            utils::set_len(&state_file, STATE_SIZE as u64).map_err(FailedStateRead)?;
            need_init = true;
        }

        let mut mmap = unsafe { MmapMut::map_mut(&state_file).map_err(FailedStateRead)? };
        if need_init {
            if !mmap.as_ptr().is_aligned() {
                return Err(FailedStateRead(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "state mapping not aligned for State",
                )));
            }
            // SAFETY: file was just sized to exactly `STATE_SIZE` above and
            // the mapping is page-aligned, so this writes exactly one
            // initialised `State` in place.
            unsafe {
                mmap.as_mut_ptr().cast::<State>().write(State::default());
            }
            mmap.flush().map_err(FailedStateRead)?;
        }

        self.mmap = Some(WL::new(mmap, state_file));
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::locks::SingleWriter;
    use crate::synchronizer::SynchronizerError;

    #[test]
    fn single_writer_lock_mode_prevents_duplicate_writer() {
        static PATH: &str = "/tmp/single_writer_lock_test";
        let mut state1 = StateContainer::<SingleWriter>::new(PATH.as_ref());
        let mut state2 = StateContainer::<SingleWriter>::new(PATH.as_ref());

        assert!(state1.state::<true>(true).is_ok());
        assert!(matches!(
            state2.state::<true>(true),
            Err(SynchronizerError::WriteLockConflict)
        ));
    }

    #[test]
    fn single_writer_lock_freed_on_drop() {
        static PATH: &str = "/tmp/single_writer_lock_drop_test";
        let mut state1 = StateContainer::<SingleWriter>::new(PATH.as_ref());
        let mut state2 = StateContainer::<SingleWriter>::new(PATH.as_ref());

        assert!(state1.state::<true>(true).is_ok());
        drop(state1);
        assert!(state2.state::<true>(true).is_ok());
    }

    #[test]
    fn runlock_never_underflows() {
        // Regression: after a grace-period reset stores 0, a still-live
        // reader's runlock used to wrap the counter to u32::MAX.
        let state = State::new();
        let version = InstanceVersion::new(0, 1, 1).unwrap();
        state.runlock(version);
        state.runlock(version);
        // Counter must saturate at 0, not wrap to u32::MAX: a writer
        // acquiring the next slot must not have to wait out its grace
        // period and reset.
        let other = InstanceVersion::new(1, 1, 1).unwrap();
        state.switch_version(other);
        let (next_idx, reset) = state
            .acquire_next_idx(Duration::from_millis(10), Duration::from_millis(1))
            .unwrap();
        assert_eq!(next_idx, 0);
        assert!(!reset);
    }
}
