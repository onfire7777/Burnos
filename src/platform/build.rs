//! One immutable identifier for both native executables in a build.
//! Cargo watches option_env! and recompiles this crate when the ID changes.
//! A development run never infers a revision from the folder or a settings file.

pub const PREFIX: &str = "BurnOS2:";
pub const ID: Option<&str> = option_env!("BURNOS_BUILD_ID");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Build<'a> {
    pub number: u32,
    pub revision: &'a str,
}

impl<'a> Build<'a> {
    pub fn parse(value: &'a str) -> Option<Self> {
        let (number, revision) = value
            .strip_prefix(PREFIX)?
            .strip_suffix('!')?
            .split_once(':')?;
        if number.starts_with('0')
            || !number.bytes().all(|b| b.is_ascii_digit())
            || revision.len() != 40
            || !revision
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || revision.bytes().all(|b| b == b'0')
        {
            return None;
        }
        Some(Self {
            number: number.parse().ok()?,
            revision,
        })
    }
}

pub fn current() -> Option<Build<'static>> {
    ID.and_then(Build::parse)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_ids_are_unambiguous_and_cannot_carry_extra_fields() {
        let rev = "13579bdf2468ace013579bdf2468ace013579bdf";
        let good = format!("BurnOS2:20035:{rev}!");
        assert_eq!(
            Build::parse(&good),
            Some(Build {
                number: 20035,
                revision: rev
            })
        );
        for bad in [
            good.replace("20035", "+42"),
            good.replace("20035", "0022"),
            good.replace("20035", "0"),
            good.replace("20035", "4294967296"),
            good.replace(rev, "abcd"),
            good.replace(rev, &"0".repeat(40)),
            good.to_uppercase(),
            good.replace('!', ""),
            good + "\nignored",
        ] {
            assert!(Build::parse(&bad).is_none());
        }
    }
}
