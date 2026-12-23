use super::{Error, GrayImage};
use std::io::Cursor;

pub(super) fn decode(bytes: &[u8]) -> Result<GrayImage, Error> {
    if bytes.starts_with(b"BM") {
        return bmp(bytes);
    }
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(Error::UnsupportedFormat);
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_limits(png::Limits {
        bytes: 8 * 1024 * 1024,
    });
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let header = decoder
        .read_header_info()
        .map_err(|_| Error::InvalidImage)?;
    let (width, height) = (header.width, header.height);
    dimensions(width, height)?;
    let mut reader = decoder.read_info().map_err(|_| Error::InvalidImage)?;
    if reader.info().animation_control.is_some() {
        return Err(Error::UnsupportedFormat);
    }
    let mut buf = vec![0; reader.output_buffer_size().ok_or(Error::TooLarge)?];
    let frame = reader
        .next_frame(&mut buf)
        .map_err(|_| Error::InvalidImage)?;
    reader.finish().map_err(|_| Error::InvalidImage)?;
    let mut luma = Vec::with_capacity((width * height) as usize);
    for pixel in buf[..frame.buffer_size()].chunks_exact(frame.color_type.samples()) {
        luma.push(match *pixel {
            [gray] => gray,
            [gray, a] => blend(gray, a),
            [r, g, b] => gray(r, g, b),
            [r, g, b, a] => blend(gray(r, g, b), a),
            _ => return Err(Error::InvalidImage),
        });
    }
    Ok(GrayImage {
        width,
        height,
        luma,
    })
}

fn blend(gray: u8, alpha: u8) -> u8 {
    255 - (((255 - gray) as u16 * alpha as u16 + 127) / 255) as u8
}

fn gray(r: u8, g: u8, b: u8) -> u8 {
    ((77 * r as u16 + 150 * g as u16 + 29 * b as u16 + 128) >> 8) as u8
}

fn dimensions(width: u32, height: u32) -> Result<(), Error> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidImage);
    }
    if width > 8192 || height > 8192 || u64::from(width) * u64::from(height) > 8_388_608 {
        return Err(Error::TooLarge);
    }
    Ok(())
}

// Deliberately narrow: BITMAPINFOHEADER, BI_RGB, 24-bit BGR. Verify the
// complete row layout before allocating or indexing any pixel storage.
fn bmp(bytes: &[u8]) -> Result<GrayImage, Error> {
    let header = bytes.first_chunk::<54>().ok_or(Error::InvalidImage)?;
    let word = |i: usize| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
    if word(2) as usize != bytes.len() || word(14) != 40 || header[26..28] != [1, 0] {
        return Err(Error::InvalidImage);
    }
    if header[28..30] != [24, 0] || word(30) != 0 {
        return Err(Error::UnsupportedFormat);
    }
    let width = word(18);
    let signed_height = word(22) as i32;
    let height = signed_height.unsigned_abs();
    if width > i32::MAX as u32 {
        return Err(Error::InvalidImage);
    }
    dimensions(width, height)?;
    let offset = word(10) as usize;
    let row = width as usize * 3;
    let stride = row.next_multiple_of(4);
    let size = stride * height as usize;
    if offset < header.len()
        || offset.checked_add(size) != Some(bytes.len())
        || (word(34) != 0 && word(34) as usize != size)
    {
        return Err(Error::InvalidImage);
    }
    let mut luma = Vec::with_capacity((width * height) as usize);
    for y in 0..height {
        let source = if signed_height < 0 { y } else { height - 1 - y };
        let start = offset + source as usize * stride;
        for &[b, g, r] in bytes[start..start + row].as_chunks::<3>().0 {
            luma.push(gray(r, g, b));
        }
    }
    Ok(GrayImage {
        width,
        height,
        luma,
    })
}
