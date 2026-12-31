//! The Windows Runtime host stack.
//!
//! A WinRT guest reaches Windows through exactly one seam: an activation
//! server. `combase.dll` turns a runtime class name into an
//! `IActivationFactory`, the factory turns it into an object, and every method
//! on that object is a vtable slot. WIE implements the whole chain host-side:
//!
//! | DLLs | what a guest asks them for |
//! |---|---|
//! | `combase.dll` | `RoInitialize`, `RoGetActivationFactory`, `RoActivateInstance`, the six `Windows*String` (`HSTRING`) exports, and the `IWinRT_*` vtable slots every WinRT object's methods dispatch through |
//! | the 10 companion DLLs ([`companions`]) | `coremessaging` (the dispatcher queue), `twinapi.appcore` (`CoreApplication`/`CoreWindow`), `bcp47langs` (BCP-47 language APIs), plus the thread-pool, crypto, manipulation, data-exchange, geolocation, gaming-UI and AppX client servers |
//! | the 28 `windows.*.dll` activation servers ([`core_dlls`]) | `DllGetActivationFactory` / `DllCanUnloadNow` / `DllGetClassObject`, and the runtime classes each one owns |
//! | `windows.ui.xaml.dll` ([`xaml`]) | the retained UI engine: `XamlReader.Load`, the dependency-property store, and two-pass measure/arrange layout |
//!
//! # Why every object lives on the extended-COM window
//!
//! A WinRT method has no export name: the guest loads a vtable slot and calls
//! it. Each slot therefore has to be a host-stop address `wie-runtime` can
//! name, and the dense COM window is full. WinRT rides
//! [`EXT_COM_WINRT_BASE`](crate::fake_va::EXT_COM_WINRT_BASE) —
//! `0x0500..=0x05FF` — which [`crate::fake_va::ext_com_library_and_prefix`]
//! already routes to `"combase.dll"` with `"IWinRT_{iface:04X}::Slot{slot:03}"`
//! names. This module is the router for those names, so it is also the single
//! place `dispatch_table` needs an arm for.
//!
//! # Interfaces are shapes, classes are data
//!
//! A vtable slot number is only meaningful together with the interface it
//! belongs to, so the interface id is what the router switches on. WinRT's
//! generic interfaces (`IVectorView<T>`, `IAsyncOperation<T>`, …) have one
//! *shape* per interface family and one *payload type* per instantiation, so
//! WIE keeps one interface id per family and the element type in the object
//! ([`Payload`]). Runtime classes, by contrast, are data: [`registry`] holds a
//! [`registry::ClassSpec`] row per class naming its DLL, what
//! `ActivateInstance` builds, and its statics methods in slot order.
//!
//! # Deliberate limits
//!
//! * `QueryInterface` answers the IIDs in [`answer_iids`] plus `IUnknown`; any
//!   other IID is `E_NOINTERFACE`. WIE has no type library to resolve an
//!   interface from, so answering an unlisted IID would be guessing at a
//!   vtable shape instead of refusing it.
//! * `GetIids` reports an empty set: the IIDs are what a component-agnostic
//!   caller enumerates, and no guest WIE hosts iterates them in practice.
//! * Apartment marshalling, `RoRegisterActivationFactories`, and the
//!   `IComCallableWrapper` bridge do not exist: every object is an in-process
//!   host object and no guest thread ever crosses an apartment boundary with
//!   one.

pub(crate) mod async_op;
pub(crate) mod collections;
pub(crate) mod companions;
pub(crate) mod core_dlls;
pub(crate) mod hstring;
pub(crate) mod notifications;
pub(crate) mod objects;
pub(crate) mod registry;
pub(crate) mod services;
pub(crate) mod storage;
pub(crate) mod xaml;

#[cfg(test)]
mod tests;

use anyhow::Result;
use foldhash::HashMap;
use wie_cpu::CpuEngine;

use crate::fake_va::EXT_COM_WINRT_BASE;
use crate::guest_memory::{read_bytes, write_u32, write_u64};
use crate::host_com::{ComRefCounter, IID_IUNKNOWN, alloc_ext_com_object};
use crate::{HandlerContext, WinApiHandlerResult};

// ── HRESULTs ───────────────────────────────────────────────────────────
//
// The WinRT surface answers HRESULTs, never Win32 error codes, so every
// handler below returns one of these.

/// `S_OK`.
pub(crate) const S_OK: u64 = 0x0000_0000;
/// `S_FALSE`.
pub(crate) const S_FALSE: u64 = 0x0000_0001;
/// `E_NOTIMPL`.
pub(crate) const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_NOINTERFACE`.
pub(crate) const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_POINTER`.
pub(crate) const E_POINTER: u64 = 0x8000_4003;
/// `E_BOUNDS` — an index past the end of a vector or map.
pub(crate) const E_BOUNDS: u64 = 0x8000_000B;
/// `E_INVALIDARG`.
pub(crate) const E_INVALIDARG: u64 = 0x8007_0057;
/// `E_OUTOFMEMORY`.
pub(crate) const E_OUTOFMEMORY: u64 = 0x8007_000E;
/// `E_ILLEGAL_STATE_CHANGE` — `GetResults` on an operation that has not
/// finished, or a state transition WinRT does not allow.
pub(crate) const E_ILLEGAL_STATE: u64 = 0x8000_0011;
/// `HRESULT_FROM_WIN32(ERROR_INSUFFICIENT_BUFFER)` — the "call again with a
/// bigger buffer" answer the wide-string protocols are built on.
pub(crate) const E_INSUFFICIENT_BUFFER: u64 = 0x8007_007A;
/// `HRESULT_FROM_WIN32(APPMODEL_ERROR_NO_PACKAGE)` — what a class of the package
/// model answers a program that is not installed as a package.
pub(crate) const E_NO_PACKAGE: u64 = 0x8007_3D54;
/// `TYPE_E_TYPEMISMATCH` — an `IPropertyValue` read as a type it does not fit.
pub(crate) const E_TYPE_MISMATCH: u64 = 0x8002_8CA0;
/// `CLASS_E_CLASSNOTAVAILABLE` — no factory for that runtime class name.
pub(crate) const CLASS_E_CLASSNOTAVAILABLE: u64 = 0x8004_0111;

// ── Interface ids ──────────────────────────────────────────────────────
//
// One id per interface *shape*, as offsets from
// [`EXT_COM_WINRT_BASE`] so the family layout reads at a glance. The numbers
// must stay inside `0x0500..=0x05FF`: that is the range
// `fake_va::ext_com_library_and_prefix` routes to `combase.dll`.

/// `IActivationFactory`: `IInspectable` (slots 0–5) plus `ActivateInstance` (6).
pub(crate) const IFACE_ACTIVATION_FACTORY: u16 = EXT_COM_WINRT_BASE;

/// One of a class's statics interfaces: `IInspectable` (0–5), then the methods
/// at the slots its [`registry::Statics`] gives them.
pub(crate) const IFACE_STATICS: u16 = EXT_COM_WINRT_BASE + 1;

/// `IAsyncAction`: 6 `put_Completed`, 7 `get_Completed`, 8 `GetResults`.
pub(crate) const IFACE_ASYNC_ACTION: u16 = EXT_COM_WINRT_BASE + 2;

/// `IAsyncOperation<T>`: 6 `put_Completed`, 7 `get_Completed`, 8 `GetResults`.
pub(crate) const IFACE_ASYNC_OPERATION: u16 = EXT_COM_WINRT_BASE + 3;

/// `IAsyncInfo`: 6 `get_Id`, 7 `get_Status`, 8 `get_ErrorCode`, 9 `Cancel`,
/// 10 `Close`.
pub(crate) const IFACE_ASYNC_INFO: u16 = EXT_COM_WINRT_BASE + 4;

/// `IVectorView<T>`: 6 `GetAt`, 7 `get_Size`, 8 `IndexOf`, 9 `GetMany`.
pub(crate) const IFACE_VECTOR_VIEW: u16 = EXT_COM_WINRT_BASE + 5;

/// `IMapView<K,V>`: 6 `Lookup`, 7 `get_Size`, 8 `HasKey`, 9 `Split`.
pub(crate) const IFACE_MAP_VIEW: u16 = EXT_COM_WINRT_BASE + 6;

/// A bare `IInspectable`: the shape of an object whose only contract is
/// identity (`IPropertyValue` results, session-style tokens, …).
pub(crate) const IFACE_INSPECTABLE: u16 = EXT_COM_WINRT_BASE + 7;

/// `IStorageItem`: 6/7 `RenameAsync` (7 with an option), 8/9 `DeleteAsync` (9
/// with an option), 10 `GetBasicPropertiesAsync`, 11 `get_Name`, 12 `get_Path`,
/// 13 `get_Attributes`, 14 `get_DateCreated`, 15 `IsOfType`.
pub(crate) const IFACE_STORAGE_ITEM: u16 = EXT_COM_WINRT_BASE + 8;

/// `IStorageFolder`: 6/7 `CreateFileAsync` (7 with an option),
/// 8/9 `CreateFolderAsync` (9 with an option), 10 `GetFileAsync`,
/// 11 `GetFolderAsync`, 12 `GetItemAsync`, 13 `GetFilesAsync`,
/// 14 `GetFoldersAsync`, 15 `GetItemsAsync`. Its `IStorageItem` is another
/// interface, through `QueryInterface`.
pub(crate) const IFACE_STORAGE_FOLDER: u16 = EXT_COM_WINRT_BASE + 9;

/// `IStorageFile`: 6 `get_FileType`, 7 `get_ContentType`, 8 `OpenAsync`,
/// 9 `OpenTransactedWriteAsync`, 10–12 `CopyAsync`, 13 `CopyAndReplaceAsync`,
/// 14–16 `MoveAsync`, 17 `MoveAndReplaceAsync`.
pub(crate) const IFACE_STORAGE_FILE: u16 = EXT_COM_WINRT_BASE + 0x0A;

/// `IBuffer`: 6 `get_Capacity`, 7 `get_Length`, 8 `put_Length`.
pub(crate) const IFACE_BUFFER: u16 = EXT_COM_WINRT_BASE + 0x0B;

/// `IMemoryBuffer`: 6 `CreateReference`.
pub(crate) const IFACE_MEMORY_BUFFER: u16 = EXT_COM_WINRT_BASE + 0x0C;

/// `IApplicationData`: 6 `get_Version`, 7 `SetVersionAsync`, 8 `ClearAllAsync`,
/// 9 `ClearAsync`, 10 `get_LocalSettings`, 11 `get_RoamingSettings`,
/// 12 `get_LocalFolder`, 13 `get_RoamingFolder`, 14 `get_TemporaryFolder`,
/// 15 `add_DataChanged`, 16 `remove_DataChanged`, 17 `SignalDataChanged`,
/// 18 `get_RoamingStorageQuota`.
pub(crate) const IFACE_APPLICATION_DATA: u16 = EXT_COM_WINRT_BASE + 0x0D;

/// `IUriRuntimeClass`: 6 `get_AbsoluteUri`, 7 `get_DisplayUri`,
/// 8 `get_Domain`, 9 `get_Extension`, 10 `get_Fragment`, 11 `get_Host`,
/// 12 `get_Password`, 13 `get_Path`, 14 `get_Query`, 15 `get_QueryParsed`,
/// 16 `get_RawUri`, 17 `get_SchemeName`, 18 `get_UserName`, 19 `get_Port`,
/// 20 `get_Suspicious`, 21 `Equals`, 22 `CombineUri`.
pub(crate) const IFACE_URI: u16 = EXT_COM_WINRT_BASE + 0x0E;

/// `IPropertyValue`: 6 `get_Type`, 7 `get_IsNumericScalar`, 8 `GetUInt8`,
/// 9 `GetInt16`, 10 `GetUInt16`, 11 `GetInt32`, 12 `GetUInt32`, 13 `GetInt64`,
/// 14 `GetUInt64`, 15 `GetSingle`, 16 `GetDouble`, 17 `GetChar16`,
/// 18 `GetBoolean`, 19 `GetString`, 20 `GetGuid`, 21 `GetDateTime`,
/// 22 `GetTimeSpan`, 23 `GetPoint`, 24 `GetSize`, 25 `GetRect`, 26–44 the same
/// types as arrays.
pub(crate) const IFACE_PROPERTY_VALUE: u16 = EXT_COM_WINRT_BASE + 0x0F;

/// `IGamepad`: 6 `get_Vibration`, 7 `put_Vibration`, 8 `GetCurrentReading`.
pub(crate) const IFACE_GAMEPAD: u16 = EXT_COM_WINRT_BASE + 0x10;

/// `ILanguage`: 6 `get_LanguageTag`, 7 `get_DisplayName`,
/// 8 `get_NativeName`, 9 `get_ScriptName`.
pub(crate) const IFACE_LANGUAGE: u16 = EXT_COM_WINRT_BASE + 0x11;

/// `IGeographicRegion`: 6 `get_Code`, 7 `get_CodeTwoLetter`,
/// 8 `get_CodeThreeLetter`, 9 `get_CodeThreeDigit`, 10 `get_DisplayName`,
/// 11 `get_NativeName`, 12 `get_CurrenciesInUse`.
pub(crate) const IFACE_GEOGRAPHIC_REGION: u16 = EXT_COM_WINRT_BASE + 0x12;

/// `IUISettings`: 6 `get_HandPreference`, 7 `get_CursorSize`, 8
/// `get_ScrollBarSize`, 9 `get_ScrollBarArrowSize`, 10
/// `get_ScrollBarThumbBoxSize`, 11 `get_MessageDuration`, 12
/// `get_AnimationsEnabled`, 13 `get_CaretBrowsingEnabled`, 14
/// `get_CaretBlinkRate`, 15 `get_CaretWidth`, 16 `get_DoubleClickTime`, 17
/// `get_MouseHoverTime`, 18 `UIElementColor`.
pub(crate) const IFACE_UI_SETTINGS: u16 = EXT_COM_WINRT_BASE + 0x13;

/// `IUISettings2`: 6 `get_TextScaleFactor`, 7 `add_TextScaleFactorChanged`,
/// 8 `remove_TextScaleFactorChanged`.
pub(crate) const IFACE_UI_SETTINGS2: u16 = EXT_COM_WINRT_BASE + 0x1E;

/// `IDispatcherQueue`: 6 `CreateTimer`, 7 `TryEnqueue`,
/// 8 `TryEnqueueWithPriority`, 9 `add_ShutdownStarting`,
/// 10 `remove_ShutdownStarting`, 11 `add_ShutdownCompleted`,
/// 12 `remove_ShutdownCompleted`.
pub(crate) const IFACE_DISPATCHER_QUEUE: u16 = EXT_COM_WINRT_BASE + 0x14;

/// `IDispatcherQueue2`: 6 `get_HasThreadAccess`.
pub(crate) const IFACE_DISPATCHER_QUEUE2: u16 = EXT_COM_WINRT_BASE + 0x1F;

/// `IDispatcherQueueController`: 6 `get_DispatcherQueue`, 7 `ShutdownQueueAsync`.
pub(crate) const IFACE_DISPATCHER_QUEUE_CONTROLLER: u16 = EXT_COM_WINRT_BASE + 0x15;

/// `ICoreWindow`: 6 `get_AutomationHostProvider`, 7 `get_Bounds`,
/// 8 `get_CustomProperties`, 9 `get_Dispatcher`, 10 `get_FlowDirection`,
/// 11 `put_FlowDirection`, 12 `get_IsInputEnabled`, 13 `put_IsInputEnabled`,
/// 14 `get_PointerCursor`, 15 `put_PointerCursor`, 16 `get_PointerPosition`,
/// 17 `get_Visible`, 18 `Activate`, 19 `Close`, 20 `GetAsyncKeyState`,
/// 21 `GetKeyState`, 22 `ReleasePointerCapture`, 23 `SetPointerCapture`, then
/// 24–57 the `add_` and `remove_` of 17 events, `add_` at the even slots.
pub(crate) const IFACE_CORE_WINDOW: u16 = EXT_COM_WINRT_BASE + 0x16;

/// `IDisplayInformation`: 6 `get_CurrentOrientation`, 7 `get_NativeOrientation`,
/// 8 `add_OrientationChanged`, 9 `remove_OrientationChanged`,
/// 10 `get_ResolutionScale`, 11 `get_LogicalDpi`, 12 `get_RawDpiX`,
/// 13 `get_RawDpiY`, 14 `add_DpiChanged`, 15 `remove_DpiChanged`,
/// 16 `get_StereoEnabled`, 17/18 its event, 19 `GetColorProfileAsync`,
/// 20/21 its event.
pub(crate) const IFACE_DISPLAY_INFORMATION: u16 = EXT_COM_WINRT_BASE + 0x17;

/// `IApplicationView`: 6 `get_Orientation`, 7 `get_AdjacentToLeftDisplayEdge`,
/// 8 `get_AdjacentToRightDisplayEdge`, 9 `get_IsFullScreen`,
/// 10 `get_IsOnLockScreen`, 11 `get_IsScreenCaptureEnabled`,
/// 12 `put_IsScreenCaptureEnabled`, 13 `put_Title`, 14 `get_Title`,
/// 15 `get_Id`, 16 `add_Consolidated`, 17 `remove_Consolidated`.
pub(crate) const IFACE_APPLICATION_VIEW: u16 = EXT_COM_WINRT_BASE + 0x18;

/// `IHostName`: 6 `get_IPInformation`, 7 `get_RawName`, 8 `get_DisplayName`,
/// 9 `get_CanonicalName`, 10 `get_Type`, 11 `IsEqual`.
pub(crate) const IFACE_HOST_NAME: u16 = EXT_COM_WINRT_BASE + 0x1C;

/// `IConnectionProfile`: 6 `get_ProfileName`, 7 `GetNetworkConnectivityLevel`,
/// 8 `GetNetworkNames`, 9 `GetConnectionCost`, 10 `GetDataPlanStatus`,
/// 11 `get_NetworkAdapter`, 12/13 `GetLocalUsage`,
/// 14 `get_NetworkSecuritySettings`.
pub(crate) const IFACE_CONNECTION_PROFILE: u16 = EXT_COM_WINRT_BASE + 0x20;

/// `IDependencyObject`, the interface every XAML element is handed out as:
/// 6 `GetValue`, 7 `SetValue`, 8 `ClearValue`, 9 `ReadLocalValue`,
/// 10 `GetAnimationBaseValue`, 11 `get_Dispatcher`. The others are a
/// `QueryInterface` away.
pub(crate) const IFACE_DEPENDENCY_OBJECT: u16 = EXT_COM_WINRT_BASE + 0x19;

/// `IUIElement`, 102 slots. The ones that answer: 6 `get_DesiredSize`,
/// 23 `get_RenderSize`, 41–90 the `add_` and `remove_` of 25 events, `add_` at
/// the odd slots, 91 `Measure`, 92 `Arrange`.
pub(crate) const IFACE_UI_ELEMENT: u16 = EXT_COM_WINRT_BASE + 0x21;

/// `IFrameworkElement`, 53 slots. The ones that answer: 13 `get_ActualWidth`,
/// 14 `get_ActualHeight`, 15–18 `Width` and `Height`, 31/32 `Margin`,
/// 33/34 `Name`, 40 `get_Parent`, 43–50 four events, `add_` at the odd slots.
pub(crate) const IFACE_FRAMEWORK_ELEMENT: u16 = EXT_COM_WINRT_BASE + 0x22;

/// `IPanel`: 6 `get_Children`, 7/8 `Background`, 9 `get_IsItemsHost`,
/// 10/11 `ChildrenTransitions`.
pub(crate) const IFACE_PANEL: u16 = EXT_COM_WINRT_BASE + 0x23;

/// `IVector<UIElement>`, a panel's children: 6 `GetAt`, 7 `get_Size`,
/// 8 `GetView`, 9 `IndexOf`, 10 `SetAt`, 11 `InsertAt`, 12 `RemoveAt`,
/// 13 `Append`, 14 `RemoveAtEnd`, 15 `Clear`, 16 `GetMany`, 17 `ReplaceAll`.
pub(crate) const IFACE_ELEMENT_COLLECTION: u16 = EXT_COM_WINRT_BASE + 0x24;

/// `IApplication` (`Windows.UI.Xaml.Application`): 6/7 `Resources`,
/// 8 `get_DebugSettings`, 9/10 `RequestedTheme`, 11–16 the `add_` and `remove_`
/// of 3 events, `add_` at the odd slots, 17 `Exit`.
pub(crate) const IFACE_XAML_APPLICATION: u16 = EXT_COM_WINRT_BASE + 0x1A;

/// `IWindow` (`Windows.UI.Xaml.Window`): 6 `get_Bounds`, 7 `get_Visible`,
/// 8/9 `Content`, 10 `get_CoreWindow`, 11 `get_Dispatcher`, 12–19 the `add_` and
/// `remove_` of 4 events, `add_` at the even slots, 20 `Activate`, 21 `Close`.
pub(crate) const IFACE_XAML_WINDOW: u16 = EXT_COM_WINRT_BASE + 0x1B;

/// `IUISettings3`: 6 `GetColorValue` (`UIColorType`, `Color *`),
/// 7 `add_ColorValuesChanged`, 8 `remove_ColorValuesChanged`.
///
/// The same runtime class as [`IFACE_UI_SETTINGS`], and deliberately a separate
/// shape: `IUISettings` spends slot 6 on `get_HandPreference` and reaches the
/// colour at slot 18 (`UIElementColor`), while `IUISettings3` puts
/// `GetColorValue` at slot 6 — one vtable cannot answer for both.
/// `QueryInterface` hands out a sibling object instead.
pub(crate) const IFACE_UI_SETTINGS3: u16 = EXT_COM_WINRT_BASE + 0x1D;

/// `IXmlDocument` (`Windows.Data.Xml.Dom.XmlDocument`).
pub(crate) const IFACE_XML_DOCUMENT: u16 = EXT_COM_WINRT_BASE + 0x25;
/// `IXmlDocumentIO`.
pub(crate) const IFACE_XML_DOCUMENT_IO: u16 = EXT_COM_WINRT_BASE + 0x26;
/// `IXmlNode`.
pub(crate) const IFACE_XML_NODE: u16 = EXT_COM_WINRT_BASE + 0x27;
/// `IXmlNodeSerializer`.
pub(crate) const IFACE_XML_NODE_SERIALIZER: u16 = EXT_COM_WINRT_BASE + 0x28;
/// `IXmlNodeSelector`.
pub(crate) const IFACE_XML_NODE_SELECTOR: u16 = EXT_COM_WINRT_BASE + 0x29;
/// `IXmlElement`.
pub(crate) const IFACE_XML_ELEMENT: u16 = EXT_COM_WINRT_BASE + 0x2A;
/// `IXmlAttribute`.
pub(crate) const IFACE_XML_ATTRIBUTE: u16 = EXT_COM_WINRT_BASE + 0x2B;
/// `IXmlText`.
pub(crate) const IFACE_XML_TEXT: u16 = EXT_COM_WINRT_BASE + 0x2C;
/// `IXmlNodeList`.
pub(crate) const IFACE_XML_NODE_LIST: u16 = EXT_COM_WINRT_BASE + 0x2D;
/// `IXmlNamedNodeMap`.
pub(crate) const IFACE_XML_NAMED_NODE_MAP: u16 = EXT_COM_WINRT_BASE + 0x2E;
/// `IToastNotifier`.
pub(crate) const IFACE_TOAST_NOTIFIER: u16 = EXT_COM_WINRT_BASE + 0x2F;
/// `IToastNotification`.
pub(crate) const IFACE_TOAST_NOTIFICATION: u16 = EXT_COM_WINRT_BASE + 0x30;
/// `IToastNotification2`.
pub(crate) const IFACE_TOAST_NOTIFICATION2: u16 = EXT_COM_WINRT_BASE + 0x31;
/// `IToastNotificationHistory`.
pub(crate) const IFACE_TOAST_NOTIFICATION_HISTORY: u16 = EXT_COM_WINRT_BASE + 0x32;
/// `IToastNotificationHistory2`.
pub(crate) const IFACE_TOAST_NOTIFICATION_HISTORY2: u16 = EXT_COM_WINRT_BASE + 0x33;

/// Vtable length of `IActivationFactory` (slots 0–6).
pub(crate) const ACTIVATION_FACTORY_SLOTS: u8 = 7;

// ── IIDs ───────────────────────────────────────────────────────────────
//
// A `GUID` in guest memory is `{ u32, u16, u16, u8[8] }` little-endian, so each
// array is the wire form of the documented `{…}` spelling.

/// The wire form of the `{…}` spelling written as one number.
#[must_use]
pub(crate) const fn iid(spelling: u128) -> [u8; 16] {
    let [
        a3,
        a2,
        a1,
        a0,
        b1,
        b0,
        c1,
        c0,
        d0,
        d1,
        d2,
        d3,
        d4,
        d5,
        d6,
        d7,
    ] = spelling.to_be_bytes();
    [
        a0, a1, a2, a3, b0, b1, c0, c1, d0, d1, d2, d3, d4, d5, d6, d7,
    ]
}

/// `IID_IInspectable` = `{AF86E2E0-B12D-4C6A-9C5A-D7AA65101E90}`.
pub(crate) const IID_IINSPECTABLE: [u8; 16] = [
    0xE0, 0xE2, 0x86, 0xAF, 0x2D, 0xB1, 0x6A, 0x4C, 0x9C, 0x5A, 0xD7, 0xAA, 0x65, 0x10, 0x1E, 0x90,
];

/// `IID_IActivationFactory` = `{00000035-0000-0000-C000-000000000046}`.
pub(crate) const IID_IACTIVATION_FACTORY: [u8; 16] = [
    0x35, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// `IID_IAsyncInfo` = `{00000036-0000-0000-C000-000000000046}`.
pub(crate) const IID_IASYNC_INFO: [u8; 16] = [
    0x36, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

/// `IID_IAsyncAction` = `{5A648006-843A-4DA9-865B-9D26E5DFAD7B}`.
pub(crate) const IID_IASYNC_ACTION: [u8; 16] = [
    0x06, 0x80, 0x64, 0x5A, 0x3A, 0x84, 0xA9, 0x4D, 0x86, 0x5B, 0x9D, 0x26, 0xE5, 0xDF, 0xAD, 0x7B,
];

/// `IID_IBuffer` = `{905A0FE0-BC53-11DF-8C49-001E4FC686DA}`.
pub(crate) const IID_IBUFFER: [u8; 16] = [
    0xE0, 0x0F, 0x5A, 0x90, 0x53, 0xBC, 0xDF, 0x11, 0x8C, 0x49, 0x00, 0x1E, 0x4F, 0xC6, 0x86, 0xDA,
];

/// `IID_IStorageItem` = `{4207A996-CA2F-42F7-BDE8-8B10457A7F30}`.
pub(crate) const IID_ISTORAGE_ITEM: [u8; 16] = [
    0x96, 0xA9, 0x07, 0x42, 0x2F, 0xCA, 0xF7, 0x42, 0xBD, 0xE8, 0x8B, 0x10, 0x45, 0x7A, 0x7F, 0x30,
];

/// `IID_IStorageFolder`.
pub(crate) const IID_ISTORAGE_FOLDER: [u8; 16] = iid(0x72D1CB78_B3EF_4F75_A80B_6FD9DAE2944B);

/// `IID_IStorageFile`.
pub(crate) const IID_ISTORAGE_FILE: [u8; 16] = iid(0xFA3F6186_4214_428C_A64C_14C9AC7315EA);

/// `IID_IUriRuntimeClass`.
pub(crate) const IID_IURI: [u8; 16] = iid(0x9E365E57_48B2_4160_956F_C7385120BBFC);

/// `IID_IGeographicRegion`.
pub(crate) const IID_IGEOGRAPHIC_REGION: [u8; 16] = iid(0x01E9A621_4A64_4ED9_954F_9EDEB07BD903);

/// `IID_IDependencyObject`.
pub(crate) const IID_IDEPENDENCY_OBJECT: [u8; 16] = iid(0x5C526665_F60E_4912_AF59_5FE0680F089D);

/// `IID_IUIElement`.
pub(crate) const IID_IUI_ELEMENT: [u8; 16] = iid(0x676D0BE9_B65C_41C6_BA40_58CF87F201C1);

/// `IID_IFrameworkElement`.
pub(crate) const IID_IFRAMEWORK_ELEMENT: [u8; 16] = iid(0xA391D09B_4A99_4B7C_9D8D_6FA5D01F6FBF);

/// `IID_IPanel`.
pub(crate) const IID_IPANEL: [u8; 16] = iid(0xA50A4BBD_8361_469C_90DA_E9A40C7474DF);

/// `IID_IPropertyValue` = `{4BD682DD-7554-40E9-9A9B-82654EDE7E62}`.
pub(crate) const IID_IPROPERTY_VALUE: [u8; 16] = [
    0xDD, 0x82, 0xD6, 0x4B, 0x54, 0x75, 0xE9, 0x40, 0x9A, 0x9B, 0x82, 0x65, 0x4E, 0xDE, 0x7E, 0x62,
];

/// `IID_IAgileObject` = `{94EA2B94-E9CC-49E0-C0FF-EE64CA8F5B90}`.
///
/// A marker interface: answering it says "this object can be used from any
/// apartment". Every WIE host object qualifies — they live in the guest's own
/// address space and are never marshalled — and C++/WinRT asks before it hands
/// an object to another apartment, throwing `hresult_no_interface` when the
/// answer is no.
pub(crate) const IID_IAGILE_OBJECT: [u8; 16] = [
    0x94, 0x2B, 0xEA, 0x94, 0xCC, 0xE9, 0xE0, 0x49, 0xC0, 0xFF, 0xEE, 0x64, 0xCA, 0x8F, 0x5B, 0x90,
];

/// `IID_IUISettings` = `{85361600-1C63-4627-BCB1-3A89E0BC9C55}`.
pub(crate) const IID_IUISETTINGS: [u8; 16] = [
    0x00, 0x16, 0x36, 0x85, 0x63, 0x1C, 0x27, 0x46, 0xBC, 0xB1, 0x3A, 0x89, 0xE0, 0xBC, 0x9C, 0x55,
];

/// `IID_IUISettings2` = `{BAD82401-2721-44F9-BB91-2BB228BE442F}`.
pub(crate) const IID_IUISETTINGS2: [u8; 16] = [
    0x01, 0x24, 0xD8, 0xBA, 0x21, 0x27, 0xF9, 0x44, 0xBB, 0x91, 0x2B, 0xB2, 0x28, 0xBE, 0x44, 0x2F,
];

/// `IID_IUISettings3` = `{03021BE4-5254-4781-8194-5168F7D06D7B}`.
pub(crate) const IID_IUISETTINGS3: [u8; 16] = [
    0xE4, 0x1B, 0x02, 0x03, 0x54, 0x52, 0x81, 0x47, 0x81, 0x94, 0x51, 0x68, 0xF7, 0xD0, 0x6D, 0x7B,
];

/// `IID_IDispatcherQueue` = `{603E88E4-A338-4FFE-A457-A5CFB9CEB899}`.
pub(crate) const IID_IDISPATCHER_QUEUE: [u8; 16] = [
    0xE4, 0x88, 0x3E, 0x60, 0x38, 0xA3, 0xFE, 0x4F, 0xA4, 0x57, 0xA5, 0xCF, 0xB9, 0xCE, 0xB8, 0x99,
];

/// `IID_IDispatcherQueue2` = `{C822C647-30EF-506E-BD1E-A647AE6675FF}`.
pub(crate) const IID_IDISPATCHER_QUEUE2: [u8; 16] = [
    0x47, 0xC6, 0x22, 0xC8, 0xEF, 0x30, 0x6E, 0x50, 0xBD, 0x1E, 0xA6, 0x47, 0xAE, 0x66, 0x75, 0xFF,
];

/// `IID_IXmlDocument`.
pub(crate) const IID_IXML_DOCUMENT: [u8; 16] = iid(0xF7F3A506_1E87_42D6_BCFB_B8C809FA5494);
/// `IID_IXmlDocumentIO`.
pub(crate) const IID_IXML_DOCUMENT_IO: [u8; 16] = iid(0x6CD0E74E_EE65_4489_9EBF_CA43E87BA637);
/// `IID_IXmlNode`.
pub(crate) const IID_IXML_NODE: [u8; 16] = iid(0x1C741D59_2122_47D5_A856_83F3D4214875);
/// `IID_IXmlNodeSerializer`.
pub(crate) const IID_IXML_NODE_SERIALIZER: [u8; 16] = iid(0x5CC5B382_E6DD_4991_ABEF_06D8D2E7BD0C);
/// `IID_IXmlNodeSelector`.
pub(crate) const IID_IXML_NODE_SELECTOR: [u8; 16] = iid(0x63DBBA8B_D0DB_4FE1_B745_F9433AFDC25B);
/// `IID_IXmlElement`.
pub(crate) const IID_IXML_ELEMENT: [u8; 16] = iid(0x2DFB8A1F_6B10_4EF8_9F83_EFCCE8FAEC37);
/// `IID_IXmlAttribute`.
pub(crate) const IID_IXML_ATTRIBUTE: [u8; 16] = iid(0xAC144AA4_B4F1_4DB6_B206_8A22C308DB0A);
/// `IID_IXmlText`.
pub(crate) const IID_IXML_TEXT: [u8; 16] = iid(0xF931A4CB_308D_4760_A1D5_43B67450AC7E);
/// `IID_IXmlNodeList`.
pub(crate) const IID_IXML_NODE_LIST: [u8; 16] = iid(0x8C60AD77_83A4_4EC1_9C54_7BA429E13DA6);
/// `IID_IXmlNamedNodeMap`.
pub(crate) const IID_IXML_NAMED_NODE_MAP: [u8; 16] = iid(0xB3A69EB0_AAB0_4B82_A6FA_B1453F7C021B);
/// `IID_IToastNotifier`.
pub(crate) const IID_ITOAST_NOTIFIER: [u8; 16] = iid(0x75927B93_03F3_41EC_91D3_6E5BAC1B38E7);
/// `IID_IToastNotification`.
pub(crate) const IID_ITOAST_NOTIFICATION: [u8; 16] = iid(0x997E2675_059E_4E60_8B06_1760917C8B80);
/// `IID_IToastNotification2`.
pub(crate) const IID_ITOAST_NOTIFICATION2: [u8; 16] = iid(0x9DFB9FD1_143A_490E_90BF_B9FBA7132DE7);
/// `IID_IToastNotificationHistory`.
pub(crate) const IID_ITOAST_NOTIFICATION_HISTORY: [u8; 16] =
    iid(0x5CADDC63_01D3_4C97_986F_0533483FEE14);
/// `IID_IToastNotificationHistory2`.
pub(crate) const IID_ITOAST_NOTIFICATION_HISTORY2: [u8; 16] =
    iid(0x3BC3D253_2F31_4092_9129_8AD5ABF067DA);

/// The IIDs an object of interface shape `iface` answers besides `IUnknown`.
///
/// This is the whole of `QueryInterface`'s knowledge: an IID outside it is
/// `E_NOINTERFACE`, which is a legitimate COM answer and, unlike a guess,
/// cannot hand a caller a vtable whose slots mean something else. `IInspectable`
/// is deliberately absent — [`inspectable_slot`] answers it for every object.
#[must_use]
pub(crate) const fn answer_iids(iface: u16) -> &'static [[u8; 16]] {
    match iface {
        IFACE_ACTIVATION_FACTORY => &[IID_IACTIVATION_FACTORY],
        IFACE_ASYNC_ACTION => &[IID_IASYNC_ACTION],
        IFACE_ASYNC_INFO => &[IID_IASYNC_INFO],
        IFACE_STORAGE_ITEM => &[IID_ISTORAGE_ITEM],
        IFACE_STORAGE_FOLDER => &[IID_ISTORAGE_FOLDER],
        IFACE_STORAGE_FILE => &[IID_ISTORAGE_FILE],
        IFACE_DISPATCHER_QUEUE => &[IID_IDISPATCHER_QUEUE],
        IFACE_DISPATCHER_QUEUE2 => &[IID_IDISPATCHER_QUEUE2],
        IFACE_BUFFER | IFACE_MEMORY_BUFFER => &[IID_IBUFFER],
        IFACE_URI => &[IID_IURI],
        IFACE_GEOGRAPHIC_REGION => &[IID_IGEOGRAPHIC_REGION],
        IFACE_DEPENDENCY_OBJECT => &[IID_IDEPENDENCY_OBJECT],
        IFACE_UI_ELEMENT => &[IID_IUI_ELEMENT],
        IFACE_FRAMEWORK_ELEMENT => &[IID_IFRAMEWORK_ELEMENT],
        IFACE_PANEL => &[IID_IPANEL],
        IFACE_PROPERTY_VALUE => &[IID_IPROPERTY_VALUE],
        IFACE_UI_SETTINGS => &[IID_IUISETTINGS],
        IFACE_UI_SETTINGS2 => &[IID_IUISETTINGS2],
        IFACE_UI_SETTINGS3 => &[IID_IUISETTINGS3],
        IFACE_XML_DOCUMENT => &[IID_IXML_DOCUMENT],
        IFACE_XML_DOCUMENT_IO => &[IID_IXML_DOCUMENT_IO],
        IFACE_XML_NODE => &[IID_IXML_NODE],
        IFACE_XML_NODE_SERIALIZER => &[IID_IXML_NODE_SERIALIZER],
        IFACE_XML_NODE_SELECTOR => &[IID_IXML_NODE_SELECTOR],
        IFACE_XML_ELEMENT => &[IID_IXML_ELEMENT],
        IFACE_XML_ATTRIBUTE => &[IID_IXML_ATTRIBUTE],
        IFACE_XML_TEXT => &[IID_IXML_TEXT],
        IFACE_XML_NODE_LIST => &[IID_IXML_NODE_LIST],
        IFACE_XML_NAMED_NODE_MAP => &[IID_IXML_NAMED_NODE_MAP],
        IFACE_TOAST_NOTIFIER => &[IID_ITOAST_NOTIFIER],
        IFACE_TOAST_NOTIFICATION => &[IID_ITOAST_NOTIFICATION],
        IFACE_TOAST_NOTIFICATION2 => &[IID_ITOAST_NOTIFICATION2],
        IFACE_TOAST_NOTIFICATION_HISTORY => &[IID_ITOAST_NOTIFICATION_HISTORY],
        IFACE_TOAST_NOTIFICATION_HISTORY2 => &[IID_ITOAST_NOTIFICATION_HISTORY2],
        _ => &[],
    }
}

// ── Values and payloads ────────────────────────────────────────────────

/// A dynamic WinRT value: what an `IPropertyValue`, an `IVectorView<T>` item,
/// an `IMapView<K,V>` key or value, or an `IAsyncOperation<T>` result carries.
///
/// One enum rather than a type parameter per element type: the payload of a
/// host object is already dynamically typed, and every consumer of a `Value`
/// (the property reader, the vector reader, the async result reader) matches on
/// it anyway.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    /// No value at all: the `IAsyncAction` result, or an unset property.
    Empty,
    /// `Boolean`.
    Bool(bool),
    /// `Int32`.
    I32(i32),
    /// `UInt32`.
    U32(u32),
    /// `UInt64` (`Int64` rides the same storage and is read back through
    /// `GetInt64`, which reports the same bits).
    U64(u64),
    /// `Double`.
    F64(f64),
    /// `HSTRING`.
    Str(String),
    /// A live WinRT object, by its guest address.
    Object(u64),
}

/// The payload of one host WinRT object.
///
/// The variant *is* the object's interface shape: [`WinrtObject::iface`] names
/// the vtable layout and this names what the slots answer.
#[derive(Debug, Clone)]
pub(crate) enum Payload {
    /// The `IActivationFactory` of the runtime class [`WinrtObject::class`]
    /// names, or one of its statics interfaces.
    Factory(Option<&'static registry::Statics>),
    /// An `IAsyncAction` / `IAsyncOperation<T>` body, shared with its
    /// `IAsyncInfo` twin through the id.
    Async(async_op::AsyncOpId),
    /// An `IVectorView<T>`.
    Vector(Vec<Value>),
    /// An `IMapView<K,V>`, in insertion order.
    Map(Vec<(Value, Value)>),
    /// A `StorageFolder` (`is_folder`) or `StorageFile` rooted at a guest path.
    StorageItem {
        /// Guest path (`C:\…`), the VFS key.
        path: String,
        /// Whether this is the folder half of `StorageItem`.
        is_folder: bool,
    },
    /// An `IBuffer` / `IMemoryBuffer` with its bytes copied guest-side.
    Buffer(Vec<u8>),
    /// `ApplicationData`: its local, roaming and temporary roots.
    ApplicationData,
    /// A `Uri`, already resolved to an absolute URI string.
    Uri {
        /// The absolute URI text.
        absolute: String,
    },
    /// An `IPropertyValue`-shaped wrapper around one [`Value`].
    Property(Value),
    /// A `Gamepad`: present and idle.
    Gamepad,
    /// A `Language` (BCP-47 tag).
    Language(String),
    /// A `GeographicRegion` (ISO 3166 code).
    Region(String),
    /// A `HostName`: a name or an IP address.
    HostName(String),
    /// The `ConnectionProfile` of the host's network.
    ConnectionProfile,
    /// A `UISettings` singleton.
    UISettings,
    /// A `DispatcherQueue`.
    DispatcherQueue,
    /// A `DispatcherQueueController`.
    DispatcherQueueController,
    /// A `CoreWindow`.
    CoreWindow,
    /// A `DisplayInformation`.
    DisplayInformation,
    /// An `ApplicationView`.
    ApplicationView,
    /// A XAML `DependencyObject`, by its node id in the tree.
    Xaml(xaml::NodeId),
    /// The children of a XAML panel, by the panel's node id.
    XamlChildren(xaml::NodeId),
    /// A `XamlApplication` / `XamlWindow` singleton.
    XamlHost,
    /// An XML DOM node (`XmlDocument`, `XmlElement`, `XmlText`, `XmlAttribute`).
    XmlNode(notifications::XmlNodeId),
    /// An `XmlNodeList`.
    XmlNodeList(Vec<notifications::XmlNodeId>),
    /// An `XmlNamedNodeMap` over an element's attributes.
    XmlNamedNodeMap(notifications::XmlNodeId),
    /// A `ToastNotifier` bound to an AppUserModelID.
    ToastNotifier(String),
    /// A `ToastNotification`.
    ToastNotification(notifications::ToastId),
    /// A `ToastNotificationHistory`.
    ToastHistory,
    /// An object whose only contract is identity.
    Inspectable,
}

/// One live host WinRT object.
#[derive(Debug)]
pub(crate) struct WinrtObject {
    /// Which interface shape the vtable was built for.
    pub(crate) iface: u16,
    /// The runtime class name (`"Windows.Storage.StorageFolder"`).
    pub(crate) class: String,
    /// `AddRef`/`Release` count: the object dies at zero.
    pub(crate) refs: ComRefCounter,
    /// What the slots answer.
    pub(crate) payload: Payload,
}

/// Host-side state for the whole Windows Runtime stack.
///
/// Lives in the [`crate::state::DllStateMap`] slot `DllId::Winrt`, so a guest
/// that never touches WinRT never allocates it. Every lookup is keyed by the
/// guest object address, which is also the address the guest calls back
/// through — there is no handle indirection to get wrong.
#[derive(Debug, Default)]
pub struct WinrtState {
    objects: HashMap<u64, WinrtObject>,
    async_ops: HashMap<async_op::AsyncOpId, async_op::AsyncOp>,
    next_async_id: async_op::AsyncOpId,
    /// The XAML element tree and its dependency-property store.
    pub(crate) xaml: xaml::XamlState,
    /// The XML DOM and Windows Toast Notification store.
    pub(crate) notifications: notifications::NotificationState,
    /// How many `RoInitialize` calls are outstanding.
    apartment_inits: u32,
    /// The apartment the guest asked for (`0` MTA, `1` STA).
    apartment: u32,
    /// How many `DispatcherQueueController`s were created.
    dispatcher_queues: u32,
}

impl WinrtState {
    /// One live object.
    #[must_use]
    pub(crate) fn object(&self, address: u64) -> Option<&WinrtObject> {
        self.objects.get(&address)
    }

    /// One live object, mutably.
    pub(crate) fn object_mut(&mut self, address: u64) -> Option<&mut WinrtObject> {
        self.objects.get_mut(&address)
    }

    /// The payload of one live object.
    #[must_use]
    pub(crate) fn payload(&self, address: u64) -> Option<&Payload> {
        self.object(address).map(|object| &object.payload)
    }

    /// Record a freshly built object (one reference held by the caller).
    pub(crate) fn insert(&mut self, address: u64, object: WinrtObject) {
        self.objects.insert(address, object);
    }

    /// `AddRef`: the new reference count.
    pub(crate) fn add_ref(&mut self, address: u64) -> u32 {
        match self.objects.get_mut(&address) {
            Some(object) => object.refs.add_ref(),
            None => 0,
        }
    }

    /// `Release`: the remaining reference count, dropping the object at zero.
    ///
    /// An object that shared an async body with an `IAsyncInfo` twin leaves the
    /// body alive until the last of the two goes, so a guest that released one
    /// and then polls through the other still sees its status.
    pub(crate) fn release(&mut self, address: u64) -> u32 {
        let dead = match self.objects.get_mut(&address) {
            Some(object) => object.refs.release(),
            None => return 0,
        };
        if !dead {
            return self
                .objects
                .get(&address)
                .map_or(0, |object| object.refs.count());
        }
        if let Some(object) = self.objects.remove(&address)
            && let Payload::Async(id) = object.payload
            && !self
                .objects
                .values()
                .any(|live| matches!(live.payload, Payload::Async(live_id) if live_id == id))
        {
            self.async_ops.remove(&id);
        }
        0
    }

    /// Follow the file or folder `from` to `to` in every object that names it or
    /// something in it. A `StorageFile` and its `IStorageItem` are two objects.
    pub(crate) fn storage_renamed(&mut self, from: &str, to: &str) {
        for object in self.objects.values_mut() {
            if let Payload::StorageItem { path, .. } = &mut object.payload
                && let Some((head, tail)) = path.split_at_checked(from.len())
                && head.eq_ignore_ascii_case(from)
                && (tail.is_empty() || tail.starts_with('\\'))
            {
                *path = format!("{to}{tail}");
            }
        }
    }

    /// How many objects are live (tests and diagnostics).
    #[must_use]
    pub fn live_objects(&self) -> usize {
        self.objects.len()
    }

    /// The apartment this process initialised (`0` MTA, `1` STA).
    #[must_use]
    pub fn apartment(&self) -> u32 {
        self.apartment
    }

    /// Record one `RoInitialize`.
    pub(crate) fn initialize(&mut self, apartment: u32) {
        self.apartment_inits = self.apartment_inits.saturating_add(1);
        self.apartment = apartment;
    }

    /// Record one `RoUninitialize`; reports whether anything was initialised.
    pub(crate) fn uninitialize(&mut self) -> bool {
        if self.apartment_inits == 0 {
            return false;
        }
        self.apartment_inits = self.apartment_inits.saturating_sub(1);
        true
    }

    /// How many `RoInitialize` calls are outstanding.
    #[must_use]
    pub fn apartment_inits(&self) -> u32 {
        self.apartment_inits
    }

    /// Record one created dispatcher queue, returning its ordinal.
    pub(crate) fn next_dispatcher_queue(&mut self) -> u32 {
        self.dispatcher_queues = self.dispatcher_queues.saturating_add(1);
        self.dispatcher_queues
    }

    /// How many dispatcher queues were created.
    #[must_use]
    pub fn dispatcher_queues(&self) -> u32 {
        self.dispatcher_queues
    }

    /// Record an async body, returning its id.
    pub(crate) fn insert_async(&mut self, op: async_op::AsyncOp) -> async_op::AsyncOpId {
        self.next_async_id = self.next_async_id.saturating_add(1);
        let id = self.next_async_id;
        self.async_ops.insert(id, op);
        id
    }

    /// One async body.
    #[must_use]
    pub(crate) fn async_op(&self, id: async_op::AsyncOpId) -> Option<&async_op::AsyncOp> {
        self.async_ops.get(&id)
    }

    /// One async body, mutably.
    pub(crate) fn async_op_mut(
        &mut self,
        id: async_op::AsyncOpId,
    ) -> Option<&mut async_op::AsyncOp> {
        self.async_ops.get_mut(&id)
    }
}

// ── Object allocation ──────────────────────────────────────────────────

/// Allocate a guest COM object for interface shape `iface` and record its
/// payload, returning its address (`0` when the guest heap is exhausted).
///
/// The vtable length is fixed per interface shape, never per call, so a guest
/// that walks past the last method reads an address the runtime reports as
/// unresolved instead of another object's method.
pub(crate) fn alloc_object(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    iface: u16,
    class: &str,
    payload: Payload,
) -> Result<u64> {
    let slots = match &payload {
        Payload::Factory(Some(statics)) => statics.1,
        _ => vtable_len(iface)?,
    };
    let address = alloc_ext_com_object(engine, state, iface, slots)?;
    if address == 0 {
        return Ok(0);
    }
    state.winrt().insert(
        address,
        WinrtObject {
            iface,
            class: class.to_owned(),
            refs: ComRefCounter::new(),
            payload,
        },
    );
    Ok(address)
}

/// Vtable length of interface shape `iface`. [`IFACE_STATICS`] has none: it is
/// each [`registry::Statics`]' own.
pub(crate) fn vtable_len(iface: u16) -> Result<u8> {
    let slots = match iface {
        IFACE_ACTIVATION_FACTORY => ACTIVATION_FACTORY_SLOTS,
        IFACE_ASYNC_ACTION | IFACE_ASYNC_OPERATION => 9,
        IFACE_ASYNC_INFO => 11,
        IFACE_VECTOR_VIEW | IFACE_MAP_VIEW => 10,
        IFACE_INSPECTABLE => 6,
        IFACE_HOST_NAME => 12,
        IFACE_CONNECTION_PROFILE => 15,
        IFACE_STORAGE_ITEM => 16,
        IFACE_STORAGE_FOLDER => 16,
        IFACE_STORAGE_FILE => 18,
        IFACE_BUFFER | IFACE_MEMORY_BUFFER => 9,
        IFACE_APPLICATION_DATA => 19,
        IFACE_URI => 23,
        IFACE_PROPERTY_VALUE => 45,
        IFACE_GAMEPAD => 9,
        IFACE_LANGUAGE => 10,
        IFACE_GEOGRAPHIC_REGION => 13,
        IFACE_UI_SETTINGS => 19,
        IFACE_UI_SETTINGS2 => 9,
        IFACE_UI_SETTINGS3 => 9,
        IFACE_DISPATCHER_QUEUE => 13,
        IFACE_DISPATCHER_QUEUE2 => 7,
        IFACE_DISPATCHER_QUEUE_CONTROLLER => 8,
        IFACE_CORE_WINDOW => 58,
        IFACE_DISPLAY_INFORMATION => 22,
        IFACE_APPLICATION_VIEW => 18,
        IFACE_DEPENDENCY_OBJECT => 12,
        IFACE_UI_ELEMENT => 102,
        IFACE_FRAMEWORK_ELEMENT => 53,
        IFACE_PANEL => 12,
        IFACE_ELEMENT_COLLECTION => 18,
        IFACE_XAML_APPLICATION => 18,
        IFACE_XAML_WINDOW => 22,
        IFACE_XML_DOCUMENT => 23,
        IFACE_XML_DOCUMENT_IO => 9,
        IFACE_XML_NODE => 29,
        IFACE_XML_NODE_SERIALIZER => 9,
        IFACE_XML_NODE_SELECTOR => 10,
        IFACE_XML_ELEMENT => 19,
        IFACE_XML_ATTRIBUTE => 10,
        IFACE_XML_TEXT => 7,
        IFACE_XML_NODE_LIST => 8,
        IFACE_XML_NAMED_NODE_MAP => 14,
        IFACE_TOAST_NOTIFIER => 12,
        IFACE_TOAST_NOTIFICATION => 15,
        IFACE_TOAST_NOTIFICATION2 => 12,
        IFACE_TOAST_NOTIFICATION_HISTORY => 13,
        IFACE_TOAST_NOTIFICATION_HISTORY2 => 8,
        other => {
            anyhow::bail!("no vtable shape for WinRT interface {other:#06X}");
        }
    };
    Ok(slots)
}

/// Write a freshly built object into a guest out-pointer slot.
pub(crate) fn write_object_out(engine: &mut dyn CpuEngine, out: u64, object: u64) -> Result<()> {
    write_u64(engine, out, object)
}

// ── The `IInspectable` base slots ──────────────────────────────────────

/// The interface shape `QueryInterface` builds a sibling object for.
///
/// `IUISettings` and `IUISettings3` describe one runtime class but disagree
/// about slot 6 (`get_HandPreference` versus `GetColorValue`), so one vtable
/// cannot answer for both IIDs. The real class hands out a second pointer whose
/// vtable matches the IID asked for; so does this, rather than answering an IID
/// with a vtable whose slots mean something else.
fn sibling_shape(payload: &Payload, iid: &[u8; 16]) -> Option<u16> {
    match (payload, *iid) {
        (Payload::UISettings, IID_IUISETTINGS) => Some(IFACE_UI_SETTINGS),
        (Payload::UISettings, IID_IUISETTINGS2) => Some(IFACE_UI_SETTINGS2),
        (Payload::UISettings, IID_IUISETTINGS3) => Some(IFACE_UI_SETTINGS3),
        (Payload::Async(_), IID_IASYNC_INFO) => Some(IFACE_ASYNC_INFO),
        (Payload::StorageItem { .. }, IID_ISTORAGE_ITEM) => Some(IFACE_STORAGE_ITEM),
        (Payload::StorageItem { is_folder, .. }, IID_ISTORAGE_FOLDER) if *is_folder => {
            Some(IFACE_STORAGE_FOLDER)
        }
        (Payload::StorageItem { is_folder, .. }, IID_ISTORAGE_FILE) if !*is_folder => {
            Some(IFACE_STORAGE_FILE)
        }
        (Payload::DispatcherQueue, IID_IDISPATCHER_QUEUE) => Some(IFACE_DISPATCHER_QUEUE),
        (Payload::DispatcherQueue, IID_IDISPATCHER_QUEUE2) => Some(IFACE_DISPATCHER_QUEUE2),
        (Payload::Xaml(_), IID_IDEPENDENCY_OBJECT) => Some(IFACE_DEPENDENCY_OBJECT),
        (Payload::Xaml(_), IID_IUI_ELEMENT) => Some(IFACE_UI_ELEMENT),
        (Payload::Xaml(_), IID_IFRAMEWORK_ELEMENT) => Some(IFACE_FRAMEWORK_ELEMENT),
        // Whether the element is a panel is the caller's to check.
        (Payload::Xaml(_), IID_IPANEL) => Some(IFACE_PANEL),
        (Payload::XmlNode(_), IID_IXML_DOCUMENT) => Some(IFACE_XML_DOCUMENT),
        (Payload::XmlNode(_), IID_IXML_DOCUMENT_IO) => Some(IFACE_XML_DOCUMENT_IO),
        (Payload::XmlNode(_), IID_IXML_NODE) => Some(IFACE_XML_NODE),
        (Payload::XmlNode(_), IID_IXML_NODE_SERIALIZER) => Some(IFACE_XML_NODE_SERIALIZER),
        (Payload::XmlNode(_), IID_IXML_NODE_SELECTOR) => Some(IFACE_XML_NODE_SELECTOR),
        (Payload::XmlNode(_), IID_IXML_ELEMENT) => Some(IFACE_XML_ELEMENT),
        (Payload::XmlNode(_), IID_IXML_ATTRIBUTE) => Some(IFACE_XML_ATTRIBUTE),
        (Payload::XmlNode(_), IID_IXML_TEXT) => Some(IFACE_XML_TEXT),
        (Payload::ToastNotification(_), IID_ITOAST_NOTIFICATION) => Some(IFACE_TOAST_NOTIFICATION),
        (Payload::ToastNotification(_), IID_ITOAST_NOTIFICATION2) => {
            Some(IFACE_TOAST_NOTIFICATION2)
        }
        (Payload::ToastHistory, IID_ITOAST_NOTIFICATION_HISTORY) => {
            Some(IFACE_TOAST_NOTIFICATION_HISTORY)
        }
        (Payload::ToastHistory, IID_ITOAST_NOTIFICATION_HISTORY2) => {
            Some(IFACE_TOAST_NOTIFICATION_HISTORY2)
        }
        _ => None,
    }
}

/// Allocate the sibling [`sibling_shape`] names, or `None` when this object has
/// no second shape to offer the caller.
fn allocate_sibling(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    iid: &[u8; 16],
) -> Result<Option<u64>> {
    let winrt = ctx.state.winrt();
    let Some(object) = winrt.object(this) else {
        return Ok(None);
    };
    let shape = match &object.payload {
        // The factory of a class and its statics are one object on Windows.
        Payload::Factory(_) => registry::factory_shape(&object.class, iid)
            .map(|(target, statics)| (target, Payload::Factory(statics))),
        Payload::Xaml(node) if *iid == IID_IPANEL && !winrt.xaml.is_panel(*node) => None,
        payload => sibling_shape(payload, iid).map(|target| (target, payload.clone())),
    };
    let Some((target, payload)) = shape else {
        return Ok(None);
    };
    let class = object.class.clone();
    let sibling = alloc_object(&mut *ctx.engine, ctx.state, target, &class, payload)?;
    Ok((sibling != 0).then_some(sibling))
}

/// Answer slots 0–5 (`QueryInterface`, `AddRef`, `Release`, `GetIids`,
/// `GetRuntimeClassName`, `GetTrustLevel`) for the object `ctx` is called on.
///
/// `Ok(None)` means "not an `IInspectable` slot — the caller's own match
/// decides". The answered IIDs are [`answer_iids`] of the object's own
/// recorded shape.
pub(crate) fn inspectable_slot(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    if slot > 5 {
        return Ok(None);
    }
    let this = ctx.engine.read_rcx()?;
    // Which interfaces the object answers comes from the shape it was
    // allocated with, not from the caller: a `QueryInterface` on a pointer WIE
    // never handed out must not be able to claim an interface that exists.
    let iids = ctx
        .state
        .winrt()
        .object(this)
        .map_or(&[][..], |object| answer_iids(object.iface));
    match slot {
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            if riid_ptr != 0 {
                let mut iid = [0_u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                let answered = iid == IID_IUNKNOWN
                    || iid == IID_IINSPECTABLE
                    || iid == IID_IAGILE_OBJECT
                    || answers(iids, &iid);
                if answered && ctx.state.winrt().object(this).is_some() {
                    ctx.state.winrt().add_ref(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
                // A second shape of the same class, when this object's vtable
                // cannot serve the IID the caller named.
                if let Some(sibling) = allocate_sibling(ctx, this, &iid)? {
                    write_u64(&mut *ctx.engine, ppv, sibling)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            Ok(Some(ctx.finish(E_NOINTERFACE)?))
        }
        1 => {
            let refs = ctx.state.winrt().add_ref(this);
            Ok(Some(ctx.finish(u64::from(refs))?))
        }
        2 => {
            let refs = ctx.state.winrt().release(this);
            Ok(Some(ctx.finish(u64::from(refs))?))
        }
        // 3: GetIids(this, ULONG *count, IID **iids) — an empty set.
        3 => {
            let count_ptr = ctx.engine.read_rdx()?;
            let iids_ptr = ctx.engine.read_r8()?;
            if count_ptr != 0 {
                write_u32(&mut *ctx.engine, count_ptr, 0)?;
            }
            if iids_ptr != 0 {
                write_u64(&mut *ctx.engine, iids_ptr, 0)?;
            }
            Ok(Some(ctx.finish(S_OK)?))
        }
        // 4: GetRuntimeClassName(this, HSTRING *className)
        4 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let class = ctx.state.winrt().object(this).map_or_else(
                || "Windows.Foundation.IInspectable".to_owned(),
                |o| o.class.clone(),
            );
            let text = hstring::create(&mut *ctx.engine, ctx.state, &class)?;
            write_u64(&mut *ctx.engine, out, text)?;
            Ok(Some(ctx.finish(S_OK)?))
        }
        // 5: GetTrustLevel(this, TrustLevel *trustLevel) — BaseTrust (0).
        _ => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                write_u32(&mut *ctx.engine, out, 0)?;
            }
            Ok(Some(ctx.finish(S_OK)?))
        }
    }
}

/// Whether `iid` is one of `iids`.
#[must_use]
pub(crate) fn answers(iids: &[[u8; 16]], iid: &[u8; 16]) -> bool {
    iids.iter().any(|candidate| candidate == iid)
}

// ── HSTRING helpers shared by the whole stack ──────────────────────────

/// Read the `HSTRING` argument at `hstring`, or the empty string for null.
pub(crate) fn read_hstring(engine: &mut dyn CpuEngine, hstring: u64) -> Result<String> {
    hstring::read(engine, hstring)
}

/// Create an `HSTRING` out-parameter for `text` at `out`.
pub(crate) fn write_hstring_out(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    out: u64,
    text: &str,
) -> Result<u64> {
    if out == 0 {
        return Ok(E_POINTER);
    }
    let value = hstring::create(engine, state, text)?;
    if value == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    write_u64(engine, out, value)?;
    Ok(S_OK)
}

// ── Dispatch ───────────────────────────────────────────────────────────

/// Whether `library` is one of the 40 DLLs this module answers for:
/// `combase.dll`, the 10 companion DLLs and the 29 `windows.*.dll` activation
/// servers.
///
/// Answered from [`RUNTIME_DLLS`], the one list the router, the census and the
/// tests all read — the per-family tables
/// ([`companions::COMPANIONS`](companions::COMPANIONS),
/// [`core_dlls::DLLS`](core_dlls::DLLS)) own the *exports* of those names, not
/// whether they exist.
#[must_use]
pub fn is_winrt_library(library: &str) -> bool {
    // Case-insensitive without allocating: this runs in the string-dispatch
    // prologue, once per soft API call, so it must not build a `String`.
    RUNTIME_DLLS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(library))
}

/// Every library this module serves, in census order.
///
/// The dispatch arm in `dispatch_table::dispatch_winapi` consults
/// [`is_winrt_library`]; this list is what the census sweeps and what
/// `wie inspect` reports, and the two are kept honest by
/// `winrt::tests::every_advertised_library_dispatches`.
pub(crate) const RUNTIME_DLLS: &[&str] = &[
    "combase.dll",
    "coremessaging.dll",
    "twinapi.appcore.dll",
    "threadpoolwinrt.dll",
    "cryptowinrt.dll",
    "directmanipulation.dll",
    "dataexchange.dll",
    "bcp47langs.dll",
    "geolocation.dll",
    "gamingtcui.dll",
    "appxdeploymentclient.dll",
    "windows.foundation.dll",
    "windows.storage.dll",
    "windows.storage.streams.dll",
    "windows.storage.applicationdata.dll",
    "windows.system.dll",
    "windows.system.profile.systemid.dll",
    "windows.gaming.input.dll",
    "windows.gaming.ui.dll",
    "windows.globalization.dll",
    "windows.graphics.dll",
    "windows.networking.dll",
    "windows.networking.connectivity.dll",
    "windows.web.http.dll",
    "windows.media.dll",
    "windows.media.speech.dll",
    "windows.media.devices.dll",
    "windows.devices.enumeration.dll",
    "windows.devices.bluetooth.dll",
    "windows.devices.usb.dll",
    "windows.devices.sensors.dll",
    "windows.devices.geolocation.dll",
    "windows.security.credentials.dll",
    "windows.security.cryptography.dll",
    "windows.applicationmodel.dll",
    "windows.data.json.dll",
    "windows.data.xml.dom.dll",
    "windows.ui.dll",
    "windows.ui.notifications.dll",
    "windows.ui.viewmanagement.dll",
    "windows.ui.composition.dll",
    "windows.ui.xaml.dll",
];

/// Whether `library` (any case) serves `name`.
///
/// This is the oracle `dispatch_table::names::is_winapi_implemented` consults,
/// so an import of a WinRT export resolves to a host slot instead of a missing
/// stub. Distance from the dispatch itself is the point: the two agree because
/// both read the same tables ([`EXPORTS`], [`companions::COMPANIONS`],
/// [`core_dlls::EXPORTS`]).
#[must_use]
pub(crate) fn is_export(library: &str, name: &str) -> bool {
    let lower = library.to_ascii_lowercase();
    let folded = name.to_ascii_lowercase();
    let folded = folded.as_str();
    if lower == "combase.dll" {
        return EXPORTS.contains(&folded);
    }
    if core_dlls::is_core(&lower) {
        return core_dlls::EXPORTS.contains(&folded);
    }
    companions::companion(&lower).is_some_and(|companion| companion.exports.contains(&folded))
}

/// Every export name this module serves for `library`.
///
/// The synthetic image of a WinRT companion DLL spells its export table with
/// these (`dispatch_table::builtin_export_names`), so the three tables
/// [`is_export`] reads are the three this reads.
#[must_use]
pub(crate) fn export_names(library: &str) -> &'static [&'static str] {
    let lower = library.to_ascii_lowercase();
    if lower == "combase.dll" {
        return EXPORTS;
    }
    if core_dlls::is_core(&lower) {
        return core_dlls::EXPORTS;
    }
    companions::companion(&lower).map_or(&[], |companion| companion.exports)
}

/// Is `library!name` a `combase.dll` export WIE serves on the host even when the
/// bottle maps Wine's own copy of that DLL?
///
/// Wine's `combase.dll` has no WinRT class registry: its `RoGetActivationFactory`
/// falls back to `LoadLibraryW("<namespace>.dll")`, which no bottle has, so
/// every activation fails with `REGDB_E_CLASSNOTREG` — and a C++/WinRT guest
/// turns that into a `winrt::hresult_error` throw. WIE's registry knows the
/// classes, so the flat API stays host-owned; [`crate::host_exports`] is the
/// seam that leaves the guest DLL's `DllMain` and its intra-module calls alone
/// while importers reach the host handler instead.
#[must_use]
pub(crate) fn is_host_export(library: &str, name: &str) -> bool {
    library.eq_ignore_ascii_case("combase.dll") && is_export(library, name)
}

/// Every `(library, exports)` pair this module serves, for the census sweep.
///
/// A function rather than a `const` because the companion rows' export slices
/// live in [`companions::Companion`] structs: the table is still single-source,
/// and `dispatch_table::census_tests` proves every row dispatches. Test-only,
/// because the production dispatch reads the same three tables by name and has
/// no reason to materialise this view.
#[cfg(test)]
#[must_use]
pub(crate) fn census() -> Vec<(&'static str, &'static [&'static str])> {
    RUNTIME_DLLS
        .iter()
        .map(|library| {
            let exports = if *library == "combase.dll" {
                EXPORTS
            } else if core_dlls::is_core(library) {
                core_dlls::EXPORTS
            } else {
                companions::companion(library).map_or(&[][..], |c| c.exports)
            };
            (*library, exports)
        })
        .collect()
}

/// Dispatch a WinRT name: an `IWinRT_*` vtable slot, or an export of one of the
/// libraries this module serves.
///
/// `Ok(None)` means "not a WinRT name", which `dispatch_winapi` turns into the
/// unsupported-API bail.
pub(crate) fn dispatch_winrt(
    ctx: &mut HandlerContext<'_>,
    library: &str,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((iface, slot)) = parse_winrt_slot(name) {
        return dispatch_slot(ctx, iface, slot);
    }
    let lower = library.to_ascii_lowercase();
    if lower == "combase.dll" {
        return dispatch_combase(ctx, name);
    }
    if core_dlls::is_core(&lower) {
        return core_dlls::dispatch(ctx, &lower, name);
    }
    companions::dispatch(ctx, &lower, name)
}

/// Split `"IWinRT_050A::Slot007"` into `(0x050A, 7)`.
///
/// The name shape is [`crate::fake_va::ext_com_method_name`]'s, so this is the
/// inverse of the encoder rather than a second convention: the hex id is what
/// tells two interfaces of one family apart.
fn parse_winrt_slot(name: &str) -> Option<(u16, u8)> {
    let (prefix, rest) = name.split_once("::Slot")?;
    let hex = prefix.strip_prefix("IWinRT_")?;
    let iface = u16::from_str_radix(hex, 16).ok()?;
    let slot = rest.parse::<u8>().ok()?;
    Some((iface, slot))
}

/// Route one vtable slot to the handler that owns its interface shape.
fn dispatch_slot(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    let result = match iface {
        IFACE_ACTIVATION_FACTORY | IFACE_STATICS => {
            registry::dispatch_factory_slot(ctx, iface, slot)?
        }
        IFACE_ASYNC_ACTION | IFACE_ASYNC_OPERATION | IFACE_ASYNC_INFO => {
            async_op::dispatch_slot(ctx, iface, slot)?
        }
        IFACE_VECTOR_VIEW => collections::dispatch_vector_slot(ctx, slot)?,
        IFACE_MAP_VIEW => collections::dispatch_map_slot(ctx, slot)?,
        IFACE_DEPENDENCY_OBJECT
        | IFACE_UI_ELEMENT
        | IFACE_FRAMEWORK_ELEMENT
        | IFACE_PANEL
        | IFACE_ELEMENT_COLLECTION => xaml::dispatch_element_slot(ctx, iface, slot)?,
        IFACE_XAML_APPLICATION | IFACE_XAML_WINDOW => xaml::dispatch_host_slot(ctx, iface, slot)?,
        IFACE_XML_DOCUMENT
        | IFACE_XML_DOCUMENT_IO
        | IFACE_XML_NODE
        | IFACE_XML_NODE_SERIALIZER
        | IFACE_XML_NODE_SELECTOR
        | IFACE_XML_ELEMENT
        | IFACE_XML_ATTRIBUTE
        | IFACE_XML_TEXT
        | IFACE_XML_NODE_LIST
        | IFACE_XML_NAMED_NODE_MAP
        | IFACE_TOAST_NOTIFIER
        | IFACE_TOAST_NOTIFICATION
        | IFACE_TOAST_NOTIFICATION2
        | IFACE_TOAST_NOTIFICATION_HISTORY
        | IFACE_TOAST_NOTIFICATION_HISTORY2 => {
            notifications::dispatch_object_slot(ctx, iface, slot)?
        }
        _ => services::dispatch_object_slot(ctx, iface, slot)?,
    };
    Ok(Some(result))
}

// ── combase.dll ────────────────────────────────────────────────────────

/// The `combase.dll` exports this module serves.
///
/// These are the runtime's flat API — the six `HSTRING` helpers plus the
/// activation entry points — and a guest reaches them either as an import from
/// `combase.dll` itself or forwarded through `api-ms-win-ro-apis-*`.
pub(crate) const EXPORTS: &[&str] = &[
    "roinitialize",
    "rouninitialize",
    "rogetactivationfactory",
    "roactivateinstance",
    "roregisteractivationfactories",
    "rorevokeactivationfactories",
    "coregisterclassobject",
    "corevokeclassobject",
    "coresumeclassobjects",
    "coaddrefserverprocess",
    "coreleaseserverprocess",
    "windowscreatestring",
    "windowscreatestringreference",
    "windowsdeletestring",
    "windowsgetstringrawbuffer",
    "windowsduplicatestring",
    "windowsgetstringlen",
    "windowscomparestringordinal",
    "windowsisstringempty",
    "windowsstringhasembeddednull",
    "windowspreallocatestringbuffer",
    "windowspromotestringbuffer",
    "windowsdeletestringbuffer",
    "getrestrictederrorinfo",
    "iserrorpropagationenabled",
    "rocaptureerrorcontext",
    "roclearerror",
    "rofailfastwitherrorcontext",
    "rogetagilereference",
    "rogetapartmentidentifier",
    "rogeterrorreportingflags",
    "rogetmatchingrestrictederrorinfo",
    "rogetmetadatafile",
    "rooriginateerror",
    "rooriginateerrorw",
    "rooriginatelanguageexception",
    "roregisterforapartmentshutdown",
    "roreportfaileddelegate",
    "roreportunhandlederror",
    "roresolvenamespace",
    "roseterrorreportingflags",
    "rotransformerror",
    "rotransformerrorw",
    "rounregisterforapartmentshutdown",
    "setrestrictederrorinfo",
];

/// Dispatch a `combase.dll` export.
fn dispatch_combase(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let lower = name.to_ascii_lowercase();
    let result = match lower.as_str() {
        "roinitialize" => {
            let apartment = u32::try_from(ctx.engine.read_rcx()?).unwrap_or(0);
            ctx.state.winrt().initialize(apartment);
            ctx.finish(S_OK)?
        }
        // `RoUninitialize` on a never-initialised process is not an error on
        // Windows either: the call is simply a no-op.
        "rouninitialize" => {
            ctx.state.winrt().uninitialize();
            ctx.finish(S_OK)?
        }
        "rogetactivationfactory" => registry::handle_get_activation_factory(ctx)?,
        "roactivateinstance" => registry::handle_activate_instance(ctx)?,
        "roregisteractivationfactories" => {
            let cookie_out = crate::win64_args::arg(&mut *ctx.engine, 3)?;
            if cookie_out == 0 {
                return ctx.finish(E_POINTER).map(Some);
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, cookie_out, 1)?;
            ctx.finish(S_OK)?
        }
        "rorevokeactivationfactories" => ctx.finish(S_OK)?,
        "coregisterclassobject" => crate::ole32::handle_co_register_class_object(ctx)?,
        "corevokeclassobject" => crate::ole32::handle_co_revoke_class_object(ctx)?,
        "coresumeclassobjects" => crate::ole32::handle_co_resume_class_objects(ctx)?,
        "coaddrefserverprocess" => crate::ole32::handle_co_add_ref_server_process(ctx)?,
        "coreleaseserverprocess" => crate::ole32::handle_co_release_server_process(ctx)?,
        "windowscreatestring" => hstring::handle_create_string(ctx)?,
        "windowscreatestringreference" => hstring::handle_create_string_reference(ctx)?,
        "windowsdeletestring" => hstring::handle_delete_string(ctx)?,
        "windowsgetstringrawbuffer" => hstring::handle_get_raw_buffer(ctx)?,
        "windowsduplicatestring" => hstring::handle_duplicate_string(ctx)?,
        "windowsgetstringlen" => hstring::handle_get_length(ctx)?,
        "windowscomparestringordinal" => hstring::handle_compare_ordinal(ctx)?,
        "windowsisstringempty" => hstring::handle_is_string_empty(ctx)?,
        "windowsstringhasembeddednull" => hstring::handle_string_has_embedded_null(ctx)?,
        "windowspreallocatestringbuffer" => hstring::handle_preallocate_string_buffer(ctx)?,
        "windowspromotestringbuffer" => hstring::handle_promote_string_buffer(ctx)?,
        "windowsdeletestringbuffer" => hstring::handle_delete_string_buffer(ctx)?,
        // The error's text is for a debugger; the `HRESULT` the caller returns or
        // throws next carries the error itself.
        "rooriginateerror"
        | "rooriginateerrorw"
        | "rooriginatelanguageexception"
        | "rotransformerror"
        | "rotransformerrorw" => ctx.finish(1)?,
        "rocaptureerrorcontext"
        | "roclearerror"
        | "roreportfaileddelegate"
        | "roreportunhandlederror"
        | "roseterrorreportingflags"
        | "setrestrictederrorinfo" => ctx.finish(S_OK)?,
        "rogeterrorreportingflags" => {
            let out = ctx.engine.read_rcx()?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)?
        }
        "rogetapartmentidentifier" => {
            let out = ctx.engine.read_rcx()?;
            if out == 0 {
                return ctx.finish(E_INVALIDARG).map(Some);
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, out, 1)?;
            ctx.finish(S_OK)?
        }
        "roregisterforapartmentshutdown" => {
            let id_out = ctx.engine.read_rdx()?;
            let cookie_out = ctx.engine.read_r8()?;
            if id_out != 0 {
                crate::guest_memory::write_u64(&mut *ctx.engine, id_out, 1)?;
            }
            if cookie_out != 0 {
                crate::guest_memory::write_u64(&mut *ctx.engine, cookie_out, 1)?;
            }
            ctx.finish(S_OK)?
        }
        "rounregisterforapartmentshutdown" => ctx.finish(S_OK)?,
        "getrestrictederrorinfo" => {
            const S_FALSE: u64 = 1;
            let out = ctx.engine.read_rcx()?;
            crate::guest_memory::write_u64(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_FALSE)?
        }
        "iserrorpropagationenabled" => ctx.finish(0)?,
        "rofailfastwitherrorcontext" => ctx.finish(0)?,
        "rogetagilereference"
        | "rogetmatchingrestrictederrorinfo"
        | "rogetmetadatafile"
        | "roresolvenamespace" => ctx.finish(E_NOTIMPL)?,
        _ => return Ok(None),
    };
    Ok(Some(result))
}

/// The `RoGetActivationFactory` / `DllGetActivationFactory` entry point, exposed
/// for the DLL modules in this directory.
pub(crate) fn activation_factory_for(
    ctx: &mut HandlerContext<'_>,
    class_hstring: u64,
    riid_ptr: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let class = read_hstring(&mut *ctx.engine, class_hstring)?;
    registry::get_activation_factory(ctx, &class, riid_ptr, out)
}

/// `E_BOUNDS` when `index` is outside `len`, `S_OK` otherwise.
pub(crate) fn bounds_check(index: u32, len: usize) -> Option<u64> {
    if usize::try_from(index).is_ok_and(|at| at < len) {
        None
    } else {
        Some(E_BOUNDS)
    }
}
