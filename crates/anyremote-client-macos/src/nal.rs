//! H.264 Annex-B NAL unit parser and AVCC (4-byte big-endian length-prefixed)
//! converter for VideoToolbox `CMVideoFormatDescription` and `CMSampleBuffer`.

/// Parsed H.264 access unit separated into parameter sets and AVCC-framed VCL slices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedH264Unit<'a> {
    pub sps: Option<&'a [u8]>,
    pub pps: Option<&'a [u8]>,
    pub has_idr: bool,
    pub avcc_payload: Vec<u8>,
}

/// Iterates over raw NAL unit slices inside an Annex-B byte stream (handling
/// both 3-byte `00 00 01` and 4-byte `00 00 00 01` start codes).
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0usize;
    let mut current_start: Option<usize> = None;

    while i + 2 < data.len() {
        let start_code_len = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            Some(3)
        } else if i + 3 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            Some(4)
        } else {
            None
        };

        if let Some(sc_len) = start_code_len {
            if let Some(start) = current_start
                && start < i
            {
                nals.push(&data[start..i]);
            }
            i += sc_len;
            current_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = current_start
        && start < data.len()
    {
        nals.push(&data[start..]);
    }

    nals
}

/// Parses an Annex-B H.264 access unit, extracting SPS/PPS and repacking VCL
/// NAL units (types 1..=5) into 4-byte big-endian length-prefixed AVCC format.
pub fn parse_h264_annex_b(data: &[u8]) -> ParsedH264Unit<'_> {
    let mut parsed = ParsedH264Unit::default();
    for nal in split_annex_b(data) {
        let Some(&first) = nal.first() else {
            continue;
        };
        let nal_type = first & 0x1F;
        match nal_type {
            7 => parsed.sps = Some(nal),
            8 => parsed.pps = Some(nal),
            1..=5 => {
                if nal_type == 5 {
                    parsed.has_idr = true;
                }
                if let Ok(len) = u32::try_from(nal.len()) {
                    parsed.avcc_payload.extend_from_slice(&len.to_be_bytes());
                    parsed.avcc_payload.extend_from_slice(nal);
                }
            }
            _ => {}
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_3_and_4_byte_start_codes_into_sps_pps_and_avcc() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS (4-byte start code)
            0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS (3-byte start code)
            0, 0, 0, 1, 0x06, 0x05, 0x01, // SEI (ignored in AVCC VCL payload)
            0, 0, 1, 0x65, 0x88, 0x84, 0x21, // IDR slice
        ];
        let parsed = parse_h264_annex_b(&stream);
        assert_eq!(parsed.sps, Some(&[0x67, 0x42, 0x00, 0x1E][..]));
        assert_eq!(parsed.pps, Some(&[0x68, 0xCE, 0x3C, 0x80][..]));
        assert!(parsed.has_idr);
        assert_eq!(
            parsed.avcc_payload,
            vec![0, 0, 0, 4, 0x65, 0x88, 0x84, 0x21]
        );
    }

    #[test]
    fn returns_empty_for_non_annex_b_bytes() {
        let parsed = parse_h264_annex_b(&[1, 2, 3, 4]);
        assert!(parsed.sps.is_none());
        assert!(parsed.pps.is_none());
        assert!(!parsed.has_idr);
        assert!(parsed.avcc_payload.is_empty());
    }
}
