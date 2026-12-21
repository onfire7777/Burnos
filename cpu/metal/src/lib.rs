//! CPU-only target. No shader implementations exist.
#![forbid(unsafe_code)]
#[derive(Default)]
pub struct MetalProfile {
    pub available: bool,
    pub device_name: Option<String>,
    pub recommended_working_set_bytes: u64,
}
impl MetalProfile {
    pub fn detect() -> Self {
        Self::default()
    }
}
pub mod embd_kinds {
    pub enum EmbdKind {}
    impl EmbdKind {
        pub fn from_kind_name(_: &str) -> Option<Self> {
            None
        }
    }
}

#[test]
fn no_metal_device_or_kernel() {
    let profile = MetalProfile::detect();
    assert!(!profile.available);
    assert_eq!(profile.recommended_working_set_bytes, 0);
    assert!(profile.device_name.is_none());
    assert!(embd_kinds::EmbdKind::from_kind_name("Q4_K").is_none());
}
