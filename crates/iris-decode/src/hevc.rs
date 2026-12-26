//! HEVC bitstream helpers: Annex B splitting and conversion to HVCC.

use crate::h264;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalUnitType {
    IdrWRadl,
    IdrNLp,
    Cra,
    /// Any other type that holds picture data.
    Slice(u8),
    Vps,
    Sps,
    Pps,
    Other(u8),
}

impl NalUnitType {
    /// Whether the unit holds picture data.
    pub fn is_vcl(self) -> bool {
        matches!(
            self,
            Self::IdrWRadl | Self::IdrNLp | Self::Cra | Self::Slice(_)
        )
    }
}

impl From<u8> for NalUnitType {
    /// Reads the type from the first of a NAL unit's two header bytes.
    fn from(header: u8) -> Self {
        match header >> 1 & 0x3f {
            19 => Self::IdrWRadl,
            20 => Self::IdrNLp,
            21 => Self::Cra,
            other @ 0..=31 => Self::Slice(other),
            32 => Self::Vps,
            33 => Self::Sps,
            34 => Self::Pps,
            other => Self::Other(other),
        }
    }
}

/// One NAL unit, borrowed from the stream without its start code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalUnit<'a> {
    pub unit_type: NalUnitType,
    /// Both header bytes included.
    pub data: &'a [u8],
}

/// Splits an Annex B stream, which has the same start codes as H.264. Units too short for a header
/// are skipped.
pub fn nal_units(annex_b: &[u8]) -> impl Iterator<Item = NalUnit<'_>> {
    h264::nal_units(annex_b)
        .filter(|nal| nal.data.len() >= 2)
        .map(|nal| NalUnit {
            unit_type: nal.data[0].into(),
            data: nal.data,
        })
}

/// Whether a decoder can start at this access unit.
pub fn is_keyframe(annex_b: &[u8]) -> bool {
    nal_units(annex_b).any(|nal| {
        matches!(
            nal.unit_type,
            NalUnitType::IdrWRadl | NalUnitType::IdrNLp | NalUnitType::Cra
        )
    })
}

/// The last VPS, SPS and PPS in the stream, or `None` unless it has all three.
pub fn extract_vps_sps_pps(annex_b: &[u8]) -> Option<[&[u8]; 3]> {
    let (mut vps, mut sps, mut pps) = (None, None, None);
    for nal in nal_units(annex_b) {
        match nal.unit_type {
            NalUnitType::Vps => vps = Some(nal.data),
            NalUnitType::Sps => sps = Some(nal.data),
            NalUnitType::Pps => pps = Some(nal.data),
            _ => {}
        }
    }
    Some([vps?, sps?, pps?])
}

/// Converts the picture data in Annex B to HVCC with 4-byte big-endian lengths.
///
/// Leaves out everything else: HVCC carries the parameter sets in the format description instead
/// (see [`extract_vps_sps_pps`]).
pub fn annex_b_to_hvcc(annex_b: &[u8]) -> Vec<u8> {
    // Each 3-byte start code can grow by one byte.
    let mut out = Vec::with_capacity(annex_b.len() + 16);
    for nal in nal_units(annex_b).filter(|nal| nal.unit_type.is_vcl()) {
        out.extend_from_slice(&(nal.data.len() as u32).to_be_bytes());
        out.extend_from_slice(nal.data);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &[u8] = &[
        0, 0, 0, 1, 0x46, 0x01, 0x10, // AUD
        0, 0, 0, 1, 0x40, 0x01, 0x0c, // VPS
        0, 0, 1, 0x42, 0x01, 0, 0, 3, 1, // SPS with an emulation prevention byte
        0, 0, 1, 0x44, 0x01, 0xc1, // PPS
        0, 0, 1, 0x4e, 0x01, 0x05, // SEI
        0, 0, 1, 0x26, 0x01, 0xaf, 0, 1, // IDR holding zeros that are not a start code
        0, 0, 0, 1, 0x02, 0x01, 0xd0, 0, 0, // slice with trailing zeros
    ];

    #[test]
    fn splits_at_both_start_codes() {
        let nals: Vec<_> = nal_units(STREAM).map(|n| (n.unit_type, n.data)).collect();
        assert_eq!(
            nals,
            [
                (NalUnitType::Other(35), &[0x46, 0x01, 0x10][..]),
                (NalUnitType::Vps, &[0x40, 0x01, 0x0c]),
                (NalUnitType::Sps, &[0x42, 0x01, 0, 0, 3, 1]),
                (NalUnitType::Pps, &[0x44, 0x01, 0xc1]),
                (NalUnitType::Other(39), &[0x4e, 0x01, 0x05]),
                (NalUnitType::IdrWRadl, &[0x26, 0x01, 0xaf, 0, 1]),
                (NalUnitType::Slice(1), &[0x02, 0x01, 0xd0]),
            ]
        );
    }

    #[test]
    fn skips_units_without_a_whole_header() {
        assert_eq!(nal_units(&[0, 0, 1, 0x26, 0, 0, 1, 0x02]).count(), 0);
    }

    #[test]
    fn only_types_up_to_31_are_picture_data() {
        for unit_type in 0..64 {
            // The other bits belong to the next field and to the forbidden zero bit.
            for header in [unit_type << 1, unit_type << 1 | 0x81] {
                assert_eq!(NalUnitType::from(header).is_vcl(), unit_type <= 31);
            }
        }
    }

    #[test]
    fn keyframes_are_idr_and_cra() {
        let keyframes: Vec<u8> = (0..64)
            .filter(|unit_type| is_keyframe(&[0, 0, 1, unit_type << 1, 1, 0xaf]))
            .collect();
        assert_eq!(keyframes, [19, 20, 21]);
        assert!(is_keyframe(STREAM));
    }

    #[test]
    fn extracts_the_last_parameter_sets() {
        let sps = &[0x42, 0x01, 0, 0, 3, 1][..];
        let pps = &[0x44, 0x01, 0xc1][..];
        assert_eq!(
            extract_vps_sps_pps(STREAM),
            Some([&[0x40, 0x01, 0x0c][..], sps, pps])
        );

        let newer = [STREAM, &[0, 0, 1, 0x40, 0x01, 0x0d]].concat();
        assert_eq!(
            extract_vps_sps_pps(&newer),
            Some([&[0x40, 0x01, 0x0d][..], sps, pps])
        );
        // Without the VPS.
        assert_eq!(extract_vps_sps_pps(&STREAM[14..]), None);
    }

    #[test]
    fn hvcc_prefixes_lengths_and_keeps_only_picture_data() {
        assert_eq!(
            annex_b_to_hvcc(STREAM),
            [
                0, 0, 0, 5, 0x26, 0x01, 0xaf, 0, 1, // IDR
                0, 0, 0, 3, 0x02, 0x01, 0xd0, // slice
            ]
        );
    }
}
