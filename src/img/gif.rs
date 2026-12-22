//! GIF, first frame only (PicACG serves some pages as GIF): a small LZW decoder of our own, so
//! no new dependency. A transparent pixel, and any part of the screen the frame leaves out, is
//! white paper, as for PNG and WebP alpha.

use super::pipeline::Gray;

/// The first frame as gray. `check(w, h, bytes)` vets the canvas size before anything
/// image-sized is allocated (the decoder's size and memory caps).
pub fn decode(data: &[u8], check: impl Fn(usize, usize, u64) -> Result<(), String>) -> Result<Gray, String> {
    if data.len() < 13 || !(data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        return Err("gif: bad header".into());
    }
    let u16at = |o: usize| u16::from_le_bytes([data[o], data[o + 1]]) as usize;
    let (sw, sh, flags) = (u16at(6), u16at(8), data[10]);
    let mut at = 13;
    let mut global = None;
    if flags & 0x80 != 0 {
        let n = 3 << ((flags & 7) + 1);
        global = Some(data.get(at..at + n).ok_or("gif: cut short in the colour table")?);
        at += n;
    }
    let mut transparent = None;
    loop {
        match data.get(at) {
            Some(0x21) => {
                let label = *data.get(at + 1).ok_or("gif: cut short")?;
                at += 2;
                let mut first = true;
                loop {
                    let n = *data.get(at).ok_or("gif: cut short in an extension")? as usize;
                    at += 1;
                    if n == 0 {
                        break;
                    }
                    let b = data.get(at..at + n).ok_or("gif: cut short in an extension")?;
                    // Graphic control: which colour, if any, is transparent in the next frame.
                    if label == 0xF9 && first && n >= 4 {
                        transparent = (b[0] & 1 != 0).then_some(b[3]);
                    }
                    first = false;
                    at += n;
                }
            }
            Some(0x2C) => break,
            Some(0x3B) | None => return Err("gif: no image in it".into()),
            Some(b) => return Err(format!("gif: unexpected block 0x{b:02x}")),
        }
    }
    let d = data.get(at..at + 10).ok_or("gif: cut short in the image descriptor")?;
    let le = |o: usize| u16::from_le_bytes([d[o], d[o + 1]]) as usize;
    let (left, top, fw, fh, iflags) = (le(1), le(3), le(5), le(7), d[9]);
    at += 10;
    let mut local = None;
    if iflags & 0x80 != 0 {
        let n = 3 << ((iflags & 7) + 1);
        local = Some(data.get(at..at + n).ok_or("gif: cut short in the colour table")?);
        at += n;
    }
    let table = local.or(global).ok_or("gif: no colour table")?;
    // The canvas is the logical screen, grown to hold the frame where an encoder got it wrong.
    let (w, h) = (sw.max(left + fw), sh.max(top + fh));
    check(w, h, w as u64 * h as u64 + fw as u64 * fh as u64)?;
    let mut gray = [255u8; 256];
    for (g, c) in gray.iter_mut().zip(table.as_chunks::<3>().0) {
        *g = ((77 * c[0] as u32 + 150 * c[1] as u32 + 29 * c[2] as u32 + 128) >> 8) as u8;
    }
    if let Some(t) = transparent {
        gray[t as usize] = 255;
    }
    let min = *data.get(at).ok_or("gif: cut short before the image data")?;
    at += 1;
    if !(1..=11).contains(&min) {
        return Err(format!("gif: bad LZW code size {min}"));
    }
    let mut idx = vec![0u8; fw * fh];
    // A frame cut short keeps what was decoded; the rest stays paper-coloured below.
    let got = lzw(SubBlocks { data, at, left: 0 }, min, &mut idx);
    let mut px = vec![255u8; w * h];
    let interlaced = iflags & 0x40 != 0;
    let rows = (0..fh).map(|r| if interlaced { interlaced_row(r, fh) } else { r });
    for (r, y) in rows.enumerate() {
        let src = &idx[r * fw..(r + 1) * fw];
        let row = (r + 1) * fw <= got;
        let n = if row { fw } else { got.saturating_sub(r * fw).min(fw) };
        let dst = &mut px[(top + y) * w + left..][..n];
        for (p, &i) in dst.iter_mut().zip(&src[..n]) {
            *p = gray[i as usize];
        }
    }
    Ok(Gray { w, h, px })
}

/// Which row of the frame the `r`-th row stored in an interlaced GIF is (rows 0, 8, 16, ...,
/// then 4, 12, ..., then 2, 6, ..., then 1, 3, ...).
fn interlaced_row(r: usize, h: usize) -> usize {
    let mut r = r;
    for (start, step) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
        let n = h.saturating_sub(start).div_ceil(step);
        if r < n {
            return start + r * step;
        }
        r -= n;
    }
    unreachable!("r < h")
}

/// The image data's bytes across its sub-blocks (each a length byte, then that many bytes).
struct SubBlocks<'a> {
    data: &'a [u8],
    at: usize,
    left: usize,
}

impl Iterator for SubBlocks<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        if self.left == 0 {
            self.left = *self.data.get(self.at)? as usize;
            self.at += 1;
            if self.left == 0 {
                self.at = self.data.len();
                return None;
            }
        }
        let b = *self.data.get(self.at)?;
        self.at += 1;
        self.left -= 1;
        Some(b)
    }
}

/// Decode GIF LZW codes into `out`; returns how many pixels it filled.
fn lzw(mut bytes: impl Iterator<Item = u8>, min: u8, out: &mut [u8]) -> usize {
    let clear = 1usize << min;
    let end = clear + 1;
    let mut prefix = [0u16; 4096];
    let mut suffix = [0u8; 4096];
    let mut first = [0u8; 4096];
    let mut len = [0u16; 4096];
    for i in 0..clear {
        (suffix[i], first[i], len[i]) = (i as u8, i as u8, 1);
    }
    let (mut next, mut width) = (clear + 2, min as u32 + 1);
    let (mut bits, mut nbits) = (0u32, 0u32);
    let mut prev: Option<usize> = None;
    let mut pos = 0;
    while pos < out.len() {
        while nbits < width {
            let Some(b) = bytes.next() else { return pos };
            bits |= (b as u32) << nbits;
            nbits += 8;
        }
        let code = (bits & ((1 << width) - 1)) as usize;
        bits >>= width;
        nbits -= width;
        if code == clear {
            (next, width, prev) = (clear + 2, min as u32 + 1, None);
            continue;
        }
        if code == end {
            break;
        }
        let Some(p) = prev else {
            if code >= clear {
                break;
            }
            out[pos] = code as u8;
            pos += 1;
            prev = Some(code);
            continue;
        };
        // The new entry is the previous string and the first byte of this one (for a code not
        // in the table yet, this one is the previous string and its own first byte).
        let c = match code {
            c if c < next => first[c],
            c if c == next && next < 4096 => first[p],
            _ => break,
        };
        if next < 4096 {
            (prefix[next], suffix[next], first[next], len[next]) = (p as u16, c, first[p], len[p] + 1);
            next += 1;
            if next == 1 << width && width < 12 {
                width += 1;
            }
        }
        // Write the string backwards from its last byte (cut at the end of the frame).
        let n = len[code] as usize;
        let mut k = code;
        for i in (0..n).rev() {
            if pos + i < out.len() {
                out[pos + i] = suffix[k];
            }
            k = prefix[k] as usize;
        }
        pos += n;
        prev = Some(code);
    }
    pos.min(out.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/gif")
    }

    fn ok(_: usize, _: usize, _: u64) -> Result<(), String> {
        Ok(())
    }

    /// Against Pillow's decode of the same files (composited over white), turned gray with the
    /// luma we use: interlaced and not, a transparent colour, an animation's first frame, and
    /// 256 random colours (the code table fills up and is cleared).
    #[test]
    fn first_frames_match_a_reference_decoder() {
        for f in ["plain", "flat", "trns", "anim", "full"] {
            let g = decode(&std::fs::read(dir().join(format!("{f}.gif"))).unwrap(), ok).unwrap();
            let rgb = std::fs::read(dir().join(format!("{f}.rgb"))).unwrap();
            let want: Vec<u8> = rgb
                .as_chunks::<3>()
                .0
                .iter()
                .map(|c| ((77 * c[0] as u32 + 150 * c[1] as u32 + 29 * c[2] as u32 + 128) >> 8) as u8)
                .collect();
            assert_eq!(g.w * g.h, want.len(), "{f}");
            assert!(g.px == want, "{f}: pixels differ");
        }
    }

    /// A frame smaller than the screen, placed at (5, 7): the rest of the screen is paper.
    #[test]
    fn a_frame_sits_where_it_says_on_white() {
        let g = decode(&std::fs::read(dir().join("offset.gif")).unwrap(), ok).unwrap();
        assert_eq!((g.w, g.h), (40, 30));
        let red = 77;
        for y in 0..30 {
            for x in 0..40 {
                let inside = (5..25).contains(&x) && (7..17).contains(&y);
                assert_eq!(g.px[y * 40 + x], if inside { red } else { 255 }, "({x}, {y})");
            }
        }
    }

    /// Cut short, damaged or oversized GIFs are errors or partial pictures, never a panic, and
    /// the size check runs before the canvas is allocated.
    #[test]
    fn bad_gifs_never_panic() {
        let full = std::fs::read(dir().join("full.gif")).unwrap();
        let g = decode(&full[..full.len() / 2], ok).unwrap();
        assert_eq!((g.w, g.h), (64, 64));
        assert!(g.px[64 * 63..].iter().all(|&p| p == 255), "the part not decoded is white");
        for cut in 0..40 {
            let _ = decode(&full[..cut], ok);
        }
        let mut big = full.clone();
        big[6..10].copy_from_slice(&[0xFF; 4]);
        let refuse = |w: usize, h: usize, _: u64| if w * h > 1 << 20 { Err("too big".to_string()) } else { Ok(()) };
        assert_eq!(decode(&big, refuse).err().as_deref(), Some("too big"));
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for f in ["plain", "flat", "trns", "anim", "full", "offset"] {
            let d = std::fs::read(dir().join(format!("{f}.gif"))).unwrap();
            for _ in 0..300 {
                let mut m = d.clone();
                for _ in 0..1 + rand() % 4 {
                    let i = rand() as usize % m.len();
                    m[i] = rand() as u8;
                }
                let _ = decode(&m, refuse);
            }
        }
    }

    #[test]
    fn interlaced_rows_cover_every_row_once() {
        for h in 1..40 {
            let mut rows: Vec<usize> = (0..h).map(|r| interlaced_row(r, h)).collect();
            rows.sort();
            assert_eq!(rows, (0..h).collect::<Vec<_>>(), "h = {h}");
        }
    }
}
