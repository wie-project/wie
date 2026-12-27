//! Guest data-page builders: metrics/colors tables, clock table.

use anyhow::{Context, Result};

use super::config::{CLOCK_TABLE_SIZE, COLOR_COUNT, METRICS_COUNT, OFFSET_COLORS};

/// Builds the tables of `GetSystemMetrics` and `GetSysColor`.
///
/// Takes the session's [`wie_winapi::DisplayMetrics`] so the in-guest
/// GetSystemMetrics accelerator reports the same dimensions as the host-side
/// handler (the table previously hardcoded 1024×768 and drifted).
pub(crate) fn build_stub_data_page(display: wie_winapi::port::DisplayMetrics) -> Vec<u8> {
    let mut page = vec![0_u8; 0x500];
    // Metrics
    for i in 0..METRICS_COUNT {
        let index = u64::try_from(i).unwrap_or(0);
        let metric = wie_winapi::port::system_metric(index, &display, wie_winapi::port::dpi());
        let metric_value = u32::try_from(metric).unwrap_or(0);
        let off = i * 4;
        page[off..off + 4].copy_from_slice(&metric_value.to_le_bytes());
    }
    // Colors at OFFSET_COLORS
    let color_base = OFFSET_COLORS as usize;
    for i in 0..COLOR_COUNT {
        let color_value = wie_winapi::port::sys_colorref(u32::try_from(i).unwrap_or(u32::MAX));
        let off = color_base + i * 4;
        page[off..off + 4].copy_from_slice(&color_value.to_le_bytes());
    }
    page
}

/// Write the metrics again if a display changed since this thread last looked.
pub(crate) fn refresh_metrics(core: &mut crate::quantum::QuantumCore<'_>) -> Result<()> {
    thread_local! {
        static SEEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }
    let changes = wie_winapi::port::display_changes();
    if SEEN.replace(changes) == changes {
        return Ok(());
    }
    let at = core.layout().guest_stub_data.base;
    core.with_locked(|engine, state| {
        let page = build_stub_data_page(state.display_metrics());
        engine.mem_write(at, page.get(..METRICS_COUNT * 4).unwrap_or_default())
    })
    .context("failed to refresh the metrics table")
}

/// Publish the current clock snapshot into the host-written guest clock table.
///
/// Slot layout must match the classify offsets above and
/// `wie_winapi::kernel32::clock::clock_table_values`. The host refreshes this
/// table on every API stop (and once at session init) so the in-guest clock
/// stubs observe advancing values with no host stop.
pub(crate) fn refresh_clock_table(
    engine: &mut dyn wie_cpu::CpuEngine,
    clock_table_va: u64,
) -> Result<()> {
    let mut table = [0_u8; CLOCK_TABLE_SIZE];
    let values = wie_winapi::port::clock_table_values();
    for (slot, value) in values.iter().enumerate() {
        let off = slot.saturating_mul(8);
        if let Some(dst) = table.get_mut(off..off.saturating_add(8)) {
            dst.copy_from_slice(&value.to_le_bytes());
        }
    }
    engine
        .mem_write(clock_table_va, &table)
        .context("failed to refresh guest clock table")
}
