//! The native text selection is in UTF-16 units. Bind the pending turn to
//! those indices without querying the field value or the selected text.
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
}
