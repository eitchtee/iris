//! H.264 bitstream helpers: Annex B splitting and conversion to AVCC.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NalUnitType {
    Slice,
    Idr,
    Sei,
    Sps,
    Pps,
    Aud,
    Other(u8),
}

impl From<u8> for NalUnitType {
    /// Reads the type from a NAL unit's header byte.
    fn from(header: u8) -> Self {
        match header & 0x1f {
            1 => Self::Slice,
            5 => Self::Idr,
            6 => Self::Sei,
            7 => Self::Sps,
            8 => Self::Pps,
            9 => Self::Aud,
            other => Self::Other(other),
        }
    }
}

/// One NAL unit, borrowed from the stream without its start code. Never empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalUnit<'a> {
    pub unit_type: NalUnitType,
    /// Header byte included.
    pub data: &'a [u8],
}

/// Splits an Annex B stream at its 3- and 4-byte start codes. Bytes before the first start code
/// are skipped.
pub fn nal_units(annex_b: &[u8]) -> NalUnits<'_> {
    NalUnits {
        rest: after_start_code(annex_b).1,
    }
}

#[derive(Debug, Clone)]
pub struct NalUnits<'a> {
    rest: Option<&'a [u8]>,
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = NalUnit<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (mut data, rest) = after_start_code(self.rest?);
            self.rest = rest;
            // A NAL unit never ends in a zero byte, so these are padding or the first byte of a
            // 4-byte start code.
            while let [head @ .., 0] = data {
                data = head;
            }
            if let Some(&header) = data.first() {
                return Some(NalUnit {
                    unit_type: header.into(),
                    data,
                });
            }
        }
    }
}

/// The bytes before the next `00 00 01`, and those after it if there is one.
fn after_start_code(data: &[u8]) -> (&[u8], Option<&[u8]>) {
    let mut i = 0;
    while let Some(&[a, b, c]) = data.get(i..i + 3) {
        match (a, b, c) {
            (0, 0, 1) => return (&data[..i], Some(&data[i + 3..])),
            // No start code can include this byte, so skip past it.
            (_, _, 2..) => i += 3,
            _ => i += 1,
        }
    }
    (data, None)
}

/// The last SPS and PPS in the stream, or `None` unless it has both.
pub fn extract_sps_pps(annex_b: &[u8]) -> Option<(&[u8], &[u8])> {
    let (mut sps, mut pps) = (None, None);
    for nal in nal_units(annex_b) {
        match nal.unit_type {
            NalUnitType::Sps => sps = Some(nal.data),
            NalUnitType::Pps => pps = Some(nal.data),
            _ => {}
        }
    }
    sps.zip(pps)
}

/// Converts Annex B to AVCC with 4-byte big-endian lengths.
///
/// Leaves out SPS, PPS and access unit delimiters: AVCC carries the parameter sets in the format
/// description instead (see [`extract_sps_pps`]).
pub fn annex_b_to_avcc(annex_b: &[u8]) -> Vec<u8> {
    // Each 3-byte start code can grow by one byte.
    let mut out = Vec::with_capacity(annex_b.len() + 16);
    for nal in nal_units(annex_b) {
        if matches!(
            nal.unit_type,
            NalUnitType::Sps | NalUnitType::Pps | NalUnitType::Aud
        ) {
            continue;
        }
        out.extend_from_slice(&(nal.data.len() as u32).to_be_bytes());
        out.extend_from_slice(nal.data);
    }
    out
}

/// What an SPS says about the pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureFormat {
    /// Without the cropped borders.
    pub width: u32,
    pub height: u32,
    /// `chroma_format_idc`: 1 is 4:2:0.
    pub chroma_format: u8,
    /// Bits per sample beyond 8.
    pub extra_luma_bits: u8,
    pub extra_chroma_bits: u8,
}

/// `None` if the SPS is malformed, or has parts that Iris hosts don't use.
pub fn picture_format(sps: &[u8]) -> Option<PictureFormat> {
    let mut bits = Bits::new(sps);
    let profile = bits.take(16)? & 0xff;
    bits.take(16)?; // constraints and level
    bits.golomb()?; // id
    let (mut extra_luma_bits, mut extra_chroma_bits) = (0, 0);
    if !matches!(profile, 66 | 77 | 88) {
        // Only 4:2:0 without scaling lists.
        if bits.golomb()? != 1 {
            return None;
        }
        extra_luma_bits = bits.golomb()?.try_into().ok()?;
        extra_chroma_bits = bits.golomb()?.try_into().ok()?;
        if bits.take(2)? != 0 {
            return None;
        }
    }
    bits.golomb()?; // frame number length
    match bits.golomb()? {
        0 => drop(bits.golomb()?), // picture order length
        2 => {}
        _ => return None,
    }
    bits.golomb()?; // references
    bits.take(1)?; // gaps
    let columns = bits.golomb()?.checked_add(1)?;
    let rows = bits.golomb()?.checked_add(1)?;
    let fields = 2 - bits.take(1)?;
    if fields == 2 {
        bits.take(1)?;
    }
    bits.take(1)?; // direct 8x8
    let (width, height) = bits.crop(
        columns.checked_mul(16)?,
        rows.checked_mul(16 * fields)?,
        (2, 2 * fields),
    )?;
    Some(PictureFormat {
        width,
        height,
        chroma_format: 1,
        extra_luma_bits,
        extra_chroma_bits,
    })
}

/// The bits of a NAL unit without its emulation prevention, and how many of them are read.
pub(crate) struct Bits(pub(crate) Vec<bool>, pub(crate) usize);

impl Bits {
    pub(crate) fn new(nal: &[u8]) -> Self {
        let mut zeros = 0;
        let mut bits = Vec::with_capacity(nal.len() * 8);
        for &byte in nal {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            bits.extend((0..8).rev().map(|i| byte >> i & 1 == 1));
        }
        Self(bits, 0)
    }

    /// At most 32.
    pub(crate) fn take(&mut self, count: usize) -> Option<u32> {
        let bits = self.0.get(self.1..self.1 + count)?;
        self.1 += count;
        Some(bits.iter().fold(0, |n, &bit| n << 1 | u32::from(bit)))
    }

    /// An Exp-Golomb number, `ue(v)` in the standard.
    pub(crate) fn golomb(&mut self) -> Option<u32> {
        let zeros = self.0.get(self.1..)?.iter().position(|&bit| bit)?;
        if zeros > 31 {
            return None;
        }
        self.1 += zeros;
        Some(self.take(zeros + 1)? - 1)
    }

    /// Reads how much of a picture is cropped, in units of `unit`, and returns the size of the rest.
    pub(crate) fn crop(&mut self, width: u32, height: u32, unit: (u32, u32)) -> Option<(u32, u32)> {
        if self.take(1)? == 0 {
            return Some((width, height));
        }
        let mut side = |size: u32, unit: u32| {
            let cut = self.golomb()?.checked_add(self.golomb()?)?;
            size.checked_sub(cut.checked_mul(unit)?)
                .filter(|&left| left > 0)
        };
        Some((side(width, unit.0)?, side(height, unit.1)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &[u8] = &[
        0, 0, 0, 1, 0x09, 0xf0, // AUD
        0, 0, 0, 1, 0x67, 0x42, 0, 0, 3, 1, // SPS with an emulation prevention byte
        0, 0, 1, 0x68, 0xce, // PPS
        0, 0, 1, 0x06, 0x05, // SEI
        0, 0, 1, 0x65, 0x88, 0, 1, // IDR holding zeros that are not a start code
        0, 0, 0, 1, 0x41, 0x9a, 0, 0, // slice with trailing zeros
    ];

    #[test]
    fn splits_at_both_start_codes() {
        let nals: Vec<_> = nal_units(STREAM).map(|n| (n.unit_type, n.data)).collect();
        assert_eq!(
            nals,
            [
                (NalUnitType::Aud, &[0x09, 0xf0][..]),
                (NalUnitType::Sps, &[0x67, 0x42, 0, 0, 3, 1]),
                (NalUnitType::Pps, &[0x68, 0xce]),
                (NalUnitType::Sei, &[0x06, 0x05]),
                (NalUnitType::Idr, &[0x65, 0x88, 0, 1]),
                (NalUnitType::Slice, &[0x41, 0x9a]),
            ]
        );
    }

    #[test]
    fn finds_start_codes_at_every_offset() {
        for pad in 0..7 {
            let mut data = vec![0, 0, 1, 0x41];
            data.extend(std::iter::repeat_n(0xff, pad));
            data.extend([0, 0, 1, 0x65]);
            let types: Vec<_> = nal_units(&data).map(|n| n.unit_type).collect();
            assert_eq!(types, [NalUnitType::Slice, NalUnitType::Idr], "pad {pad}");
        }
    }

    #[test]
    fn malformed_streams_have_no_units() {
        for data in [
            &[][..],
            &[0, 0],
            &[1, 2, 3, 4],
            &[0, 0, 1],
            &[0, 0, 1, 0, 0, 1, 0, 0],
        ] {
            assert_eq!(nal_units(data).count(), 0, "{data:?}");
        }
    }

    #[test]
    fn extracts_the_last_parameter_sets() {
        let (sps, pps) = extract_sps_pps(STREAM).expect("both sets");
        assert_eq!((sps[0], pps[0]), (0x67, 0x68));

        let mut newer = STREAM.to_vec();
        newer.extend([0, 0, 1, 0x67, 0x64]);
        assert_eq!(
            extract_sps_pps(&newer),
            Some((&[0x67, 0x64][..], &[0x68, 0xce][..]))
        );
        assert_eq!(extract_sps_pps(&[0, 0, 1, 0x67, 0x42]), None);
    }

    #[test]
    fn avcc_prefixes_lengths_and_drops_parameter_sets() {
        assert_eq!(
            annex_b_to_avcc(STREAM),
            [
                0, 0, 0, 2, 0x06, 0x05, // SEI
                0, 0, 0, 4, 0x65, 0x88, 0, 1, // IDR
                0, 0, 0, 2, 0x41, 0x9a, // slice
            ]
        );
    }

    #[test]
    fn the_sps_tells_the_size_without_the_borders() {
        let clips: [(&[u8], _); 2] = [
            (include_bytes!("../tests/fixtures/320x180.h264"), (320, 180)),
            (include_bytes!("../tests/fixtures/640x360.h264"), (640, 360)),
        ];
        for (clip, size) in clips {
            let (sps, _) = extract_sps_pps(clip).unwrap();
            let format = picture_format(sps).unwrap();
            assert_eq!((format.width, format.height), size);
            for len in 0..8 {
                assert_eq!(picture_format(&sps[..len]), None);
            }
        }
    }
}
