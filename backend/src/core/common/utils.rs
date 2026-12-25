/// Release memory to the OS (Linux only)
///
/// This function calls `malloc_trim(0)` to release free memory back to the OS.
/// This is useful for long-running processes that allocate and free large amounts of memory,
/// as the glibc allocator may hold onto memory for reuse.
pub fn release_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

/// Trim after the scan future and its buffers have actually been dropped.
pub fn release_memory_after_work() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        static PENDING: AtomicBool = AtomicBool::new(false);
        if !PENDING.swap(true, Ordering::AcqRel) {
            tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let _ = tokio::task::spawn_blocking(release_memory).await;
                PENDING.store(false, Ordering::Release);
            });
        }
    }
}
