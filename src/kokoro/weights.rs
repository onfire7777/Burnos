//! Load only the named float initializers from the exact, pinned v0.19 export.
//! No graph interpreter, external tensor files, or executable deserialization.
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    io::{self, BufReader, Read},
    path::Path,
};

pub(super) type Result<T> = std::result::Result<T, String>;
const MODEL: &str = "10ff414106a038ce7e9e0126c6461e4dc8a86efaa89dc91d2009d69fe635e339";
const STYLES: &str = "a372c67b056ef0b695c375d39b99630d23fb07ad4c8d87aa32a19a62fca523ad";
const INVALID: &str = "Invalid Kokoro v0.19 weights";

struct HashingReader {
    input: io::Take<File>,
    hash: Sha256,
}

impl Read for HashingReader {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(data)?;
        self.hash.update(&data[..n]);
        Ok(n)
    }
}

fn checked<T>(
    path: &Path,
    size: u64,
    expected: &str,
    load: impl FnOnce(&mut dyn Read) -> io::Result<T>,
) -> Result<T> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if file.metadata().map_err(|e| e.to_string())?.len() != size {
        return Err(format!("Unexpected file size for {}", path.display()));
    }
    let mut reader = BufReader::with_capacity(
        128 * 1024,
        HashingReader {
            input: file.take(size),
            hash: Sha256::new(),
        },
    );
    let data = load(&mut reader).map_err(|e| format!("{}: {e}", path.display()))?;
    // Include trailing metadata. Never publish any decoded weights until the
    // digest of the very same input stream matches the bundled model.
    io::copy(&mut reader, &mut io::sink()).map_err(|e| e.to_string())?;
    let digest: String = reader
        .into_inner()
        .hash
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if digest != expected {
        return Err(format!("Damaged or incompatible file {}", path.display()));
    }
    Ok(data)
}

fn floats(data: &[u8]) -> Vec<f32> {
    data.as_chunks::<4>()
        .0
        .iter()
        .map(|&b| f32::from_le_bytes(b))
        .collect()
}

pub(super) fn styles(dir: &Path) -> Result<Vec<f32>> {
    let size = super::VOICES.len() * 511 * 256 * 4;
    checked(&dir.join("voices.bin"), size as u64, STYLES, |input| {
        let mut bytes = vec![0; size];
        input.read_exact(&mut bytes)?;
        Ok(floats(&bytes))
    })
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, INVALID)
}

fn varint(reader: &mut dyn Read) -> io::Result<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        let b = byte[0];
        if shift == 63 && b > 1 {
            return Err(invalid());
        }
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Ok(n);
        }
    }
    Err(invalid())
}

// ModelProto, GraphProto and TensorProto in this export use only varints
// and length-delimited fields. Varints have no remaining payload.
fn field(reader: &mut dyn Read) -> io::Result<(u64, u64)> {
    let key = varint(reader)?;
    let value = varint(reader)?;
    match key & 7 {
        0 => Ok((0, 0)),
        2 => Ok((key >> 3, value)),
        _ => Err(invalid()),
    }
}

fn tensor(mut bytes: &[u8]) -> io::Result<(String, Vec<f32>)> {
    let (mut name, mut data) = (None, None);
    while !bytes.is_empty() {
        let (id, size) = field(&mut bytes)?;
        let (payload, rest) = bytes
            .split_at_checked(usize::try_from(size).map_err(|_| invalid())?)
            .ok_or_else(invalid)?;
        bytes = rest;
        match id {
            8 if size <= 256 => name = std::str::from_utf8(payload).ok(),
            9 if size.is_multiple_of(4) => data = Some(payload),
            _ => {}
        }
    }
    let name = name.ok_or_else(invalid)?;
    let mut data = data.ok_or_else(invalid)?;
    if name == "decoder.generator.stft.stft.window_sum" {
        // Five million entries. The five-sample overlap repeats after 20.
        data = data.get(..20 * 4).ok_or_else(invalid)?;
    }
    Ok((name.to_owned(), floats(data)))
}

fn initializers(input: &mut dyn Read) -> io::Result<HashMap<String, Vec<f32>>> {
    let mut graph = loop {
        let (id, size) = field(input)?;
        if id == 7 {
            break Read::take(&mut *input, size);
        }
        io::copy(&mut Read::take(&mut *input, size), &mut io::sink())?;
    };
    let mut named = HashMap::new();
    let mut buf = Vec::new();
    while graph.limit() != 0 {
        let (id, size) = field(&mut graph)?;
        // Parse one initializer at a time. This also bounds allocations if a
        // truncated or corrupted file advertises a bogus protobuf field size.
        if size > graph.limit() || size > 24 * 1024 * 1024 {
            return Err(invalid());
        }
        buf.resize(size as usize, 0);
        graph.read_exact(&mut buf)?;
        if id == 5 {
            let (name, values) = tensor(&buf)?;
            if named.len() >= 512 || named.insert(name, values).is_some() {
                return Err(invalid());
            }
        }
    }
    Ok(named)
}

// Only the single-threaded loader holds this table. Each layer takes
// ownership of its weight buffers without copying or retaining the file.
pub(super) struct Weights(RefCell<HashMap<String, Vec<f32>>>);
impl Weights {
    pub fn load(dir: &Path) -> Result<Self> {
        let data = checked(&dir.join("model.onnx"), 345_555_491, MODEL, initializers)?;
        Ok(Self(RefCell::new(data)))
    }
    pub fn take(&self, key: &str, count: usize) -> Result<Vec<f32>> {
        self.0
            .borrow_mut()
            .remove(key)
            .filter(|v| v.len() == count)
            .ok_or_else(|| format!("{INVALID}: {key}"))
    }
    pub fn finish(self) -> Result<()> {
        if let Some(key) = self.0.into_inner().into_keys().next() {
            return Err(format!("Unused Kokoro weight: {key}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn truncated_tensor_is_rejected() {
        assert!(initializers(&mut &[58, 4, 42, 2, 66, 0][..]).is_err());
        assert!(initializers(&mut &[58, 255, 255][..]).is_err());
        assert!(tensor(&[10, 200, 1, 0]).is_err());
        assert!(varint(&mut &[255; 10][..]).is_err());
    }
    #[test]
    fn reading_a_valid_prefix_still_checks_the_digest_of_the_whole_file() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let bytes = std::fs::read(&path).unwrap();
        let sha = |data: &[u8]| {
            Sha256::digest(data)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let read_first = |input: &mut dyn Read| {
            let mut first = [0];
            input.read_exact(&mut first)?;
            Ok(first[0])
        };
        let size = bytes.len() as u64;
        assert_eq!(
            checked(&path, size, &sha(&bytes), read_first).unwrap(),
            bytes[0]
        );
        assert!(checked(&path, size, &sha(&bytes[..1]), read_first).is_err());
        assert!(checked(&path, size + 1, &sha(&bytes), read_first).is_err());
    }
    #[test]
    fn exact_shape_and_single_use_for_each_weight() {
        let samples = [58, 11, 42, 9, 66, 1, b'x', 74, 4, 0, 0, 128, 63];
        let table = || Weights(RefCell::new(initializers(&mut samples.as_slice()).unwrap()));
        assert!(table().finish().is_err());
        assert!(table().take("x", 2).is_err());
        let weights = table();
        assert_eq!(weights.take("x", 1).unwrap(), [1.]);
        assert!(weights.take("x", 1).is_err());
        assert!(weights.finish().is_ok());
    }
}
