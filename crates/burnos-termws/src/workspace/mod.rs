//! Project-workspace discovery, voice-alias disambiguation, native directory
//! identity pinning, strict path containment, and workspace-bound command
//! context construction.

pub mod context;
pub mod identity;
pub mod registry;

pub use registry::{PinnedWorkspace, WorkspaceRegistry};

#[cfg(test)]
pub(crate) mod test_support {
    use std::{
        env, fs,
        path::{Path, PathBuf},
        process,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

    /// Pure-std RAII temporary directory isolated under `TMPDIR` / `temp_dir()`.
    pub(crate) struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        pub(crate) fn new(prefix: &str) -> Self {
            let base = env::temp_dir();
            let pid = process::id();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            for _ in 0..64 {
                let seq = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
                let candidate = base.join(format!("burnos-termws-ut-{prefix}-{pid}-{nanos}-{seq}"));
                if fs::create_dir(&candidate).is_ok() {
                    let canonical = fs::canonicalize(&candidate).unwrap_or(candidate);
                    return Self { path: canonical };
                }
            }
            panic!(
                "failed to allocate unique temp dir under {}",
                base.display()
            );
        }

        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}
