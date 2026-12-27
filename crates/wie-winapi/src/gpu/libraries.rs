//! Metal libraries, compiled before the draw that needs them.
//!
//! Metal takes tens of milliseconds for a new shader. A guest creates its
//! shaders well before it draws with them, so compilation starts there, on a few
//! threads of its own. A draw that comes first compiles its shader itself
//! instead of waiting for the queue, and waits only for one that is under way.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};

use safe_metal::library::{CompileOptions, LanguageVersion, Library};

/// Threads that compile. Metal's compiler gains nothing from many more.
const COMPILERS: usize = 4;

type Compiled = Arc<OnceLock<Result<Arc<Library>, String>>>;

/// Every library asked for, by its source.
/// shortcut: kept for the process, evict once a guest makes shaders without end.
static LIBRARIES: LazyLock<Mutex<HashMap<Arc<str>, Compiled>>> = LazyLock::new(Mutex::default);

/// The libraries to compile early.
static QUEUE: LazyLock<Sender<(Arc<str>, Compiled)>> = LazyLock::new(|| {
    let (sender, receiver) = channel();
    let receiver = Arc::new(Mutex::new(receiver));
    for index in 0..COMPILERS {
        let receiver = Arc::clone(&receiver);
        let spawned = std::thread::Builder::new()
            .name(format!("wie-shader-{index}"))
            .spawn(move || compile_all(&receiver));
        if let Err(error) = spawned {
            tracing::warn!("no shader compiler thread: {error}");
        }
    }
    sender
});

fn compile_all(queue: &Mutex<Receiver<(Arc<str>, Compiled)>>) {
    loop {
        let next = queue.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok((source, slot)) = next else {
            return;
        };
        let _ready = slot.get_or_init(|| compile(&source));
    }
}

fn compile(source: &str) -> Result<Arc<Library>, String> {
    let gpu = super::shared_gpu().ok_or("no GPU device")?;
    // naga says on the first line what it wrote for.
    let version = if source.starts_with("// language: metal3.1") {
        LanguageVersion::Msl3_1
    } else {
        LanguageVersion::default()
    };
    // Vulkan and OpenGL shaders count on infinities, NaN and the order they
    // compute in, which fast math gives up.
    let from_naga = source.starts_with("// language: metal");
    let options = CompileOptions::default()
        .language_version(version)
        .fast_math(!from_naga);
    Library::from_source(gpu.device(), source, &options)
        .map(Arc::new)
        .map_err(|error| error.to_string())
}

/// The slot of `source`, and whether it is new.
fn slot(source: &str) -> (Compiled, Option<Arc<str>>) {
    let mut libraries = LIBRARIES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(slot) = libraries.get(source) {
        return (Arc::clone(slot), None);
    }
    let source: Arc<str> = Arc::from(source);
    let slot = Compiled::default();
    libraries.insert(Arc::clone(&source), Arc::clone(&slot));
    (slot, Some(source))
}

/// Start compiling `source`, which a draw will probably need.
pub(crate) fn prepare(source: &str) {
    if super::shared_gpu().is_none() {
        return;
    }
    if let (slot, Some(source)) = slot(source) {
        // Without a thread to take it, the draw compiles it.
        let _queued = QUEUE.send((source, slot));
    }
}

/// The library of `source`, compiled now if it is not yet.
pub(crate) fn library(source: &str) -> Result<Arc<Library>, String> {
    slot(source).0.get_or_init(|| compile(source)).clone()
}

#[cfg(test)]
mod tests {
    use super::{library, prepare};

    #[test]
    fn a_prepared_library_is_the_one_a_draw_gets() {
        if crate::gpu::shared_gpu().is_none() {
            return;
        }
        let source = "#include <metal_stdlib>\nkernel void prepared_once() {}\n";
        prepare(source);
        let first = library(source).expect("a library");
        let second = library(source).expect("a library");
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert!(library("not metal").is_err());
    }
}
