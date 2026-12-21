//! The native text selection is in UTF-16 units. Bind the pending turn to
//! those indices without querying the field value or the selected text.
use super::{CFGetTypeID, Owned, Ref};
use std::ffi::c_void;
const CF_RANGE: u32 = 4;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetType(value: Ref) -> u32;
    fn AXValueGetValue(value: Ref, kind: u32, result: *mut c_void) -> u8;
}

#[repr(C)]
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
pub(super) struct Selection {
    pub location: isize,
    pub length: isize,
}

impl Selection {
    pub fn end_after(self, text: &str) -> Option<Self> {
        let offset = isize::try_from(text.encode_utf16().count()).ok()?;
        Some(Self {
            location: self.location.checked_add(offset)?,
            length: 0,
        })
    }

    fn from_value(value: &Owned) -> Option<Self> {
        let mut range = Self::default();
        // SAFETY: only a CFRange AXValue can initialize the two signed
        // CFIndex fields. Refuse kCFNotFound, invalid or overflowing ranges.
        unsafe {
            if CFGetTypeID(value.0) != AXValueGetTypeID()
                || AXValueGetType(value.0) != CF_RANGE
                || AXValueGetValue(value.0, CF_RANGE, std::ptr::from_mut(&mut range).cast()) == 0
                || range.location < 0
                || range.length < 0
            {
                return None;
            }
        }
        range.location.checked_add(range.length)?;
        Some(range)
    }
}
impl Owned {
    pub(super) fn bounds(&self) -> Option<crate::desktop::Bounds> {
        let pair = |attr: &str, kind| -> Option<[f64; 2]> {
            let value = self.value(attr)?;
            let mut xy = [0.0f64; 2];
            // SAFETY: kAXValueCGPointType (1) and kAXValueCGSizeType (2)
            // are two CGFloat doubles on 64-bit Mac. Check both types.
            unsafe {
                if CFGetTypeID(value.0) != AXValueGetTypeID()
                    || AXValueGetType(value.0) != kind
                    || AXValueGetValue(value.0, kind, xy.as_mut_ptr().cast()) == 0
                {
                    return None;
                }
            }
            xy.iter().all(|v| v.is_finite()).then_some(xy)
        };
        let [x, y] = pair("AXPosition", 1)?;
        let [w, h] = pair("AXSize", 2)?;
        crate::desktop::Bounds::checked(
            x.round() as i32,
            y.round() as i32,
            w.round() as i32,
            h.round() as i32,
        )
    }
    pub(super) fn selection(&self) -> Option<Selection> {
        Selection::from_value(&self.value("AXSelectedTextRange")?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Result;
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXValueCreate(kind: u32, range: Ref) -> Ref;
    }
    #[test]
    fn native_ranges_are_checked_and_count_utf16_units() -> Result<()> {
        for (location, length, ok) in [
            (1, 2, true),
            (0, 0, true),
            (-1, 0, false),
            (5, -1, false),
            (isize::MAX, 1, false),
        ] {
            let range = Selection { location, length };
            // SAFETY: the wrapper copies the contents of this CFRange.
            let handle =
                Owned::new(unsafe { AXValueCreate(CF_RANGE, std::ptr::from_ref(&range).cast()) })?;
            assert_eq!(Selection::from_value(&handle), ok.then_some(range));
        }
        assert_eq!(
            Selection {
                location: 1,
                length: 2
            }
            .end_after("🎙é"),
            Some(Selection {
                location: 4,
                length: 0
            })
        );
        assert_eq!(
            Selection {
                location: isize::MAX,
                length: 0
            }
            .end_after("x"),
            None
        );
        Ok(())
    }
}
