//! Human-readable code entry. No authority or credentials from another realm.
pub struct PairCode {
    pub number: String,
    pub pin: String,
}
impl PairCode {
    pub fn new(number: &str, pin: &str) -> Option<Self> {
        let digits = |v: &str, n| v.len() == n && v.bytes().all(|c| c.is_ascii_digit());
        if !digits(number, 9) || !digits(pin, 6) {
            return None;
        }
        Some(Self {
            number: number.into(),
            pin: pin.into(),
        })
    }
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim();
        if !input.is_char_boundary(9) {
            return None;
        }
        let (number, pin) = input.split_at_checked(9)?;
        Self::new(number, pin.strip_prefix(['-', '－']).unwrap_or(pin))
    }
    pub fn encode(&self) -> String {
        format!("{}-{}", self.number, self.pin)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paired_entry_is_exact_and_preserves_leading_zeroes() {
        let code = PairCode::parse("012345678-000123").unwrap();
        assert_eq!(code.number, "012345678");
        assert_eq!(code.pin, "000123");
        assert_eq!(code.encode(), "012345678-000123");
        assert!(PairCode::parse("012345678000123").is_some());
        for bad in [
            "短码",
            "012345678-01234",
            "012345678-0123456",
            "０１２３４５６７８-000123",
            "012345678-00012x",
        ] {
            assert!(PairCode::parse(bad).is_none());
        }
    }
}
