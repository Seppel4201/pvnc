//! ZRLE (RFC 6143, 7.7.6) for the client's pixel format: 32 bit, little endian, depth 24.
//!
//! In that format a compressed pixel ("CPIXEL") is the three low bytes: blue, green, red.

use crate::{Framebuffer, ProtocolError};

const TILE: usize = 64;

/// Decode one ZRLE rectangle from its already decompressed data into `fb`.
pub fn decode(
    data: &[u8],
    fb: &mut Framebuffer,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
) -> Result<(), ProtocolError> {
    let mut r = Reader { data, pos: 0 };
    let mut ty = 0;
    while ty < h {
        let th = TILE.min(h - ty);
        let mut tx = 0;
        while tx < w {
            let tw = TILE.min(w - tx);
            tile(&mut r, fb, x + tx, y + ty, tw, th)?;
            tx += TILE;
        }
        ty += TILE;
    }
    Ok(())
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn u8(&mut self) -> Result<u8, ProtocolError> {
        let b = *self.data.get(self.pos).ok_or(ProtocolError::Truncated)?;
        self.pos += 1;
        Ok(b)
    }

    fn bytes(&mut self, n: usize) -> Result<&[u8], ProtocolError> {
        let s = self
            .data
            .get(self.pos..self.pos + n)
            .ok_or(ProtocolError::Truncated)?;
        self.pos += n;
        Ok(s)
    }

    fn cpixel(&mut self) -> Result<[u8; 4], ProtocolError> {
        let p = self.bytes(3)?;
        Ok([p[0], p[1], p[2], 255])
    }

    fn palette(&mut self, n: usize) -> Result<Vec<[u8; 4]>, ProtocolError> {
        (0..n).map(|_| self.cpixel()).collect()
    }

    /// Run length: 1 plus the sum of bytes up to and including the first one below 255.
    fn run(&mut self) -> Result<usize, ProtocolError> {
        let mut len = 1usize;
        loop {
            let b = self.u8()?;
            len += b as usize;
            if b != 255 {
                return Ok(len);
            }
        }
    }
}

fn tile(
    r: &mut Reader,
    fb: &mut Framebuffer,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
) -> Result<(), ProtocolError> {
    let sub = r.u8()?;
    match sub {
        0 => {
            for row in 0..h {
                for col in 0..w {
                    let p = r.cpixel()?;
                    fb.put(x + col, y + row, p);
                }
            }
        }
        1 => {
            let p = r.cpixel()?;
            fb.fill(x, y, w, h, p);
        }
        2..=16 => {
            let palette = r.palette(sub as usize)?;
            let bits = match sub {
                2 => 1,
                3..=4 => 2,
                _ => 4,
            };
            let per_row = (w * bits).div_ceil(8);
            for row in 0..h {
                let line = r.bytes(per_row)?;
                for col in 0..w {
                    let bit = col * bits;
                    let byte = line[bit / 8];
                    let shift = 8 - bits - (bit % 8);
                    let idx = (byte >> shift) as usize & ((1 << bits) - 1);
                    let p = *palette.get(idx).ok_or(ProtocolError::BadPalette)?;
                    fb.put(x + col, y + row, p);
                }
            }
        }
        128 => {
            let mut i = 0;
            while i < w * h {
                let p = r.cpixel()?;
                let n = r.run()?;
                put_run(fb, x, y, w, h, &mut i, n, p)?;
            }
        }
        130..=255 => {
            let palette = r.palette(sub as usize - 128)?;
            let mut i = 0;
            while i < w * h {
                let b = r.u8()?;
                let p = *palette
                    .get((b & 0x7f) as usize)
                    .ok_or(ProtocolError::BadPalette)?;
                let n = if b & 0x80 != 0 { r.run()? } else { 1 };
                put_run(fb, x, y, w, h, &mut i, n, p)?;
            }
        }
        _ => return Err(ProtocolError::BadSubencoding(sub)),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn put_run(
    fb: &mut Framebuffer,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    i: &mut usize,
    n: usize,
    p: [u8; 4],
) -> Result<(), ProtocolError> {
    if *i + n > w * h {
        return Err(ProtocolError::Truncated);
    }
    for k in *i..*i + n {
        fb.put(x + k % w, y + k / w, p);
    }
    *i += n;
    Ok(())
}

#[cfg(test)]
pub(crate) mod encode {
    //! A tiny encoder for tests: every tile as plain RLE or solid.
    pub fn solid_tiles(w: usize, h: usize, color: [u8; 3]) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..h.div_ceil(64) * w.div_ceil(64) {
            out.push(1);
            out.extend_from_slice(&color);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fb(w: usize, h: usize) -> Framebuffer {
        Framebuffer::new(w as u16, h as u16)
    }

    #[test]
    fn solid_tiles_fill_the_rectangle() {
        let mut f = fb(100, 70);
        let data = encode::solid_tiles(100, 70, [1, 2, 3]);
        decode(&data, &mut f, 0, 0, 100, 70).unwrap();
        assert_eq!(f.pixel(0, 0), [1, 2, 3, 255]);
        assert_eq!(f.pixel(99, 69), [1, 2, 3, 255]);
    }

    #[test]
    fn raw_and_packed_palette_tiles() {
        let mut f = fb(3, 2);
        // Raw: six pixels.
        let mut data = vec![0];
        for i in 0..6u8 {
            data.extend_from_slice(&[i, i, i]);
        }
        decode(&data, &mut f, 0, 0, 3, 2).unwrap();
        assert_eq!(f.pixel(2, 1), [5, 5, 5, 255]);

        // Packed palette with two colours, one bit per pixel, rows padded to a byte.
        let data = vec![2, 9, 9, 9, 7, 7, 7, 0b1010_0000, 0b0100_0000];
        decode(&data, &mut f, 0, 0, 3, 2).unwrap();
        assert_eq!(f.pixel(0, 0), [7, 7, 7, 255]);
        assert_eq!(f.pixel(1, 0), [9, 9, 9, 255]);
        assert_eq!(f.pixel(2, 0), [7, 7, 7, 255]);
        assert_eq!(f.pixel(1, 1), [7, 7, 7, 255]);
    }

    #[test]
    fn run_length_tiles() {
        let mut f = fb(300, 1);
        // Plain RLE: 260 pixels of one colour (1 + 255 + 4), 40 of another.
        let data = vec![128, 1, 1, 1, 255, 4, 2, 2, 2, 39];
        decode(&data[..], &mut f, 0, 0, 64, 1).unwrap_err();
        let mut f = fb(64, 5);
        let data = vec![128, 1, 1, 1, 255, 4, 2, 2, 2, 59];
        decode(&data, &mut f, 0, 0, 64, 5).unwrap();
        assert_eq!(f.pixel(63, 3), [1, 1, 1, 255]);
        assert_eq!(f.pixel(4, 4), [2, 2, 2, 255]);

        // Palette RLE: index 1 for 3 pixels, then index 0 once.
        let mut f = fb(4, 1);
        let data = vec![130, 5, 5, 5, 6, 6, 6, 0x81, 2, 0x00];
        decode(&data, &mut f, 0, 0, 4, 1).unwrap();
        assert_eq!(f.pixel(2, 0), [6, 6, 6, 255]);
        assert_eq!(f.pixel(3, 0), [5, 5, 5, 255]);
    }

    #[test]
    fn broken_data_is_an_error_not_a_panic() {
        let mut f = fb(8, 8);
        assert!(decode(&[], &mut f, 0, 0, 8, 8).is_err());
        assert!(decode(&[17], &mut f, 0, 0, 8, 8).is_err());
        assert!(decode(&[2, 1, 1, 1], &mut f, 0, 0, 8, 8).is_err());
        assert!(decode(&[130, 1, 1, 1, 2, 2, 2, 5], &mut f, 0, 0, 8, 8).is_err());
    }
}
