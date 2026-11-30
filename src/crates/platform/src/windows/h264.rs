//! Validate the wire codec before handing an untrusted SPS to the native MFT.
use super::video::{VideoConfig, VideoError};
use h264_reader::{
    annexb::AnnexBReader,
    nal::{
        Nal, RefNal, UnitType,
        sps::{ChromaFormat, FrameMbsFlags, SeqParameterSet},
    },
    push::NalInterest,
};
use std::io::Read;

pub(super) fn validate(
    data: &[u8],
    config: VideoConfig,
    require_sps: bool,
) -> Result<bool, VideoError> {
    if data.is_empty()
        || data.len() > 8 * 1024 * 1024
        || !matches!(data.iter().position(|b| *b != 0), Some(n) if n >= 2 && data[n] == 1)
    {
        return Err(VideoError::Bitstream);
    }
    let (mut saw_nal, mut saw_sps, mut invalid) = (false, false, false);
    {
        let mut reader = AnnexBReader::accumulate(|nal: RefNal<'_>| {
            if invalid {
                return NalInterest::Ignore;
            }
            saw_nal = true;
            let header = match nal.header() {
                Ok(h) => h,
                Err(_) => {
                    invalid = true;
                    return NalInterest::Ignore;
                }
            };
            match header.nal_unit_type() {
                UnitType::SeqParameterSet => {
                    // Only parameter sets are buffered. Compressed picture
                    // slices are inspected by reference and never copied here.
                    let mut bytes = Vec::new();
                    let result = nal.reader().take(16385).read_to_end(&mut bytes);
                    if bytes.len() > 16384 || result.is_err() && nal.is_complete() {
                        invalid = true;
                        return NalInterest::Ignore;
                    }
                    if !nal.is_complete() {
                        return NalInterest::Buffer;
                    }
                    let valid = SeqParameterSet::from_bits(nal.rbsp_bits())
                        .ok()
                        .is_some_and(|sps| {
                            let coded_width = sps
                                .pic_width_in_mbs_minus1
                                .checked_add(1)
                                .and_then(|v| v.checked_mul(16));
                            let coded_height = sps
                                .pic_height_in_map_units_minus1
                                .checked_add(1)
                                .and_then(|v| v.checked_mul(16));
                            matches!(sps.frame_mbs_flags, FrameMbsFlags::Frames)
                                && sps.chroma_info.chroma_format == ChromaFormat::YUV420
                                && sps.chroma_info.bit_depth_luma_minus8 == 0
                                && sps.chroma_info.bit_depth_chroma_minus8 == 0
                                && sps.max_num_ref_frames <= 16
                                && sps.frame_cropping.as_ref().is_none_or(|crop| {
                                    crop.left_offset == 0 && crop.top_offset == 0
                                })
                                && coded_width == Some(config.width.div_ceil(16) * 16)
                                && coded_height == Some(config.height.div_ceil(16) * 16)
                                && sps.pixel_dimensions().ok()
                                    == Some((config.width, config.height))
                        });
                    invalid |= !valid;
                    saw_sps |= valid;
                }
                UnitType::SliceLayerWithoutPartitioningNonIdr
                | UnitType::SliceLayerWithoutPartitioningIdr
                | UnitType::PicParameterSet
                | UnitType::SEI
                | UnitType::AccessUnitDelimiter
                | UnitType::EndOfSeq
                | UnitType::EndOfStream
                | UnitType::FillerData => {}
                _ => invalid = true,
            }
            NalInterest::Ignore
        });
        reader.push(data);
        reader.reset();
    }
    if invalid || !saw_nal || require_sps && !saw_sps {
        return Err(VideoError::Bitstream);
    }
    Ok(saw_sps)
}

#[cfg(test)]
mod tests {
    use super::super::video::Codec;
    use super::*;
    #[test]
    fn missing_truncated_and_excessive_parameter_sets_are_rejected() {
        let config = VideoConfig {
            width: 128,
            height: 128,
            fps: 30,
            bitrate: 1_000_000,
            codec: Codec::H264,
        };
        for bytes in [
            b"".as_slice(),
            b"garbage",
            b"\0\0\x01\x67",
            b"\0\0\x01\x41\x80",
        ] {
            assert!(validate(bytes, config, true).is_err());
        }
        let mut excessive = vec![0, 0, 1, 0x67];
        excessive.extend_from_slice(&[0xff; 16385]);
        assert!(validate(&excessive, config, true).is_err());
    }
}
