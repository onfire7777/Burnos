//! CreateProcessW takes a mutable command line. Use CRT argument rules,
//! including empty arguments and trailing slashes in quoted file names.
//! No command interpreter, interpolation or Unicode round trip.
pub(super) fn argument(
    line: &mut Vec<u16>,
    units: impl Iterator<Item = u16>,
) -> std::io::Result<()> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    if !line.is_empty() {
        line.push(b' ' as u16)
    }
    line.push(QUOTE);
    let mut count = 0;
    for ch in units {
        if ch == 0 {
            return Err(std::io::Error::other("Invalid command argument"));
        }
        if ch == QUOTE {
            line.extend(std::iter::repeat_n(BACKSLASH, count + 1));
        }
        count = if ch == BACKSLASH { count + 1 } else { 0 };
        line.push(ch);
    }
    line.extend(std::iter::repeat_n(BACKSLASH, count));
    line.push(QUOTE);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quoted_windows_console_arguments_remain_distinct() {
        let mut line = Vec::new();
        for arg in [
            r"C:\program files\a.exe",
            r"café\",
            r#"a"b"#,
            r#"a\"b"#,
            "",
            "& | %PATH%",
        ] {
            argument(&mut line, arg.encode_utf16()).unwrap();
        }
        assert_eq!(
            String::from_utf16(&line).unwrap(),
            r#""C:\program files\a.exe" "café\\" "a\"b" "a\\\"b" "" "& | %PATH%""#
        );
        assert!(argument(&mut line, [b'A' as u16, 0].into_iter()).is_err());
    }
}
