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

/// Reads the bits of a NAL unit payload (emulation prevention removed).
struct Bits {
    data: Vec<u8>,
    pos: usize,
    /// Position of the RBSP stop bit.
    end: usize,
}

impl Bits {
    fn new(nal: &[u8]) -> Option<Self> {
        // Skip the NAL header; drop emulation prevention bytes (00 00 03).
        let mut data = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for &b in nal.get(1..)? {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            data.push(b);
        }
        let last = data.iter().rposition(|&b| b != 0)?;
        let end = last * 8 + 7 - data[last].trailing_zeros() as usize;
        Some(Self { data, pos: 0, end })
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let bit = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(bit))
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0u32, |v, _| Some((v << 1) | self.bit()?))
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }

    fn se(&mut self) -> Option<i64> {
        let v = i64::from(self.ue()?);
        Some(if v % 2 == 1 { (v + 1) / 2 } else { -(v / 2) })
    }

    fn more_data(&self) -> bool {
        self.pos < self.end
    }
}

/// The SPS fields that decoding depends on (everything before the VUI).
/// None for layouts this does not handle (scaling matrices, POC type 1).
fn sps_fields(sps: &[u8]) -> Option<Vec<i64>> {
    let mut b = Bits::new(sps)?;
    let mut f = Vec::new();
    let profile = b.bits(8)?;
    let _constraints = b.bits(8)?;
    f.push(i64::from(profile));
    f.push(i64::from(b.bits(8)?)); // level
    f.push(i64::from(b.ue()?)); // seq_parameter_set_id
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = b.ue()?;
        f.push(i64::from(chroma));
        if chroma == 3 {
            f.push(i64::from(b.bit()?));
        }
        f.push(i64::from(b.ue()?)); // bit depth luma
        f.push(i64::from(b.ue()?)); // bit depth chroma
        f.push(i64::from(b.bit()?)); // qpprime_y_zero_transform_bypass
        if b.bit()? == 1 {
            return None; // seq_scaling_matrix_present
        }
    }
    f.push(i64::from(b.ue()?)); // log2_max_frame_num_minus4
    let poc_type = b.ue()?;
    f.push(i64::from(poc_type));
    match poc_type {
        0 => f.push(i64::from(b.ue()?)),
        1 => return None,
        _ => {}
    }
    f.push(i64::from(b.ue()?)); // max_num_ref_frames
    f.push(i64::from(b.bit()?)); // gaps_in_frame_num_allowed
    f.push(i64::from(b.ue()?)); // width in macroblocks
    f.push(i64::from(b.ue()?)); // height in map units
    let frame_mbs_only = b.bit()?;
    f.push(i64::from(frame_mbs_only));
    if frame_mbs_only == 0 {
        f.push(i64::from(b.bit()?));
    }
    f.push(i64::from(b.bit()?)); // direct_8x8_inference
    if b.bit()? == 1 {
        for _ in 0..4 {
            f.push(i64::from(b.ue()?)); // cropping
        }
    } else {
        f.extend([0, 0, 0, 0]);
    }
    Some(f)
}

/// Every PPS field. None for layouts this does not handle.
fn pps_fields(pps: &[u8]) -> Option<Vec<i64>> {
    let mut b = Bits::new(pps)?;
    let mut f = vec![
        i64::from(b.ue()?),  // pic_parameter_set_id
        i64::from(b.ue()?),  // seq_parameter_set_id
        i64::from(b.bit()?), // entropy_coding_mode
        i64::from(b.bit()?), // bottom_field_pic_order_in_frame_present
    ];
    if b.ue()? != 0 {
        return None; // slice groups
    }
    f.push(i64::from(b.ue()?)); // num_ref_idx_l0_default_active_minus1
    f.push(i64::from(b.ue()?)); // num_ref_idx_l1_default_active_minus1
    f.push(i64::from(b.bit()?)); // weighted_pred
    f.push(i64::from(b.bits(2)?)); // weighted_bipred_idc
    f.push(b.se()?); // pic_init_qp_minus26
    f.push(b.se()?); // pic_init_qs_minus26
    f.push(b.se()?); // chroma_qp_index_offset
    f.push(i64::from(b.bit()?)); // deblocking_filter_control_present
    f.push(i64::from(b.bit()?)); // constrained_intra_pred
    f.push(i64::from(b.bit()?)); // redundant_pic_cnt_present
    if b.more_data() {
        f.push(i64::from(b.bit()?)); // transform_8x8_mode
        if b.bit()? == 1 {
            return None; // pic_scaling_matrix_present
        }
        f.push(b.se()?); // second_chroma_qp_index_offset
    } else {
        // Defaults: no 8x8 transform, second offset = first.
        f.push(0);
        f.push(f[10]);
    }
    Some(f)
}

/// Whether slices encoded with one pair of parameter sets decode the same
/// with the other pair: equal in everything but the VUI (timing, color).
pub fn compatible_parameter_sets(sps_a: &[u8], pps_a: &[u8], sps_b: &[u8], pps_b: &[u8]) -> bool {
    let sps = sps_fields(sps_a).zip(sps_fields(sps_b));
    let pps = pps_fields(pps_a).zip(pps_fields(pps_b));
    matches!(sps, Some((a, b)) if a == b) && matches!(pps, Some((a, b)) if a == b)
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

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parameter_sets_compare_without_vui() {
        // A clip's hardware encoder vs Windows' software encoder: same
        // stream layout, different VUI (color, timing).
        let sps = hex("6764002aac2b403c0113f2e02d4040005000003e80001d4c00f1c2aa");
        let pps = hex("68ee3cb0");
        let other_sps = hex("6764002aac2b403c0113f2e022000003000200000300f01b41108d40");
        assert!(compatible_parameter_sets(&sps, &pps, &other_sps, &pps));
        // Without the 8x8 transform the slices decode differently.
        let no_8x8 = hex("68ee3c30");
        assert!(!compatible_parameter_sets(&sps, &pps, &other_sps, &no_8x8));
    }
}
