//! Limits of the host process, and the name of its machine.

/// `OPEN_MAX` of `<sys/syslimits.h>`: above it the kernel refuses the call when
/// the hard limit is "unlimited", which it is by default.
const OPEN_MAX: libc::rlim_t = 10_240;

/// Let this process open as many files as the host allows.
///
/// Every guest file handle keeps its host file open, and macOS starts a program
/// with room for 256.
#[expect(unsafe_code, reason = "the limit is only reachable through libc")]
pub fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid `rlimit` for the call to fill in.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return;
    }
    let wanted = limit.rlim_max.min(OPEN_MAX);
    if limit.rlim_cur >= wanted {
        return;
    }
    limit.rlim_cur = wanted;
    // SAFETY: `limit` is a valid `rlimit` that the call only reads.
    let raised = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } == 0;
    if !raised {
        tracing::warn!(wanted, "could not raise the open file limit");
    }
}

/// The host name, as `hostname` prints it.
#[must_use]
#[expect(unsafe_code, reason = "the name is only reachable through libc")]
pub fn host_name() -> Option<String> {
    let mut name = [0_u8; 256];
    // SAFETY: the call writes at most `len` bytes of `name`, whose last byte is
    // left out and stays the terminator.
    let result = unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) };
    let name = std::ffi::CStr::from_bytes_until_nul(&name).ok()?;
    let name = name.to_str().ok()?.trim();
    (result == 0 && !name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_host_has_a_name() {
        assert!(super::host_name().is_some_and(|name| !name.contains('\0')));
    }
}
