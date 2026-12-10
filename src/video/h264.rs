//! H.264 bitstream helpers: Annex B (start codes, what encoders emit) to
//! AVCC (length prefixes, what MP4 stores) and the avcC configuration record.

const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;

pub struct AccessUnit {
    /// NAL units with 4-byte big-endian length prefixes, without parameter
    /// sets or access unit delimiters.
    pub avcc: Vec<u8>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub idr: bool,
}

/// Splits an Annex B buffer into NAL units (without start codes).
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    for (index, &(_, payload_start)) in starts.iter().enumerate() {
        let mut end = match starts.get(index + 1) {
            Some(&(next_code, _)) => next_code,
            None => data.len(),
        };
        // A 4-byte start code leaves a zero byte at the end of the previous unit.
        while end > payload_start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > payload_start {
            units.push(&data[payload_start..end]);
        }
    }
    units
}

pub fn to_access_unit(annex_b: &[u8]) -> AccessUnit {
    let mut unit = AccessUnit {
        avcc: Vec::with_capacity(annex_b.len() + 16),
        sps: None,
        pps: None,
        idr: false,
    };
    for nal in nal_units(annex_b) {
        match nal[0] & 0x1f {
            NAL_SPS => unit.sps = Some(nal.to_vec()),
            NAL_PPS => unit.pps = Some(nal.to_vec()),
            NAL_AUD => {}
            kind => {
                if kind == NAL_IDR {
                    unit.idr = true;
                }
                unit.avcc
                    .extend_from_slice(&(nal.len() as u32).to_be_bytes());
                unit.avcc.extend_from_slice(nal);
            }
        }
    }
    unit
}

/// Builds an AVCDecoderConfigurationRecord (the payload of the avcC box).
pub fn avc_decoder_config(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(sps.get(1).copied().unwrap_or(100)); // AVCProfileIndication
    out.push(sps.get(2).copied().unwrap_or(0)); // profile_compatibility
    out.push(sps.get(3).copied().unwrap_or(41)); // AVCLevelIndication
    out.push(0xfc | 3); // lengthSizeMinusOne = 3
    out.push(0xe0 | 1); // one SPS
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // one PPS
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);

    // High profiles also carry chroma format and bit depth.
    let profile = sps.get(1).copied().unwrap_or(0);
    if matches!(profile, 100 | 110 | 122 | 144) {
        out.push(0xfc | 1); // chroma_format_idc = 1 (4:2:0)
        out.push(0xf8); // bit_depth_luma_minus8 = 0
        out.push(0xf8); // bit_depth_chroma_minus8 = 0
        out.push(0); // no SPS extensions
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_mixed_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5,
        ];
        let units = nal_units(&data);
        assert_eq!(
            units,
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]
        );
    }

    #[test]
    fn converts_to_avcc_and_extracts_parameter_sets() {
        let data = [
            0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 9,
        ];
        let unit = to_access_unit(&data);
        assert!(unit.idr);
        assert_eq!(unit.sps.as_deref(), Some(&[0x67, 1][..]));
        assert_eq!(unit.pps.as_deref(), Some(&[0x68, 2][..]));
        assert_eq!(unit.avcc, vec![0, 0, 0, 2, 0x65, 9]);
    }
}
