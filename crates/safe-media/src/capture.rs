//! Capture devices (AVFoundation `AVCaptureDevice`).

use objc2_av_foundation::{AVCaptureDevice, AVMediaTypeVideo};

/// One video capture device, as the system lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoDevice {
    /// The user-facing name (`localizedName`), e.g. "FaceTime HD Camera".
    pub name: String,
    /// The model identifier (`modelID`), stable across systems for one model.
    pub model: String,
}

/// The video capture devices connected now, in the system's order.
///
/// Listing devices needs no camera permission; only opening one does.
#[must_use]
pub fn video_devices() -> Vec<VideoDevice> {
    // SAFETY: `AVMediaTypeVideo` is an immutable framework constant, linked in
    // with AVFoundation and valid for the life of the process.
    #[expect(unsafe_code, reason = "reading an AVFoundation extern static")]
    let media_type = unsafe { AVMediaTypeVideo };
    let Some(media_type) = media_type else {
        return Vec::new();
    };
    // SAFETY: `devicesWithMediaType:` takes a media-type constant, which
    // `media_type` is, and returns an autoreleased array we retain.
    // `AVCaptureDeviceDiscoverySession` replaces it but needs a device-type
    // list to search; this asks for every device of the media type.
    #[expect(unsafe_code, reason = "AVFoundation class method")]
    #[expect(
        deprecated,
        reason = "the media-type-only query has no non-deprecated equivalent"
    )]
    let devices = unsafe { AVCaptureDevice::devicesWithMediaType(media_type) };
    devices
        .iter()
        .map(|device| {
            // SAFETY: both are read-only properties of a live device object.
            #[expect(unsafe_code, reason = "AVCaptureDevice property getters")]
            let (name, model) = unsafe { (device.localizedName(), device.modelID()) };
            VideoDevice {
                name: name.to_string(),
                model: model.to_string(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn listing_devices_never_fails() {
        // A CI runner has no camera; the call must still answer (possibly empty).
        let devices = super::video_devices();
        assert!(devices.iter().all(|device| !device.name.is_empty()));
    }
}
