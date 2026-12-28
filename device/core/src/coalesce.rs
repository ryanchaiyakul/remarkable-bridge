//! Bounded debounce and deduplication queue for `inotify` file change events.

/// Error returned when recording a path into [`Coalescer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoalesceError {
    EmptyPath,
    PathTooLong,
    Full,
}

#[derive(Debug, Clone, Copy)]
struct Entry<const MAX_PATH: usize> {
    occupied: bool,
    path_len: u16,
    ready_at_us: u64,
    path: [u8; MAX_PATH],
}

impl<const MAX_PATH: usize> Entry<MAX_PATH> {
    const fn empty() -> Self {
        Self {
            occupied: false,
            path_len: 0,
            ready_at_us: 0,
            path: [0; MAX_PATH],
        }
    }

    fn path_slice(&self) -> &[u8] {
        self.path.get(..usize::from(self.path_len)).unwrap_or(&[])
    }
}

/// Fixed-capacity file-change coalescer.
///
/// Deduplicates rapid `inotify` events for the same relative path and delays
/// emission until `debounce_us` has elapsed since the latest event for that path.
#[derive(Debug, Clone)]
pub struct Coalescer<const MAX_ENTRIES: usize, const MAX_PATH: usize> {
    entries: [Entry<MAX_PATH>; MAX_ENTRIES],
    len: usize,
}

impl<const MAX_ENTRIES: usize, const MAX_PATH: usize> Coalescer<MAX_ENTRIES, MAX_PATH> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: [Entry::empty(); MAX_ENTRIES],
            len: 0,
        }
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Records a file modification at `now_us`, debounced by `debounce_us`.
    ///
    /// If `path` is already pending, refreshes its deadline without consuming
    /// another slot.
    pub fn record(
        &mut self,
        path: &[u8],
        now_us: u64,
        debounce_us: u64,
    ) -> Result<(), CoalesceError> {
        if path.is_empty() {
            return Err(CoalesceError::EmptyPath);
        }
        if path.len() > MAX_PATH {
            return Err(CoalesceError::PathTooLong);
        }
        let path_len_u16 = u16::try_from(path.len()).map_err(|_| CoalesceError::PathTooLong)?;
        let deadline = now_us.saturating_add(debounce_us);

        let mut free_idx: Option<usize> = None;

        for (idx, entry) in self.entries.iter_mut().enumerate() {
            if entry.occupied {
                if entry.path_slice() == path {
                    entry.ready_at_us = deadline;
                    return Ok(());
                }
            } else if free_idx.is_none() {
                free_idx = Some(idx);
            }
        }

        let slot_idx = free_idx.ok_or(CoalesceError::Full)?;
        let slot = self.entries.get_mut(slot_idx).ok_or(CoalesceError::Full)?;
        let dst = slot
            .path
            .get_mut(..path.len())
            .ok_or(CoalesceError::PathTooLong)?;
        dst.copy_from_slice(path);
        slot.path_len = path_len_u16;
        slot.ready_at_us = deadline;
        slot.occupied = true;
        self.len = self.len.saturating_add(1);
        Ok(())
    }

    /// Returns the earliest `ready_at_us` among all pending entries, if any.
    #[must_use]
    pub fn next_deadline_us(&self) -> Option<u64> {
        let mut earliest: Option<u64> = None;
        for entry in &self.entries {
            if entry.occupied {
                earliest = match earliest {
                    Some(cur) if cur <= entry.ready_at_us => Some(cur),
                    _ => Some(entry.ready_at_us),
                };
            }
        }
        earliest
    }

    /// Pops the earliest entry whose `ready_at_us <= now_us`, copying its path
    /// into `out_path` and returning the path byte length.
    ///
    /// Returns `None` if no entry is ready or if `out_path` is too small.
    pub fn pop_ready(&mut self, now_us: u64, out_path: &mut [u8]) -> Option<usize> {
        let mut best_idx: Option<usize> = None;
        let mut best_time: u64 = u64::MAX;

        for (idx, entry) in self.entries.iter().enumerate() {
            if entry.occupied && entry.ready_at_us <= now_us && entry.ready_at_us <= best_time {
                best_time = entry.ready_at_us;
                best_idx = Some(idx);
            }
        }

        let idx = best_idx?;
        let entry = self.entries.get_mut(idx)?;
        let len = usize::from(entry.path_len);
        let dst = out_path.get_mut(..len)?;
        let src = entry.path.get(..len)?;
        dst.copy_from_slice(src);
        entry.occupied = false;
        entry.path_len = 0;
        self.len = self.len.saturating_sub(1);
        Some(len)
    }

    /// Clears all pending entries (e.g. before a full rescan on `IN_Q_OVERFLOW`).
    pub fn clear(&mut self) {
        for entry in &mut self.entries {
            entry.occupied = false;
            entry.path_len = 0;
        }
        self.len = 0;
    }
}

impl<const MAX_ENTRIES: usize, const MAX_PATH: usize> Default
    for Coalescer<MAX_ENTRIES, MAX_PATH>
{
    fn default() -> Self {
        Self::new()
    }
}
