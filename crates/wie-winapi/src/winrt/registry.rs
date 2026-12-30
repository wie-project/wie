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
    /// `Windows.Data.Xml.Dom.XmlDocument`.
    XmlDocument,
}

/// What a statics method does.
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
    /// `CoreApplication.Id`.
    CoreApplicationId,
    /// `CoreWindow.GetForCurrentThread()`.
    CoreWindowCurrent,
    /// `ApplicationView.GetForCurrentView()`.
    ApplicationViewCurrent,
    /// `DisplayInformation.GetForCurrentView()`.
    DisplayInformationCurrent,
    /// `GeographicRegion.CreateGeographicRegion(HSTRING)`.
    CreateRegion,
    /// `Language.CreateLanguage(HSTRING)`.
    CreateLanguage,
    /// `ApplicationLanguages.PrimaryLanguageOverride`,
    /// `Language.CurrentInputMethodLanguageTag`.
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
    /// `CryptographicBuffer.CreateFromByteArray(UINT32, BYTE *)`.
    BufferFromBytes,
    /// `CryptographicBuffer.GenerateRandom(UINT32)`.
    RandomBuffer,
    /// `CryptographicBuffer.ConvertStringToBinary(HSTRING, …)`.
    BufferFromString,
    /// `HostName.CreateHostName(HSTRING)`.
    HostNameFromString,
    /// `NetworkInformation.GetInternetConnectionProfile()`.
    InternetConnectionProfile,
    /// `SpeechSynthesizer.AllVoices`.
    SpeechVoices,
    /// `MediaDevice.GetDefaultAudioRenderId(…): HSTRING`.
    DefaultAudioRender,
    /// `DeviceInformation.FindAllAsync(…)`, with the index of its out-argument.
    DeviceFindAll(usize),
    /// `BluetoothAdapter.GetDefaultAsync()`.
    BluetoothDefault,
    /// `Accelerometer.GetDefault()`.
    AccelerometerDefault,
    /// `Geolocator.RequestAccessAsync()`.
    GeolocationAccess,
    /// `Launcher.LaunchUriAsync(Uri)`.
    LaunchUri,
    /// A `BOOLEAN` property whose honest answer is `false`.
    Unsupported,
    /// `Colors.Black`.
    ColorBlack,
    /// `ColorHelper.FromArgb(BYTE, BYTE, BYTE, BYTE)`.
    ColorFromArgb,
    /// `add_…(handler, token *)` of an event that never fires.
    EventAdd,
    /// `remove_…(token)` of such an event.
    EventRemove,
    /// `Package.Current`.
    PackageCurrent,
    /// `XamlReader.Load(HSTRING)`.
    XamlReaderLoad,
    /// `Application.Current`.
    XamlApplicationCurrent,
    /// `Window.Current`.
    XamlWindowCurrent,
    /// `ToastNotificationManager.CreateToastNotifier()`.
    ToastCreateNotifier,
    /// `ToastNotificationManager.CreateToastNotifier(HSTRING)`.
    ToastCreateNotifierWithId,
    /// `ToastNotificationManager.GetTemplateContent(ToastTemplateType)`.
    ToastGetTemplateContent,
    /// `ToastNotificationManager.History`.
    ToastHistory,
    /// `ToastNotification.CreateToastNotification(IXmlDocument)`.
    ToastCreateNotification,
}

/// One statics interface of a class: its IID as the number its `{…}` spelling
/// writes, the length of its vtable, and the methods WIE answers, each by its
/// slot in the SDK. The others are `E_NOTIMPL`.
#[derive(Debug)]
pub(crate) struct Statics(
    pub(crate) u128,
    pub(crate) u8,
    pub(crate) &'static [(u8, &'static str, StaticsOp)],
);

/// One runtime class.
#[derive(Debug)]
pub(crate) struct ClassSpec {
    /// The runtime class name a guest passes as an `HSTRING`.
    pub(crate) name: &'static str,
    /// The activation server that owns it.
    pub(crate) library: &'static str,
    /// What an instance is.
    pub(crate) kind: ClassKind,
    /// The statics interfaces WIE answers something of.
    pub(crate) statics: &'static [Statics],
}

/// Constructor so [`CLASSES`] stays one line per class.
const fn class(
    name: &'static str,
    library: &'static str,
    kind: ClassKind,
    statics: &'static [Statics],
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
    Map, Region, StaticsOnly, UISettings, Uri, XamlApplication, XamlElement, XamlWindow,
    XmlDocument,
};
use StaticsOp::{
    AccelerometerDefault, ApplicationDataCurrent, ApplicationViewCurrent, BluetoothDefault,
    BufferFromBytes, BufferFromString, ColorBlack, ColorFromArgb, CoreApplicationId,
    CoreWindowCurrent, CreateDispatcherQueue, CreateLanguage, CreateRegion, DefaultAudioRender,
    DeviceFindAll, DispatcherQueueForCurrentThread, DisplayInformationCurrent, DocumentsLibrary,
    EventAdd, EventRemove, FileFromPath, FolderFromPath, Gamepads, GeolocationAccess,
    HostNameFromString, InternetConnectionProfile, LaunchUri, PackageCurrent, PicturesLibrary,
    PrimaryLanguage, PropertyFromBoolean, PropertyFromDouble, PropertyFromInt32,
    PropertyFromString, PropertyFromUInt32, RandomBuffer, SpeechVoices, ToastCreateNotification,
    ToastCreateNotifier, ToastCreateNotifierWithId, ToastGetTemplateContent, ToastHistory,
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
            // IPropertyValueStatics
            Statics(
                0x629BDBC8_D932_4FF4_96B9_8D96C5C1E858,
                45,
                &[
                    (10, "CreateInt32", PropertyFromInt32),
                    (11, "CreateUInt32", PropertyFromUInt32),
                    (15, "CreateDouble", PropertyFromDouble),
                    (17, "CreateBoolean", PropertyFromBoolean),
                    (18, "CreateString", PropertyFromString),
                ],
            ),
        ],
    ),
    class(
        "Windows.Foundation.Uri",
        "windows.foundation.dll",
        Uri,
        &[
            // IUriRuntimeClassFactory
            Statics(
                0x44A9796F_723E_4FDF_A218_033E75B0C084,
                8,
                &[(6, "CreateUri", UriCreate)],
            ),
        ],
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
        &[
            // IStorageFolderStatics
            Statics(
                0x08F327FF_85D5_48B9_AEE9_28511E339F9F,
                7,
                &[(6, "GetFolderFromPathAsync", FolderFromPath)],
            ),
        ],
    ),
    class(
        "Windows.Storage.StorageFile",
        "windows.storage.dll",
        File(TEMP_DOCUMENT),
        &[
            // IStorageFileStatics
            Statics(
                0x5984C710_DAF2_43C8_8BB4_A4D3EACFD03F,
                12,
                &[(6, "GetFileFromPathAsync", FileFromPath)],
            ),
        ],
    ),
    class(
        "Windows.Storage.KnownFolders",
        "windows.storage.dll",
        StaticsOnly,
        &[
            // IKnownFoldersStatics
            Statics(
                0x5A2A7520_4802_452D_9AD9_4351ADA7EC35,
                13,
                &[
                    (7, "get_PicturesLibrary", PicturesLibrary),
                    (9, "get_DocumentsLibrary", DocumentsLibrary),
                ],
            ),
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
        &[
            // IApplicationDataStatics
            Statics(
                0x5612147B_E843_45E3_94D8_06169E3C8E17,
                7,
                &[(6, "get_Current", ApplicationDataCurrent)],
            ),
        ],
    ),
    // ── windows.system.dll ─────────────────────────────────────────────
    class(
        "Windows.System.Launcher",
        "windows.system.dll",
        StaticsOnly,
        &[
            // ILauncherStatics
            Statics(
                0x277151C3_9E3E_42F6_91A4_5DFDEB232451,
                10,
                &[(8, "LaunchUriAsync", LaunchUri)],
            ),
        ],
    ),
    class(
        "Windows.System.User",
        "windows.system.dll",
        StaticsOnly,
        &[],
    ),
    // ── windows.system.profile.systemid.dll ────────────────────────────
    class(
        "Windows.System.Profile.SystemIdentification",
        "windows.system.profile.systemid.dll",
        StaticsOnly,
        &[],
    ),
    // ── windows.gaming.input.dll ───────────────────────────────────────
    class(
        "Windows.Gaming.Input.Gamepad",
        "windows.gaming.input.dll",
        Gamepad,
        &[
            // IGamepadStatics
            Statics(
                0x8BBCE529_D49C_39E9_9560_E47DDE96B7C8,
                11,
                &[
                    (6, "add_GamepadAdded", EventAdd),
                    (7, "remove_GamepadAdded", EventRemove),
                    (8, "add_GamepadRemoved", EventAdd),
                    (9, "remove_GamepadRemoved", EventRemove),
                    (10, "get_Gamepads", Gamepads),
                ],
            ),
        ],
    ),
    // ── windows.gaming.ui.dll ──────────────────────────────────────────
    class(
        "Windows.Gaming.UI.GameBar",
        "windows.gaming.ui.dll",
        StaticsOnly,
        &[
            // IGameBarStatics
            Statics(
                0x1DB9A292_CC78_4173_BE45_B61E67283EA7,
                12,
                &[
                    (6, "add_VisibilityChanged", EventAdd),
                    (7, "remove_VisibilityChanged", EventRemove),
                    (8, "add_IsInputRedirectedChanged", EventAdd),
                    (9, "remove_IsInputRedirectedChanged", EventRemove),
                    (10, "get_Visible", Unsupported),
                    (11, "get_IsInputRedirected", Unsupported),
                ],
            ),
        ],
    ),
    // ── windows.globalization.dll ──────────────────────────────────────
    class(
        "Windows.Globalization.Language",
        "windows.globalization.dll",
        Language("en-US"),
        &[
            // ILanguageFactory
            Statics(
                0x9B0252AC_0C27_44F8_B792_9793FB66C63E,
                7,
                &[(6, "CreateLanguage", CreateLanguage)],
            ),
            // ILanguageStatics
            Statics(
                0xB23CD557_0865_46D4_89B8_D59BE8990F0D,
                8,
                &[(7, "get_CurrentInputMethodLanguageTag", PrimaryLanguage)],
            ),
        ],
    ),
    class(
        "Windows.Globalization.GeographicRegion",
        "windows.globalization.dll",
        Region("US"),
        &[
            // IGeographicRegionFactory
            Statics(
                0x53425270_77B4_426B_859F_81E19D512546,
                7,
                &[(6, "CreateGeographicRegion", CreateRegion)],
            ),
        ],
    ),
    // ── windows.graphics.dll ───────────────────────────────────────────
    class(
        "Windows.Graphics.Display.DisplayInformation",
        "windows.graphics.dll",
        DisplayInformation,
        &[
            // IDisplayInformationStatics
            Statics(
                0xC6A02A6C_D452_44DC_BA07_96F3C6ADF9D1,
                11,
                &[
                    (6, "GetForCurrentView", DisplayInformationCurrent),
                    (9, "add_DisplayContentsInvalidated", EventAdd),
                    (10, "remove_DisplayContentsInvalidated", EventRemove),
                ],
            ),
        ],
    ),
    // ── windows.networking.dll ─────────────────────────────────────────
    class(
        "Windows.Networking.HostName",
        "windows.networking.dll",
        StaticsOnly,
        &[
            // IHostNameFactory
            Statics(
                0x458C23ED_712F_4576_ADF1_C20B2C643558,
                7,
                &[(6, "CreateHostName", HostNameFromString)],
            ),
        ],
    ),
    // ── windows.networking.connectivity.dll ────────────────────────────
    class(
        "Windows.Networking.Connectivity.NetworkInformation",
        "windows.networking.connectivity.dll",
        StaticsOnly,
        &[
            // INetworkInformationStatics
            Statics(
                0x5074F851_950D_4165_9C15_365619481EEA,
                14,
                &[
                    (7, "GetInternetConnectionProfile", InternetConnectionProfile),
                    (12, "add_NetworkStatusChanged", EventAdd),
                    (13, "remove_NetworkStatusChanged", EventRemove),
                ],
            ),
        ],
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
        &[],
    ),
    // ── windows.media.speech.dll ───────────────────────────────────────
    class(
        "Windows.Media.SpeechSynthesis.SpeechSynthesizer",
        "windows.media.speech.dll",
        Inspectable,
        &[
            // IInstalledVoicesStatic
            Statics(
                0x7D526ECC_7533_4C3F_85BE_888C2BAEEBDC,
                8,
                &[(6, "get_AllVoices", SpeechVoices)],
            ),
        ],
    ),
    // ── windows.media.devices.dll ──────────────────────────────────────
    class(
        "Windows.Media.Devices.MediaDevice",
        "windows.media.devices.dll",
        StaticsOnly,
        &[
            // IMediaDeviceStatics
            Statics(
                0xAA2D9A40_909F_4BBA_BF8B_0C0D296F14F0,
                15,
                &[
                    (10, "GetDefaultAudioRenderId", DefaultAudioRender),
                    (11, "add_DefaultAudioCaptureDeviceChanged", EventAdd),
                    (12, "remove_DefaultAudioCaptureDeviceChanged", EventRemove),
                    (13, "add_DefaultAudioRenderDeviceChanged", EventAdd),
                    (14, "remove_DefaultAudioRenderDeviceChanged", EventRemove),
                ],
            ),
        ],
    ),
    // ── windows.devices.enumeration.dll ────────────────────────────────
    class(
        "Windows.Devices.Enumeration.DeviceInformation",
        "windows.devices.enumeration.dll",
        StaticsOnly,
        &[
            // IDeviceInformationStatics
            Statics(
                0xC17F100E_3A46_4A78_8013_769DC9B97390,
                16,
                &[
                    (8, "FindAllAsync", DeviceFindAll(1)),
                    (9, "FindAllAsyncDeviceClass", DeviceFindAll(2)),
                    (10, "FindAllAsyncAqsFilter", DeviceFindAll(2)),
                    (
                        11,
                        "FindAllAsyncAqsFilterAndAdditionalProperties",
                        DeviceFindAll(3),
                    ),
                ],
            ),
        ],
    ),
    // ── windows.devices.bluetooth.dll ──────────────────────────────────
    class(
        "Windows.Devices.Bluetooth.BluetoothAdapter",
        "windows.devices.bluetooth.dll",
        StaticsOnly,
        &[
            // IBluetoothAdapterStatics
            Statics(
                0x8B02FB6A_AC4C_4741_8661_8EAB7D17EA9F,
                9,
                &[(8, "GetDefaultAsync", BluetoothDefault)],
            ),
        ],
    ),
    // ── windows.devices.usb.dll ────────────────────────────────────────
    class(
        "Windows.Devices.Usb.UsbDevice",
        "windows.devices.usb.dll",
        StaticsOnly,
        &[],
    ),
    // ── windows.devices.sensors.dll ────────────────────────────────────
    class(
        "Windows.Devices.Sensors.Accelerometer",
        "windows.devices.sensors.dll",
        Inspectable,
        &[
            // IAccelerometerStatics
            Statics(
                0xA5E28B74_5A87_4A2D_BECC_0F906EA061DD,
                7,
                &[(6, "GetDefault", AccelerometerDefault)],
            ),
        ],
    ),
    // ── windows.devices.geolocation.dll ────────────────────────────────
    class(
        "Windows.Devices.Geolocation.Geolocator",
        "windows.devices.geolocation.dll",
        Inspectable,
        &[
            // IGeolocatorStatics
            Statics(
                0x9A8E7571_2DF5_4591_9F87_EB5FD894E9B7,
                9,
                &[(6, "RequestAccessAsync", GeolocationAccess)],
            ),
        ],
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
        Inspectable,
        &[],
    ),
    // ── windows.security.cryptography.dll ──────────────────────────────
    class(
        "Windows.Security.Cryptography.CryptographicBuffer",
        "windows.security.cryptography.dll",
        StaticsOnly,
        &[
            // ICryptographicBufferStatics
            Statics(
                0x320B7E22_3CB0_4CDF_8663_1D28910065EB,
                17,
                &[
                    (7, "GenerateRandom", RandomBuffer),
                    (9, "CreateFromByteArray", BufferFromBytes),
                    (15, "ConvertStringToBinary", BufferFromString),
                ],
            ),
        ],
    ),
    // ── windows.applicationmodel.dll ───────────────────────────────────
    class(
        "Windows.ApplicationModel.Package",
        "windows.applicationmodel.dll",
        StaticsOnly,
        &[
            // IPackageStatics
            Statics(
                0x4E534BDF_2960_4878_97A4_9624DEB72F2D,
                7,
                &[(6, "get_Current", PackageCurrent)],
            ),
        ],
    ),
    class(
        "Windows.ApplicationModel.DesignMode",
        "windows.applicationmodel.dll",
        StaticsOnly,
        &[
            // IDesignModeStatics
            Statics(
                0x2C3893CC_F81A_4E7A_B857_76A80887E185,
                7,
                &[(6, "get_DesignModeEnabled", Unsupported)],
            ),
            // IDesignModeStatics2
            Statics(
                0x80CF8137_B064_4858_BEC8_3EBA22357535,
                7,
                &[(6, "get_DesignMode2Enabled", Unsupported)],
            ),
        ],
    ),
    // ── windows.data.json.dll ──────────────────────────────────────────
    class(
        "Windows.Data.Json.JsonValue",
        "windows.data.json.dll",
        StaticsOnly,
        &[],
    ),
    class(
        "Windows.Data.Json.JsonObject",
        "windows.data.json.dll",
        Map,
        &[],
    ),
    // ── windows.data.xml.dom.dll ───────────────────────────────────────
    class(
        "Windows.Data.Xml.Dom.XmlDocument",
        "windows.data.xml.dom.dll",
        XmlDocument,
        &[],
    ),
    // ── windows.ui.dll ─────────────────────────────────────────────────
    class(
        "Windows.UI.Colors",
        "windows.ui.dll",
        StaticsOnly,
        &[
            // IColorsStatics
            Statics(
                0xCFF52E04_CCA6_4614_A17E_754910C84A99,
                147,
                &[(13, "get_Black", ColorBlack)],
            ),
        ],
    ),
    class(
        "Windows.UI.ColorHelper",
        "windows.ui.dll",
        StaticsOnly,
        &[
            // IColorHelperStatics
            Statics(
                0x8504DBEA_FB6A_4144_A6C2_33499C9284F5,
                7,
                &[(6, "FromArgb", ColorFromArgb)],
            ),
        ],
    ),
    // ── windows.ui.notifications.dll ───────────────────────────────────
    class(
        "Windows.UI.Notifications.ToastNotificationManager",
        "windows.ui.notifications.dll",
        StaticsOnly,
        &[
            // IToastNotificationManagerStatics
            Statics(
                0x50AC103F_D235_4598_BBEF_98FE4D1A3AD4,
                9,
                &[
                    (6, "CreateToastNotifier", ToastCreateNotifier),
                    (7, "CreateToastNotifierWithId", ToastCreateNotifierWithId),
                    (8, "GetTemplateContent", ToastGetTemplateContent),
                ],
            ),
            // IToastNotificationManagerStatics2
            Statics(
                0x7AB93C52_0E48_4750_BA9D_1A4113981847,
                7,
                &[(6, "get_History", ToastHistory)],
            ),
        ],
    ),
    class(
        "Windows.UI.Notifications.ToastNotification",
        "windows.ui.notifications.dll",
        StaticsOnly,
        &[
            // IToastNotificationFactory
            Statics(
                0x04124B20_82C6_4229_B109_FD9ED4662B53,
                7,
                &[(6, "CreateToastNotification", ToastCreateNotification)],
            ),
        ],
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
        &[
            // IApplicationViewStatics2
            Statics(
                0xAF338AE5_CF64_423C_85E5_F3E72448FB23,
                9,
                &[(6, "GetForCurrentView", ApplicationViewCurrent)],
            ),
        ],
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
        &[
            // IApplicationStatics
            Statics(
                0x06499997_F7B4_45FE_B763_7577D1D3CB4A,
                10,
                &[(6, "get_Current", XamlApplicationCurrent)],
            ),
        ],
    ),
    class(
        "Windows.UI.Xaml.Window",
        "windows.ui.xaml.dll",
        XamlWindow,
        &[
            // IWindowStatics
            Statics(
                0x93328409_4EA1_4AFA_83DC_0C4E73E88BB1,
                7,
                &[(6, "get_Current", XamlWindowCurrent)],
            ),
        ],
    ),
    class(
        "Windows.UI.Xaml.Markup.XamlReader",
        "windows.ui.xaml.dll",
        StaticsOnly,
        &[
            // IXamlReaderStatics
            Statics(
                0x9891C6BD_534F_4955_B85A_8A8DC0DCA602,
                8,
                &[(6, "Load", XamlReaderLoad)],
            ),
        ],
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
        &[
            // IDispatcherQueueControllerStatics
            Statics(
                0x0A6C98E0_5198_49A2_A313_3F70D1F13C27,
                7,
                &[(6, "CreateOnDedicatedThread", CreateDispatcherQueue)],
            ),
        ],
    ),
    class(
        "Windows.System.DispatcherQueue",
        "coremessaging.dll",
        DispatcherQueue,
        &[
            // IDispatcherQueueStatics
            Statics(
                0xA96D83D7_9371_4517_9245_D0824AC12C74,
                7,
                &[(6, "GetForCurrentThread", DispatcherQueueForCurrentThread)],
            ),
        ],
    ),
    // ── twinapi.appcore.dll ────────────────────────────────────────────
    class(
        "Windows.ApplicationModel.Core.CoreApplication",
        "twinapi.appcore.dll",
        Inspectable,
        &[
            // ICoreApplication
            Statics(
                0x0AACF7A4_5E1D_49DF_8034_FB6A68BC5ED1,
                15,
                &[
                    (6, "get_Id", CoreApplicationId),
                    (7, "add_Suspending", EventAdd),
                    (8, "remove_Suspending", EventRemove),
                    (9, "add_Resuming", EventAdd),
                    (10, "remove_Resuming", EventRemove),
                ],
            ),
        ],
    ),
    class(
        "Windows.UI.Core.CoreWindow",
        "twinapi.appcore.dll",
        CoreWindow,
        &[
            // ICoreWindowStatic
            Statics(
                0x4D239005_3C2A_41B1_9022_536BB9CF93B1,
                7,
                &[(6, "GetForCurrentThread", CoreWindowCurrent)],
            ),
        ],
    ),
    class(
        "Windows.ApplicationModel.Core.CoreApplicationView",
        "twinapi.appcore.dll",
        ApplicationView,
        &[],
    ),
    // ── threadpoolwinrt.dll ────────────────────────────────────────────
    class(
        "Windows.System.Threading.ThreadPool",
        "threadpoolwinrt.dll",
        StaticsOnly,
        &[],
    ),
    class(
        "Windows.System.Threading.ThreadPoolTimer",
        "threadpoolwinrt.dll",
        StaticsOnly,
        &[],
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
        &[],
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
        &[],
    ),
    // ── bcp47langs.dll ─────────────────────────────────────────────────
    class(
        "Windows.Globalization.ApplicationLanguages",
        "bcp47langs.dll",
        StaticsOnly,
        &[
            // IApplicationLanguagesStatics
            Statics(
                0x75B40847_0A4C_4A92_9565_FD63C95F7AED,
                10,
                &[(6, "get_PrimaryLanguageOverride", PrimaryLanguage)],
            ),
        ],
    ),
    // ── geolocation.dll ────────────────────────────────────────────────
    class(
        "Windows.Devices.Geolocation.PositionSource",
        "geolocation.dll",
        StaticsOnly,
        &[],
    ),
    // ── gamingtcui.dll ─────────────────────────────────────────────────
    class(
        "Windows.Gaming.UI.GameInvite",
        "gamingtcui.dll",
        StaticsOnly,
        &[],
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
    let factory = create_factory(&mut *ctx.engine, ctx.state, spec, None)?;
    if factory == 0 {
        return ctx.finish(super::E_OUTOFMEMORY);
    }
    write_object_out(&mut *ctx.engine, out, factory)?;
    ctx.finish(S_OK)
}

/// Resolve a `(class, IID)` pair into the factory object the caller asked for.
///
/// The base factory and each statics interface have a vtable of their own, so
/// each is an object of its own. An interface that is not in the class's row is
/// `E_NOINTERFACE`: a guess would run another method than the one called.
pub(crate) fn get_activation_factory(
    ctx: &mut HandlerContext<'_>,
    class: &str,
    riid_ptr: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let Some(spec) = find_class(class) else {
        return ctx.finish(CLASS_E_CLASSNOTAVAILABLE);
    };
    let statics = if riid_ptr == 0 {
        None
    } else {
        let mut iid = [0_u8; 16];
        read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
        if iid == IID_IUNKNOWN || iid == IID_IINSPECTABLE {
            None
        } else if let Some((_, statics)) = factory_shape(spec.name, &iid) {
            statics
        } else {
            write_u64(&mut *ctx.engine, out, 0)?;
            return ctx.finish(E_NOINTERFACE);
        }
    };
    let factory = create_factory(&mut *ctx.engine, ctx.state, spec, statics)?;
    if factory == 0 {
        return ctx.finish(super::E_OUTOFMEMORY);
    }
    write_object_out(&mut *ctx.engine, out, factory)?;
    ctx.finish(S_OK)
}

/// The interface shape `iid` names on the factory of `class`, with its methods
/// when it is a statics interface.
pub(crate) fn factory_shape(
    class: &str,
    iid: &[u8; 16],
) -> Option<(u16, Option<&'static Statics>)> {
    if *iid == IID_IACTIVATION_FACTORY {
        return Some((IFACE_ACTIVATION_FACTORY, None));
    }
    let statics = find_class(class)?
        .statics
        .iter()
        .find(|statics| super::iid(statics.0) == *iid)?;
    Some((IFACE_STATICS, Some(statics)))
}

/// Allocate the `IActivationFactory` of `spec`, or one of its statics
/// interfaces.
pub(crate) fn create_factory(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    spec: &ClassSpec,
    statics: Option<&'static Statics>,
) -> Result<u64> {
    let iface = if statics.is_some() {
        IFACE_STATICS
    } else {
        IFACE_ACTIVATION_FACTORY
    };
    alloc_object(engine, state, iface, spec.name, Payload::Factory(statics))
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
    let Some((class, Payload::Factory(statics))) = ctx
        .state
        .winrt()
        .object(this)
        .map(|object| (object.class.clone(), object.payload.clone()))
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
    let Some((_, _, op)) =
        statics.and_then(|statics| statics.2.iter().find(|(at, _, _)| *at == slot))
    else {
        return ctx.finish(super::E_NOTIMPL);
    };
    services::dispatch_statics(ctx, *op)
}
