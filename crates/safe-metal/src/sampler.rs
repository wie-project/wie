//! A texture sampler state.

use std::fmt;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLCompareFunction, MTLDevice, MTLSamplerAddressMode, MTLSamplerBorderColor,
    MTLSamplerDescriptor, MTLSamplerMinMagFilter, MTLSamplerMipFilter, MTLSamplerState,
};

use crate::device::Device;
use crate::error::{Error, Result};

/// The largest anisotropy Metal accepts for a sampler.
pub const MAX_ANISOTROPY: u32 = 16;

/// How a texel is picked within one mip level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Filter {
    /// Take the nearest texel.
    Nearest,
    /// Blend the four surrounding texels.
    Linear,
}

impl Filter {
    fn to_mtl(self) -> MTLSamplerMinMagFilter {
        match self {
            Self::Nearest => MTLSamplerMinMagFilter::Nearest,
            Self::Linear => MTLSamplerMinMagFilter::Linear,
        }
    }
}

/// How two mip levels are combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MipFilter {
    /// Ignore mip levels entirely; the base level is always sampled.
    NotMipmapped,
    /// Pick one mip level.
    Nearest,
    /// Blend neighbouring mip levels.
    Linear,
}

impl MipFilter {
    fn to_mtl(self) -> MTLSamplerMipFilter {
        match self {
            Self::NotMipmapped => MTLSamplerMipFilter::NotMipmapped,
            Self::Nearest => MTLSamplerMipFilter::Nearest,
            Self::Linear => MTLSamplerMipFilter::Linear,
        }
    }
}

/// What happens to a coordinate outside `0..1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AddressMode {
    /// Clamp to the last texel of the edge.
    ClampToEdge,
    /// Tile.
    Repeat,
    /// Tile with every other repeat mirrored.
    MirrorRepeat,
    /// Return the sampler's [`BorderColor`].
    ClampToBorderColor,
}

impl AddressMode {
    fn to_mtl(self) -> MTLSamplerAddressMode {
        match self {
            Self::ClampToEdge => MTLSamplerAddressMode::ClampToEdge,
            Self::Repeat => MTLSamplerAddressMode::Repeat,
            Self::MirrorRepeat => MTLSamplerAddressMode::MirrorRepeat,
            Self::ClampToBorderColor => MTLSamplerAddressMode::ClampToBorderColor,
        }
    }
}

/// The texel value returned outside the texture when the address mode is
/// [`AddressMode::ClampToBorderColor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BorderColor {
    /// `(0, 0, 0, 0)`.
    TransparentBlack,
    /// `(0, 0, 0, 1)`.
    OpaqueBlack,
    /// `(1, 1, 1, 1)`.
    OpaqueWhite,
}

impl BorderColor {
    fn to_mtl(self) -> MTLSamplerBorderColor {
        match self {
            Self::TransparentBlack => MTLSamplerBorderColor::TransparentBlack,
            Self::OpaqueBlack => MTLSamplerBorderColor::OpaqueBlack,
            Self::OpaqueWhite => MTLSamplerBorderColor::OpaqueWhite,
        }
    }
}

/// The depth-test function a shadow-map sampler compares against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompareFunction {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

impl CompareFunction {
    fn to_mtl(self) -> MTLCompareFunction {
        match self {
            Self::Never => MTLCompareFunction::Never,
            Self::Less => MTLCompareFunction::Less,
            Self::Equal => MTLCompareFunction::Equal,
            Self::LessEqual => MTLCompareFunction::LessEqual,
            Self::Greater => MTLCompareFunction::Greater,
            Self::NotEqual => MTLCompareFunction::NotEqual,
            Self::GreaterEqual => MTLCompareFunction::GreaterEqual,
            Self::Always => MTLCompareFunction::Always,
        }
    }
}

/// Everything [`SamplerState::new`] needs, with the checks Metal would
/// otherwise make at pipeline time or not at all.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplerDescriptor {
    min_filter: Filter,
    mag_filter: Filter,
    mip_filter: MipFilter,
    address_u: AddressMode,
    address_v: AddressMode,
    address_w: AddressMode,
    border_color: BorderColor,
    max_anisotropy: u32,
    lod_min: f32,
    lod_max: f32,
    compare: Option<CompareFunction>,
    normalized: bool,
}

impl Default for SamplerDescriptor {
    fn default() -> Self {
        Self {
            min_filter: Filter::Nearest,
            mag_filter: Filter::Nearest,
            mip_filter: MipFilter::NotMipmapped,
            address_u: AddressMode::ClampToEdge,
            address_v: AddressMode::ClampToEdge,
            address_w: AddressMode::ClampToEdge,
            border_color: BorderColor::TransparentBlack,
            max_anisotropy: 1,
            lod_min: 0.0,
            lod_max: f32::MAX,
            compare: None,
            normalized: true,
        }
    }
}

impl SamplerDescriptor {
    /// Point sampling, clamp to edge, one mip level, normalized coordinates —
    /// what a D3D9-style renderer gets when it does not ask for anything.
    pub fn new() -> Self {
        Self::default()
    }

    /// Filter used when a texel covers more than one pixel.
    pub fn with_min_filter(mut self, filter: Filter) -> Self {
        self.min_filter = filter;
        self
    }

    /// Filter used when a texel covers less than one pixel.
    pub fn with_mag_filter(mut self, filter: Filter) -> Self {
        self.mag_filter = filter;
        self
    }

    /// How mip levels are combined.
    pub fn with_mip_filter(mut self, filter: MipFilter) -> Self {
        self.mip_filter = filter;
        self
    }

    /// Address mode for all three axes.
    pub fn with_address_mode(mut self, mode: AddressMode) -> Self {
        self.address_u = mode;
        self.address_v = mode;
        self.address_w = mode;
        self
    }

    /// Address modes for the three axes separately.
    pub fn with_address_mode_uvw(mut self, u: AddressMode, v: AddressMode, w: AddressMode) -> Self {
        self.address_u = u;
        self.address_v = v;
        self.address_w = w;
        self
    }

    /// Colour returned outside the texture under
    /// [`AddressMode::ClampToBorderColor`].
    pub fn with_border_color(mut self, color: BorderColor) -> Self {
        self.border_color = color;
        self
    }

    /// Samples per pixel for anisotropic filtering, `1..=16`.
    pub fn with_max_anisotropy(mut self, samples: u32) -> Self {
        self.max_anisotropy = samples;
        self
    }

    /// Clamp applied to the computed level of detail.
    pub fn with_lod_range(mut self, lod_min: f32, lod_max: f32) -> Self {
        self.lod_min = lod_min;
        self.lod_max = lod_max;
        self
    }

    /// Depth-test function for shadow-map sampling; `None` samples as a plain
    /// texture.
    pub fn with_compare(mut self, function: CompareFunction) -> Self {
        self.compare = Some(function);
        self
    }

    /// Whether texture coordinates are `0..1` (normalized) or `0..width`.
    ///
    /// Non-normalized coordinates are only defined with
    /// [`AddressMode::ClampToEdge`].
    pub fn with_normalized_coordinates(mut self, normalized: bool) -> Self {
        self.normalized = normalized;
        self
    }

    /// Filter used when a texel covers more than one pixel.
    pub fn min_filter(&self) -> Filter {
        self.min_filter
    }

    /// Filter used when a texel covers less than one pixel.
    pub fn mag_filter(&self) -> Filter {
        self.mag_filter
    }

    /// How mip levels are combined.
    pub fn mip_filter(&self) -> MipFilter {
        self.mip_filter
    }

    /// Address mode of each axis, in `(u, v, w)` order.
    pub fn address_modes(&self) -> (AddressMode, AddressMode, AddressMode) {
        (self.address_u, self.address_v, self.address_w)
    }

    /// Colour returned outside the texture under
    /// [`AddressMode::ClampToBorderColor`].
    pub fn border_color(&self) -> BorderColor {
        self.border_color
    }

    /// Samples per pixel for anisotropic filtering.
    pub fn max_anisotropy(&self) -> u32 {
        self.max_anisotropy
    }

    /// The level-of-detail clamp.
    pub fn lod_clamp(&self) -> (f32, f32) {
        (self.lod_min, self.lod_max)
    }

    /// Depth-test function, when one is set.
    pub fn compare(&self) -> Option<CompareFunction> {
        self.compare
    }

    /// Whether texture coordinates are normalized.
    pub fn normalized_coordinates(&self) -> bool {
        self.normalized
    }

    /// Check the parts Metal does not accept silently.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for an anisotropy outside `1..=16`, a NaN or
    /// negative level-of-detail clamp, a clamp whose minimum exceeds its
    /// maximum, or non-normalized coordinates with an address mode other than
    /// clamp-to-edge.
    pub fn validate(&self) -> Result<()> {
        if self.max_anisotropy == 0 || self.max_anisotropy > MAX_ANISOTROPY {
            return Err(Error::InvalidArgument(
                "maximum anisotropy must be between 1 and 16",
            ));
        }
        if self.lod_min.is_nan() || self.lod_max.is_nan() {
            return Err(Error::InvalidArgument(
                "level-of-detail clamp values must not be NaN",
            ));
        }
        if self.lod_min < 0.0 {
            return Err(Error::InvalidArgument(
                "minimum level of detail must not be negative",
            ));
        }
        if self.lod_min > self.lod_max {
            return Err(Error::InvalidArgument(
                "minimum level of detail exceeds the maximum",
            ));
        }
        if !self.normalized
            && (self.address_u != AddressMode::ClampToEdge
                || self.address_v != AddressMode::ClampToEdge
                || self.address_w != AddressMode::ClampToEdge)
        {
            return Err(Error::InvalidArgument(
                "non-normalized coordinates need clamp-to-edge addressing",
            ));
        }
        Ok(())
    }
}

/// A texture sampler state.
pub struct SamplerState {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLSamplerState>>,
}

#[expect(
    unsafe_code,
    reason = "Metal objects' documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: `SamplerState` is documented as safe to use from multiple threads (Apple's
// Metal *Threading* guidance: only an encoder belongs to the thread recording
// it). The wrapper owns one immutable retained reference and no interior
// mutability, so both moving it across threads and sharing `&self` are
// race-free. What is not granted is concurrent *recording*: the encoder that
// uses it is single-threaded by construction.
unsafe impl Send for SamplerState {}

#[expect(
    unsafe_code,
    reason = "Metal objects' documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: as above — every public method takes `&self` and reads immutable
// state; no method mutates through a shared borrow.
unsafe impl Sync for SamplerState {}

impl SamplerState {
    /// Create the sampler `desc` describes.
    ///
    /// # Errors
    ///
    /// Whatever [`SamplerDescriptor::validate`] reports, or
    /// [`Error::Creation`] when Metal refuses the descriptor.
    pub fn new(device: &Device, desc: &SamplerDescriptor) -> Result<Self> {
        desc.validate()?;
        let raw_desc = MTLSamplerDescriptor::new();
        raw_desc.setMinFilter(desc.min_filter.to_mtl());
        raw_desc.setMagFilter(desc.mag_filter.to_mtl());
        raw_desc.setMipFilter(desc.mip_filter.to_mtl());
        raw_desc.setSAddressMode(desc.address_u.to_mtl());
        raw_desc.setTAddressMode(desc.address_v.to_mtl());
        raw_desc.setRAddressMode(desc.address_w.to_mtl());
        raw_desc.setBorderColor(desc.border_color.to_mtl());
        raw_desc.setMaxAnisotropy(usize::try_from(desc.max_anisotropy).unwrap_or(1));
        raw_desc.setLodMinClamp(desc.lod_min);
        raw_desc.setLodMaxClamp(desc.lod_max);
        if let Some(compare) = desc.compare {
            raw_desc.setCompareFunction(compare.to_mtl());
        }
        raw_desc.setNormalizedCoordinates(desc.normalized);
        let raw = device
            .raw()
            .newSamplerStateWithDescriptor(&raw_desc)
            .ok_or(Error::Creation("sampler state"))?;
        Ok(Self { raw })
    }

    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLSamplerState> {
        &self.raw
    }
}

impl fmt::Debug for SamplerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SamplerState").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The system device, or `None` on a machine without Metal so the test can
    /// skip instead of failing.
    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    #[test]
    fn anisotropy_stays_inside_metals_range() {
        let anisotropy = |samples: u32| {
            SamplerDescriptor::new()
                .with_max_anisotropy(samples)
                .validate()
        };
        assert!(anisotropy(1).is_ok());
        assert!(anisotropy(MAX_ANISOTROPY).is_ok());
        assert!(matches!(anisotropy(0), Err(Error::InvalidArgument(_))));
        assert!(matches!(
            anisotropy(MAX_ANISOTROPY + 1),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn the_lod_clamp_must_be_ordered_and_non_negative() {
        assert!(
            SamplerDescriptor::new()
                .with_lod_range(0.0, 4.0)
                .validate()
                .is_ok()
        );
        assert!(matches!(
            SamplerDescriptor::new().with_lod_range(4.0, 2.0).validate(),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            SamplerDescriptor::new()
                .with_lod_range(-1.0, 4.0)
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            SamplerDescriptor::new()
                .with_lod_range(f32::NAN, 4.0)
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn non_normalized_coordinates_need_clamp_to_edge() {
        assert!(
            SamplerDescriptor::new()
                .with_normalized_coordinates(false)
                .validate()
                .is_ok()
        );
        assert!(matches!(
            SamplerDescriptor::new()
                .with_normalized_coordinates(false)
                .with_address_mode(AddressMode::Repeat)
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            SamplerDescriptor::new()
                .with_normalized_coordinates(false)
                .with_address_mode_uvw(
                    AddressMode::ClampToEdge,
                    AddressMode::MirrorRepeat,
                    AddressMode::ClampToEdge
                )
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
        // The same modes are fine with normalized coordinates.
        assert!(
            SamplerDescriptor::new()
                .with_address_mode(AddressMode::MirrorRepeat)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn the_builder_records_what_it_was_given() {
        let descriptor = SamplerDescriptor::new()
            .with_min_filter(Filter::Linear)
            .with_mag_filter(Filter::Nearest)
            .with_mip_filter(MipFilter::Linear)
            .with_address_mode_uvw(
                AddressMode::Repeat,
                AddressMode::MirrorRepeat,
                AddressMode::ClampToBorderColor,
            )
            .with_border_color(BorderColor::OpaqueWhite)
            .with_max_anisotropy(8)
            .with_lod_range(0.5, 3.5)
            .with_compare(CompareFunction::LessEqual);
        assert_eq!(descriptor.min_filter(), Filter::Linear);
        assert_eq!(descriptor.mag_filter(), Filter::Nearest);
        assert_eq!(descriptor.mip_filter(), MipFilter::Linear);
        assert_eq!(
            descriptor.address_modes(),
            (
                AddressMode::Repeat,
                AddressMode::MirrorRepeat,
                AddressMode::ClampToBorderColor
            )
        );
        assert_eq!(descriptor.border_color(), BorderColor::OpaqueWhite);
        assert_eq!(descriptor.max_anisotropy(), 8);
        assert_eq!(descriptor.lod_clamp(), (0.5, 3.5));
        assert_eq!(descriptor.compare(), Some(CompareFunction::LessEqual));
        assert!(descriptor.normalized_coordinates());
        assert!(descriptor.validate().is_ok());
    }

    #[test]
    fn sampler_states_are_created_for_a_few_combinations() {
        let Some(device) = device() else {
            return;
        };
        let combinations = [
            SamplerDescriptor::new(),
            SamplerDescriptor::new()
                .with_min_filter(Filter::Linear)
                .with_mag_filter(Filter::Linear)
                .with_mip_filter(MipFilter::Linear),
            SamplerDescriptor::new()
                .with_address_mode(AddressMode::Repeat)
                .with_max_anisotropy(16),
            SamplerDescriptor::new()
                .with_address_mode(AddressMode::ClampToBorderColor)
                .with_border_color(BorderColor::OpaqueBlack)
                .with_lod_range(0.0, 12.0),
            SamplerDescriptor::new()
                .with_compare(CompareFunction::LessEqual)
                .with_min_filter(Filter::Linear)
                .with_mag_filter(Filter::Linear),
        ];
        for (index, descriptor) in combinations.iter().enumerate() {
            SamplerState::new(&device, descriptor)
                .unwrap_or_else(|error| panic!("combination {index} failed: {error}"));
        }
    }

    #[test]
    fn a_rejected_descriptor_never_reaches_metal() {
        let Some(device) = device() else {
            return;
        };
        let descriptor = SamplerDescriptor::new().with_max_anisotropy(17);
        assert!(matches!(
            SamplerState::new(&device, &descriptor),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn sampler_state_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SamplerState>();
    }
}
