//! Choose a bounded cache before Frink reads its process-wide settings.
//! The quantized kernels need the entire working set. A least-recently-used
//! cache that is just too small can repack every matrix on every token.

const MIB: u64 = 1024 * 1024;
const BUILTIN: u64 = 512 * MIB;

fn budget(available: Option<u64>) -> u64 {
    // These are ceilings, not reservations. Leave at least two GiB outside
    // this cache for speech models, the mapped decoder, KV rows and the OS.
    let free = available.unwrap_or(0) / MIB;
    let mib = match free {
        0..2560 => 0,
        2560..4096 => 512,
        4096..7168 => 1536,
        7168..10240 => 3072,
        _ => 5120,
    };
    mib * MIB
}

#[cfg(target_os = "macos")]
fn available_bytes() -> Option<u64> {
    use libc::{HOST_VM_INFO64, HOST_VM_INFO64_COUNT, KERN_SUCCESS};
    unsafe extern "C" {
        fn mach_host_self() -> libc::mach_port_t;
        static mach_task_self_: libc::mach_port_t;
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }
    // SAFETY: The Mach flavor and count match the writable statistics
    // structure. Release the host send right exactly once on either result.
    unsafe {
        let mut info = std::mem::zeroed::<libc::vm_statistics64>();
        let mut count = HOST_VM_INFO64_COUNT;
        let host = mach_host_self();
        if host == 0 {
            return None;
        }
        let status =
            libc::host_statistics64(host, HOST_VM_INFO64, (&raw mut info).cast(), &mut count);
        mach_port_deallocate(mach_task_self_, host);
        // Different kernel revisions return different lengths. Only the
        // first three natural_t fields are needed (free, active, inactive).
        if status != KERN_SUCCESS || count < 3 {
            return None;
        }
        // Match the free + inactive accounting of Frink's vm_stat parser
        // without starting a command or parsing localized output.
        let pages = u64::from(info.free_count) + u64::from(info.inactive_count);
        pages.checked_mul(libc::vm_page_size as u64)
    }
}

#[cfg(windows)]
fn available_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: Windows receives a writable, correctly sized MEMORYSTATUSEX.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullAvailPhys)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn available_bytes() -> Option<u64> {
    None
}

/// Configure the resident CPU decoder. Explicit developer settings win.
///
/// # Safety
/// Call once at program entry while single-threaded. Frink reads its
/// environment once and retains the resulting configuration until exit.
pub unsafe fn initialize_cpu() {
    const CACHE: &str = "FRINK_REPACK_CACHE_BYTES";
    let bytes = if let Some(value) = std::env::var_os(CACHE) {
        value
            .to_str()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    } else {
        let bytes = budget(available_bytes());
        // SAFETY: The caller guarantees single-threaded startup.
        unsafe { std::env::set_var(CACHE, bytes.to_string()) };
        bytes
    };
    if bytes >= BUILTIN {
        // SAFETY: As above. The helper honors FRINK_CPU_INT_DOT=0.
        unsafe { frink_inference::core::weight_matrix::default_cpu_int_dot_on() };
    }
    frink_inference::core::threads::init_cpu_pool();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_is_bounded_and_small_hosts_keep_the_reference_path() {
        assert_eq!(budget(None), 0);
        assert_eq!(budget(Some(2559 * MIB)), 0);
        assert_eq!(budget(Some(2560 * MIB)), BUILTIN);
        assert!(budget(Some(2560 * MIB)) >= 522_640_096);
        assert!(budget(Some(4096 * MIB)) >= 1_359_279_776);
        for mib in 0..32768 {
            let cap = budget(Some(mib * MIB));
            assert!(cap <= 5120 * MIB && cap <= (mib * MIB).saturating_sub(2048 * MIB));
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn host_reports_available_physical_memory() {
        assert!(available_bytes().is_some_and(|n| n > 0));
    }
}
