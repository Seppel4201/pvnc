//! BGRX (X11 ZPixmap, 32 bpp) to I420, BT.709 limited range, with optional
//! nearest-neighbour downscaling.

/// Planar I420 buffer: Y (w*h), then U and V (w/2 * h/2 each).
pub struct I420 {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl I420 {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0; width * height * 3 / 2],
        }
    }
}

impl openh264::formats::YUVSource for I420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }
    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }
    fn y(&self) -> &[u8] {
        &self.data[..self.width * self.height]
    }
    fn u(&self) -> &[u8] {
        let n = self.width * self.height;
        &self.data[n..n + n / 4]
    }
    fn v(&self) -> &[u8] {
        let n = self.width * self.height;
        &self.data[n + n / 4..]
    }
}

/// Convert `src` (`sw`x`sh` BGRX, `stride` bytes per row) into `dst` (even size).
/// Downscaling (if `dst` is smaller) samples the nearest source pixel.
pub fn bgrx_to_i420(src: &[u8], sw: usize, sh: usize, stride: usize, dst: &mut I420) {
    let (w, h) = (dst.width, dst.height);
    if (w, h) == (sw, sh) {
        convert_rows(|y| &src[y * stride..y * stride + w * 4], dst);
    } else {
        let xs: Vec<usize> = (0..w).map(|x| x * sw / w * 4).collect();
        let mut scaled = vec![0u8; w * 4 * h];
        for (y, row) in scaled.chunks_exact_mut(w * 4).enumerate() {
            let s = &src[(y * sh / h) * stride..];
            for (px, &sx) in row.as_chunks_mut::<4>().0.iter_mut().zip(&xs) {
                px.copy_from_slice(&s[sx..sx + 4]);
            }
        }
        convert_rows(|y| &scaled[y * w * 4..(y + 1) * w * 4], dst);
    }
}

#[inline(always)]
fn luma(p: &[u8; 4]) -> u8 {
    let (b, g, r) = (p[0] as i32, p[1] as i32, p[2] as i32);
    (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)) as u8
}

/// Two source rows at a time: four Y samples and one U/V pair per 2x2 block.
fn convert_rows<'a>(row: impl Fn(usize) -> &'a [u8], dst: &mut I420) {
    let (w, h) = (dst.width, dst.height);
    let n = w * h;
    let (y_plane, uv) = dst.data.split_at_mut(n);
    let (u_plane, v_plane) = uv.split_at_mut(n / 4);
    for cy in 0..h / 2 {
        let (r0, r1) = (
            row(cy * 2).as_chunks::<8>().0,
            row(cy * 2 + 1).as_chunks::<8>().0,
        );
        let (y0, y1) = y_plane[cy * 2 * w..(cy * 2 + 2) * w].split_at_mut(w);
        let (y0, y1) = (y0.as_chunks_mut::<2>().0, y1.as_chunks_mut::<2>().0);
        let us = &mut u_plane[cy * w / 2..(cy + 1) * w / 2];
        let vs = &mut v_plane[cy * w / 2..(cy + 1) * w / 2];
        for (((((a, b), ya), yb), u), v) in r0.iter().zip(r1).zip(y0).zip(y1).zip(us).zip(vs) {
            let px = |s: &[u8; 8], i: usize| -> [u8; 4] { [s[i], s[i + 1], s[i + 2], s[i + 3]] };
            let (p00, p01, p10, p11) = (px(a, 0), px(a, 4), px(b, 0), px(b, 4));
            *ya = [luma(&p00), luma(&p01)];
            *yb = [luma(&p10), luma(&p11)];
            let sum =
                |i: usize| (p00[i] as i32 + p01[i] as i32 + p10[i] as i32 + p11[i] as i32 + 2) >> 2;
            let (bb, gg, rr) = (sum(0), sum(1), sum(2));
            *u = (128 + ((-26 * rr - 87 * gg + 113 * bb + 128) >> 8)).clamp(0, 255) as u8;
            *v = (128 + ((112 * rr - 102 * gg - 10 * bb + 128) >> 8)).clamp(0, 255) as u8;
        }
    }
}

/// Blend a premultiplied ARGB cursor image onto the BGRX frame at (`x`, `y`).
#[cfg(target_os = "linux")]
pub fn blend_cursor(
    frame: &mut [u8],
    (fw, fh, stride): (usize, usize, usize),
    cursor: &[u32],
    (cw, ch): (usize, usize),
    (x, y): (i32, i32),
) {
    for cy in 0..ch {
        let fy = y + cy as i32;
        if fy < 0 || fy >= fh as i32 {
            continue;
        }
        for cx in 0..cw {
            let fx = x + cx as i32;
            if fx < 0 || fx >= fw as i32 {
                continue;
            }
            let argb = cursor[cy * cw + cx];
            let a = argb >> 24;
            if a == 0 {
                continue;
            }
            let o = fy as usize * stride + fx as usize * 4;
            for (i, shift) in [(0usize, 0u32), (1, 8), (2, 16)] {
                let c = (argb >> shift) & 0xFF; // premultiplied
                let d = frame[o + i] as u32;
                frame[o + i] = (c + d * (255 - a) / 255).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_map_to_bt709_limited() {
        let (w, h) = (4, 2);
        let mut src = vec![0u8; w * h * 4];
        // Left half white, right half black.
        for y in 0..h {
            for x in 0..2 {
                src[(y * w + x) * 4..][..3].copy_from_slice(&[255, 255, 255]);
            }
        }
        let mut dst = I420::new(w, h);
        bgrx_to_i420(&src, w, h, w * 4, &mut dst);
        assert_eq!(&dst.data[..4], &[235, 235, 16, 16]);
        assert!(dst.data[8..].iter().all(|&c| (c as i32 - 128).abs() <= 1));
    }

    #[test]
    fn red_has_high_cr() {
        let src = [0u8, 0, 255, 0].repeat(4); // BGRX red, 2x2
        let mut dst = I420::new(2, 2);
        bgrx_to_i420(&src, 2, 2, 8, &mut dst);
        let (u, v) = (dst.data[4], dst.data[5]);
        assert!(v > 230 && u < 110, "u={u} v={v}");
    }

    #[test]
    fn downscale_halves() {
        let src = vec![255u8; 8 * 4 * 4];
        let mut dst = I420::new(4, 2);
        bgrx_to_i420(&src, 8, 4, 32, &mut dst);
        assert!(dst.data[..8].iter().all(|&y| y == 235));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cursor_blends_and_clips() {
        let mut frame = vec![0u8; 4 * 4 * 4];
        let cursor = vec![0xFFFF_FFFFu32; 4]; // opaque white 2x2
        blend_cursor(&mut frame, (4, 4, 16), &cursor, (2, 2), (3, 3));
        assert_eq!(&frame[(3 * 4 + 3) * 4..][..3], &[255, 255, 255]);
        assert_eq!(&frame[..3], &[0, 0, 0]);
    }
}
