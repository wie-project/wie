//! Compiled shaders kept between runs.
//!
//! Engines compile the same HLSL at every start. A file is named after the
//! SHA-256 of everything the result depends on, so it never goes stale: another
//! source, option or compiler has another name.

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use sha2::{Digest, Sha256};

/// Largest container kept.
const MOST_BYTES: usize = 16 << 20;
/// What a compiled shader starts with, and where its header has its size.
const MAGIC: &[u8] = b"DXBC";
const SIZE_AT: std::ops::Range<usize> = 24..28;
/// Bytes to read before the size is known.
pub(super) const HEADER_BYTES: usize = SIZE_AT.end;

/// The directory, once [`keep_in`] named one.
static DIRECTORY: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Use and add to the shaders in `dir`. Without this call each one is compiled.
pub fn keep_in(dir: PathBuf) {
    *DIRECTORY.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
}

fn directory() -> Option<PathBuf> {
    DIRECTORY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Whether shaders are kept at all.
pub(super) fn is_on() -> bool {
    directory().is_some()
}

/// The name of the result that `parts` lead to.
pub(super) fn name_of<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        // With its length, a part cannot run into the next one.
        hash.update(part.len().to_le_bytes());
        hash.update(part);
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The size a container's header gives, for one that can be kept.
pub(super) fn size_of(header: &[u8]) -> Option<usize> {
    let size = header.get(SIZE_AT)?.try_into().ok()?;
    let size = usize::try_from(u32::from_le_bytes(size)).ok()?;
    (header.starts_with(MAGIC) && (HEADER_BYTES..=MOST_BYTES).contains(&size)).then_some(size)
}

/// The shader kept under `name`.
pub(super) fn find(name: &str) -> Option<Vec<u8>> {
    let path = directory()?.join(name).with_extension("dxbc");
    let shader = std::fs::read(path).ok()?;
    (size_of(&shader) == Some(shader.len())).then_some(shader)
}

/// Keep `shader` under `name`.
pub(super) fn keep(name: &str, shader: &[u8]) {
    let Some(path) = directory().map(|dir| dir.join(name)) else {
        return;
    };
    // Another process may write the same shader: each has its own file, and a
    // rename never shows half of one.
    let partial = path.with_extension(format!("{}.tmp", std::process::id()));
    let kept = std::fs::write(&partial, shader)
        .and_then(|()| std::fs::rename(&partial, path.with_extension("dxbc")));
    if let Err(error) = kept {
        tracing::debug!("shader not kept at {}: {error}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::{HEADER_BYTES, find, keep, keep_in, name_of, size_of};

    #[test]
    fn a_shader_comes_back_whole_or_not_at_all() {
        let dir = std::env::temp_dir().join(format!("wie-kept-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("directory");
        keep_in(dir.clone());
        let mut shader = b"DXBC".to_vec();
        shader.resize(HEADER_BYTES + 12, 7);
        shader[24..28].copy_from_slice(&40_u32.to_le_bytes());
        assert_eq!(size_of(&shader), Some(40));

        let name = name_of([b"source".as_slice(), b"main"]);
        assert_ne!(name, name_of([b"sourcem".as_slice(), b"ain"]));
        assert_eq!(find(&name), None);
        keep(&name, &shader);
        assert_eq!(find(&name), Some(shader.clone()));
        keep(&name, &shader[..30]);
        assert_eq!(find(&name), None, "a cut file is not a shader");
        std::fs::remove_dir_all(dir).expect("clean up");
    }
}
