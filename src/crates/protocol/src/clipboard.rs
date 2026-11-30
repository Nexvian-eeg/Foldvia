//! Text-only, explicit transfers. Records are separately encrypted and ordered.
use crate::ProtocolError;
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
pub const CHUNK_BYTES: usize = 8 * 1024;
pub fn validate(text: &str) -> Result<(), ProtocolError> {
    if text.is_empty() || text.len() > MAX_TEXT_BYTES || text.contains('\0') {
        return Err(ProtocolError::Length);
    }
    Ok(())
}
pub enum Record<'a> {
    Start { id: u64, bytes: usize },
    Chunk(&'a [u8]),
    End,
    Stored(u64),
}
impl Record<'_> {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut bytes = Vec::new();
        match self {
            Self::Start { id, bytes: size } if *id > 0 && *size > 0 && *size <= MAX_TEXT_BYTES => {
                bytes.push(1);
                bytes.extend(id.to_be_bytes());
                bytes.extend((*size as u32).to_be_bytes());
            }
            Self::Chunk(data) if !data.is_empty() && data.len() <= CHUNK_BYTES => {
                bytes.push(2);
                bytes.extend(*data);
            }
            Self::End => bytes.push(3),
            Self::Stored(id) if *id > 0 => {
                bytes.push(4);
                bytes.extend(id.to_be_bytes());
            }
            _ => return Err(ProtocolError::Length),
        }
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> Result<Record<'_>, ProtocolError> {
        let record = match bytes.first() {
            Some(1) if bytes.len() == 13 => Record::Start {
                id: u64::from_be_bytes(bytes[1..9].try_into().unwrap()),
                bytes: u32::from_be_bytes(bytes[9..13].try_into().unwrap()) as usize,
            },
            Some(2) if (2..=CHUNK_BYTES + 1).contains(&bytes.len()) => Record::Chunk(&bytes[1..]),
            Some(3) if bytes.len() == 1 => Record::End,
            Some(4) if bytes.len() == 9 => {
                Record::Stored(u64::from_be_bytes(bytes[1..9].try_into().unwrap()))
            }
            _ => return Err(ProtocolError::Malformed),
        };
        match record {
            Record::Start { id, bytes } if id == 0 || bytes == 0 || bytes > MAX_TEXT_BYTES => {
                Err(ProtocolError::Length)
            }
            Record::Stored(0) => Err(ProtocolError::Malformed),
            _ => Ok(record),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_and_records_are_bounded() {
        assert!(validate(&"汉".repeat(8192)).is_ok());
        assert!(validate(&"x".repeat(MAX_TEXT_BYTES + 1)).is_err());
        assert!(validate("x\0y").is_err());
        for record in [
            Record::Start {
                id: 1,
                bytes: MAX_TEXT_BYTES,
            },
            Record::Chunk(b"abc"),
            Record::End,
            Record::Stored(1),
        ] {
            let bytes = record.encode().unwrap();
            assert!(Record::decode(&bytes).is_ok());
            let mut extra = bytes.clone();
            extra.push(0);
            if bytes[0] != 2 {
                assert!(Record::decode(&extra).is_err());
            }
        }
        assert!(Record::Start { id: 0, bytes: 1 }.encode().is_err());
        assert!(Record::Chunk(&vec![0; CHUNK_BYTES + 1]).encode().is_err());
    }
}
