//! The runtime-class registry: every WinRT class WIE serves, what
//! `ActivateInstance` builds for it, and its statics methods.
//!
//! A guest never names a class to a vtable — it names it to
//! `RoGetActivationFactory` (or to a specific server's
//! `DllGetActivationFactory`) as an `HSTRING`, and gets back either an
//! `IActivationFactory` or the class's statics interface. Both are answered out
//! of [`CLASSES`], one row per class:
//!
//! ```text
//!     ClassSpec {
//!         name:     "Windows.Storage.StorageFolder",
//!         library:  "windows.storage.dll",
//!         kind:     ClassKind::Folder("C:\\Users\\WIE\\Documents"),
//!         statics:  [("GetFolderFromPathAsync", FolderFromPath)],
//!     }
//! ```
//!
//! `library` is the server that owns the class, so a
//! `DllGetActivationFactory` on the wrong DLL answers
//! `CLASS_E_CLASSNOTAVAILABLE` exactly as Windows does; `combase.dll`'s
//! `RoGetActivationFactory` serves them all, which is the point of `combase`.
//!
//! # Statics are a slot table, not a second convention
//!
//! A statics method's slot is `6 + its index` in the class's `statics` list, in
//! declaration order — the same one-row-per-method discipline the soft export
//! tables use. Adding a method is one row, and the class's vtable already has
//! room for it ([`STATICS_LAST_SLOT`]).

use anyhow::Result;

use crate::guest_memory::{read_bytes, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::xaml::ElementKind;
use super::{
    CLASS_E_CLASSNOTAVAILABLE, E_ILLEGAL_STATE, E_NOINTERFACE, E_POINTER, IFACE_ACTIVATION_FACTORY,
    IFACE_STATICS, IID_IACTIVATION_FACTORY, IID_IINSPECTABLE, IID_IUNKNOWN, Payload, S_OK,
    alloc_object, inspectable_slot, read_hstring, services, write_object_out,
};

/// The highest slot a statics vtable reserves: `IInspectable` (0–5) plus room
/// for eight statics methods. A class whose list outgrows it fails
/// `registry_covers_every_library`/`statics_fit_their_vtable` rather than
/// writing past the vtable.
pub(crate) const STATICS_LAST_SLOT: u8 = 14;

/// What an instance of a runtime class is.
///
/// The variant decides the payload and the interface shape; the class name
/// decides the content. That split is why 70 classes need 20 variants instead of
/// 70.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClassKind {
    /// The class has no instances at all: only statics. `ActivateInstance`
    /// reports `E_ILLEGAL_STATE_CHANGE`, which is what Windows answers for a
    /// statics-only runtime class.
    StaticsOnly,
    /// Instances are identity objects with no state of their own.
    Inspectable,
    /// Instances carry one name (`HostName`, `Package`, `JsonValue`, …).
    Named(&'static str),
    /// `StorageFolder` rooted at a guest path.
    Folder(&'static str),
    /// `StorageFile` for a guest path.
    File(&'static str),
    /// An `IBuffer` with no bytes yet.
    Buffer,
    /// A map-shaped collection (`PropertySet`, `JsonObject`, `DataPackage`).
    Map,
    /// `ApplicationData`.
    ApplicationData,
    /// A `Uri`. `ActivateInstance` yields the empty URI; the
    /// `CreateUri` statics is what a caller uses.
    Uri,
    /// A `Gamepad` with no controller attached.
    Gamepad,
    /// A `Language` with this BCP-47 tag.
    Language(&'static str),
    /// A `GeographicRegion` with this ISO 3166 code.
    Region(&'static str),
    /// `UISettings`.
    UISettings,
    /// `DispatcherQueue`.
    DispatcherQueue,
    /// `DispatcherQueueController`.
    DispatcherQueueController,
    /// `CoreWindow`.
    CoreWindow,
    /// `DisplayInformation`.
    DisplayInformation,
    /// `ApplicationView`.
    ApplicationView,
    /// A XAML element of this kind.
    XamlElement(ElementKind),
    /// `Windows.UI.Xaml.Application`.
    XamlApplication,
    /// `Windows.UI.Xaml.Window`.
    XamlWindow,
}

/// One statics method: its documented name and what it does.
///
/// The name is documentation and diagnostics only — the *slot* is the
/// mechanism — but it is also what `winrt::tests` uses to prove the table
/// answers in declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StaticsOp {
    /// `StorageFolder.GetFolderFromPathAsync(HSTRING)`.
    FolderFromPath,
    /// `StorageFile.GetFileFromPathAsync(HSTRING)`.
    FileFromPath,
    /// `KnownFolders.DocumentsLibrary`.
    DocumentsLibrary,
    /// `KnownFolders.PicturesLibrary`.
    PicturesLibrary,
    /// `ApplicationData.Current`.
    ApplicationDataCurrent,
    /// `Gamepad.Gamepads`.
    Gamepads,
    /// `DispatcherQueueController.CreateOnCurrentThread()`.
    CreateDispatcherQueue,
    /// `DispatcherQueue.GetForCurrentThread()`.
    DispatcherQueueForCurrentThread,
    /// `CoreApplication.Current`.
    CoreApplicationCurrent,
    /// `CoreWindow.GetForCurrentThread()`.
    CoreWindowCurrent,
    /// `ApplicationView.GetForCurrentView()` / `CoreApplicationView.MainView`.
    ApplicationViewCurrent,
    /// `DisplayInformation.GetForCurrentView()` / `.Current`.
    DisplayInformationCurrent,
    /// `GeographicRegion.HomeGeographicRegion`.
    HomeGeographicRegion,
    /// `Language.CreateLanguage(HSTRING)`.
    CreateLanguage,
    /// `ApplicationLanguages.PrimaryLanguageOverride`.
    PrimaryLanguage,
    /// `PropertyValue.CreateString`.
    PropertyFromString,
    /// `PropertyValue.CreateUInt32`.
    PropertyFromUInt32,
    /// `PropertyValue.CreateInt32`.
    PropertyFromInt32,
    /// `PropertyValue.CreateBoolean`.
    PropertyFromBoolean,
    /// `PropertyValue.CreateDouble`.
    PropertyFromDouble,
    /// `Uri.CreateUri(HSTRING)`.
    UriCreate,
    /// `CryptographicBuffer.CreateFromByteArray(IBuffer)`.
    BufferFromBytes,
    /// `CryptographicBuffer.GenerateRandom(UINT32)`.
    RandomBuffer,
    /// `CryptographicBuffer.ConvertStringToBinary(HSTRING, …)`.
    BufferFromString,
    /// `JsonValue.Parse(HSTRING)`.
    JsonParse,
    /// `HostName.CreateHostName(HSTRING)`.
    HostNameFromString,
    /// `NetworkInformation.GetInternetConnectionProfile()`.
    InternetConnectionProfile,
    /// `SpeechSynthesizer.AllVoices`.
    SpeechVoices,
    /// `MediaDevice.GetDefaultAudioRenderId(…): HSTRING`.
    DefaultAudioRender,
    /// `DeviceInformation.FindAllAsync(…)`.
    DeviceFindAll,
    /// `BluetoothAdapter.GetDefaultAsync()`.
    BluetoothDefault,
    /// `Accelerometer.GetDefault()`.
    AccelerometerDefault,
    /// `Geolocator.RequestAccessAsync()`.
    GeolocationAccess,
    /// `SystemIdentification.GetSystemIdForPublisher()`.
    SystemIdForPublisher,
    /// `Launcher.LaunchUriAsync(Uri)`.
    LaunchUri,
    /// A statics whose honest answer is `false` (a probe for a feature this
    /// host does not have).
    Unsupported,
    /// `Colors.Black` / `ColorHelper.FromArgb`.
    ColorBlack,
    /// `Package.Current`.
    PackageCurrent,
    /// `XamlReader.Load(HSTRING)`.
    XamlReaderLoad,
    /// `Application.Current`.
    XamlApplicationCurrent,
    /// `Window.Current`.
    XamlWindowCurrent,
}

/// One runtime class.
#[derive(Debug)]
pub(crate) struct ClassSpec {
    /// The runtime class name a guest passes as an `HSTRING`.
    pub(crate) name: &'static str,
    /// The activation server that owns it.
    pub(crate) library: &'static str,
    /// What an instance is.
    pub(crate) kind: ClassKind,
    /// Statics methods in slot order, starting at slot 6.
    pub(crate) statics: &'static [(&'static str, StaticsOp)],
}

/// Constructor so [`CLASSES`] stays one line per class.
const fn class(
    name: &'static str,
    library: &'static str,
    kind: ClassKind,
    statics: &'static [(&'static str, StaticsOp)],
) -> ClassSpec {
    ClassSpec {
        name,
        library,
        kind,
        statics,
    }
}

use ClassKind::{
    ApplicationData, ApplicationView, Buffer, CoreWindow, DispatcherQueue,
    DispatcherQueueController, DisplayInformation, File, Folder, Gamepad, Inspectable, Language,
    Map, Named, Region, StaticsOnly, UISettings, Uri, XamlApplication, XamlElement, XamlWindow,
};
use StaticsOp::{
    AccelerometerDefault, ApplicationDataCurrent, ApplicationViewCurrent, BluetoothDefault,
    BufferFromBytes, BufferFromString, ColorBlack, CoreApplicationCurrent, CoreWindowCurrent,
    CreateDispatcherQueue, CreateLanguage, DefaultAudioRender, DeviceFindAll,
    DispatcherQueueForCurrentThread, DisplayInformationCurrent, DocumentsLibrary, FileFromPath,
    FolderFromPath, Gamepads, GeolocationAccess, HomeGeographicRegion, HostNameFromString,
    InternetConnectionProfile, JsonParse, LaunchUri, PackageCurrent, PicturesLibrary,
    PrimaryLanguage, PropertyFromBoolean, PropertyFromDouble, PropertyFromInt32,
    PropertyFromString, PropertyFromUInt32, RandomBuffer, SpeechVoices, SystemIdForPublisher,
    Unsupported, UriCreate, XamlApplicationCurrent, XamlReaderLoad, XamlWindowCurrent,
};

/// The file `Windows.Storage.StorageFile` activates to: the bottle's scratch
/// file, so `StorageFile`'s getters have a real path to describe.
const TEMP_DOCUMENT: &str = r"C:\Users\WIE\AppData\Local\Temp\wie.txt";
/// `C:\Users\WIE\Documents` — the `KnownFolders.DocumentsLibrary` root.
const DOCUMENTS: &str = r"C:\Users\WIE\Documents";

/// Every runtime class WIE serves, grouped by the library that owns it.
///
/// The table is the single source for three consumers: `RoGetActivationFactory`,
/// each server's `DllGetActivationFactory`, and `wie inspect`'s class list.
pub(crate) const CLASSES: &[ClassSpec] = &[
    // ── windows.foundation.dll ─────────────────────────────────────────
    class(
        "Windows.Foundation.PropertyValue",
        "windows.foundation.dll",
        StaticsOnly,
        &[
            ("CreateString", PropertyFromString),
            ("CreateUInt32", PropertyFromUInt32),
            ("CreateInt32", PropertyFromInt32),
            ("CreateBoolean", PropertyFromBoolean),
            ("CreateDouble", PropertyFromDouble),
        ],
    ),
    class(
        "Windows.Foundation.Uri",
        "windows.foundation.dll",
        Uri,
        &[("CreateUri", UriCreate)],
    ),
    class(
        "Windows.Foundation.WwwFormUrlDecoder",
        "windows.foundation.dll",
        Inspectable,
        &[],
    ),
    class(
        "Windows.Foundation.Collections.PropertySet",
        "windows.foundation.dll",
        Map,
        &[],
    ),
    // ── windows.storage.dll ────────────────────────────────────────────
    class(
        "Windows.Storage.StorageFolder",
        "windows.storage.dll",
        Folder(DOCUMENTS),
        &[("GetFolderFromPathAsync", FolderFromPath)],
    ),
    class(
        "Windows.Storage.StorageFile",
        "windows.storage.dll",
        File(TEMP_DOCUMENT),
        &[("GetFileFromPathAsync", FileFromPath)],
    ),
    class(
        "Windows.Storage.KnownFolders",
        "windows.storage.dll",
        StaticsOnly,
        &[
            ("get_DocumentsLibrary", DocumentsLibrary),
            ("get_PicturesLibrary", PicturesLibrary),
        ],
    ),
    // ── windows.storage.streams.dll ────────────────────────────────────
    class(
        "Windows.Storage.Streams.Buffer",
        "windows.storage.streams.dll",
        Buffer,
        &[],
    ),
    class(
        "Windows.Storage.Streams.InMemoryRandomAccessStream",
        "windows.storage.streams.dll",
        Inspectable,
        &[],
    ),
    // ── windows.storage.applicationdata.dll ────────────────────────────
    class(
        "Windows.Storage.ApplicationData",
        "windows.storage.applicationdata.dll",
        ApplicationData,
        &[("get_Current", ApplicationDataCurrent)],
    ),
    // ── windows.system.dll ─────────────────────────────────────────────
    class(
        "Windows.System.Launcher",
        "windows.system.dll",
        StaticsOnly,
        &[("LaunchUriAsync", LaunchUri)],
    ),
    class(
        "Windows.System.User",
        "windows.system.dll",
        Named("WIE User"),
        &[],
    ),
    // ── windows.system.profile.systemid.dll ────────────────────────────
    class(
        "Windows.System.Profile.SystemIdentification",
        "windows.system.profile.systemid.dll",
        StaticsOnly,
        &[("GetSystemIdForPublisher", SystemIdForPublisher)],
    ),
    // ── windows.gaming.input.dll ───────────────────────────────────────
    class(
        "Windows.Gaming.Input.Gamepad",
        "windows.gaming.input.dll",
        Gamepad,
        &[("get_Gamepads", Gamepads)],
    ),
    // ── windows.gaming.ui.dll ──────────────────────────────────────────
    class(
        "Windows.Gaming.UI.GameBar",
        "windows.gaming.ui.dll",
        StaticsOnly,
        &[("get_IsInputRedirected", Unsupported)],
    ),
    // ── windows.globalization.dll ──────────────────────────────────────
    class(
        "Windows.Globalization.Language",
        "windows.globalization.dll",
        Language("en-US"),
        &[
            ("CreateLanguage", CreateLanguage),
            ("get_CurrentInputMethodLanguageTag", PrimaryLanguage),
        ],
    ),
    class(
        "Windows.Globalization.GeographicRegion",
        "windows.globalization.dll",
        Region("US"),
        &[("get_HomeGeographicRegion", HomeGeographicRegion)],
    ),
    // ── windows.graphics.dll ───────────────────────────────────────────
    class(
        "Windows.Graphics.Display.DisplayInformation",
        "windows.graphics.dll",
        DisplayInformation,
        &[
            ("get_Current", DisplayInformationCurrent),
            ("GetForCurrentView", DisplayInformationCurrent),
        ],
    ),
    // ── windows.networking.dll ─────────────────────────────────────────
    class(
        "Windows.Networking.HostName",
        "windows.networking.dll",
        Named("localhost"),
        &[("CreateHostName", HostNameFromString)],
    ),
    // ── windows.networking.connectivity.dll ────────────────────────────
    class(
        "Windows.Networking.Connectivity.NetworkInformation",
        "windows.networking.connectivity.dll",
        StaticsOnly,
        &[("GetInternetConnectionProfile", InternetConnectionProfile)],
    ),
    // ── windows.web.http.dll ───────────────────────────────────────────
    class(
        "Windows.Web.Http.HttpClient",
        "windows.web.http.dll",
        Map,
        &[],
    ),
    // ── windows.media.dll ──────────────────────────────────────────────
    class(
        "Windows.Media.Playback.MediaPlayer",
        "windows.media.dll",
        Inspectable,
        &[],
    ),
    class(
        "Windows.Media.SystemMediaTransportControls",
        "windows.media.dll",
        StaticsOnly,
        &[("get_GetForCurrentView", Unsupported)],
    ),
    // ── windows.media.speech.dll ───────────────────────────────────────
    class(
        "Windows.Media.SpeechSynthesis.SpeechSynthesizer",
        "windows.media.speech.dll",
        Inspectable,
        &[("get_AllVoices", SpeechVoices)],
    ),
    // ── windows.media.devices.dll ──────────────────────────────────────
    class(
        "Windows.Media.Devices.MediaDevice",
        "windows.media.devices.dll",
        StaticsOnly,
        &[("GetDefaultAudioRenderId", DefaultAudioRender)],
    ),
    // ── windows.devices.enumeration.dll ────────────────────────────────
    class(
        "Windows.Devices.Enumeration.DeviceInformation",
        "windows.devices.enumeration.dll",
        Named("WIE device"),
        &[("FindAllAsync", DeviceFindAll)],
    ),
    // ── windows.devices.bluetooth.dll ──────────────────────────────────
    class(
        "Windows.Devices.Bluetooth.BluetoothAdapter",
        "windows.devices.bluetooth.dll",
        Named("WIE Bluetooth Adapter"),
        &[("GetDefaultAsync", BluetoothDefault)],
    ),
    // ── windows.devices.usb.dll ────────────────────────────────────────
    class(
        "Windows.Devices.Usb.UsbDevice",
        "windows.devices.usb.dll",
        Named("WIE USB Device"),
        &[],
    ),
    // ── windows.devices.sensors.dll ────────────────────────────────────
    class(
        "Windows.Devices.Sensors.Accelerometer",
        "windows.devices.sensors.dll",
        Inspectable,
        &[("GetDefault", AccelerometerDefault)],
    ),
    // ── windows.devices.geolocation.dll ────────────────────────────────
    class(
        "Windows.Devices.Geolocation.Geolocator",
        "windows.devices.geolocation.dll",
        Inspectable,
        &[("RequestAccessAsync", GeolocationAccess)],
    ),
    // ── windows.security.credentials.dll ───────────────────────────────
    class(
        "Windows.Security.Credentials.PasswordVault",
        "windows.security.credentials.dll",
        Inspectable,
        &[],
    ),
    class(
        "Windows.Security.Credentials.PasswordCredential",
        "windows.security.credentials.dll",
        Named("WIE"),
        &[],
    ),
    // ── windows.security.cryptography.dll ──────────────────────────────
    class(
        "Windows.Security.Cryptography.CryptographicBuffer",
        "windows.security.cryptography.dll",
        StaticsOnly,
        &[
            ("GenerateRandom", RandomBuffer),
            ("CreateFromByteArray", BufferFromBytes),
            ("ConvertStringToBinary", BufferFromString),
        ],
    ),
    // ── windows.applicationmodel.dll ───────────────────────────────────
    class(
        "Windows.ApplicationModel.Package",
        "windows.applicationmodel.dll",
        Named("WIE.App"),
        &[("get_Current", PackageCurrent)],
    ),
    class(
        "Windows.ApplicationModel.DesignMode",
        "windows.applicationmodel.dll",
        StaticsOnly,
        &[("get_DesignModeEnabled", Unsupported)],
    ),
    // ── windows.data.json.dll ──────────────────────────────────────────
    class(
        "Windows.Data.Json.JsonValue",
        "windows.data.json.dll",
        Named("null"),
        &[
            ("Parse", JsonParse),
            ("CreateStringValue", PropertyFromString),
        ],
    ),
    class(
        "Windows.Data.Json.JsonObject",
        "windows.data.json.dll",
        Map,
        &[],
    ),
    // ── windows.ui.dll ─────────────────────────────────────────────────
    class(
        "Windows.UI.Colors",
        "windows.ui.dll",
        StaticsOnly,
        &[("get_Black", ColorBlack)],
    ),
    class(
        "Windows.UI.ColorHelper",
        "windows.ui.dll",
        StaticsOnly,
        &[("FromArgb", ColorBlack)],
    ),
    // ── windows.ui.viewmanagement.dll ──────────────────────────────────
    class(
        "Windows.UI.ViewManagement.UISettings",
        "windows.ui.viewmanagement.dll",
        UISettings,
        &[],
    ),
    class(
        "Windows.UI.ViewManagement.ApplicationView",
        "windows.ui.viewmanagement.dll",
        ApplicationView,
        &[("GetForCurrentView", ApplicationViewCurrent)],
    ),
    // ── windows.ui.composition.dll ─────────────────────────────────────
    class(
        "Windows.UI.Composition.Compositor",
        "windows.ui.composition.dll",
        Inspectable,
        &[],
    ),
    // ── windows.ui.xaml.dll ────────────────────────────────────────────
    class(
        "Windows.UI.Xaml.Application",
        "windows.ui.xaml.dll",
        XamlApplication,
        &[("get_Current", XamlApplicationCurrent)],
    ),
    class(
        "Windows.UI.Xaml.Window",
        "windows.ui.xaml.dll",
        XamlWindow,
        &[("get_Current", XamlWindowCurrent)],
    ),
    class(
        "Windows.UI.Xaml.Markup.XamlReader",
        "windows.ui.xaml.dll",
        StaticsOnly,
        &[("Load", XamlReaderLoad)],
    ),
    class(
        "Windows.UI.Xaml.Controls.Grid",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::Grid),
        &[],
    ),
    class(
        "Windows.UI.Xaml.Controls.StackPanel",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::StackPanel),
        &[],
    ),
    class(
        "Windows.UI.Xaml.Controls.Canvas",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::Canvas),
        &[],
    ),
    class(
        "Windows.UI.Xaml.Controls.Border",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::Border),
        &[],
    ),
    class(
        "Windows.UI.Xaml.Controls.TextBlock",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::TextBlock),
        &[],
    ),
    class(
        "Windows.UI.Xaml.Controls.Button",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::Button),
        &[],
    ),
    class(
        "Windows.UI.Xaml.Controls.TextBox",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::TextBox),
        &[],
    ),
    class(
        "Windows.UI.Xaml.Controls.Image",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::Image),
        &[],
    ),
    class(
        "Windows.UI.Xaml.Controls.SwapChainPanel",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::SwapChainPanel),
        &[],
    ),
    class(
        "Windows.UI.Xaml.Controls.Page",
        "windows.ui.xaml.dll",
        XamlElement(ElementKind::Page),
        &[],
    ),
    // ── coremessaging.dll ──────────────────────────────────────────────
    class(
        "Windows.System.DispatcherQueueController",
        "coremessaging.dll",
        DispatcherQueueController,
        &[("CreateOnCurrentThread", CreateDispatcherQueue)],
    ),
    class(
        "Windows.System.DispatcherQueue",
        "coremessaging.dll",
        DispatcherQueue,
        &[("GetForCurrentThread", DispatcherQueueForCurrentThread)],
    ),
    // ── twinapi.appcore.dll ────────────────────────────────────────────
    class(
        "Windows.ApplicationModel.Core.CoreApplication",
        "twinapi.appcore.dll",
        Inspectable,
        &[("get_Current", CoreApplicationCurrent)],
    ),
    class(
        "Windows.UI.Core.CoreWindow",
        "twinapi.appcore.dll",
        CoreWindow,
        &[("GetForCurrentThread", CoreWindowCurrent)],
    ),
    class(
        "Windows.ApplicationModel.Core.CoreApplicationView",
        "twinapi.appcore.dll",
        ApplicationView,
        &[("get_MainView", ApplicationViewCurrent)],
    ),
    // ── threadpoolwinrt.dll ────────────────────────────────────────────
    class(
        "Windows.System.Threading.ThreadPool",
        "threadpoolwinrt.dll",
        StaticsOnly,
        &[("RunAsync", Unsupported)],
    ),
    class(
        "Windows.System.Threading.ThreadPoolTimer",
        "threadpoolwinrt.dll",
        StaticsOnly,
        &[("CreateTimer", Unsupported)],
    ),
    // ── cryptowinrt.dll ────────────────────────────────────────────────
    class(
        "Windows.Security.Cryptography.DataProtection.DataProtectionProvider",
        "cryptowinrt.dll",
        Inspectable,
        &[],
    ),
    class(
        "Windows.Security.Cryptography.Core.CryptographicEngine",
        "cryptowinrt.dll",
        StaticsOnly,
        &[("Encrypt", Unsupported)],
    ),
    // ── directmanipulation.dll ─────────────────────────────────────────
    class(
        "Windows.UI.Input.GestureRecognizer",
        "directmanipulation.dll",
        Inspectable,
        &[],
    ),
    // ── dataexchange.dll ───────────────────────────────────────────────
    class(
        "Windows.ApplicationModel.DataTransfer.DataPackage",
        "dataexchange.dll",
        Map,
        &[],
    ),
    class(
        "Windows.ApplicationModel.DataTransfer.Clipboard",
        "dataexchange.dll",
        StaticsOnly,
        &[("GetContent", Unsupported)],
    ),
    // ── bcp47langs.dll ─────────────────────────────────────────────────
    class(
        "Windows.Globalization.ApplicationLanguages",
        "bcp47langs.dll",
        StaticsOnly,
        &[("get_PrimaryLanguageOverride", PrimaryLanguage)],
    ),
    // ── geolocation.dll ────────────────────────────────────────────────
    class(
        "Windows.Devices.Geolocation.PositionSource",
        "geolocation.dll",
        StaticsOnly,
        &[("RequestAccessAsync", GeolocationAccess)],
    ),
    // ── gamingtcui.dll ─────────────────────────────────────────────────
    class(
        "Windows.Gaming.UI.GameInvite",
        "gamingtcui.dll",
        StaticsOnly,
        &[("get_IsSupported", Unsupported)],
    ),
    // ── appxdeploymentclient.dll ───────────────────────────────────────
    class(
        "Windows.Management.Deployment.PackageManager",
        "appxdeploymentclient.dll",
        Inspectable,
        &[],
    ),
];

/// The class row for `name` (case-insensitive).
#[must_use]
pub(crate) fn find_class(name: &str) -> Option<&'static ClassSpec> {
    CLASSES
        .iter()
        .find(|spec| spec.name.eq_ignore_ascii_case(name))
}

/// The class row for `name`, provided `library` is the server that owns it.
///
/// This is what a server's `DllGetActivationFactory` checks: `windows.storage.dll`
/// asked for `Windows.Gaming.Input.Gamepad` answers `CLASS_E_CLASSNOTAVAILABLE`,
/// which is the contract every activation server follows.
#[must_use]
pub(crate) fn find_class_in(name: &str, library: &str) -> Option<&'static ClassSpec> {
    find_class(name).filter(|spec| spec.library.eq_ignore_ascii_case(library))
}

// ── Activation ─────────────────────────────────────────────────────────

/// `RoGetActivationFactory(HSTRING classId, REFIID riid, void **factory)`.
pub(crate) fn handle_get_activation_factory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let class_hstring = ctx.engine.read_rcx()?;
    let riid_ptr = ctx.engine.read_rdx()?;
    let out = ctx.engine.read_r8()?;
    super::activation_factory_for(ctx, class_hstring, riid_ptr, out)
}

/// `RoActivateInstance(HSTRING classId, IInspectable **instance)`.
pub(crate) fn handle_activate_instance(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let class_hstring = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let class = read_hstring(&mut *ctx.engine, class_hstring)?;
    let Some(spec) = find_class(&class) else {
        return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
    };
    let Some(instance) = services::create_instance(&mut *ctx.engine, ctx.state, spec)? else {
        return ctx.finish(E_ILLEGAL_STATE);
    };
    if instance == 0 {
        return ctx.finish(super::E_OUTOFMEMORY);
    }
    write_object_out(&mut *ctx.engine, out, instance)?;
    ctx.finish(S_OK)
}

/// `DllGetActivationFactory(HSTRING classId, IActivationFactory **factory)` —
/// the export every activation server serves, restricted to the classes
/// `library` owns.
pub(crate) fn dll_get_activation_factory(
    ctx: &mut HandlerContext<'_>,
    library: &str,
) -> Result<WinApiHandlerResult> {
    let class_hstring = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let class = read_hstring(&mut *ctx.engine, class_hstring)?;
    let Some(spec) = find_class_in(&class, library) else {
        write_u64(&mut *ctx.engine, out, 0)?;
        return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
    };
    let factory = create_factory(&mut *ctx.engine, ctx.state, spec, false)?;
    if factory == 0 {
        return ctx.finish(super::E_OUTOFMEMORY);
    }
    write_object_out(&mut *ctx.engine, out, factory)?;
    ctx.finish(S_OK)
}

/// Resolve a `(class, IID)` pair into the factory object the caller asked for.
///
/// A class with statics serves *two* objects: the `IActivationFactory` (whose
/// slot 6 is `ActivateInstance`) and the statics interface (whose slot 6 is its
/// first statics method). A caller that asks for anything other than the base
/// factory IIDs gets the statics object — WIE cannot tell which statics
/// interface was named, and the slot routing is keyed on the class anyway, so
/// the object answers whichever statics method that IID's slots name.
pub(crate) fn get_activation_factory(
    ctx: &mut HandlerContext<'_>,
    class: &str,
    riid_ptr: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let Some(spec) = find_class(class) else {
        return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
    };
    let wants_base = if riid_ptr == 0 {
        true
    } else {
        let mut iid = [0_u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        iid == IID_IUNKNOWN || iid == IID_IINSPECTABLE || iid == IID_IACTIVATION_FACTORY
    };
    if !wants_base && spec.statics.is_empty() {
        return ctx.finish(E_NOINTERFACE);
    }
    let factory = create_factory(&mut *ctx.engine, ctx.state, spec, !wants_base)?;
    if factory == 0 {
        return ctx.finish(super::E_OUTOFMEMORY);
    }
    write_object_out(&mut *ctx.engine, out, factory)?;
    ctx.finish(S_OK)
}

/// Allocate the `IActivationFactory` (or the statics half) for `spec`.
pub(crate) fn create_factory(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    spec: &ClassSpec,
    statics: bool,
) -> Result<u64> {
    let iface = if statics {
        IFACE_STATICS
    } else {
        IFACE_ACTIVATION_FACTORY
    };
    alloc_object(engine, state, iface, spec.name, Payload::Factory)
}

/// Answer one `IActivationFactory` / statics vtable slot.
pub(crate) fn dispatch_factory_slot(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    let Some(class) = ctx
        .state
        .winrt()
        .object(this)
        .map(|object| object.class.clone())
    else {
        return ctx.finish(E_NOINTERFACE);
    };
    let Some(spec) = find_class(&class) else {
        return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
    };
    if iface == IFACE_ACTIVATION_FACTORY {
        // 6: ActivateInstance(IInspectable **instance)
        if slot != 6 {
            return ctx.finish(super::E_NOTIMPL);
        }
        let out = ctx.engine.read_rdx()?;
        if out == 0 {
            return ctx.finish(E_POINTER);
        }
        let Some(instance) = services::create_instance(&mut *ctx.engine, ctx.state, spec)? else {
            return ctx.finish(E_ILLEGAL_STATE);
        };
        if instance == 0 {
            return ctx.finish(super::E_OUTOFMEMORY);
        }
        write_object_out(&mut *ctx.engine, out, instance)?;
        return ctx.finish(S_OK);
    }
    // Statics: slot 6 + index into the class's method list.
    let index = usize::from(slot).saturating_sub(6);
    let Some((_, op)) = spec.statics.get(index) else {
        return ctx.finish(super::E_NOTIMPL);
    };
    let op = *op;
    services::dispatch_statics(ctx, op)
}
