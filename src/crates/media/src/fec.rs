//! Reed-Solomon block repair over already validated media packets.
//! Apply session AEAD to each wire shard; reconstruct only authenticated shards.
use crate::MediaError;
use bytes::Bytes;
use reed_solomon_erasure::galois_8::ReedSolomon;

const MAX_DATA: usize = 16;
const MAX_PARITY: usize = 4;
const MAX_PAYLOAD: usize = 1088;

#[derive(Clone, Debug)]
pub struct Shard {
    pub group: u64,
    pub data_count: u8,
    pub parity_count: u8,
    pub index: u8,
    pub payload: Bytes,
}
impl Shard {
    pub fn wire(&self) -> Result<Bytes, MediaError> {
        validate(self)?;
        let mut b = Vec::with_capacity(11 + self.payload.len());
        b.extend_from_slice(&self.group.to_be_bytes());
        b.extend_from_slice(&[self.data_count, self.parity_count, self.index]);
        b.extend_from_slice(&self.payload);
        Ok(Bytes::from(b))
    }
    pub fn parse(packet: Bytes) -> Result<Self, MediaError> {
        if packet.len() < 14 {
            return Err(MediaError::Metadata);
        }
        let s = Self {
            group: u64::from_be_bytes(packet[..8].try_into().unwrap()),
            data_count: packet[8],
            parity_count: packet[9],
            index: packet[10],
            payload: packet.slice(11..),
        };
        validate(&s)?;
        Ok(s)
    }
}
fn validate(s: &Shard) -> Result<(), MediaError> {
    if s.group == 0
        || !(1..=MAX_DATA).contains(&(s.data_count as usize))
        || !(1..=MAX_PARITY).contains(&(s.parity_count as usize))
        || s.index as usize >= s.data_count as usize + s.parity_count as usize
        || s.payload.len() < 3
        || s.payload.len() > MAX_PAYLOAD + 2
    {
        return Err(MediaError::Metadata);
    }
    Ok(())
}
pub fn encode(group: u64, packets: &[Bytes], parity: usize) -> Result<Vec<Shard>, MediaError> {
    if group == 0
        || packets.is_empty()
        || packets.len() > MAX_DATA
        || parity == 0
        || parity > MAX_PARITY
        || packets
            .iter()
            .any(|p| p.is_empty() || p.len() > MAX_PAYLOAD)
    {
        return Err(MediaError::Metadata);
    }
    let size = packets.iter().map(Bytes::len).max().unwrap() + 2;
    let mut shards = vec![vec![0u8; size]; packets.len() + parity];
    for (slot, packet) in shards.iter_mut().zip(packets) {
        slot[..2].copy_from_slice(&(packet.len() as u16).to_be_bytes());
        slot[2..2 + packet.len()].copy_from_slice(packet);
    }
    ReedSolomon::new(packets.len(), parity)
        .map_err(|_| MediaError::Metadata)?
        .encode(&mut shards)
        .map_err(|_| MediaError::Metadata)?;
    Ok(shards
        .into_iter()
        .enumerate()
        .map(|(index, payload)| Shard {
            group,
            data_count: packets.len() as u8,
            parity_count: parity as u8,
            index: index as u8,
            payload: Bytes::from(payload),
        })
        .collect())
}
/// One bounded block; the session owns its expiry and number of live blocks.
pub struct RepairBlock {
    first: Shard,
    shards: Vec<Option<Bytes>>,
    received: usize,
}
pub struct RepairOutput {
    pub packets: Vec<Bytes>,
    pub complete: bool,
}
impl RepairBlock {
    pub fn new(first: Shard) -> Result<Self, MediaError> {
        validate(&first)?;
        let slots = first.data_count as usize + first.parity_count as usize;
        Ok(Self {
            first,
            shards: vec![None; slots],
            received: 0,
        })
    }
    pub fn push(&mut self, shard: Shard) -> Result<RepairOutput, MediaError> {
        validate(&shard)?;
        if shard.group != self.first.group
            || shard.data_count != self.first.data_count
            || shard.parity_count != self.first.parity_count
            || shard.payload.len() != self.first.payload.len()
        {
            return Err(MediaError::Metadata);
        }
        let index = shard.index as usize;
        let data_count = self.first.data_count as usize;
        let mut packets = Vec::new();
        if self.shards[index].is_some() {
            return Ok(RepairOutput {
                packets,
                complete: self.shards[..data_count].iter().all(Option::is_some),
            });
        }
        // Systematic data is usable immediately. Keep a slice of the original
        // authenticated datagram, without copying or waiting for other shards.
        if index < data_count {
            packets.push(payload(&shard.payload)?);
        }
        self.shards[index] = Some(shard.payload);
        self.received += 1;
        if self.shards[..data_count].iter().all(Option::is_some) {
            return Ok(RepairOutput {
                packets,
                complete: true,
            });
        }
        if self.received < data_count {
            return Ok(RepairOutput {
                packets,
                complete: false,
            });
        }
        // Only the loss path materializes mutable shards for Reed-Solomon.
        let mut repaired = self
            .shards
            .iter()
            .map(|s| s.as_ref().map(|s| s.to_vec()))
            .collect::<Vec<_>>();
        ReedSolomon::new(data_count, self.first.parity_count as usize)
            .map_err(|_| MediaError::Metadata)?
            .reconstruct_data(&mut repaired)
            .map_err(|_| MediaError::Metadata)?;
        for (index, shard) in repaired.into_iter().enumerate().take(data_count) {
            if self.shards[index].is_none() {
                let shard = Bytes::from(shard.ok_or(MediaError::Metadata)?);
                packets.push(payload(&shard)?);
                self.shards[index] = Some(shard);
            }
        }
        Ok(RepairOutput {
            packets,
            complete: true,
        })
    }
}
fn payload(shard: &Bytes) -> Result<Bytes, MediaError> {
    let n = u16::from_be_bytes(shard[..2].try_into().unwrap()) as usize;
    if n == 0 || n > shard.len() - 2 {
        return Err(MediaError::Metadata);
    }
    Ok(shard.slice(2..2 + n))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repairs_two_losses_and_rejects_mixed_blocks() {
        let packets: Vec<_> = (0..8)
            .map(|n| Bytes::from(vec![n; 100 + n as usize]))
            .collect();
        let shards = encode(1, &packets, 2).unwrap();
        let mut decoder = RepairBlock::new(shards[0].clone()).unwrap();
        let mut restored = Vec::new();
        let mut complete = false;
        for (index, s) in shards.into_iter().enumerate() {
            if index != 1 && index != 4 {
                let output = decoder
                    .push(Shard::parse(s.wire().unwrap()).unwrap())
                    .unwrap();
                restored.extend(output.packets);
                complete |= output.complete;
            }
        }
        restored.sort_by_key(|p| p[0]);
        assert!(complete);
        assert_eq!(restored, packets);
        let foreign = encode(2, &packets, 2).unwrap().remove(0);
        assert!(decoder.push(foreign).is_err());
    }
    #[test]
    fn systematic_shards_arrive_immediately_without_copying_or_waiting() {
        let packets = (0..8)
            .map(|i| Bytes::from(vec![i; 100]))
            .collect::<Vec<_>>();
        let shards = encode(1, &packets, 1).unwrap();
        let mut block = RepairBlock::new(shards[0].clone()).unwrap();
        let pointer = shards[0].payload[2..].as_ptr();
        let first = block.push(shards[0].clone()).unwrap();
        assert!(!first.complete);
        assert_eq!(first.packets[0], packets[0]);
        assert_eq!(first.packets[0].as_ptr(), pointer);
        assert!(block.push(shards[0].clone()).unwrap().packets.is_empty());
        for (index, shard) in shards.iter().enumerate().take(8).skip(1) {
            let out = block.push(shard.clone()).unwrap();
            assert_eq!(out.packets, vec![packets[index].clone()]);
            assert_eq!(out.complete, index == 7);
        }
    }
}
