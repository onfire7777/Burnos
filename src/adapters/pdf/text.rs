//! Decode PDF strings and the text-showing subset of content streams. Never
//! interpret arbitrary PostScript, execute actions or traverse external resources.
use super::{
    Job, malformed,
    parser::{Lex, Parsed, Val},
};
use std::collections::BTreeMap;

type Cmap = BTreeMap<Vec<u8>, String>;
fn bad() -> super::PdfLimitation {
    malformed("Invalid or unsupported text or character map")
}
fn utf16(bytes: &[u8]) -> String {
    char::decode_utf16(bytes.chunks(2).map(|b| match b {
        [a, b] => u16::from_be_bytes([*a, *b]),
        _ => 0xfffd,
    }))
    .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
    .collect()
}
pub(super) fn string(data: &[u8]) -> String {
    if let Some(bytes) = data.strip_prefix(&[0xfe, 0xff]) {
        return utf16(bytes);
    }
    data.iter()
        .map(|&b| match b {
            24..=31 => "˘ˇˆ˙˝˛˚˜".chars().nth((b - 24) as usize).unwrap_or('�'),
            0x80..=0x9e => "•†‡…—–ƒ⁄‹›−‰„“”‘’‚™ﬁﬂŁŒŠŸŽıłœšž"
                .chars()
                .nth((b - 128) as usize)
                .unwrap_or('�'),
            0x7f | 0x9f | 0xad => '�',
            0xa0 => '€',
            _ => b as char,
        })
        .collect()
}
fn code(v: Val) -> Parsed<Vec<u8>> {
    match v {
        Val::Bytes(b) if (1..=4).contains(&b.len()) => Ok(b),
        _ => Err(bad()),
    }
}
fn number(b: &[u8]) -> u32 {
    b.iter().fold(0, |v, &x| v << 8 | u32::from(x))
}
fn target(v: &Val) -> Parsed<String> {
    match v {
        Val::Bytes(b) if !b.is_empty() && b.len() <= 32 && b.len() % 2 == 0 => Ok(utf16(b)),
        _ => Err(bad()),
    }
}

pub(super) fn cmap(data: &[u8], left: &mut usize) -> Parsed<Cmap> {
    let mut l = Lex::new(data);
    let mut map = Cmap::new();
    let mut count = None;
    while l.more() {
        let Val::Word(w) = l.value(0)? else { continue };
        if !matches!(w.as_str(), "beginbfchar" | "beginbfrange") {
            count = w.parse::<usize>().ok();
            continue;
        }
        let range = w == "beginbfrange";
        for _ in 0..count.take().ok_or_else(bad)? {
            let start = code(l.value(0)?)?;
            let end = if range {
                code(l.value(0)?)?
            } else {
                start.clone()
            };
            if start.len() != end.len() {
                return Err(bad());
            }
            let first = number(&start);
            let last = number(&end);
            let amount = last
                .checked_sub(first)
                .and_then(|n| n.checked_add(1))
                .ok_or_else(bad)? as usize;
            *left = left.checked_sub(amount).ok_or_else(bad)?;
            let dest = l.value(0)?;
            for (i, n) in (first..=last).enumerate() {
                let out = match &dest {
                    Val::Array(a) if range && a.len() == amount => target(&a[i])?,
                    Val::Bytes(b) if range && b.len() == 2 => {
                        let point = u16::from_be_bytes([b[0], b[1]])
                            .checked_add(i as u16)
                            .ok_or_else(bad)?;
                        utf16(&point.to_be_bytes())
                    }
                    _ if amount == 1 => target(&dest)?,
                    _ => return Err(bad()),
                };
                map.insert(n.to_be_bytes()[4 - start.len()..].to_vec(), out);
            }
        }
        let expected = if range { "endbfrange" } else { "endbfchar" };
        if !matches!(l.value(0)?,Val::Word(end) if end==expected) {
            return Err(bad());
        }
    }
    if map.is_empty() {
        return Err(bad());
    }
    Ok(map)
}
struct Output<'a> {
    s: String,
    left: &'a mut usize,
}
impl Output<'_> {
    fn push(&mut self, s: &str) -> Parsed<()> {
        *self.left = self
            .left
            .checked_sub(s.len())
            .ok_or_else(|| malformed("Decoded text limit"))?;
        self.s.push_str(s);
        Ok(())
    }
    fn show(&mut self, mut b: &[u8], map: Option<&Cmap>) -> Parsed<()> {
        let Some(map) = map else {
            return self.push(&string(b));
        };
        while !b.is_empty() {
            let Some((n, value)) = (1..=4.min(b.len()))
                .rev()
                .find_map(|n| map.get(&b[..n]).map(|v| (n, v)))
            else {
                return Err(bad());
            };
            self.push(value)?;
            b = &b[n..];
        }
        Ok(())
    }
}
pub(super) fn extract(
    data: &[u8],
    maps: &BTreeMap<String, Cmap>,
    job: &Job,
    left: &mut usize,
) -> Parsed<String> {
    let mut l = Lex::new(data);
    let mut out = Output {
        s: String::new(),
        left,
    };
    let mut args = vec![];
    let mut in_text = false;
    let mut font = None;
    while l.more() {
        if job.check().is_err() {
            return Err(bad());
        }
        let v = l.value(0)?;
        let op = match &v {
            Val::Word(w) if w.parse::<f64>().is_err() => w.as_str(),
            _ => {
                if args.len() >= 256 {
                    return Err(bad());
                }
                args.push(v);
                continue;
            }
        };
        if op == "BI" {
            return Err(malformed("Inline image stream not supported"));
        }
        if op == "BT" {
            if in_text {
                return Err(bad());
            }
            in_text = true
        }
        if in_text {
            if matches!(op, "BT" | "T*" | "Td" | "TD" | "Tm" | "'" | "\"")
                && !out.s.is_empty()
                && !out.s.ends_with('\n')
            {
                out.push("\n")?
            }
            match op {
                "ET" => in_text = false,
                "Tf" => {
                    let Some(Val::Name(name)) = args.first() else {
                        return Err(bad());
                    };
                    font = maps.get(name);
                }
                "Tj" | "'" | "\"" => {
                    let Some(Val::Bytes(s)) = args.last() else {
                        return Err(bad());
                    };
                    out.show(s, font)?
                }
                "TJ" => {
                    let Some(Val::Array(a)) = args.last() else {
                        return Err(bad());
                    };
                    for item in a {
                        match item {
                            Val::Bytes(b) => out.show(b, font)?,
                            Val::Word(k) => {
                                if k.parse::<f64>().map_err(|_| bad())? <= -120.0 {
                                    out.push(" ")?
                                }
                            }
                            _ => return Err(bad()),
                        }
                    }
                }
                _ => {}
            }
        }
        args.clear();
    }
    if in_text {
        return Err(bad());
    }
    Ok(out.s.trim().to_owned())
}
