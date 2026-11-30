//! Bounded tombstones prevent completed or expired work from being reopened.
pub(crate) struct RetiredSequences {
    highest: u64,
    slots: [u64; 1024],
}
impl RetiredSequences {
    pub fn highest(&self) -> u64 {
        self.highest
    }
    pub fn new() -> Self {
        Self {
            highest: 0,
            slots: [0; 1024],
        }
    }
    pub fn contains(&self, sequence: u64) -> bool {
        sequence == 0
            || self.highest.saturating_sub(sequence) >= self.slots.len() as u64
            || self.slots[sequence as usize % self.slots.len()] == sequence
    }
    pub fn insert(&mut self, sequence: u64) {
        if sequence == 0 || self.highest.saturating_sub(sequence) >= self.slots.len() as u64 {
            return;
        }
        self.highest = self.highest.max(sequence);
        let slot = sequence as usize % self.slots.len();
        self.slots[slot] = sequence;
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retiring_obsolete_work_cannot_overwrite_a_recent_tombstone() {
        let mut retired = RetiredSequences::new();
        retired.insert(2048);
        retired.insert(1024);
        assert!(retired.contains(2048));
        assert!(retired.contains(1024));
        assert!(!retired.contains(2049));
        retired.insert(2049);
        retired.insert(1);
        assert!(retired.contains(2049));
    }
}
