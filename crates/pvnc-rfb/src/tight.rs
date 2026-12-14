//! Tight (TightVNC / TigerVNC, also understood by macOS Screen Sharing): each rectangle
//! is a solid fill, a JPEG picture, or zlib-packed pixels with an optional palette or
//! gradient filter. JPEG keeps photos, videos and scrolling small on a slow network.
//!
//! In the client's pixel format (32 bit, depth 24) a Tight pixel ("TPIXEL") is three
//! bytes in the order red, green, blue. Four zlib streams live across rectangles.

use std::io::Read;

use flate2::Decompress;
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::{Error, Framebuffer, ProtocolError, inflate_into, read_u8};

const FILL: u8 = 0x08;
const JPEG: u8 = 0x09;
const FILTER_COPY: u8 = 0;
const FILTER_PALETTE: u8 = 1;
const FILTER_GRADIENT: u8 = 2;
/// Less data than this is sent without zlib.
const MIN_TO_COMPRESS: usize = 12;
/// Largest length the three-byte "compact length" can express.
const MAX_COMPACT: usize = (1 << 22) - 1;

pub(crate) struct Tight {
    streams: [Decompress; 4],
    packed: Vec<u8>,
    data: Vec<u8>,
}

impl Tight {
    pub fn new() -> Self {
        Self {
            streams: std::array::from_fn(|_| Decompress::new(true)),
            packed: Vec::new(),
            data: Vec::new(),
        }
    }

    /// Read one Tight rectangle from `r` and draw it into `fb`. The caller has checked
    /// that the rectangle lies inside the framebuffer.
    pub fn rect(
        &mut self,
        r: &mut impl Read,
        fb: &mut Framebuffer,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    ) -> Result<(), Error> {
        let control = read_u8(r)?;
        for (i, z) in self.streams.iter_mut().enumerate() {
            if control & (1 << i) != 0 {
                z.reset(true);
            }
        }
        match control >> 4 {
            FILL => {
                let mut p = [0u8; 3];
                r.read_exact(&mut p)?;
                fb.fill(x, y, w, h, bgra(&p));
            }
            JPEG => {
                let len = compact_len(r)?;
                self.packed.resize(len, 0);
                r.read_exact(&mut self.packed)?;
                // A picture larger than the rectangle is refused before it is unpacked.
                let options = DecoderOptions::default()
                    .jpeg_set_out_colorspace(ColorSpace::BGRA)
                    .set_max_width(w)
                    .set_max_height(h);
                let mut dec = JpegDecoder::new_with_options(ZCursor::new(&self.packed), options);
                let pixels = dec.decode().map_err(|_| ProtocolError::Jpeg)?;
                let info = dec.info().ok_or(ProtocolError::Jpeg)?;
                if (info.width as usize, info.height as usize) != (w, h)
                    || pixels.len() != w * h * 4
                {
                    return Err(ProtocolError::Jpeg.into());
                }
                fb.put_rows(x, y, w, h, &pixels);
            }
            basic if basic & 0x08 == 0 => {
                let stream = (basic & 0x03) as usize;
                let filter = if basic & 0x04 != 0 {
                    read_u8(r)?
                } else {
                    FILTER_COPY
                };
                match filter {
                    FILTER_COPY | FILTER_GRADIENT => {
                        self.read_data(r, stream, w * h * 3)?;
                        if filter == FILTER_GRADIENT {
                            ungradient(&mut self.data, w);
                        }
                        for (i, p) in self.data.as_chunks::<3>().0.iter().enumerate() {
                            fb.put(x + i % w, y + i / w, bgra(p));
                        }
                    }
                    FILTER_PALETTE => {
                        let n = read_u8(r)? as usize + 1;
                        if n < 2 {
                            return Err(ProtocolError::BadPalette.into());
                        }
                        let mut raw = vec![0u8; n * 3];
                        r.read_exact(&mut raw)?;
                        let palette: Vec<[u8; 4]> =
                            raw.as_chunks::<3>().0.iter().map(bgra).collect();
                        if n == 2 {
                            // One bit per pixel, each row padded to whole bytes.
                            let stride = w.div_ceil(8);
                            self.read_data(r, stream, stride * h)?;
                            for row in 0..h {
                                let bits = &self.data[row * stride..(row + 1) * stride];
                                for col in 0..w {
                                    let bit = (bits[col / 8] >> (7 - col % 8)) & 1;
                                    fb.put(x + col, y + row, palette[bit as usize]);
                                }
                            }
                        } else {
                            self.read_data(r, stream, w * h)?;
                            for (i, &c) in self.data.iter().enumerate() {
                                let p =
                                    *palette.get(c as usize).ok_or(ProtocolError::BadPalette)?;
                                fb.put(x + i % w, y + i / w, p);
                            }
                        }
                    }
                    other => return Err(ProtocolError::BadTight(other).into()),
                }
            }
            other => return Err(ProtocolError::BadTight(other).into()),
        }
        Ok(())
    }

    /// The pixel data of a basic rectangle: `size` bytes, zlib-packed in `stream`
    /// unless they are fewer than [`MIN_TO_COMPRESS`].
    fn read_data(&mut self, r: &mut impl Read, stream: usize, size: usize) -> Result<(), Error> {
        if size < MIN_TO_COMPRESS {
            self.data.resize(size, 0);
            r.read_exact(&mut self.data)?;
            return Ok(());
        }
        let len = compact_len(r)?;
        self.packed.resize(len, 0);
        r.read_exact(&mut self.packed)?;
        self.data.clear();
        self.data.reserve(size);
        inflate_into(&mut self.streams[stream], &self.packed, &mut self.data)?;
        if self.data.len() != size {
            return Err(ProtocolError::Truncated.into());
        }
        Ok(())
    }
}

fn bgra(p: &[u8; 3]) -> [u8; 4] {
    [p[2], p[1], p[0], 255]
}

/// One to three bytes, seven bits each, low bits first; the third byte uses all eight.
fn compact_len(r: &mut impl Read) -> Result<usize, Error> {
    let mut n = 0usize;
    for (i, shift) in [0, 7, 14].into_iter().enumerate() {
        let b = read_u8(r)?;
        if i == 2 {
            n |= (b as usize) << shift;
            break;
        }
        n |= ((b & 0x7f) as usize) << shift;
        if b & 0x80 == 0 {
            break;
        }
    }
    debug_assert!(n <= MAX_COMPACT);
    Ok(n)
}

/// Undo the gradient filter in place: each byte was sent as the difference to
/// left + above - above-left, per colour, with zero outside the rectangle.
fn ungradient(data: &mut [u8], w: usize) {
    let row = w * 3;
    for i in 0..data.len() {
        let (x, y) = ((i % row) / 3, i / row);
        let left = if x > 0 { data[i - 3] as i32 } else { 0 };
        let up = if y > 0 { data[i - row] as i32 } else { 0 };
        let up_left = if x > 0 && y > 0 {
            data[i - row - 3] as i32
        } else {
            0
        };
        let predicted = (left + up - up_left).clamp(0, 255);
        data[i] = data[i].wrapping_add(predicted as u8);
    }
}

#[cfg(test)]
pub(crate) mod encode {
    //! The sending side, for the tests.

    pub fn compact_len(n: usize) -> Vec<u8> {
        let mut out = vec![(n & 0x7f) as u8];
        if n > 0x7f {
            out[0] |= 0x80;
            out.push(((n >> 7) & 0x7f) as u8);
            if n > 0x3fff {
                out[1] |= 0x80;
                out.push((n >> 14) as u8);
            }
        }
        out
    }

    pub fn gradient(rgb: &[u8], w: usize) -> Vec<u8> {
        let row = w * 3;
        (0..rgb.len())
            .map(|i| {
                let (x, y) = ((i % row) / 3, i / row);
                let left = if x > 0 { rgb[i - 3] as i32 } else { 0 };
                let up = if y > 0 { rgb[i - row] as i32 } else { 0 };
                let up_left = if x > 0 && y > 0 {
                    rgb[i - row - 3] as i32
                } else {
                    0
                };
                rgb[i].wrapping_sub((left + up - up_left).clamp(0, 255) as u8)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_lengths() {
        for n in [0, 1, 127, 128, 300, 16383, 16384, 100_000, MAX_COMPACT] {
            let bytes = encode::compact_len(n);
            assert_eq!(compact_len(&mut bytes.as_slice()).unwrap(), n, "{n}");
        }
    }

    #[test]
    fn gradient_round_trip() {
        let rgb: Vec<u8> = (0..5 * 4 * 3).map(|i| (i * 37 % 251) as u8).collect();
        let mut data = encode::gradient(&rgb, 5);
        ungradient(&mut data, 5);
        assert_eq!(data, rgb);
    }
}
