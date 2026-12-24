//! Bounded macOS Accessibility queries. No UI or screen data is read on launch.
//! Desktop owns approvals. Discard observations after each action, including
//! unconfirmed delivery; never retry a mutation based on a timeout.
#[cfg(debug_assertions)]
use crate::desktop::{Backend, Command, Proposal, Target};
use crate::{Result, tools::normal};
#[cfg(debug_assertions)]
use live::key;
#[cfg(debug_assertions)]
use objc2_foundation::NSString;
#[cfg(debug_assertions)]
mod fixture;
#[cfg(debug_assertions)]
pub use fixture::test_local_controls;
mod adapter;
mod error;
mod provider;
mod types;
pub use adapter::MacAxAdapter;
pub use error::*;
pub use provider::*;
pub use types::*;

mod backend;
mod grid;
mod live;
mod selection;
pub use backend::Native;
pub use live::{LiveAxProvider, LiveElement, open_accessibility_settings, request_access, trusted};
fn protected(role: &str, subrole: &str) -> bool {
    [role, subrole].iter().any(|value| {
        let name = value.to_ascii_lowercase();
        name.contains("secure") || name.contains("password")
    })
}

fn checked_control<T>(
    old: &[(String, T)],
    new: &[(String, T)],
    label: &str,
    selected: Option<usize>,
    same: impl Fn(&T, &T) -> bool,
) -> Result<usize> {
    let changed = "The control changed. No click sent.";
    if let Some(index) = selected {
        if new.get(index).is_none_or(|(s, _)| normal(s) != label)
            || old.len() != new.len()
            || !old
                .iter()
                .zip(new)
                .all(|((a, x), (b, y))| a == b && same(x, y))
        {
            return Err(changed.into());
        }
        return Ok(index);
    }
    let unique = |list: &[(String, T)]| {
        let mut results = list
            .iter()
            .enumerate()
            .filter(|(_, (s, _))| normal(s) == label);
        let (first, _) = results.next()?;
        results.next().is_none().then_some(first)
    };
    let a = unique(old).ok_or(changed)?;
    let b = unique(new).ok_or(changed)?;
    if old[a].0 != new[b].0 || !same(&old[a].1, &new[b].1) {
        return Err(changed.into());
    }
    Ok(b)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identical_titles_cannot_retarget_an_approved_press() {
        let old = [
            ("A".to_string(), 1),
            ("B".to_string(), 2),
            ("A".to_string(), 3),
        ];
        let mut new = old.clone();
        assert_eq!(
            checked_control(&old, &new, "a", Some(2), PartialEq::eq).unwrap(),
            2
        );
        assert!(checked_control(&old, &new, "a", None, PartialEq::eq).is_err());
        new.swap(0, 2);
        assert!(checked_control(&old, &new, "a", Some(2), PartialEq::eq).is_err());
        assert_eq!(
            checked_control(&old, &new, "b", None, PartialEq::eq).unwrap(),
            1
        );
        new[1].1 = 4;
        assert!(checked_control(&old, &new, "b", None, PartialEq::eq).is_err());
        assert!(checked_control(&old, &old[..1], "a", Some(0), PartialEq::eq).is_err());
    }
}
