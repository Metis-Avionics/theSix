//! A fixed-capacity value allocator.
//!
//! The pool is the bounded allocation half of the contract: a manager holds values
//! in a fixed set of slots, and an exhausted pool fails allocation rather than
//! growing, which keeps worst-case memory a constructor argument.

#[derive(Debug)]
/// The slot-backed value pool: exactly `capacity` slots, allocation by free index.
///
/// Not internally synchronized — the manager owns its own coordination around
/// it — and the index is the handle handed back to `deallocate`.
pub struct MemoryPool<V> {
    slots: Vec<Option<V>>,
    free_indices: Vec<usize>,
    capacity: usize,
}

impl<V> MemoryPool<V> {
    /// Creates a pool of exactly `capacity` slots. Zero is a misconfiguration
    /// and rejected rather than silently making every allocation fail.
    pub fn new(capacity: usize) -> Result<Self, crate::error::CacheError> {
        // Rule 7: validate parameters on entry. A zero-capacity pool would make
        // every allocation fail; reject the misconfiguration explicitly.
        if capacity == 0 {
            return Err(crate::error::CacheError::ConfigurationError);
        }
        let mut slots = Vec::with_capacity(capacity);
        let mut free_indices = Vec::with_capacity(capacity);
        for i in 0..capacity {
            slots.push(None);
            free_indices.push(i);
        }
        Ok(MemoryPool {
            slots,
            free_indices,
            capacity,
        })
    }

    /// Takes a free slot for `value` and returns its index. Errors when the
    /// pool is full — growth is deliberately not an option.
    pub fn allocate(&mut self, value: V) -> Result<usize, crate::error::CacheError> {
        match self.free_indices.pop() {
            Some(idx) => {
                self.slots[idx] = Some(value);
                Ok(idx)
            }
            None => Err(crate::error::CacheError::ConfigurationError),
        }
    }

    /// Returns a slot to the free list. Errors for out-of-range indices; an
    /// already-free slot is accepted as idempotent.
    pub fn deallocate(&mut self, idx: usize) -> Result<(), crate::error::CacheError> {
        if idx >= self.capacity {
            return Err(crate::error::CacheError::ConfigurationError);
        }
        self.slots[idx] = None;
        self.free_indices.push(idx);
        Ok(())
    }

    /// Reads a slot, `None` for out-of-range or empty.
    pub fn get(&self, idx: usize) -> Option<&V> {
        if idx >= self.capacity {
            return None;
        }
        self.slots[idx].as_ref()
    }

    /// Mutably reads a slot, `None` for out-of-range or empty.
    pub fn get_mut(&mut self, idx: usize) -> Option<&mut V> {
        if idx >= self.capacity {
            return None;
        }
        self.slots[idx].as_mut()
    }

    /// The number of slots allocated at construction.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}
