//! Which import libraries are the C and C++ runtimes.
//!
//! WIE implements none of them: they are Wine's PE DLLs, fetched into a cache on
//! first use and seeded into each bottle's `System32`.

/// The runtime DLLs by name, beyond the `api-ms-win-crt-*` sets.
const CRT_LIBRARIES: &[&str] = &[
    "ucrtbase.dll",
    "msvcrt.dll",
    "msvcr71.dll",
    "msvcp71.dll",
    "msvcr100.dll",
    "msvcp100.dll",
    "msvcr110.dll",
    "msvcp110.dll",
    "msvcr120.dll",
    "msvcp120.dll",
    "msvcr140.dll",
    "msvcp140.dll",
];

/// True for a C or C++ runtime library, API sets included.
#[must_use]
pub fn is_ucrt_library(library: &str) -> bool {
    const API_SET: &str = "api-ms-win-crt-";
    library
        .get(..API_SET.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(API_SET))
        || CRT_LIBRARIES
            .iter()
            .any(|name| library.eq_ignore_ascii_case(name))
}
