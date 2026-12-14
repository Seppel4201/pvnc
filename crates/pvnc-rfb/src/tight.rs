//! Tight encoding (RFB encoding 7): zlib with filters, solid fills and JPEG for photo-like
//! areas. Needs far less data than ZRLE for busy pictures, which helps on Wi-Fi.
//!
//! With our pixel format (32 bit, depth 24) a pixel inside Tight data ("TPIXEL") is three
//! bytes: red, green, blue.

use std::io::Read;

use flate2::{Decompress, FlushDecompress};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::{Error, Framebuffer, ProtocolError, read_u8};

/// Tight never sends rectangles wider than this.
const MAX_WIDTH: usize = 2048;
/// Data shorter than this is sent without zlib.
const MIN_TO_COMPRESS: usize = 12;
/// Upper bound for one compressed or JPEG block, against absurd lengths.
const MAX_BLOCK: usize = 64 << 20;

const FILL: u8 = 0x8;
const JPEG: u8 = 0x9;
const FILTER_COPY: u8 = 0;
const FILTER_PALETTE: u8 = 1;
const FILTER_GRADIENT: u8 = 2;

/// Decoder state: Tight uses four zlib streams that live for the whole connection.
pub struct Tight {
    streams: [Decompress; 4],
    buf: Vec<u8>,
}

impl Default for Tight {
    fn default() -> Self {
        Self {
            streams: std::array::from_fn(|_| Decompress::new(true)),
            buf: Vec::new(),
        }
    }
}

impl Tight {
    /// Decode one rectangle from `r` into `fb`. The caller has checked that it fits.
    pub fn decode(
        &mut self,
        r: &mut impl Read,
        fb: &mut Framebuffer,
        (x, y, w, h): (usize, usize, usize, usize),
    ) -> Result<(), Error> {
        if w > MAX_WIDTH {
            return Err(ProtocolError::BadEncoding(7).into());
        }
        let ctl = read_u8(r)?;
        for (i, s) in self.streams.iter_mut().enumerate() {
            if ctl & (1 << i) != 0 {
                s.reset(true);
            }
        }
        match ctl >> 4 {
            FILL => {
                let [red, g, b] = read3(r)?;
                fb.fill(x, y, w, h, [b, g, red, 255]);
                Ok(())
            }
            JPEG => {
                let len = compact_len(r)?;
                let data = read_vec(r, len)?;
                let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
                let mut dec = JpegDecoder::new_with_options(ZCursor::new(&data[..]), opts);
                let px = dec
                    .decode()
                    .map_err(|_| ProtocolError::BadSubencoding(ctl))?;
                let info = dec.info().ok_or(ProtocolError::BadSubencoding(ctl))?;
                if (info.width as usize, info.height as usize) != (w, h) || px.len() != w * h * 4 {
                    return Err(ProtocolError::BadSubencoding(ctl).into());
                }
                for row in 0..h {
                    let src = &px[row * w * 4..(row + 1) * w * 4];
                    for (i, p) in src.as_chunks::<4>().0.iter().enumerate() {
                        fb.put(x + i, y + row, [p[0], p[1], p[2], 255]);
                    }
                }
                Ok(())
            }
            kind if kind < 8 => {
                let stream = (kind & 3) as usize;
                let filter = if kind & 4 != 0 {
                    read_u8(r)?
                } else {
                    FILTER_COPY
                };
                match filter {
                    FILTER_COPY => {
                        self.data(r, stream, w * h * 3)?;
                        for row in 0..h {
                            let line = &self.buf[row * w * 3..(row + 1) * w * 3];
                            for (i, p) in line.as_chunks::<3>().0.iter().enumerate() {
                                fb.put(x + i, y + row, [p[2], p[1], p[0], 255]);
                            }
                        }
                    }
                    FILTER_PALETTE => {
                        let n = read_u8(r)? as usize + 1;
                        let raw = read_vec(r, n * 3)?;
                        let palette: Vec<[u8; 4]> = raw
                            .as_chunks::<3>()
                            .0
                            .iter()
                            .map(|p| [p[2], p[1], p[0], 255])
                            .collect();
                        if n == 2 {
                            let stride = w.div_ceil(8);
                            self.data(r, stream, stride * h)?;
                            for row in 0..h {
                                for col in 0..w {
                                    let bit = self.buf[row * stride + col / 8] >> (7 - col % 8) & 1;
                                    fb.put(x + col, y + row, palette[bit as usize]);
                                }
                            }
                        } else {
                            self.data(r, stream, w * h)?;
                            for row in 0..h {
                                for col in 0..w {
                                    let i = self.buf[row * w + col] as usize;
                                    let p = *palette.get(i).ok_or(ProtocolError::BadPalette)?;
                                    fb.put(x + col, y + row, p);
                                }
                            }
                        }
                    }
                    FILTER_GRADIENT => {
                        self.data(r, stream, w * h * 3)?;
                        // Each component is predicted from left + up - up-left.
                        let mut prev = vec![0u8; w * 3];
                        let mut cur = vec![0u8; w * 3];
                        for row in 0..h {
                            let line = &self.buf[row * w * 3..(row + 1) * w * 3];
                            for col in 0..w {
                                for c in 0..3 {
                                    let left = if col > 0 { cur[(col - 1) * 3 + c] } else { 0 };
                                    let up = prev[col * 3 + c];
                                    let up_left = if col > 0 { prev[(col - 1) * 3 + c] } else { 0 };
                                    let pred = (left as i32 + up as i32 - up_left as i32)
                                        .clamp(0, 255)
                                        as u8;
                                    cur[col * 3 + c] = line[col * 3 + c].wrapping_add(pred);
                                }
                                let p = &cur[col * 3..col * 3 + 3];
                                fb.put(x + col, y + row, [p[2], p[1], p[0], 255]);
                            }
                            std::mem::swap(&mut prev, &mut cur);
                        }
                    }
                    _ => return Err(ProtocolError::BadSubencoding(ctl).into()),
                }
                Ok(())
            }
            _ => Err(ProtocolError::BadSubencoding(ctl).into()),
        }
    }

    /// Read `len` bytes of pixel data into `self.buf`: plain when short, else zlib.
    fn data(&mut self, r: &mut impl Read, stream: usize, len: usize) -> Result<(), Error> {
        if len < MIN_TO_COMPRESS {
            self.buf = read_vec(r, len)?;
            return Ok(());
        }
        let clen = compact_len(r)?;
        let input = read_vec(r, clen)?;
        let z = &mut self.streams[stream];
        self.buf.clear();
        self.buf.reserve(len);
        let mut rest = &input[..];
        while self.buf.len() < len {
            let (in0, out0) = (z.total_in(), self.buf.len());
            // Never write past `len`: the stream may already hold the next rectangle.
            let room = len - self.buf.len();
            let mut chunk = Vec::with_capacity(room);
            z.decompress_vec(rest, &mut chunk, FlushDecompress::Sync)
                .map_err(|_| ProtocolError::Inflate)?;
            self.buf.extend_from_slice(&chunk);
            let used = (z.total_in() - in0) as usize;
            rest = &rest[used..];
            if used == 0 && self.buf.len() == out0 {
                return Err(ProtocolError::Inflate.into());
            }
        }
        Ok(())
    }
}

/// Length in 1 to 3 bytes, 7 bits each, low bits first.
fn compact_len(r: &mut impl Read) -> Result<usize, Error> {
    let mut len = 0usize;
    for i in 0..3 {
        let b = read_u8(r)?;
        len |= ((b & if i == 2 { 0xff } else { 0x7f }) as usize) << (7 * i);
        if b & 0x80 == 0 || i == 2 {
            break;
        }
    }
    if len > MAX_BLOCK {
        return Err(ProtocolError::Truncated.into());
    }
    Ok(len)
}

fn read3(r: &mut impl Read) -> std::io::Result<[u8; 3]> {
    let mut b = [0u8; 3];
    r.read_exact(&mut b)?;
    Ok(b)
}

fn read_vec(r: &mut impl Read, n: usize) -> std::io::Result<Vec<u8>> {
    let mut v = vec![0u8; n];
    r.read_exact(&mut v)?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    fn compact(n: usize) -> Vec<u8> {
        let mut v = vec![(n & 0x7f) as u8];
        if n > 0x7f {
            v[0] |= 0x80;
            v.push((n >> 7 & 0x7f) as u8);
            if n > 0x3fff {
                v[1] |= 0x80;
                v.push((n >> 14) as u8);
            }
        }
        v
    }

    fn zlib(z: &mut Compress, raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(raw.len() + 64);
        z.compress_vec(raw, &mut out, FlushCompress::Sync).unwrap();
        out
    }

    fn decode(msg: &[u8], fb: &mut Framebuffer, t: &mut Tight, rect: (usize, usize, usize, usize)) {
        let mut r = msg;
        t.decode(&mut r, fb, rect).unwrap();
        assert!(r.is_empty(), "all data used");
    }

    #[test]
    fn compact_lengths() {
        for n in [0, 5, 127, 128, 300, 16383, 16384, 1 << 21] {
            let enc = compact(n);
            assert_eq!(compact_len(&mut &enc[..]).unwrap(), n, "{n}");
        }
    }

    #[test]
    fn fill() {
        let mut fb = Framebuffer::new(10, 10);
        decode(
            &[0x80, 10, 20, 30],
            &mut fb,
            &mut Tight::default(),
            (2, 3, 4, 5),
        );
        assert_eq!(fb.pixel(2, 3), [30, 20, 10, 255]);
        assert_eq!(fb.pixel(5, 7), [30, 20, 10, 255]);
        assert_eq!(fb.pixel(6, 7), [0, 0, 0, 255]);
    }

    #[test]
    fn copy_short_and_compressed() {
        let mut fb = Framebuffer::new(20, 20);
        let mut t = Tight::default();
        // 3 pixels = 9 bytes: sent plain.
        decode(
            &[0x00, 1, 2, 3, 4, 5, 6, 7, 8, 9],
            &mut fb,
            &mut t,
            (0, 0, 3, 1),
        );
        assert_eq!(fb.pixel(2, 0), [9, 8, 7, 255]);
        // 4x4 pixels on stream 1, twice on the same zlib stream.
        let mut z = Compress::new(Compression::default(), true);
        for round in 0..2u8 {
            let raw: Vec<u8> = (0..48u8)
                .map(|i| i.wrapping_mul(5).wrapping_add(round))
                .collect();
            let data = zlib(&mut z, &raw);
            let mut msg = vec![0x10];
            msg.extend(compact(data.len()));
            msg.extend(data);
            decode(&msg, &mut fb, &mut t, (10, 10, 4, 4));
            let last = &raw[45..48];
            assert_eq!(fb.pixel(13, 13), [last[2], last[1], last[0], 255]);
        }
    }

    #[test]
    fn two_colour_palette() {
        let mut fb = Framebuffer::new(16, 2);
        let mut t = Tight::default();
        // Explicit filter (bit 6), stream 0, palette of 2: black and white.
        // 10 pixels wide -> 2 bytes per row; 2 rows = 4 bytes (short, plain).
        let msg = [
            0x40,
            FILTER_PALETTE,
            1,
            0,
            0,
            0,
            255,
            255,
            255,
            0b1010_0000,
            0b0100_0000,
            0,
            0xff,
        ];
        decode(&msg, &mut fb, &mut t, (0, 0, 10, 2));
        assert_eq!(fb.pixel(0, 0), [255, 255, 255, 255]);
        assert_eq!(fb.pixel(1, 0), [0, 0, 0, 255]);
        assert_eq!(fb.pixel(2, 0), [255, 255, 255, 255]);
        assert_eq!(fb.pixel(9, 0), [255, 255, 255, 255], "second byte, bit 1");
        assert_eq!(fb.pixel(8, 1), [255, 255, 255, 255]);
    }

    #[test]
    fn gradient() {
        let mut fb = Framebuffer::new(4, 1);
        let mut t = Tight::default();
        // A ramp 10, 20, 30, 40 in red: first value 10, then +10 each (prediction = left).
        let raw = [10, 0, 0, 10, 0, 0, 10, 0, 0, 10, 0, 0];
        let mut z = Compress::new(Compression::default(), true);
        let data = zlib(&mut z, &raw);
        let mut msg = vec![0x40, FILTER_GRADIENT];
        msg.extend(compact(data.len()));
        msg.extend(data);
        decode(&msg, &mut fb, &mut t, (0, 0, 4, 1));
        assert_eq!(fb.pixel(3, 0), [0, 0, 40, 255]);
    }

    #[test]
    fn broken_data_is_an_error() {
        let mut fb = Framebuffer::new(4, 4);
        let mut t = Tight::default();
        // Unknown compression type.
        assert!(t.decode(&mut &[0xa0][..], &mut fb, (0, 0, 1, 1)).is_err());
        // Palette index outside a 3-colour palette.
        let msg = [0x40, FILTER_PALETTE, 2, 0, 0, 0, 1, 1, 1, 2, 2, 2, 7];
        assert!(t.decode(&mut &msg[..], &mut fb, (0, 0, 1, 1)).is_err());
        // Not a JPEG.
        let msg = [0x90, 3, 1, 2, 3];
        assert!(t.decode(&mut &msg[..], &mut fb, (0, 0, 1, 1)).is_err());
    }
}
