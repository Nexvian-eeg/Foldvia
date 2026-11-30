use bytes::Bytes;
use foldvia_media::{
    Reassembler,
    fec::{RepairBlock, encode},
    fragment,
};
use foldvia_protocol::{MediaHeader, MediaKind};
use std::{
    hint::black_box,
    time::{Duration, Instant},
};
fn main() {
    let payload = Bytes::from(vec![0x5a; 256 * 1024]);
    let start = Instant::now();
    let frames = 1000u64;
    let mut receiver = Reassembler::new(1, 1, Duration::from_millis(100)).unwrap();
    for sequence in 1..=frames {
        let header = MediaHeader {
            kind: MediaKind::H264,
            keyframe: true,
            stream: 1,
            generation: 1,
            sequence,
            frame_bytes: 0,
            part: 0,
            parts: 0,
            captured_us: 0,
        };
        for packet in fragment(header, payload.clone()).unwrap() {
            black_box(receiver.push(packet.unwrap(), Instant::now()).unwrap());
        }
    }
    let elapsed = start.elapsed();
    println!(
        "fragment+reassemble: {frames} x {} bytes in {elapsed:?}; {:.1} MiB/s; {:.1} us/frame",
        payload.len(),
        payload.len() as f64 * frames as f64 / elapsed.as_secs_f64() / 1048576.0,
        elapsed.as_secs_f64() * 1e6 / frames as f64
    );
    let packets = (0..8)
        .map(|n| Bytes::from(vec![n; 1088]))
        .collect::<Vec<_>>();
    let blocks = 10_000u64;
    let start = Instant::now();
    for group in 1..=blocks {
        black_box(encode(group, &packets, 2).unwrap());
    }
    println!(
        "FEC encode 8+2: {:.3} us/block",
        start.elapsed().as_secs_f64() * 1e6 / blocks as f64
    );
    let shards = encode(1, &packets, 2).unwrap();
    for loss in [false, true] {
        let start = Instant::now();
        for _ in 0..blocks {
            let mut block = RepairBlock::new(shards[0].clone()).unwrap();
            let mut delivered = 0;
            for (index, shard) in shards.iter().enumerate() {
                if (loss && matches!(index, 1 | 4)) || (!loss && index >= 8) {
                    continue;
                }
                let output = block.push(shard.clone()).unwrap();
                delivered += output.packets.len();
                black_box(output);
            }
            assert_eq!(delivered, 8);
        }
        println!(
            "FEC receive 8+2 ({loss} loss): {:.3} us/block",
            start.elapsed().as_secs_f64() * 1e6 / blocks as f64
        );
    }
}
