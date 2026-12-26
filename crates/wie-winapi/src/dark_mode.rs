//! The host's light or dark setting, as Windows programs see it: two registry
//! values, a `WM_SETTINGCHANGE` when they change, and a signal for whoever watches
//! the key.
//!
//! `GetSysColor` stays light. It does on Windows too: only a program that asks for
//! the setting draws itself dark.

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use wie_cpu::CpuEngine;

use crate::WinApiState;
use crate::registry::RegistryValue;

pub(crate) const PERSONALIZE_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

/// `wParam` of a `WM_SETTINGCHANGE` the host posts; its string is written when the
/// guest reads the message.
pub const HOST_COLORS_WPARAM: u64 = 1 << 32;

static DARK: AtomicBool = AtomicBool::new(false);

/// What the host uses now. The guest is told by a message with
/// [`HOST_COLORS_WPARAM`].
pub fn set_host_dark(dark: bool) {
    DARK.store(dark, Ordering::Relaxed);
}

pub(crate) fn host_is_dark() -> bool {
    DARK.load(Ordering::Relaxed)
}

/// The values under [`PERSONALIZE_KEY`].
pub(crate) fn registry_values() -> Vec<RegistryValue> {
    let light = u32::from(!host_is_dark());
    ["AppsUseLightTheme", "SystemUsesLightTheme"]
        .map(|name| crate::registry::reg_dword(name, light))
        .to_vec()
}

/// The events waiting for a change of the key, and the string the message carries
/// (UTF-16, ANSI) once a guest needed it.
#[derive(Debug, Default)]
pub struct ColorWatch {
    pub(crate) events: Vec<u64>,
    names: [Option<u64>; 2],
}

/// A guest thread reads the host's message: signal the watchers, and return the
/// `lParam`, the name of what changed.
pub(crate) fn arrive(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    hwnd: u64,
) -> Result<u64> {
    for event in std::mem::take(&mut state.window_state().colors.events) {
        let _ = state.kernel.sync.signal_event(event);
    }
    let unicode = crate::user32::find_window(state, hwnd).is_none_or(|window| window.unicode);
    let slot = usize::from(!unicode);
    let known = state
        .window_state()
        .colors
        .names
        .get(slot)
        .copied()
        .flatten();
    if let Some(name) = known {
        return Ok(name);
    }
    let bytes: Vec<u8> = if unicode {
        let units = "ImmersiveColorSet\0".encode_utf16();
        units.flat_map(u16::to_le_bytes).collect()
    } else {
        b"ImmersiveColorSet\0".to_vec()
    };
    let name = crate::guest_heap::alloc_bytes(engine, state, &bytes)?;
    if let Some(slot) = state.window_state().colors.names.get_mut(slot) {
        *slot = Some(name);
    }
    Ok(name)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_state};

    /// One test, because the setting belongs to the process.
    #[test]
    fn a_guest_reads_the_hosts_setting_and_hears_of_a_change() {
        let (mut engine, mut state) = (test_engine(), test_state());
        let mut light = |dark: bool| {
            set_host_dark(dark);
            let registry = state.registry();
            registry.ensure_virtual_subtree(PERSONALIZE_KEY);
            let value = registry.get_value(PERSONALIZE_KEY, "appsuselighttheme");
            value.map(|value| value.data.clone())
        };
        assert_eq!(light(true), Some(vec![0, 0, 0, 0]));
        assert_eq!(light(false), Some(vec![1, 0, 0, 0]));

        let (event, _object) = state.kernel.sync.register_event(true, false);
        state.window_state().colors.events.push(event);
        let name = arrive(&mut engine, &mut state, 0).expect("arrive");
        let mut text = [0_u8; 36];
        engine.mem_read(name, &mut text).expect("the name");
        let expected: Vec<u8> = "ImmersiveColorSet\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(text.to_vec(), expected);
        assert!(state.window_state().colors.events.is_empty(), "one shot");
        assert_eq!(arrive(&mut engine, &mut state, 0).expect("arrive"), name);
    }
}
