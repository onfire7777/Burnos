//! CPU-only target. No shader implementations exist.
#![forbid(unsafe_code)]
pub mod shaders {
    pub struct MatvecShader {
        pub kind: &'static str,
        pub block_elems: usize,
    }
    pub fn matvec_shader(_: &str) -> Option<&'static MatvecShader> {
        None
    }
}

#[test]
fn no_vulkan_kernels() {
    assert!(shaders::matvec_shader("Q8_0").is_none());
    assert!(shaders::matvec_shader("Q4_K").is_none());
}
