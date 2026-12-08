//! Shader libraries compiled from Metal shading-language source.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSDictionary, NSObject, NSString};
use objc2_metal::{
    MTLCompileOptions, MTLDevice, MTLFunction, MTLFunctionType, MTLLanguageVersion, MTLLibrary,
    MTLMathMode,
};

use crate::device::Device;
use crate::error::{Error, Result};

/// A compiled shader library.
pub struct Library {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLLibrary>>,
}

/// One entry point of a [`Library`].
#[derive(Clone)]
pub struct Function {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLFunction>>,
}

#[expect(
    unsafe_code,
    reason = "Metal objects' documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: `Library` is documented as safe to use from multiple threads (Apple's
// Metal *Threading* guidance: only an encoder belongs to the thread recording
// it). The wrapper owns one immutable retained reference and no interior
// mutability, so both moving it across threads and sharing `&self` are
// race-free. What is not granted is concurrent *recording*: the encoder that
// uses it is single-threaded by construction.
unsafe impl Send for Library {}

#[expect(
    unsafe_code,
    reason = "Metal objects' documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: as above — every public method takes `&self` and reads immutable
// state; no method mutates through a shared borrow.
unsafe impl Sync for Library {}

#[expect(
    unsafe_code,
    reason = "Metal objects' documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: `Function` is documented as safe to use from multiple threads (Apple's
// Metal *Threading* guidance: only an encoder belongs to the thread recording
// it). The wrapper owns one immutable retained reference and no interior
// mutability, so both moving it across threads and sharing `&self` are
// race-free. What is not granted is concurrent *recording*: the encoder that
// uses it is single-threaded by construction.
unsafe impl Send for Function {}

#[expect(
    unsafe_code,
    reason = "Metal objects' documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: as above — every public method takes `&self` and reads immutable
// state; no method mutates through a shared borrow.
unsafe impl Sync for Function {}

impl Library {
    /// Compile `msl` for `device`.
    ///
    /// The source is handed to Metal's own compiler, so a rejected program is
    /// reported as [`Error::Compile`] carrying Metal's diagnostic text
    /// (including the offending source line).
    pub fn from_source(device: &Device, msl: &str, options: &CompileOptions) -> Result<Self> {
        if msl.trim().is_empty() {
            return Err(Error::InvalidArgument("empty shader source"));
        }
        let source = NSString::from_str(msl);
        let options = options.to_mtl();
        device
            .raw()
            .newLibraryWithSource_options_error(&source, Some(&*options))
            .map(|raw| Self { raw })
            .map_err(compile_error)
    }

    /// Look up an entry point by name.
    ///
    /// Names come from the shading language, so they are compared as UTF-8
    /// strings; a name that is not in the library is [`Error::MissingFunction`]
    /// carrying that name rather than a Metal assertion.
    pub fn function(&self, name: &str) -> Result<Function> {
        if name.is_empty() {
            return Err(Error::InvalidArgument("empty shader function name"));
        }
        let key = NSString::from_str(name);
        self.raw
            .newFunctionWithName(&key)
            .map(|raw| Function { raw })
            .ok_or_else(|| Error::MissingFunction(name.to_string()))
    }

    /// Every entry point name in the library, in Metal's order.
    pub fn function_names(&self) -> Vec<String> {
        self.raw
            .functionNames()
            .iter()
            .map(|name| name.to_string())
            .collect()
    }
}

impl Function {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLFunction> {
        &self.raw
    }

    /// The entry point's name in the shading language.
    pub fn name(&self) -> String {
        self.raw.name().to_string()
    }

    /// Whether this is a vertex, fragment or kernel entry point.
    pub fn kind(&self) -> FunctionKind {
        let kind = self.raw.functionType();
        if kind == MTLFunctionType::Vertex {
            FunctionKind::Vertex
        } else if kind == MTLFunctionType::Fragment {
            FunctionKind::Fragment
        } else if kind == MTLFunctionType::Kernel {
            FunctionKind::Kernel
        } else {
            FunctionKind::Other
        }
    }
}

impl std::fmt::Debug for Library {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Library")
            .field("functions", &self.function_names())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Function {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Function")
            .field("name", &self.name())
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}

/// What kind of entry point a [`Function`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FunctionKind {
    /// Runs once per vertex, and is the only kind a render pipeline accepts as
    /// its `vertex_function`.
    Vertex,
    /// Runs once per covered fragment.
    Fragment,
    /// A compute kernel; not usable by a render pipeline.
    Kernel,
    /// A mesh, object, visible or intersection function.
    Other,
}

/// Metal shading-language version to compile against.
///
/// Apple Silicon Macs support MSL 3.0 and later on every chip, so
/// [`LanguageVersion::Msl3_0`] is the default and the version this crate's own
/// shaders are written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum LanguageVersion {
    /// MSL 1.2.
    Msl1_2,
    /// MSL 2.0.
    Msl2_0,
    /// MSL 2.1.
    Msl2_1,
    /// MSL 2.2.
    Msl2_2,
    /// MSL 2.3.
    Msl2_3,
    /// MSL 2.4.
    Msl2_4,
    /// MSL 3.0, the default.
    #[default]
    Msl3_0,
    /// MSL 3.1.
    Msl3_1,
    /// MSL 3.2.
    Msl3_2,
    /// MSL 4.0.
    Msl4_0,
}

impl LanguageVersion {
    /// The matching Metal version constant.
    pub(crate) fn to_mtl(self) -> MTLLanguageVersion {
        match self {
            Self::Msl1_2 => MTLLanguageVersion::Version1_2,
            Self::Msl2_0 => MTLLanguageVersion::Version2_0,
            Self::Msl2_1 => MTLLanguageVersion::Version2_1,
            Self::Msl2_2 => MTLLanguageVersion::Version2_2,
            Self::Msl2_3 => MTLLanguageVersion::Version2_3,
            Self::Msl2_4 => MTLLanguageVersion::Version2_4,
            Self::Msl3_0 => MTLLanguageVersion::Version3_0,
            Self::Msl3_1 => MTLLanguageVersion::Version3_1,
            Self::Msl3_2 => MTLLanguageVersion::Version3_2,
            Self::Msl4_0 => MTLLanguageVersion::Version4_0,
        }
    }
}

/// How [`Library::from_source`] compiles its source.
///
/// Cheap to clone and to keep around: the Metal object is built per compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileOptions {
    language_version: LanguageVersion,
    fast_math: bool,
    macros: Vec<(String, String)>,
}

impl Default for CompileOptions {
    /// MSL 3.0 with fast math, matching Metal's own defaults.
    fn default() -> Self {
        Self {
            language_version: LanguageVersion::default(),
            fast_math: true,
            macros: Vec::new(),
        }
    }
}

impl CompileOptions {
    /// MSL 3.0 with fast math and no preprocessor macros.
    pub fn new() -> Self {
        Self::default()
    }

    /// Compile against a specific shading-language version.
    pub fn language_version(mut self, version: LanguageVersion) -> Self {
        self.language_version = version;
        self
    }

    /// Allow floating-point optimisations that may violate IEEE 754.
    ///
    /// On enables `metal::fast` math intrinsics, off selects the `precise`
    /// ones. It is on by default, as in Metal.
    pub fn fast_math(mut self, fast_math: bool) -> Self {
        self.fast_math = fast_math;
        self
    }

    /// Define a preprocessor macro for the source being compiled.
    ///
    /// A repeat of an earlier name keeps the last value.
    pub fn define(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let name = name.into();
        let value = value.into();
        self.macros.retain(|(existing, _)| *existing != name);
        self.macros.push((name, value));
        self
    }

    /// The shading-language version these options select.
    pub fn language(&self) -> LanguageVersion {
        self.language_version
    }

    /// Whether fast math is enabled.
    pub fn is_fast_math(&self) -> bool {
        self.fast_math
    }

    /// The preprocessor macros, in the order they were defined.
    pub fn macros(&self) -> &[(String, String)] {
        &self.macros
    }

    /// Build the Metal options object this describes.
    #[expect(
        unsafe_code,
        reason = "MTLCompileOptions::setPreprocessorMacros: is objc2's generic-typed setter"
    )]
    fn to_mtl(&self) -> Retained<MTLCompileOptions> {
        let options = MTLCompileOptions::new();
        options.setLanguageVersion(self.language_version.to_mtl());
        options.setMathMode(if self.fast_math {
            MTLMathMode::Fast
        } else {
            MTLMathMode::Safe
        });
        if !self.macros.is_empty() {
            let macros = macros_dictionary(&self.macros);
            // SAFETY: the dictionary holds NSString keys and NSString values,
            // which is exactly the key/value typing this setter requires; the
            // keys arrive through `NSDictionary` so the compiler copies them.
            unsafe { options.setPreprocessorMacros(Some(&macros)) };
        }
        options
    }
}

/// A `{name: value}` dictionary of string macros, as the compiler expects.
fn macros_dictionary(macros: &[(String, String)]) -> Retained<NSDictionary<NSString, NSObject>> {
    let keys: Vec<Retained<NSString>> = macros
        .iter()
        .map(|(name, _)| NSString::from_str(name))
        .collect();
    let values: Vec<Retained<NSObject>> = macros
        .iter()
        .map(|(_, value)| NSString::from_str(value).into_super())
        .collect();
    let key_refs: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
    // Balanced with `key_refs` by construction: one value per macro.
    NSDictionary::from_retained_objects(&key_refs, &values)
}

/// Wrap Metal's diagnostic text so the caller sees the compiler's own wording.
fn compile_error(error: Retained<objc2_foundation::NSError>) -> Error {
    let log = error.localizedDescription().to_string();
    if log.trim().is_empty() {
        Error::Creation("shader library")
    } else {
        Error::Compile(log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VertexIn {
    float4 position [[attribute(0)]];
    float4 color [[attribute(1)]];
};

struct VertexOut {
    float4 position [[position]];
    float4 color;
};

vertex VertexOut vertex_entry(VertexIn in [[stage_in]]) {
    VertexOut out;
    out.position = in.position;
    out.color = in.color;
    return out;
}

fragment float4 fragment_entry(VertexOut in [[stage_in]]) {
    return in.color;
}
"#;

    /// Returns `None` instead of failing when the host has no Metal device.
    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    fn compile(source: &str, options: &CompileOptions) -> Option<Library> {
        let device = device()?;
        Some(Library::from_source(&device, source, options).expect("valid MSL should compile"))
    }

    #[test]
    fn compiles_vertex_and_fragment_entry_points() {
        let Some(library) = compile(SOURCE, &CompileOptions::default()) else {
            return;
        };

        let vertex = library
            .function("vertex_entry")
            .expect("vertex entry point");
        assert_eq!(vertex.kind(), FunctionKind::Vertex);
        assert_eq!(vertex.name(), "vertex_entry");

        let fragment = library
            .function("fragment_entry")
            .expect("fragment entry point");
        assert_eq!(fragment.kind(), FunctionKind::Fragment);

        let names = library.function_names();
        assert!(names.iter().any(|name| name == "vertex_entry"));
        assert!(names.iter().any(|name| name == "fragment_entry"));
    }

    #[test]
    fn honour_requested_language_version() {
        // The point is that the version reaches the compiler at all.
        let options = CompileOptions::new()
            .language_version(LanguageVersion::Msl2_0)
            .fast_math(false);
        assert_eq!(options.language(), LanguageVersion::Msl2_0);
        let Some(library) = compile(SOURCE, &options) else {
            return;
        };
        assert!(library.function("vertex_entry").is_ok());
    }

    #[test]
    fn preprocessor_macros_reach_the_compiler() {
        let source = r#"
#if defined(WANT_BLUE) && WANT_BLUE
fragment float4 frag() { return float4(0.0, 0.0, 1.0, 1.0); }
#else
#error WANT_BLUE is not defined
#endif
"#;

        let Some(device) = device() else {
            return;
        };
        let options = CompileOptions::new().define("WANT_BLUE", "1");
        assert_eq!(options.macros().len(), 1);

        let library = Library::from_source(&device, source, &options).expect("macro is defined");
        let function = library.function("frag").expect("fragment entry point");
        assert_eq!(function.kind(), FunctionKind::Fragment);

        // The same source without the macro is rejected by the `#error`.
        let missing = Library::from_source(&device, source, &CompileOptions::new());
        assert!(matches!(missing, Err(Error::Compile(_))));
    }

    #[test]
    fn syntax_error_returns_compile_log_with_line() {
        let Some(device) = device() else {
            return;
        };
        let error = Library::from_source(
            &device,
            "vertex float4 oops() { return nope(1.0); }",
            &CompileOptions::default(),
        )
        .expect_err("invalid MSL must not compile");
        match error {
            Error::Compile(log) => {
                assert!(!log.is_empty(), "log should carry Metal's diagnostic");
                assert!(
                    log.contains(":1:"),
                    "log should name the offending line, got: {log}"
                );
            }
            other => panic!("expected Error::Compile, got {other:?}"),
        }
    }

    #[test]
    fn empty_source_is_rejected_without_calling_metal() {
        let Some(device) = device() else {
            return;
        };
        let error = Library::from_source(&device, "   \n", &CompileOptions::default())
            .expect_err("empty source is not a program");
        assert_eq!(error, Error::InvalidArgument("empty shader source"));
    }

    #[test]
    fn missing_function_name_errors() {
        let Some(library) = compile(SOURCE, &CompileOptions::default()) else {
            return;
        };
        let error = library
            .function("not_there")
            .expect_err("no such entry point");
        assert_eq!(error, Error::MissingFunction("not_there".to_string()));
        assert_eq!(
            library.function("").expect_err("empty name"),
            Error::InvalidArgument("empty shader function name")
        );
    }

    #[test]
    fn library_and_function_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Library>();
        assert_send_sync::<Function>();
    }
}
