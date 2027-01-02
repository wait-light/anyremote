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

fn trim_trailing_zeros(mut nal: &[u8]) -> &[u8] {
    while let Some(&0) = nal.last() {
        nal = &nal[..nal.len() - 1];
    }
    nal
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
            7 => parsed.sps = Some(trim_trailing_zeros(nal)),
            8 => parsed.pps = Some(trim_trailing_zeros(nal)),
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

/// Parsed H.265/HEVC access unit separated into VPS/SPS/PPS and HVCC-framed VCL slices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedHevcUnit<'a> {
    pub vps: Option<&'a [u8]>,
    pub sps: Option<&'a [u8]>,
    pub pps: Option<&'a [u8]>,
    pub has_idr: bool,
    pub hvcc_payload: Vec<u8>,
}

/// Parses an Annex-B H.265/HEVC access unit, extracting VPS (32), SPS (33),
/// PPS (34), and repacking VCL NAL units (types 0..=31) into 4-byte big-endian
/// length-prefixed HVCC format for VideoToolbox.
pub fn parse_hevc_annex_b(data: &[u8]) -> ParsedHevcUnit<'_> {
    let mut parsed = ParsedHevcUnit::default();
    for nal in split_annex_b(data) {
        let Some(&first) = nal.first() else {
            continue;
        };
        let nal_type = (first >> 1) & 0x3F;
        match nal_type {
            32 => parsed.vps = Some(trim_trailing_zeros(nal)),
            33 => parsed.sps = Some(trim_trailing_zeros(nal)),
            34 => parsed.pps = Some(trim_trailing_zeros(nal)),
            0..=31 => {
                // HEVC IRAP NAL unit types: BLA (16..=18), IDR (19..=20), CRA (21).
                if matches!(nal_type, 16..=21) {
                    parsed.has_idr = true;
                }
                if let Ok(len) = u32::try_from(nal.len()) {
                    parsed.hvcc_payload.extend_from_slice(&len.to_be_bytes());
                    parsed.hvcc_payload.extend_from_slice(nal);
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

    #[test]
    fn parses_hevc_annex_b_into_vps_sps_pps_and_hvcc() {
        // HEVC NAL header byte 0 = (nal_type << 1): VPS=32 (0x40), SPS=33 (0x42), PPS=34 (0x44), IDR_W_RADL=19 (0x26)
        let stream = [
            0, 0, 0, 1, 0x40, 0x01, 0x0C, // VPS
            0, 0, 0, 1, 0x42, 0x01, 0x01, // SPS
            0, 0, 1, 0x44, 0x01, 0xC0, // PPS
            0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x02, // IDR
        ];
        let parsed = parse_hevc_annex_b(&stream);
        assert_eq!(parsed.vps, Some(&[0x40, 0x01, 0x0C][..]));
        assert_eq!(parsed.sps, Some(&[0x42, 0x01, 0x01][..]));
        assert_eq!(parsed.pps, Some(&[0x44, 0x01, 0xC0][..]));
        assert!(parsed.has_idr);
        assert_eq!(
            parsed.hvcc_payload,
            vec![0, 0, 0, 4, 0x26, 0x01, 0xAF, 0x02]
        );
    }

    #[test]
    fn trims_trailing_zero_padding_from_parameter_sets_and_parses_p_frames_without_headers() {
        let h264_idr = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, 0x00, 0x00, // SPS + zero padding
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, 0x00, // PPS + zero padding
            0, 0, 0, 1, 0x65, 0x88, 0x84,
        ];
        let parsed_idr = parse_h264_annex_b(&h264_idr);
        assert_eq!(parsed_idr.sps, Some(&[0x67, 0x42, 0x00, 0x1E][..]));
        assert_eq!(parsed_idr.pps, Some(&[0x68, 0xCE, 0x3C, 0x80][..]));

        let h264_p = [0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x11];
        let parsed_p = parse_h264_annex_b(&h264_p);
        assert!(parsed_p.sps.is_none());
        assert!(parsed_p.pps.is_none());
        assert!(!parsed_p.has_idr);
        assert_eq!(
            parsed_p.avcc_payload,
            vec![0, 0, 0, 4, 0x41, 0x9A, 0x22, 0x11]
        );

        let hevc_p = [0, 0, 0, 1, 0x02, 0x01, 0xD0, 0x55];
        let parsed_hevc_p = parse_hevc_annex_b(&hevc_p);
        assert!(parsed_hevc_p.vps.is_none());
        assert!(parsed_hevc_p.sps.is_none());
        assert!(parsed_hevc_p.pps.is_none());
        assert!(!parsed_hevc_p.has_idr);
        assert_eq!(
            parsed_hevc_p.hvcc_payload,
            vec![0, 0, 0, 4, 0x02, 0x01, 0xD0, 0x55]
        );

        // HEVC BLA_W_LP (NAL type 16 => byte0 = 16 << 1 = 0x20) is an IRAP keyframe.
        let hevc_bla = [0, 0, 0, 1, 0x20, 0x01, 0xAA, 0xBB];
        let parsed_bla = parse_hevc_annex_b(&hevc_bla);
        assert!(parsed_bla.has_idr);
        assert_eq!(
            parsed_bla.hvcc_payload,
            vec![0, 0, 0, 4, 0x20, 0x01, 0xAA, 0xBB]
        );
    }
}
