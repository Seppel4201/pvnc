//! Conversion between AVCC (length-prefixed, used by VideoToolbox / MP4) and
//! Annex-B (start-code prefixed, used on the wire and by Media Foundation).

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Append the NAL units of an AVCC buffer to `out` as Annex-B.
/// Returns `false` if the buffer is malformed (truncated NAL unit).
pub fn avcc_to_annexb(avcc: &[u8], nal_length_size: usize, out: &mut Vec<u8>) -> bool {
    let mut i = 0;
    while i + nal_length_size <= avcc.len() {
        let mut len = 0usize;
        for b in &avcc[i..i + nal_length_size] {
            len = (len << 8) | *b as usize;
        }
        i += nal_length_size;
        if i + len > avcc.len() {
            return false;
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&avcc[i..i + len]);
        i += len;
    }
    i == avcc.len()
}

/// Append one raw NAL unit (e.g. SPS or PPS) with a start code.
pub fn push_nal(nal: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&START_CODE);
    out.extend_from_slice(nal);
}

/// Split an Annex-B stream into NAL units (without start codes).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    for (n, &s) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |&next| next - 3);
        // A 4-byte start code leaves a trailing zero on the previous NAL.
        while end > s && n + 1 < starts.len() && data[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            nals.push(&data[s..end]);
        }
    }
    nals
}

/// H.264 NAL unit type (lower 5 bits of the first byte).
pub fn h264_nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1F)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avcc_roundtrip() {
        let avcc = [0, 0, 0, 2, 0x65, 0xAA, 0, 0, 0, 3, 0x41, 1, 2];
        let mut out = Vec::new();
        push_nal(&[0x67, 9], &mut out);
        assert!(avcc_to_annexb(&avcc, 4, &mut out));
        let nals = split_annexb(&out);
        assert_eq!(
            nals,
            vec![&[0x67, 9][..], &[0x65, 0xAA][..], &[0x41, 1, 2][..]]
        );
        assert_eq!(h264_nal_type(nals[0]), 7);
        assert_eq!(h264_nal_type(nals[1]), 5);
    }

    #[test]
    fn rejects_truncated() {
        let mut out = Vec::new();
        assert!(!avcc_to_annexb(&[0, 0, 0, 9, 1, 2], 4, &mut out));
    }

    #[test]
    fn three_byte_start_codes() {
        let data = [0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2];
        assert_eq!(split_annexb(&data), vec![&[0x67, 1][..], &[0x68, 2][..]]);
    }
}
