//! H.264 decoding with OpenH264 (software).

use anyhow::{Context, Result};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use crate::Nv12Frame;

pub struct H264Decoder {
    dec: Decoder,
}

impl H264Decoder {
    /// The size comes from the bitstream; the arguments only mirror the other platforms.
    pub fn new(_width: u32, _height: u32) -> Result<Self> {
        Ok(Self {
            dec: Decoder::new().context("OpenH264-Decoder")?,
        })
    }

    /// Decode one Annex-B access unit. Returns the decoded frames (0 or 1).
    pub fn decode(&mut self, annexb: &[u8]) -> Result<Vec<Nv12Frame>> {
        let Some(yuv) = self.dec.decode(annexb).context("H.264 dekodieren")? else {
            return Ok(Vec::new());
        };
        Ok(vec![i420_to_nv12(&yuv)])
    }
}

/// Repack planar I420 into NV12 (interleaved chroma), the layout the renderer expects.
fn i420_to_nv12(yuv: &impl YUVSource) -> Nv12Frame {
    let (w, h) = yuv.dimensions();
    let (ys, us, vs) = yuv.strides();
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let pitch = cw * 2; // >= w, even
    let mut data = vec![0u8; pitch * h + pitch * ch];
    let (y_out, uv_out) = data.split_at_mut(pitch * h);
    for row in 0..h {
        y_out[row * pitch..row * pitch + w].copy_from_slice(&yuv.y()[row * ys..row * ys + w]);
    }
    let (u, v) = (yuv.u(), yuv.v());
    for row in 0..ch {
        let out = &mut uv_out[row * pitch..row * pitch + cw * 2];
        let (u_row, v_row) = (&u[row * us..row * us + cw], &v[row * vs..row * vs + cw]);
        for (i, px) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *px = [u_row[i], v_row[i]];
        }
    }
    Nv12Frame {
        width: w as u32,
        height: h as u32,
        pitch: pitch as u32,
        coded_height: h as u32,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::encoder::Encoder;
    use openh264::formats::YUVBuffer;

    /// Encode a frame with OpenH264 and decode it again: the picture survives.
    #[test]
    fn roundtrip() {
        let (w, h) = (64usize, 48usize);
        let mut i420 = vec![0u8; w * h * 3 / 2];
        for (i, p) in i420[..w * h].iter_mut().enumerate() {
            *p = 16 + ((i % w) * 200 / w) as u8;
        }
        i420[w * h..].fill(128);
        let src = YUVBuffer::from_vec(i420.clone(), w, h);
        let mut enc = Encoder::new().unwrap();
        let bits = enc.encode(&src).unwrap().to_vec();

        let mut dec = H264Decoder::new(w as u32, h as u32).unwrap();
        let frames = dec.decode(&bits).unwrap();
        assert_eq!(frames.len(), 1);
        let f = &frames[0];
        assert_eq!((f.width, f.height), (w as u32, h as u32));
        // Lossy, but the gradient must be roughly preserved.
        let y = f.y_plane();
        for col in [0, w / 2, w - 1] {
            let want = i420[col] as i32;
            let got = y[col] as i32;
            assert!((want - got).abs() < 12, "col {col}: {want} vs {got}");
        }
        assert!(f.uv_plane().iter().all(|&c| (c as i32 - 128).abs() < 6));
    }
}
