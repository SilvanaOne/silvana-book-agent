//! Process allocator configuration and periodic heap trimming.
//!
//! On `linux-gnu`, glibc's `ptmalloc2` defaults to up to `8 * num_cpus` 64 MiB
//! arenas and retains freed interior pages across async worker threads unless
//! trimmed. Capping default arenas to 2 and calling `malloc_trim(0)` after
//! startup restore and during periodic housekeeping releases unused dirty
//! pages back to the kernel without external C allocator dependencies.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code, reason = "two calls of glibc: each block says why it is sound")]
mod sys {
    use core::ffi::c_int;

    /// glibc `<malloc.h>` `M_ARENA_MAX`.
    const M_ARENA_MAX: c_int = -8;
    /// Matches `DEFAULT_WORKER_THREADS = 2`.
    const DEFAULT_ARENA_MAX: c_int = 2;

    unsafe extern "C" {
        fn mallopt(param: c_int, value: c_int) -> c_int;
        fn malloc_trim(pad: usize) -> c_int;
    }

    pub(super) fn configure() {
        if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
            // SAFETY: called once at the start of `main` before threads are spawned;
            // `M_ARENA_MAX` (-8) with positive arena cap 2 is a valid glibc `mallopt` call.
            unsafe {
                let _ = mallopt(M_ARENA_MAX, DEFAULT_ARENA_MAX);
            }
        }
    }

    pub(super) fn trim() {
        // SAFETY: `malloc_trim(0)` is thread-safe in glibc (acquires per-arena locks
        // internally and advises the kernel via `MADV_DONTNEED` on free page runs).
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
mod sys {
    pub(super) fn configure() {}
    pub(super) fn trim() {}
}

/// Cap glibc arenas to 2 when `MALLOC_ARENA_MAX` is unset. Call at the start of `main`.
pub fn configure_allocator() {
    sys::configure();
}

/// Return unused free heap pages to the OS on `linux-gnu` (`malloc_trim(0)`).
pub fn trim_allocator() {
    sys::trim();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configure_and_trim_allocator_are_safe() {
        configure_allocator();
        let mut chunks: Vec<Vec<u8>> = (0..16).map(|_| vec![0xAB; 256 * 1024]).collect();
        assert_eq!(chunks.len(), 16);
        chunks.clear();
        drop(chunks);
        trim_allocator();
    }
}
