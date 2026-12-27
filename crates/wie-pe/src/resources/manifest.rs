//! `RT_MANIFEST`: the side-by-side assemblies the process image asks for.
//!
//! Only one answer is needed from it: whether the image depends on Common
//! Controls 6, which on Windows makes its activation context load the
//! side-by-side `comctl32.dll` (the one with `TaskDialog`) instead of the
//! System32 version 5.

use super::common::ResourceTree;
use crate::PeSectionMap;

/// `RT_MANIFEST` (winuser.h).
const RT_MANIFEST: u16 = 24;
/// `CREATEPROCESS_MANIFEST_RESOURCE_ID`: the manifest a process image uses.
const CREATEPROCESS_MANIFEST_RESOURCE_ID: u16 = 1;

/// Whether the process manifest of `image` depends on Common Controls 6.
#[must_use]
pub fn manifest_wants_common_controls_v6(image: &[u8], sections: &[PeSectionMap]) -> bool {
    let Some(tree) = ResourceTree::new(image, sections) else {
        return false;
    };
    let mut found = false;
    tree.walk_leaves(RT_MANIFEST, |id, _lang, bytes| {
        found |= id == CREATEPROCESS_MANIFEST_RESOURCE_ID && requests_common_controls_v6(bytes);
    });
    found
}

/// A substring test, not an XML parse: an `assemblyIdentity` element naming
/// `Microsoft.Windows.Common-Controls` with a version starting at 6.
fn requests_common_controls_v6(manifest: &[u8]) -> bool {
    let text = String::from_utf8_lossy(manifest).to_ascii_lowercase();
    text.split("<assemblyidentity").skip(1).any(|element| {
        let element = element.split('>').next().unwrap_or_default();
        element.contains("microsoft.windows.common-controls")
            && (element.contains("version=\"6.") || element.contains("version='6."))
    })
}

#[cfg(test)]
mod tests {
    use super::requests_common_controls_v6;

    #[test]
    fn the_common_controls_6_dependency_is_found() {
        let v6 = br#"<assembly><dependency><dependentAssembly>
            <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls"
              version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df"/>
            </dependentAssembly></dependency></assembly>"#;
        assert!(requests_common_controls_v6(v6));
    }

    #[test]
    fn other_assemblies_and_versions_are_not() {
        let own = br#"<assembly><assemblyIdentity name="VSCodium" version="6.1.0.0"/>
            <dependency><dependentAssembly><assemblyIdentity
              name="Microsoft.Windows.Common-Controls" version="5.82.0.0"/>
            </dependentAssembly></dependency></assembly>"#;
        assert!(!requests_common_controls_v6(own));
        assert!(!requests_common_controls_v6(b""));
    }
}
