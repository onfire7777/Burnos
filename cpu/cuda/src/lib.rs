//! CPU-only Frink capability boundary. No CUDA driver or source is linked.
#![deny(unsafe_op_in_unsafe_fn)]
pub mod matvec_kinds {
    pub fn kind_by_name(_: &str) -> Option<()> {
        None
    }
}

pub use matvec_kinds as get_rows;
pub use matvec_kinds as mul_mm;

/// Zero GPU capacity forces Frink to budget against the host.
#[derive(Default)]
pub struct HardwareProfile {
    pub cuda_available: bool,
    pub cuda_device_count: usize,
    pub cuda_device_name: Option<String>,
    pub cuda_vram_total_bytes: u64,
    pub cuda_vram_free_bytes: u64,
    pub host_ram_total_bytes: u64,
}

impl HardwareProfile {
    pub fn detect() -> Self {
        Self {
            host_ram_total_bytes: physical_memory(),
            ..Self::default()
        }
    }
}

#[cfg(target_os = "macos")]
fn physical_memory() -> u64 {
    let mut bytes = 0_u64;
    let mut len = size_of::<u64>();
    // SAFETY: This is a read-only query. oldp points to len bytes and the
    // NUL-terminated name and both writable outputs live through the call.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            std::ptr::from_mut(&mut bytes).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status == 0 && len == size_of::<u64>() {
        bytes
    } else {
        0
    }
}

#[cfg(windows)]
fn physical_memory() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: status has the exact Win32 layout with dwLength initialized.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        0
    } else {
        status.ullTotalPhys
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn physical_memory() -> u64 {
    0
} // Frink's unknown-memory sentinel.

#[test]
fn host_budget_without_cuda() {
    let profile = HardwareProfile::detect();
    assert!(!profile.cuda_available);
    assert_eq!(profile.cuda_device_count, 0);
    assert_eq!(profile.cuda_vram_total_bytes, 0);
    assert_eq!(profile.cuda_vram_free_bytes, 0);
    assert!(profile.cuda_device_name.is_none());
    #[cfg(any(target_os = "macos", windows))]
    assert!(profile.host_ram_total_bytes > 0);
    assert!(matvec_kinds::kind_by_name("Q4_K").is_none());
    assert!(get_rows::kind_by_name("Q8_0").is_none());
    assert!(mul_mm::kind_by_name("Q5_0").is_none());
}
