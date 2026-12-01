//! In-memory BGRA frame buffer and 8-bit PNG read/write helpers.

use crate::util::Rect;

#[derive(Clone, Debug)]
pub struct Image {
    pub w: i32,
    pub h: i32,
    /// BGRA, rows tightly packed.
    pub bgra: Vec<u8>,
}

impl Image {
    pub fn new(w: i32, h: i32, bgra: Vec<u8>) -> Self {
        debug_assert_eq!(bgra.len(), (w.max(0) * h.max(0) * 4) as usize);
        Self { w, h, bgra }
    }

    /// Solid-colour frame, useful for tests (and as the "no frame yet" placeholder).
    pub fn solid(w: i32, h: i32, rgb: [u8; 3]) -> Self {
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for px in bgra.as_chunks_mut::<4>().0 {
            px[0] = rgb[2];
            px[1] = rgb[1];
            px[2] = rgb[0];
            px[3] = 255;
        }
        Self { w, h, bgra }
    }

    pub fn black(w: i32, h: i32) -> Self {
        Self::solid(w, h, [0, 0, 0])
    }

    #[inline]
    pub fn in_bounds(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.w && y < self.h
    }

    /// Pixel at (x, y); coordinates outside the frame read the nearest edge pixel.
    #[inline]
    pub fn rgb(&self, x: i32, y: i32) -> [u8; 3] {
        let i = self.index(x, y);
        [self.bgra[i + 2], self.bgra[i + 1], self.bgra[i]]
    }

    #[inline]
    fn index(&self, x: i32, y: i32) -> usize {
        let x = x.max(0).min(self.w - 1);
        let y = y.max(0).min(self.h - 1);
        ((y * self.w + x) * 4) as usize
    }

    #[inline]
    pub fn lum(&self, x: i32, y: i32) -> f32 {
        let i = self.index(x, y);
        0.114 * self.bgra[i] as f32
            + 0.587 * self.bgra[i + 1] as f32
            + 0.299 * self.bgra[i + 2] as f32
    }

    pub fn fill(&mut self, rect: Rect, rgb: [u8; 3]) {
        self.fill_bgra(rect, [rgb[2], rgb[1], rgb[0], 255]);
    }

    pub fn fill_bgra(&mut self, rect: Rect, bgra: [u8; 4]) {
        let r = rect.clamp_to(Rect::new(0, 0, self.w, self.h));
        for y in r.y..r.bottom() {
            for x in r.x..r.right() {
                let i = ((y * self.w + x) * 4) as usize;
                self.bgra[i..i + 4].copy_from_slice(&bgra);
            }
        }
    }

    /// Draw a border of `width` pixels just inside `rect` (test helper).
    pub fn outline(&mut self, rect: Rect, rgb: [u8; 3], width: i32) {
        self.fill(Rect::new(rect.x, rect.y, rect.w, width), rgb);
        self.fill(Rect::new(rect.x, rect.bottom() - width, rect.w, width), rgb);
        self.fill(Rect::new(rect.x, rect.y, width, rect.h), rgb);
        self.fill(Rect::new(rect.right() - width, rect.y, width, rect.h), rgb);
    }

    pub fn crop(&self, rect: Rect) -> Image {
        let r = rect.clamp_to(Rect::new(0, 0, self.w, self.h));
        let mut out = vec![0u8; (r.w.max(0) * r.h.max(0) * 4) as usize];
        for y in 0..r.h {
            let src = (((r.y + y) * self.w + r.x) * 4) as usize;
            let dst = (y * r.w * 4) as usize;
            out[dst..dst + (r.w * 4) as usize]
                .copy_from_slice(&self.bgra[src..src + (r.w * 4) as usize]);
        }
        Image::new(r.w, r.h, out)
    }

    /// Nearest-neighbour scale to `max_width`, preserving aspect. No-op when already small.
    pub fn scaled_to_width(&self, max_width: i32) -> Image {
        if self.w <= max_width || max_width <= 0 || self.w <= 0 || self.h <= 0 {
            return self.clone();
        }
        let nw = max_width;
        let nh = ((self.h as i64 * nw as i64) / self.w as i64).max(1) as i32;
        let mut out = vec![0u8; (nw * nh * 4) as usize];
        for y in 0..nh {
            let sy = (y as i64 * self.h as i64 / nh as i64) as i32;
            for x in 0..nw {
                let sx = (x as i64 * self.w as i64 / nw as i64) as i32;
                let si = ((sy * self.w + sx) * 4) as usize;
                let di = ((y * nw + x) * 4) as usize;
                out[di..di + 4].copy_from_slice(&self.bgra[si..si + 4]);
            }
        }
        Image::new(nw, nh, out)
    }
}

/// Read an 8-bit RGB or RGBA PNG (the files `write_png` produces).
pub fn read_png(path: &std::path::Path) -> std::io::Result<Image> {
    let file = std::fs::File::open(path)?;
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder
        .read_info()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| std::io::Error::other("png too large"))?;
    let mut buf = vec![0u8; size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    if info.bit_depth != png::BitDepth::Eight {
        return Err(std::io::Error::other("only 8-bit PNGs are supported"));
    }
    let channels = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => {
            return Err(std::io::Error::other(format!(
                "unsupported PNG colour type {other:?}"
            )));
        }
    };
    let (w, h) = (info.width as i32, info.height as i32);
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    for px in buf[..info.buffer_size()].chunks_exact(channels) {
        bgra.extend_from_slice(&[px[2], px[1], px[0], if channels == 4 { px[3] } else { 255 }]);
    }
    Ok(Image::new(w, h, bgra))
}

/// Write an image as an 8-bit RGB PNG at `path`.
pub fn write_png(path: &std::path::Path, img: &Image) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::File::create(path)?;
    let mut rgb = Vec::with_capacity((img.w.max(0) * img.h.max(0) * 3) as usize);
    for px in img.bgra.as_chunks::<4>().0 {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), img.w as u32, img.h as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    writer
        .write_image_data(&rgb)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_and_read_png_roundtrips_pixels() {
        let mut img = Image::solid(16, 12, [0, 0, 90]);
        img.fill(Rect::new(2, 3, 6, 4), [255, 0, 255]);
        let path =
            std::env::temp_dir().join(format!("planor-rec-img-test-{}.png", std::process::id()));
        write_png(&path, &img).unwrap();
        let back = read_png(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!((back.w, back.h), (16, 12));
        assert_eq!(back.rgb(0, 0), [0, 0, 90]);
        assert_eq!(back.rgb(4, 4), [255, 0, 255]);
    }
}
