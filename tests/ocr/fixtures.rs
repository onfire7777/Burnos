//! In-memory, fictional 3x5 type. No text chunks, lookups by hash or model files.
use burnos::ocr::{Bounds, Control, Engine, Error, GrayImage, Language, Region};

pub const HI: [&str; 5] = ["#.#.###", "#.#..#.", "###..#.", "#.#..#.", "#.#.###"];

pub fn png(rows: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut enc = png::Encoder::new(&mut bytes, rows[0].len() as u32, rows.len() as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    // Transparent black must be composited onto white, not read as ink.
    let pixels: Vec<_> = rows
        .iter()
        .flat_map(|line| line.bytes())
        .flat_map(|c| [0, 0, 0, if c == b'#' { 255 } else { 0 }])
        .collect();
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&pixels).unwrap();
    writer.finish().unwrap();
    bytes
}

/// Recognizes exact glyphs from the decoded pixels, not a canned reply.
pub struct TinyFont;

impl Engine for TinyFont {
    fn recognize(
        &mut self,
        image: &GrayImage,
        _: &Language,
        control: &Control,
    ) -> Result<Vec<Region>, Error> {
        let w = image.width as usize;
        if image.height != 5 || w % 4 != 3 {
            return Err(Error::EngineFailed);
        }
        let mut text = String::new();
        for x in (0..w).step_by(4) {
            control.check()?;
            let mut glyph = [0u8; 5];
            for (row, mask) in image.luma.chunks_exact(w).zip(&mut glyph) {
                for &pixel in &row[x..x + 3] {
                    *mask = *mask * 2 + u8::from(pixel < 128);
                }
            }
            text.push(match glyph {
                [7, 4, 6, 4, 4] => 'F',
                [5, 5, 7, 5, 5] => 'H',
                [7, 2, 2, 2, 7] => 'I',
                [0, 0, 0, 0, 0] => ' ',
                _ => return Err(Error::EngineFailed),
            });
        }
        Ok(vec![Region {
            text,
            confidence: Some(1.0),
            bounds: Some(Bounds {
                x: 0,
                y: 0,
                width: image.width,
                height: image.height,
            }),
        }])
    }
}

/// Uncompressed BGR, 7 pixels per row with nonzero scanline padding.
pub fn bmp(top_down: bool) -> Vec<u8> {
    let mut data = vec![0; 54];
    data[..2].copy_from_slice(b"BM");
    data[10] = 54;
    data[14] = 40;
    data[18] = 7;
    data[22..26].copy_from_slice(&(if top_down { -5_i32 } else { 5 }).to_le_bytes());
    data[26] = 1;
    data[28] = 24;
    let mut rows = ["###.###", "#....#.", "##...#.", "#....#.", "#...###"];
    if !top_down {
        rows.reverse();
    }
    for row in rows {
        for c in row.bytes() {
            data.extend([if c == b'#' { 0 } else { 255 }; 3]);
        }
        data.extend([67; 3]);
    }
    let len = data.len() as u32;
    data[2..6].copy_from_slice(&len.to_le_bytes());
    data
}
