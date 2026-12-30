//! Host-side registry hive: per-key value storage with per-bottle persistence.
//!
//! Values are keyed by the full hive path (e.g. `HKCU\Software\Microsoft\Notepad`)
//! rather than by the per-session fake key handle: handles restart at
//! `0x7000_0000` on every launch, so only a path key survives a relaunch. The
//! whole value map is written through to `{bottle_root}/registry/hive.dat` on
//! every mutation and loaded once per session, which is what makes RNotepad
//! settings persist across relaunches.
//!
//! The store is deliberately infallible at the API boundary: a missing or
//! corrupt hive file starts the session empty (the guest falls back to its
//! built-in defaults, exactly as on a fresh Windows profile), and a failed
//! write is logged rather than failing the guest's `RegSetValueEx`.

use anyhow::{Context, Result, bail};
use sha1::{Digest as _, Sha1};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// One named value under a registry key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryValue {
    /// Value name; the empty string is the key's default value.
    pub name: String,
    /// `REG_*` type code stored with the value (`RegQueryValueEx` returns it).
    pub value_type: u32,
    /// Raw bytes exactly as the guest wrote them; `REG_SZ` data keeps its NUL.
    pub data: Vec<u8>,
}

impl RegistryValue {
    /// Create a value record.
    #[must_use]
    pub fn new(name: String, value_type: u32, data: Vec<u8>) -> Self {
        Self {
            name,
            value_type,
            data,
        }
    }
}

/// The host-side registry store, shared across the whole process.
///
/// Lives in a [`crate::state::DllStateMap`] slot so it costs nothing until the
/// guest first touches ADVAPI32 and needs no field on the big state structs.
#[derive(Debug, Clone, Default)]
pub struct RegistryState {
    /// Values keyed by full hive path (`HKCU\Software\...`).
    values: HashMap<String, Vec<RegistryValue>>,
    /// Session-only virtual values (e.g. host root certificates) never written
    /// to `hive.dat`.
    virtual_values: HashMap<String, Vec<RegistryValue>>,
    /// Whether the hive file has been loaded for this session.
    loaded: bool,
    /// Whether host root certificates have been populated into `virtual_values`.
    root_certs_loaded: bool,
    /// Whether the ACM/ICM codec table has been populated into
    /// `virtual_values`.
    drivers32_loaded: bool,
    /// Whether [`WIC_CODECS`] has been populated into `virtual_values`.
    wic_codecs_loaded: bool,
}

impl RegistryState {
    /// Load the hive file once per session. A missing file (fresh bottle) or a
    /// corrupt one starts the session with an empty store; the guest then uses
    /// its built-in defaults, matching a fresh Windows profile.
    ///
    /// A store that loaded without [`USER_SHELL_FOLDERS`] gets the profile
    /// defaults written in, so a bottle created before they existed behaves
    /// like a fresh one.
    pub fn ensure_loaded(&mut self, root: Option<&Path>) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        // Virtual, not persisted: the Edge WebView2 runtime key describes *this
        // host*, so writing it into a bottle would make a stale version durable
        // across a WIE upgrade. It is seeded before the early return below
        // because a session with no bottle root still has to answer it.
        seed_virtual_edge_webview2(&mut self.virtual_values);
        seed_virtual_com_classes(&mut self.virtual_values);
        seed_virtual_address_openers(&mut self.virtual_values);
        seed_virtual_program_folders(&mut self.virtual_values);
        // WPF draws in software, as on a PC without a capable GPU: its hardware
        // path needs shared surfaces and much of Direct3D 9Ex.
        let wpf = self.virtual_values.entry(WPF_GRAPHICS.to_owned());
        wpf.or_default().push(reg_dword("DisableHWAcceleration", 1));
        let Some(root) = root else { return };
        let path = hive_file_path(root);
        match std::fs::read(&path) {
            Ok(bytes) => match deserialize_hive(&bytes) {
                Ok(values) => self.values = join_classes(values),
                Err(err) => tracing::warn!(
                    path = %path.display(),
                    %err,
                    "registry hive load failed; starting with an empty store"
                ),
            },
            // A fresh bottle: the defaults below are the only write.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!(
                path = %path.display(),
                %err,
                "registry hive read failed; starting with an empty store"
            ),
        }
        if !self.values.contains_key(USER_SHELL_FOLDERS) {
            seed_user_shell_folders(&mut self.values);
            self.persist(Some(root));
        }
        if !self.values.contains_key(NT_CURRENT_VERSION) {
            seed_system_metadata(&mut self.values);
            self.persist(Some(root));
        }
        // Bottles created before the network parameters existed get them the
        // same way: one check, not a version number in the file.
        if !self.values.contains_key(TCPIP_PARAMETERS) {
            seed_network_parameters(&mut self.values);
            self.persist(Some(root));
        }
    }

    /// Add a key that holds no value yet.
    pub fn create_key(&mut self, path: &str) {
        let _ = self.values.entry(path.to_owned()).or_default();
    }

    /// Create or overwrite one value under `path`.
    pub fn set_value(&mut self, path: &str, value: RegistryValue) {
        // `SOFTWARE\Classes` and `Software\Classes` are one key.
        let stored = if self.values.contains_key(path) {
            None
        } else {
            self.values
                .keys()
                .find(|key| key.eq_ignore_ascii_case(path))
                .cloned()
        };
        let entry = self
            .values
            .entry(stored.unwrap_or_else(|| path.to_owned()))
            .or_default();
        if let Some(existing) = entry.iter_mut().find(|v| v.name == value.name) {
            *existing = value;
        } else {
            entry.push(value);
        }
    }

    /// Populate a virtual host subtree if `path` touches one of them.
    ///
    /// Virtual values live outside `values`, so they are never written to
    /// `hive.dat`: they describe the host (its root certificates, the codecs
    /// WIE ships), not guest state that a bottle should remember.
    pub fn ensure_virtual_subtree(&mut self, path: &str) {
        if !self.drivers32_loaded && path_touches(DRIVERS32_KEY, path) {
            self.drivers32_loaded = true;
            let entry = self
                .virtual_values
                .entry(DRIVERS32_KEY.to_owned())
                .or_default();
            for (name, module) in DRIVERS32_VALUES {
                entry.push(reg_sz(name, module));
            }
        }
        if !self.wic_codecs_loaded && path_touches(CLASS_IDS_KEY, path) {
            self.wic_codecs_loaded = true;
            match deserialize_hive(WIC_CODECS) {
                Ok(codecs) => self.virtual_values.extend(codecs),
                Err(err) => tracing::error!(%err, "the built-in WIC codec keys are damaged"),
            }
        }
        if path_touches(crate::dark_mode::PERSONALIZE_KEY, path) {
            // Read afresh: the user may change it at any time.
            drop(self.virtual_values.insert(
                crate::dark_mode::PERSONALIZE_KEY.to_owned(),
                crate::dark_mode::registry_values(),
            ));
        }
        if self.root_certs_loaded || !path_touches(SYSTEM_ROOT_CERTS_KEY, path) {
            return;
        }
        self.root_certs_loaded = true;
        for (thumbprint, blob) in host_root_certs() {
            let key_path = format!(r"{SYSTEM_ROOT_CERTS_KEY}\{thumbprint}");
            self.virtual_values
                .entry(key_path)
                .or_default()
                .push(RegistryValue::new(
                    "Blob".to_owned(),
                    REG_BINARY,
                    blob.clone(),
                ));
        }
    }

    /// The stored value, when the key and value both exist (case-insensitive
    /// fallback matching Windows registry semantics).
    #[must_use]
    pub fn get_value(&self, path: &str, name: &str) -> Option<&RegistryValue> {
        find_value_in_map(&self.values, path, name)
            .or_else(|| find_value_in_map(&self.virtual_values, path, name))
    }

    /// Every value of the key at `path`, in enumeration order: persisted values
    /// first, then the virtual ones whose names the persisted set does not
    /// already carry.
    ///
    /// This is `RegEnumValue`'s view of a key, and it is why a seeded subtree is
    /// readable at all: a caller walks the values instead of naming them.
    #[must_use]
    pub fn values_at(&self, path: &str) -> Vec<&RegistryValue> {
        let mut out: Vec<&RegistryValue> = Vec::new();
        for map in [&self.values, &self.virtual_values] {
            for (key, entry) in map {
                if !key.eq_ignore_ascii_case(path) {
                    continue;
                }
                for value in entry {
                    if !out.iter().any(|v| v.name.eq_ignore_ascii_case(&value.name)) {
                        out.push(value);
                    }
                }
            }
        }
        out
    }

    /// Whether the key at `path` exists: it holds values, or another key sits
    /// below it.
    ///
    /// A key that exists only in the store (a seeded subtree, or one written in
    /// an earlier session) has no handle record, which is what makes this the
    /// question `RegOpenKeyEx` has to ask.
    #[must_use]
    pub fn has_key(&self, path: &str) -> bool {
        self.values
            .keys()
            .chain(self.virtual_values.keys())
            .any(|key| key.eq_ignore_ascii_case(path) || is_descendant_of(key, path))
    }

    /// Direct child subkey names under `parent_path`, sorted and deduplicated
    /// case-insensitively.
    #[must_use]
    pub fn subkeys(&self, parent_path: &str) -> Vec<String> {
        let prefix_len = parent_path.len().saturating_add(1);
        let mut seen = HashMap::<String, String>::new();
        for key in self.values.keys().chain(self.virtual_values.keys()) {
            if !is_descendant_of(key, parent_path) {
                continue;
            }
            let rest = &key[prefix_len..];
            let child = rest.split('\\').next().unwrap_or("");
            if !child.is_empty() {
                seen.entry(child.to_ascii_lowercase())
                    .or_insert_with(|| child.to_owned());
            }
        }
        let mut out: Vec<String> = seen.into_values().collect();
        out.sort();
        out
    }

    /// Remove one value; returns `true` when it existed. The key stays.
    pub fn delete_value(&mut self, path: &str, name: &str) -> bool {
        let Some(entry) = self.values.get_mut(path) else {
            return false;
        };
        let before = entry.len();
        entry.retain(|v| v.name != name);
        entry.len() != before
    }

    /// Remove a key and every value at or below it (subkeys included);
    /// returns `true` when any key was present.
    ///
    /// `RegDeleteKey` subtree semantics for this model: the whole subtree goes,
    /// matching the handle-record cleanup in `advapi32.rs`.
    pub fn delete_key(&mut self, path: &str) -> bool {
        let before = self.values.len();
        self.values
            .retain(|key, _| !key.eq_ignore_ascii_case(path) && !is_descendant_of(key, path));
        self.values.len() != before
    }

    /// Move a key, and every value at or below it, under a new name.
    ///
    /// `RegRenameKey` semantics for this model: the whole subtree follows the
    /// key, and the store keeps `to`'s spelling. Returns `false` when the
    /// source has no values *and* no descendants, which the caller reports as
    /// `ERROR_FILE_NOT_FOUND`.
    pub fn rename_key(&mut self, from: &str, to: &str) -> bool {
        let prefix = format!("{from}\\");
        // A rename onto an existing key is `ERROR_ALREADY_EXISTS`; the caller
        // checks that first, so reaching here means the target is free.
        let mut moved: Vec<(String, Vec<RegistryValue>)> = Vec::new();
        self.values.retain(|key, values| {
            if key.as_str() == from || key.starts_with(&prefix) {
                let suffix = key.get(from.len()..).unwrap_or("");
                moved.push((format!("{to}{suffix}"), std::mem::take(values)));
                false
            } else {
                true
            }
        });
        let renamed = !moved.is_empty();
        for (key, values) in moved {
            self.values.insert(key, values);
        }
        renamed
    }

    /// Write the whole value map through to the bottle's hive file.
    ///
    /// Write-through on every mutation, not on shutdown: a kill -9 after a
    /// `RegSetValueEx` still leaves the previous value durable, and there is no
    /// session-teardown hook to miss.
    pub fn persist(&self, root: Option<&Path>) {
        let Some(root) = root else { return };
        let path = hive_file_path(root);
        if let Err(err) = write_hive(root, &self.values) {
            tracing::warn!(
                path = %path.display(),
                %err,
                "registry hive write failed; change stays in-memory for this session"
            );
        }
    }
}

/// What `HKEY_CLASSES_ROOT` shows.
///
/// shortcut: Windows lays `HKCU\Software\Classes` over it, which a program sees
/// here only under its own name; merge the two when one registers a class for the
/// user and looks it up in `HKCR`.
const CLASSES_KEY: &str = r"HKLM\Software\Classes";
const CLASS_IDS_KEY: &str = r"HKLM\Software\Classes\CLSID";

/// The keys `DllRegisterServer` of Wine's `windowscodecs.dll` writes, in the
/// format of the hive file. That DLL, and GDI+ through it, finds its picture
/// formats and converters nowhere else.
const WIC_CODECS: &[u8] = include_bytes!("registry/wic_codecs.hive");

/// Move the keys of a hive file from when `HKCR` was a tree of its own to where
/// that root points now.
fn join_classes(
    values: HashMap<String, Vec<RegistryValue>>,
) -> HashMap<String, Vec<RegistryValue>> {
    let (old, mut joined): (HashMap<_, _>, HashMap<_, _>) = values
        .into_iter()
        .partition(|(key, _)| key == "HKCR" || key.starts_with(r"HKCR\"));
    for (key, entry) in old {
        let below = key.trim_start_matches("HKCR");
        joined
            .entry(format!("{CLASSES_KEY}{below}"))
            .or_default()
            .extend(entry);
    }
    joined
}

/// Canonical path prefix for the well-known root handles (WinNT.h `HKEY_*`).
///
/// `None` for anything else: such a handle is either unknown (bad guest) or a
/// fake key handle, which the path walk resolves through the key records.
#[must_use]
pub(crate) fn root_prefix(handle: u64) -> Option<&'static str> {
    // 64-bit guests pass the sign-extended root spelling
    // (`(HKEY)(ULONG_PTR)((LONG)0x8000_000x)` = `0xffff_ffff_8000_000x`); the
    // zero-extended spelling is accepted too for robustness.
    match handle {
        HKEY_CLASSES_ROOT | 0x8000_0000 => Some(CLASSES_KEY),
        HKEY_CURRENT_USER | 0x8000_0001 => Some("HKCU"),
        HKEY_LOCAL_MACHINE | 0x8000_0002 => Some("HKLM"),
        HKEY_USERS | 0x8000_0003 => Some("HKU"),
        HKEY_CURRENT_CONFIG | 0x8000_0005 => Some("HKCC"),
        _ => None,
    }
}

// WinNT.h root-handle constants: the handle values guests pass to
// `RegOpenKey*` / `RegCreateKeyEx*` as the parent key. Stored in the
// sign-extended Win64 spelling, which is what a real 64-bit guest bakes in.
pub(crate) const HKEY_CLASSES_ROOT: u64 = 0xffff_ffff_8000_0000;
pub(crate) const HKEY_CURRENT_USER: u64 = 0xffff_ffff_8000_0001;
pub(crate) const HKEY_LOCAL_MACHINE: u64 = 0xffff_ffff_8000_0002;
pub(crate) const HKEY_USERS: u64 = 0xffff_ffff_8000_0003;
pub(crate) const HKEY_CURRENT_CONFIG: u64 = 0xffff_ffff_8000_0005;

/// The hive file lives at `{bottle_root}/registry/hive.dat`, beside `drive_c/`.
fn hive_file_path(root: &Path) -> PathBuf {
    root.join("registry").join("hive.dat")
}

/// The key Wine's PE `shell32.dll` answers `SHGetFolderPathW` out of.
const USER_SHELL_FOLDERS: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders";

/// `REG_SZ` (winnt.h).
const REG_SZ: u32 = 1;

/// The profile folders a bottle starts with.
///
/// Every path is one the seeded skeleton ([`crate::vfs::BOTTLE_SKELETON_DIRS`])
/// creates, and they are `REG_SZ` rather than `REG_EXPAND_SZ`: a literal path
/// needs no environment expansion before the shell can hand it to a guest.
const PROFILE_FOLDERS: &[(&str, &str)] = &[
    ("AppData", r"C:\Users\WIE\AppData\Roaming"),
    ("Contacts", r"C:\Users\WIE\Contacts"),
    ("Desktop", r"C:\Users\WIE\Desktop"),
    ("Favorites", r"C:\Users\WIE\Favorites"),
    ("Links", r"C:\Users\WIE\Links"),
    ("Local AppData", r"C:\Users\WIE\AppData\Local"),
    ("My Music", r"C:\Users\WIE\Music"),
    ("My Pictures", r"C:\Users\WIE\Pictures"),
    ("My Video", r"C:\Users\WIE\Videos"),
    ("Personal", r"C:\Users\WIE\Documents"),
    ("Searches", r"C:\Users\WIE\Searches"),
    ("Templates", r"C:\Users\WIE\Templates"),
];

/// `REG_BINARY` (winnt.h).
const REG_BINARY: u32 = 3;

/// `REG_DWORD` (winnt.h).
const REG_DWORD: u32 = 4;

/// Standard Windows system Root certificate store key read by `crypt32.dll`.
const SYSTEM_ROOT_CERTS_KEY: &str = r"HKLM\SOFTWARE\Microsoft\SystemCertificates\Root\Certificates";

/// The ACM/ICM codec table `msacm32.dll` and `msvfw32.dll` load their drivers
/// from: a value name per driver id, its data the file that implements it.
const DRIVERS32_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Drivers32";

/// The codecs and video drivers every Windows install registers here.
///
/// The files are Wine's build of the same codecs, which WIE ships as guest
/// modules ([`crate::vfs::GUEST_DLLS`]): `LoadLibrary` on a value finds the
/// guest PE, so a seeded row is a real driver rather than a name that resolves
/// nowhere.
const DRIVERS32_VALUES: &[(&str, &str)] = &[
    ("msacm.l3acm", "l3codeca.acm"),
    ("msacm.msadpcm", "msadp32.acm"),
    ("msacm.imaadpcm", "imaadp32.acm"),
    ("msacm.msg711", "msg711.acm"),
    ("msacm.msgsm610", "msgsm32.acm"),
    ("vidc.cvid", "iccvid.dll"),
    ("vidc.mrle", "msrle32.dll"),
    ("vidc.msvc", "msvidc32.dll"),
    ("vidc.iv50", "ir50_32.dll"),
];

/// `CERT_CERT_PROP_ID` (`wincrypt.h`): raw DER certificate bytes in a
/// serialized certificate store registry `Blob`.
const CERT_CERT_PROP_ID: u32 = 32;

fn find_value_in_map<'a>(
    map: &'a HashMap<String, Vec<RegistryValue>>,
    path: &str,
    name: &str,
) -> Option<&'a RegistryValue> {
    if let Some(entry) = map.get(path)
        && let Some(val) = entry.iter().find(|v| v.name.eq_ignore_ascii_case(name))
    {
        return Some(val);
    }
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(path))
        .and_then(|(_, entry)| entry.iter().find(|v| v.name.eq_ignore_ascii_case(name)))
}

/// Whether `path` is `target`, a child of it, or an ancestor of it.
///
/// A subtree is seeded once, when a guest first reaches it from either side:
/// naming the key itself, querying one of its values, or enumerating its
/// parent's subkeys.
fn path_touches(target: &str, path: &str) -> bool {
    if path.eq_ignore_ascii_case(target) {
        return true;
    }
    let is_child = path.len() > target.len()
        && path
            .get(..target.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(target))
        && path.as_bytes().get(target.len()) == Some(&b'\\');
    let is_ancestor = target.len() > path.len()
        && target
            .get(..path.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(path))
        && target.as_bytes().get(path.len()) == Some(&b'\\');
    is_child || is_ancestor
}

/// Whether the key `key` sits somewhere below `path`.
pub(crate) fn is_descendant_of(key: &str, path: &str) -> bool {
    key.len() > path.len()
        && key
            .get(..path.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(path))
        && key.as_bytes().get(path.len()) == Some(&b'\\')
}

/// Encode a DER X.509 certificate in the Windows serialized certificate store
/// registry `Blob` format (`[prop_id: u32, reserved(1): u32, len: u32, der]`).
fn serialize_cert_store_blob(der: &[u8]) -> Vec<u8> {
    let mut blob = Vec::with_capacity(12 + der.len());
    blob.extend_from_slice(&CERT_CERT_PROP_ID.to_le_bytes());
    blob.extend_from_slice(&1_u32.to_le_bytes());
    blob.extend_from_slice(&u32::try_from(der.len()).unwrap_or(u32::MAX).to_le_bytes());
    blob.extend_from_slice(der);
    blob
}

fn cert_sha1_thumbprint(der: &[u8]) -> String {
    let digest = Sha1::digest(der);
    let mut hex = String::with_capacity(40);
    for byte in digest {
        let _ = write!(hex, "{byte:02X}");
    }
    hex
}

/// Read the host's root certificates now, on the calling thread, so the first
/// registry call that needs them does not do it under the WinAPI state lock.
pub(crate) fn prefetch_root_certificates() {
    host_root_certs();
}

fn host_root_certs() -> &'static Vec<(String, Vec<u8>)> {
    static ROOTS: OnceLock<Vec<(String, Vec<u8>)>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        #[cfg(target_os = "macos")]
        {
            let result = rustls_native_certs::load_native_certs();
            if !result.errors.is_empty() {
                tracing::debug!(
                    errors = result.errors.len(),
                    "some host root certificates could not be read"
                );
            }
            result
                .certs
                .into_iter()
                .map(|cert| {
                    let der = cert.as_ref();
                    (cert_sha1_thumbprint(der), serialize_cert_store_blob(der))
                })
                .collect()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    })
}

/// Standard Windows NT version key read by installers, `wbemprox`, `msi`, and
/// runtime OS probes.
const NT_CURRENT_VERSION: &str = r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion";

/// Standard CPU description key read by WMI (`wbemprox`) and sysinfo crates.
const CPU_DESCRIPTION_KEY: &str = r"HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0";

/// WPF's own graphics settings.
const WPF_GRAPHICS: &str = r"HKCU\Software\Microsoft\Avalon.Graphics";

/// The default-mail-client key a shell reads before it hands a message to MAPI
/// (`mapi32.dll`).
const CLIENTS_MAIL: &str = r"HKLM\SOFTWARE\Clients\Mail";

/// The client name [`CLIENTS_MAIL`]'s default value carries.
///
/// WIE composes the message itself (`crate::mapi32`), so the name satisfies the
/// lookup rather than naming a registered client: there is no per-client subkey,
/// and an application that enumerates clients finds none — which is the truth
/// here.
const CLIENTS_MAIL_CLIENT: &str = "WIE Mail";

/// Install [`PROFILE_FOLDERS`] under [`USER_SHELL_FOLDERS`].
/// The key the Edge WebView2 runtime registers itself under, as the loader reads
/// it (`WebView2Loader` looks at both the 64-bit and the `WOW6432Node` view).
///
/// `F3017226-FE2A-4295-8BDF-00C3A9A7E4C5` is Edge's own fixed client GUID — the
/// same value on every Windows install — so a guest that probes for the runtime
/// finds it under the name it already knows.
const EDGE_WEBVIEW2_CLIENT_KEY: &str = r"HKLM\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";

/// The client name Edge registers beside the runtime.
const EDGE_WEBVIEW2_CLIENT_NAME: &str = "Microsoft Edge WebView2 Runtime";

/// Where a loader that is linked into a program finds the runtime's folder.
const EDGE_WEBVIEW2_STATE_KEY: &str =
    r"HKLM\SOFTWARE\Microsoft\EdgeUpdate\ClientState\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";

/// Seed the Edge WebView2 runtime client key, virtually.
///
/// `pv` is the same string `crate::webview2` reports from
/// `GetAvailableCoreWebView2BrowserVersionString`, deliberately: a guest that
/// reads the key and one that calls the export must agree about which engine it
/// is talking to, and one constant is the only way to guarantee that.
fn seed_virtual_edge_webview2(values: &mut HashMap<String, Vec<RegistryValue>>) {
    let entry = values
        .entry(EDGE_WEBVIEW2_CLIENT_KEY.to_owned())
        .or_default();
    entry.push(reg_sz("pv", crate::webview2::EDGE_RUNTIME_VERSION));
    entry.push(reg_sz("name", EDGE_WEBVIEW2_CLIENT_NAME));
    entry.push(reg_dword("isWebView2Runtime", 1));
    let folder = format!(
        r"C:\Program Files (x86)\Microsoft\EdgeWebView\Application\{}",
        crate::webview2::EDGE_RUNTIME_VERSION
    );
    let state = values.entry(EDGE_WEBVIEW2_STATE_KEY.to_owned());
    state.or_default().push(reg_sz("EBWebView", &folder));
}

/// COM classes combase cannot find on its own, as
/// `(CLSID, server DLL, ThreadingModel)`.
///
/// Wine combase's `CoCreateInstance` finds an in-process server only through
/// `HKLM\Software\Classes\CLSID\{clsid}\InprocServer32`; without the key it
/// answers `REGDB_E_CLASSNOTREG`. The threading model is the one the server
/// registers on Windows (and in Wine's own `.idl` registration): `Both` lets
/// an MTA caller (Chromium's Core Audio) use the object directly, `Apartment`
/// is what `msctf` declares.
const SEEDED_COM_CLASSES: &[(&str, &str, &str)] = &[
    // CLSID_MMDeviceEnumerator -> WIE host builtin (crate::audio)
    (
        "{BCDE0395-E52F-467C-8E3D-C4579291692E}",
        "mmdevapi.dll",
        "Both",
    ),
    // CLSID_TF_ThreadMgr -> Wine msctf.dll (vscode native-keymap)
    (
        "{529A9E6B-6587-4F23-AB9E-9C7D683E3C50}",
        "msctf.dll",
        "Apartment",
    ),
    (OLE_PROXIES, "ole32.dll", "Both"),
    // CLSID_WICImagingFactory1 and 2 -> Wine windowscodecs.dll
    (
        "{CACAF262-9370-4615-A13B-9F5539DA4C0A}",
        "windowscodecs.dll",
        "Both",
    ),
    (
        "{317D06E8-5F24-433D-BDF7-79CE68D8ABC2}",
        "windowscodecs.dll",
        "Both",
    ),
    // CLSID_FileOpenDialog -> WIE host builtin (crate::comdlg32)
    (
        "{DC1C5A9C-E88A-4DDE-A5A1-60F82A20AEF7}",
        "comdlg32.dll",
        "Both",
    ),
    // CLSID_FileSaveDialog -> WIE host builtin (crate::comdlg32)
    (
        "{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}",
        "comdlg32.dll",
        "Both",
    ),
    // CLSID_ShellLink -> Wine shell32.dll
    (
        "{00021401-0000-0000-C000-000000000046}",
        "shell32.dll",
        "Apartment",
    ),
    // CLSID_DragDropHelper -> Wine shell32.dll
    (
        "{4657278A-411B-11D2-839A-00C04FD918D0}",
        "shell32.dll",
        "Apartment",
    ),
    // CLSID_DestinationList -> Wine shell32.dll
    (
        "{77F10CF0-3DB5-4966-B520-B7C54FD35ED6}",
        "shell32.dll",
        "Apartment",
    ),
    // CLSID_EnumerableObjectCollection -> Wine shell32.dll
    (
        "{2D3468C1-36A7-43B6-AC24-D3F02FD9607A}",
        "shell32.dll",
        "Apartment",
    ),
    // CLSID_DirectManipulationManager -> WIE host builtin
    // (crate::direct_manipulation)
    (
        "{54E211B6-3650-4F75-8334-FA359598E1C5}",
        "directmanipulation.dll",
        "Both",
    ),
    // CLSID_TaskbarList -> WIE host builtin (crate::desktop)
    (
        "{56FDF344-FD6D-11D0-958A-006097C9A090}",
        "shell32.dll",
        "Both",
    ),
];

/// What opens the web and mail addresses of a guest: `CreateProcess` answers
/// for it, see [`ADDRESS_OPENER`].
fn seed_virtual_address_openers(values: &mut HashMap<String, Vec<RegistryValue>>) {
    let command = format!(r#""C:\Windows\System32\{ADDRESS_OPENER}" "%1""#);
    for scheme in ["http", "https", "mailto"] {
        let class = format!(r"{CLASSES_KEY}\{scheme}");
        let opener = format!(r"{class}\shell\open\command");
        values.entry(class).or_default().extend([
            reg_sz("", &format!("URL:{scheme}")),
            reg_sz("URL Protocol", ""),
        ]);
        values.entry(opener).or_default().push(reg_sz("", &command));
    }
}

/// Where programs go. Setup programs read it here rather than ask the shell,
/// and install to `C:\` when it is missing (7-Zip).
fn seed_virtual_program_folders(values: &mut HashMap<String, Vec<RegistryValue>>) {
    let key = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion";
    values.entry(key.to_owned()).or_default().extend([
        reg_sz("ProgramFilesDir", r"C:\Program Files"),
        reg_sz("ProgramW6432Dir", r"C:\Program Files"),
        reg_sz("CommonFilesDir", r"C:\Program Files\Common Files"),
        reg_sz("CommonW6432Dir", r"C:\Program Files\Common Files"),
    ]);
}

/// The program that stands for the host's browser and mail client. There is no
/// such file: starting it opens its argument on the host.
pub(crate) const ADDRESS_OPENER: &str = "wie-open.exe";

/// The class in `ole32.dll` that makes the proxies of OLE's own interfaces.
const OLE_PROXIES: &str = "{00000320-0000-0000-C000-000000000046}";

/// The interfaces it is looked up for: `IDropTarget` (`RegisterDragDrop`),
/// `IDataObject` (`OleSetClipboard` / drag-and-drop), `IEnumFORMATETC`,
/// `IAdviseSink`, `IDropSource`, and `IStream`.
const OLE_PROXIED_INTERFACES: &[&str] = &[
    "{0000000C-0000-0000-C000-000000000046}", // IStream
    "{00000103-0000-0000-C000-000000000046}", // IEnumFORMATETC
    "{0000010E-0000-0000-C000-000000000046}", // IDataObject
    "{0000010F-0000-0000-C000-000000000046}", // IAdviseSink
    "{00000121-0000-0000-C000-000000000046}", // IDropSource
    "{00000122-0000-0000-C000-000000000046}", // IDropTarget
];

/// Seed the `InprocServer32` keys of [`SEEDED_COM_CLASSES`], virtually: they
/// describe this WIE build's servers, not the bottle.
fn seed_virtual_com_classes(values: &mut HashMap<String, Vec<RegistryValue>>) {
    for (clsid, server, threading_model) in SEEDED_COM_CLASSES {
        let entry = values
            .entry(format!(
                r"HKLM\Software\Classes\CLSID\{clsid}\InprocServer32"
            ))
            .or_default();
        entry.push(reg_sz("", server));
        entry.push(reg_sz("ThreadingModel", threading_model));
    }
    for iid in OLE_PROXIED_INTERFACES {
        let key = format!(r"HKLM\Software\Classes\Interface\{iid}\ProxyStubClsid32");
        values.entry(key).or_default().push(reg_sz("", OLE_PROXIES));
    }
}

fn seed_user_shell_folders(values: &mut HashMap<String, Vec<RegistryValue>>) {
    let entry = values.entry(USER_SHELL_FOLDERS.to_owned()).or_default();
    for (name, path) in PROFILE_FOLDERS {
        let mut data: Vec<u8> = path.encode_utf16().flat_map(u16::to_le_bytes).collect();
        data.extend_from_slice(&0_u16.to_le_bytes());
        entry.push(RegistryValue::new((*name).to_owned(), REG_SZ, data));
    }
}

fn reg_sz(name: &str, text: &str) -> RegistryValue {
    let mut data: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    data.extend_from_slice(&0_u16.to_le_bytes());
    RegistryValue::new(name.to_owned(), REG_SZ, data)
}

pub(crate) fn reg_dword(name: &str, value: u32) -> RegistryValue {
    RegistryValue::new(name.to_owned(), REG_DWORD, value.to_le_bytes().to_vec())
}

/// The `Tcpip\Parameters` subtree a Windows network stack always has.
const TCPIP_PARAMETERS: &str = r"HKLM\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters";
/// The IPv6 twin of [`TCPIP_PARAMETERS`]: present on every Windows 7+ machine,
/// usually with no values at all.
const TCPIP6_PARAMETERS: &str = r"HKLM\SYSTEM\CurrentControlSet\Services\Tcpip6\Parameters";
/// The resolver service's own parameter key, watched for policy changes.
const DNSCACHE_PARAMETERS: &str = r"HKLM\SYSTEM\CurrentControlSet\Services\Dnscache\Parameters";

/// Seed the network configuration keys every Windows machine has.
///
/// Chromium's `DnsConfigServiceWin` opens all three and calls
/// `RegNotifyChangeKeyValue` on them; a missing key makes it log
/// "DNS registry watch failed to start" and leaves the guest with no DNS
/// configuration source other than `GetAdaptersAddresses`. The values are the
/// ones a DHCP machine shows: no static `NameServer` override, and the resolver
/// the host actually hands out as `DhcpNameServer` — the same address
/// [`crate::iphlpapi`] reports per adapter, so the two views cannot disagree.
fn seed_network_parameters(values: &mut HashMap<String, Vec<RegistryValue>>) {
    let tcpip = values.entry(TCPIP_PARAMETERS.to_owned()).or_default();
    tcpip.push(reg_sz("NameServer", ""));
    tcpip.push(reg_sz(
        "DhcpNameServer",
        &crate::iphlpapi::host_dns_server().to_string(),
    ));

    values.entry(TCPIP6_PARAMETERS.to_owned()).or_default();
    values.entry(DNSCACHE_PARAMETERS.to_owned()).or_default();
}

/// Seed baseline `HKLM` OS version and CPU description keys for installers and WMI.
fn seed_system_metadata(values: &mut HashMap<String, Vec<RegistryValue>>) {
    let cv = values.entry(NT_CURRENT_VERSION.to_owned()).or_default();
    cv.push(reg_sz("ProductName", "Windows 10 Pro"));
    cv.push(reg_sz("CurrentVersion", "6.3"));
    cv.push(reg_sz("CurrentBuild", "19045"));
    cv.push(reg_sz("CurrentBuildNumber", "19045"));
    cv.push(reg_sz("EditionID", "Professional"));
    cv.push(reg_sz("SystemRoot", r"C:\Windows"));
    cv.push(reg_dword("CurrentMajorVersionNumber", 10));
    cv.push(reg_dword("CurrentMinorVersionNumber", 0));

    let mail = values.entry(CLIENTS_MAIL.to_owned()).or_default();
    mail.push(reg_sz("", CLIENTS_MAIL_CLIENT));

    let cpu = values.entry(CPU_DESCRIPTION_KEY.to_owned()).or_default();
    cpu.push(reg_sz("ProcessorNameString", "WIE Virtual x86-64 CPU"));
    cpu.push(reg_sz(
        "Identifier",
        "Intel64 Family 6 Model 158 Stepping 10",
    ));
    cpu.push(reg_sz("VendorIdentifier", "GenuineIntel"));
    cpu.push(reg_dword("~MHz", 3200));
}

/// 8-byte magic: `WIE` + `HKCV` + version `1`.
const HIVE_MAGIC: &[u8; 8] = b"WIEHKCV1";

fn push_u32(encoded: &mut Vec<u8>, value: u32) {
    encoded.extend_from_slice(&value.to_le_bytes());
}

fn push_bytes(encoded: &mut Vec<u8>, bytes: &[u8]) {
    push_u32(encoded, u32::try_from(bytes.len()).unwrap_or(u32::MAX));
    encoded.extend_from_slice(bytes);
}

fn push_string(encoded: &mut Vec<u8>, value: &str) {
    push_bytes(encoded, value.as_bytes());
}

fn serialize_hive(values: &HashMap<String, Vec<RegistryValue>>) -> Vec<u8> {
    let mut encoded = Vec::new();
    encoded.extend_from_slice(HIVE_MAGIC);
    push_u32(
        &mut encoded,
        u32::try_from(values.len()).unwrap_or(u32::MAX),
    );
    for (path, key_values) in values {
        push_string(&mut encoded, path);
        push_u32(
            &mut encoded,
            u32::try_from(key_values.len()).unwrap_or(u32::MAX),
        );
        for value in key_values {
            push_string(&mut encoded, &value.name);
            push_u32(&mut encoded, value.value_type);
            push_bytes(&mut encoded, &value.data);
        }
    }
    encoded
}

/// Read a 4-byte little-endian length-prefixed slice, advancing the cursor.
fn take_u32(bytes: &[u8], cursor: &mut usize) -> Option<u32> {
    let slice = bytes.get(*cursor..cursor.saturating_add(4))?;
    *cursor = cursor.saturating_add(4);
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

/// Read `len` bytes, advancing the cursor.
fn take_bytes<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = cursor.checked_add(len)?;
    let slice = bytes.get(*cursor..end)?;
    *cursor = end;
    Some(slice)
}

fn take_string(bytes: &[u8], cursor: &mut usize) -> Result<String> {
    let len = usize::try_from(take_u32(bytes, cursor).context("hive: truncated string length")?)
        .unwrap_or(0);
    let body_bytes = take_bytes(bytes, cursor, len).context("hive: truncated string body")?;
    Ok(String::from_utf8_lossy(body_bytes).into_owned())
}

fn deserialize_hive(bytes: &[u8]) -> Result<HashMap<String, Vec<RegistryValue>>> {
    let mut cursor = 0usize;
    let magic = take_bytes(bytes, &mut cursor, 8).context("hive: truncated magic")?;
    if magic != HIVE_MAGIC.as_slice() {
        bail!("hive: bad magic");
    }
    let key_count = take_u32(bytes, &mut cursor).context("hive: truncated key count")?;
    let mut values = HashMap::new();
    for _ in 0..key_count {
        let path = take_string(bytes, &mut cursor).context("hive: truncated key path")?;
        let value_count = take_u32(bytes, &mut cursor).context("hive: truncated value count")?;
        let mut key_values = Vec::new();
        for _ in 0..value_count {
            let name = take_string(bytes, &mut cursor).context("hive: truncated value name")?;
            let value_type = take_u32(bytes, &mut cursor).context("hive: truncated value type")?;
            let data_len =
                usize::try_from(take_u32(bytes, &mut cursor).context("hive: truncated data len")?)
                    .unwrap_or(0);
            let data = take_bytes(bytes, &mut cursor, data_len)
                .context("hive: truncated value data")?
                .to_vec();
            key_values.push(RegistryValue {
                name,
                value_type,
                data,
            });
        }
        values.insert(path, key_values);
    }
    Ok(values)
}

fn write_hive(root: &Path, values: &HashMap<String, Vec<RegistryValue>>) -> Result<()> {
    let path = hive_file_path(root);
    let dir = path.parent().context("registry hive path has no parent")?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("create registry dir {}", dir.display()))?;
    // Another app may be reading the hive: a rename never shows it half of one.
    // shortcut: two apps that write at once keep the last one's hive, merge the
    // changes when an app loses a setting that way.
    let partial = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&partial, serialize_hive(values))
        .and_then(|()| std::fs::rename(&partial, &path))
        .with_context(|| format!("write registry hive {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // WinNT.h type codes used by the fixtures below. Kept here (not in the
    // store itself) because the store is type-agnostic: it stores whatever the
    // guest passes through, exactly as real Windows does.
    const REG_SZ: u32 = 1;
    const REG_DWORD: u32 = 4;

    #[test]
    fn store_set_get_delete() {
        let mut store = RegistryState::default();
        let path = r"HKCU\Software\Microsoft\Notepad";
        assert!(store.get_value(path, "fWrap").is_none());
        store.set_value(
            path,
            RegistryValue::new("fWrap".into(), REG_DWORD, 1_u32.to_le_bytes().to_vec()),
        );
        let value = store.get_value(path, "fWrap").expect("value stored");
        assert_eq!(value.value_type, REG_DWORD);
        assert_eq!(value.data, 1_u32.to_le_bytes().to_vec());
        // Overwrite in place, keeping a single record per name.
        store.set_value(
            path,
            RegistryValue::new("fWrap".into(), REG_DWORD, 0_u32.to_le_bytes().to_vec()),
        );
        let key_values = store.values.get(path).expect("key present");
        assert_eq!(key_values.len(), 1);
        // A key stays without values, whether it lost them or never had any.
        assert!(store.delete_value(path, "fWrap"));
        assert!(!store.delete_value(path, "fWrap"));
        assert!(store.has_key(path));
        assert!(store.delete_key(path));
        store.create_key(path);
        assert!(store.has_key(path) && store.values_at(path).is_empty());
    }

    #[test]
    fn rename_key_moves_the_values_and_the_whole_subtree() {
        let mut store = RegistryState::default();
        let from = r"HKCU\Software\Old";
        let to = r"HKCU\Software\New";
        store.set_value(
            from,
            RegistryValue::new("value".into(), REG_DWORD, 1_u32.to_le_bytes().to_vec()),
        );
        store.set_value(
            r"HKCU\Software\Old\Child",
            RegistryValue::new("nested".into(), REG_DWORD, 2_u32.to_le_bytes().to_vec()),
        );
        assert!(store.rename_key(from, to));
        assert!(!store.has_key(from), "the old name is gone");
        assert!(store.get_value(to, "value").is_some());
        assert!(
            store
                .get_value(r"HKCU\Software\New\Child", "nested")
                .is_some(),
            "a subkey follows its parent's rename"
        );
        // A source that carries nothing is not a rename: the caller reports
        // `ERROR_FILE_NOT_FOUND` from the `false`.
        assert!(!store.rename_key(r"HKCU\Software\Absent", r"HKCU\Software\Other"));
    }

    #[test]
    fn hive_serialize_round_trip() {
        let mut values = HashMap::new();
        let key_values = vec![
            RegistryValue::new(
                "iWindowPosX".into(),
                REG_DWORD,
                120_u32.to_le_bytes().to_vec(),
            ),
            RegistryValue::new("searchString".into(), REG_SZ, b"hello\0".to_vec()),
        ];
        values.insert(r"HKCU\Software\Microsoft\Notepad".to_owned(), key_values);
        let bytes = serialize_hive(&values);
        let decoded = deserialize_hive(&bytes).expect("round trip decodes");
        assert_eq!(decoded, values);
    }

    #[test]
    fn hive_rejects_corrupt_input() {
        assert!(deserialize_hive(b"nope").is_err());
        let mut bytes = serialize_hive(&HashMap::new());
        // Flip one magic byte.
        if let Some(b) = bytes.get_mut(3) {
            *b = b'X';
        }
        assert!(deserialize_hive(&bytes).is_err());
    }

    #[test]
    fn hive_persists_to_file_and_back() {
        let root = std::env::temp_dir().join("wie_registry_test_hive");
        std::fs::remove_dir_all(&root).ok();
        let path = r"HKCU\Software\Microsoft\Notepad";
        let mut first = RegistryState::default();
        first.ensure_loaded(Some(&root));
        first.set_value(
            path,
            RegistryValue::new("fStatusBar".into(), REG_DWORD, 0_u32.to_le_bytes().to_vec()),
        );
        first.persist(Some(&root));
        assert!(hive_file_path(&root).exists());

        // A brand-new session (fresh DllId slot) sees the persisted value.
        let mut second = RegistryState::default();
        second.ensure_loaded(Some(&root));
        let value = second
            .get_value(path, "fStatusBar")
            .expect("persisted value");
        assert_eq!(value.value_type, REG_DWORD);
        assert_eq!(value.data, 0_u32.to_le_bytes().to_vec());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_file_seeds_only_the_fresh_profile_defaults() {
        let root = std::env::temp_dir().join("wie_registry_test_missing");
        std::fs::remove_dir_all(&root).ok();
        let mut store = RegistryState::default();
        store.ensure_loaded(Some(&root));
        // A missing hive file is not an error: the bottle starts with the
        // profile folders and system metadata a fresh Windows install has,
        // and nothing else.
        let mut keys: Vec<&str> = store.values.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected = [
            USER_SHELL_FOLDERS,
            NT_CURRENT_VERSION,
            CPU_DESCRIPTION_KEY,
            CLIENTS_MAIL,
            TCPIP_PARAMETERS,
            TCPIP6_PARAMETERS,
            DNSCACHE_PARAMETERS,
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected);
        let folders = store
            .values
            .get(USER_SHELL_FOLDERS)
            .expect("seeded shell folders");
        assert_eq!(folders.len(), PROFILE_FOLDERS.len());
        assert!(
            hive_file_path(&root).exists(),
            "the seeded defaults are written through"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Decode a `REG_SZ` value's data as text, dropping the NUL terminator.
    fn reg_sz_text(value: &RegistryValue) -> String {
        let units: Vec<u16> = value
            .data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        let text = units.split(|unit| *unit == 0).next().unwrap_or(&[]);
        String::from_utf16_lossy(text)
    }

    #[test]
    fn the_network_parameter_keys_exist_with_the_dhcp_resolver() {
        let root = std::env::temp_dir().join("wie_registry_test_network_params");
        std::fs::remove_dir_all(&root).ok();
        let mut store = RegistryState::default();
        store.ensure_loaded(Some(&root));

        // Chromium's DNS config service opens all three before it watches them;
        // a missing key is what makes it log "DNS registry watch failed to
        // start" and give up on the registry as a config source.
        for key in [TCPIP_PARAMETERS, TCPIP6_PARAMETERS, DNSCACHE_PARAMETERS] {
            assert!(store.has_key(key), "{key} exists");
        }
        // A DHCP machine has no static override.
        let static_name_server = store
            .get_value(TCPIP_PARAMETERS, "NameServer")
            .expect("NameServer is present and empty");
        assert_eq!(reg_sz_text(static_name_server), "");
        // …and names the same resolver GetAdaptersAddresses reports per
        // adapter, so the two views of the host's DNS cannot disagree.
        let dhcp = store
            .get_value(TCPIP_PARAMETERS, "DhcpNameServer")
            .expect("DhcpNameServer is present");
        assert_eq!(
            reg_sz_text(dhcp),
            crate::iphlpapi::host_dns_server().to_string()
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_edge_webview2_client_key_is_seeded_virtually() {
        let root = std::env::temp_dir().join("wie_registry_test_edge_webview2");
        std::fs::remove_dir_all(&root).ok();
        let mut store = RegistryState::default();
        store.ensure_loaded(Some(&root));

        let value = store
            .get_value(EDGE_WEBVIEW2_CLIENT_KEY, "pv")
            .expect("the runtime key is seeded");
        assert_eq!(value.value_type, REG_SZ);
        assert_eq!(reg_sz_text(value), crate::webview2::EDGE_RUNTIME_VERSION);
        // The loader's own probe (`pv` present under the client GUID) is what a
        // guest checks for; the name beside it is informational.
        assert_eq!(
            reg_sz_text(
                store
                    .get_value(EDGE_WEBVIEW2_CLIENT_KEY, "name")
                    .expect("the client name is seeded")
            ),
            EDGE_WEBVIEW2_CLIENT_NAME
        );

        // Virtual: the persisted hive holds the profile keys only, so a bottle
        // written today cannot pin yesterday's runtime version.
        let persisted = deserialize_hive(
            &std::fs::read(hive_file_path(&root)).expect("the seeded hive exists"),
        )
        .expect("the hive decodes");
        assert!(
            !persisted
                .keys()
                .any(|key| key.eq_ignore_ascii_case(EDGE_WEBVIEW2_CLIENT_KEY)),
            "the runtime key must not be persisted"
        );

        // …and it is still visible to an enumeration, which is what a guest's
        // `RegEnumKey` under `EdgeUpdate\Clients` reads.
        assert_eq!(
            store.subkeys(r"HKLM\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients"),
            vec!["{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"]
        );

        // A session with no bottle root still answers it.
        let mut bare = RegistryState::default();
        bare.ensure_loaded(None);
        assert!(bare.get_value(EDGE_WEBVIEW2_CLIENT_KEY, "pv").is_some());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn class_keys_have_one_home_and_hold_the_wic_codecs() {
        /// `CATID_WICBitmapDecoders` holds the PNG decoder of Wine.
        const PNG_DECODER: &str = r"{7ED96837-96F0-4812-B211-F13C24117ED3}\Instance\{389EA17B-5078-4CDE-B6EF-25C15175C751}";
        assert_eq!(root_prefix(HKEY_CLASSES_ROOT), Some(CLASSES_KEY));

        let old = HashMap::from([(r"HKCR\.rar".to_owned(), vec![reg_sz("", "WinRAR")])]);
        let mut state = RegistryState {
            values: join_classes(old),
            ..RegistryState::default()
        };
        state.set_value(r"HKLM\SOFTWARE\Classes\.rar", reg_sz("", "7-Zip"));
        let value = state.get_value(r"HKLM\Software\Classes\.rar", "");
        assert_eq!(value.map(reg_sz_text).as_deref(), Some("7-Zip"));

        let decoder = format!(r"{CLASS_IDS_KEY}\{PNG_DECODER}");
        assert!(!state.has_key(&decoder));
        state.ensure_virtual_subtree(&decoder);
        assert!(state.has_key(&decoder));
    }

    #[test]
    fn root_prefix_maps_standard_hives() {
        assert_eq!(root_prefix(HKEY_CURRENT_USER), Some("HKCU"));
        assert_eq!(root_prefix(HKEY_LOCAL_MACHINE), Some("HKLM"));
        assert_eq!(root_prefix(0x7000_0000), None);
    }

    #[test]
    fn subkeys_and_case_insensitive_lookup_work() {
        let mut store = RegistryState::default();
        store.set_value(
            r"HKLM\SOFTWARE\Microsoft\SystemCertificates\Root\Certificates\AABBCC",
            RegistryValue::new("Blob".into(), REG_BINARY, vec![1, 2, 3]),
        );
        store.set_value(
            r"HKLM\SOFTWARE\Microsoft\SystemCertificates\Root\Certificates\DDEEFF",
            RegistryValue::new("Blob".into(), REG_BINARY, vec![4, 5]),
        );
        let subkeys =
            store.subkeys(r"hklm\software\microsoft\systemcertificates\root\certificates");
        assert_eq!(subkeys, vec!["AABBCC", "DDEEFF"]);
        let val = store
            .get_value(
                r"hklm\software\microsoft\systemcertificates\root\certificates\aabbcc",
                "blob",
            )
            .expect("case-insensitive value lookup");
        assert_eq!(val.data, vec![1, 2, 3]);
    }

    #[test]
    fn cert_store_blob_and_thumbprint_match_windows_format() {
        let der = b"\x30\x03\x02\x01\x01";
        let blob = serialize_cert_store_blob(der);
        assert_eq!(&blob[0..4], &32_u32.to_le_bytes());
        assert_eq!(&blob[4..8], &1_u32.to_le_bytes());
        assert_eq!(&blob[8..12], &5_u32.to_le_bytes());
        assert_eq!(&blob[12..], der);
        assert_eq!(cert_sha1_thumbprint(der).len(), 40);
    }

    #[test]
    fn drivers32_seeds_the_pinned_codec_table() {
        let mut store = RegistryState::default();
        // The guest reaches the subtree by opening the key...
        store.ensure_virtual_subtree(DRIVERS32_KEY);
        for (name, module) in DRIVERS32_VALUES {
            let value = store
                .get_value(DRIVERS32_KEY, name)
                .unwrap_or_else(|| panic!("{name} seeded"));
            assert_eq!(value.value_type, REG_SZ);
            assert_eq!(reg_sz_text(value), *module);
        }
        assert_eq!(store.values_at(DRIVERS32_KEY).len(), DRIVERS32_VALUES.len());
        assert!(store.has_key(DRIVERS32_KEY));
    }

    #[test]
    fn drivers32_lookup_is_case_insensitive() {
        let mut store = RegistryState::default();
        // ...or by asking for one of its values directly, in any spelling.
        store
            .ensure_virtual_subtree(r"hklm\software\microsoft\windows nt\currentversion\drivers32");
        let value = store
            .get_value(
                r"HKLM\SOFTWARE\MICROSOFT\Windows NT\CurrentVersion\DRIVERS32",
                "MSACM.L3ACM",
            )
            .expect("case-insensitive Drivers32 lookup");
        assert_eq!(reg_sz_text(value), "l3codeca.acm");
        // Enumerating the values (what msacm32 does) sees the same table, in
        // the order it was seeded.
        let found: Vec<String> = store
            .values_at(r"hklm\software\microsoft\windows nt\currentversion\drivers32")
            .iter()
            .map(|value| value.name.clone())
            .collect();
        let seeded: Vec<String> = DRIVERS32_VALUES
            .iter()
            .map(|(name, _)| (*name).to_owned())
            .collect();
        assert_eq!(found, seeded);
        // A name outside the table is absent, not a panic.
        assert!(store.get_value(DRIVERS32_KEY, "msacm.notacodec").is_none());
    }

    #[test]
    fn drivers32_stays_out_of_the_hive() {
        // Virtual values are host facts, so a bottle's `hive.dat` must not grow
        // a Drivers32 row just because a guest read it.
        let root = std::env::temp_dir().join("wie_registry_test_drivers32");
        std::fs::remove_dir_all(&root).ok();
        let mut store = RegistryState::default();
        store.ensure_loaded(Some(&root));
        store.ensure_virtual_subtree(DRIVERS32_KEY);
        store.persist(Some(&root));
        assert!(
            !store.values.contains_key(DRIVERS32_KEY),
            "seeded codecs are virtual, not persisted"
        );
        let reloaded = deserialize_hive(&std::fs::read(hive_file_path(&root)).expect("hive"))
            .expect("hive decodes");
        assert!(!reloaded.keys().any(|key| key.contains("Drivers32")));
        std::fs::remove_dir_all(&root).ok();
    }
}
