//! The guest-facing half of the XAML engine: the `IWinRT_*` vtable slots of
//! `IDependencyObject`, `IUIElement`, `IFrameworkElement`, `IPanel`,
//! `IVector<UIElement>`, `IApplication` and `IWindow`, plus the statics a guest
//! enters the engine through (`XamlReader.Load`, `Application.Current`,
//! `Window.Current`).
//!
//! Kept apart from the engine itself so the layout code has no ABI in it: this
//! module translates registers to [`super::XamlState`] calls and back, and holds
//! no state of its own.

use anyhow::Result;

use crate::guest_memory::{read_bytes, write_bytes, write_u32, write_u64};
use crate::winrt::services::{
    self, arg, arg_f64, arg_u32, write_bool_out, write_u32_out, write_u64_out,
};
use crate::winrt::{
    E_BOUNDS, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, IFACE_CORE_WINDOW,
    IFACE_DEPENDENCY_OBJECT, IFACE_ELEMENT_COLLECTION, IFACE_FRAMEWORK_ELEMENT, IFACE_PANEL,
    IFACE_UI_ELEMENT, IFACE_XAML_APPLICATION, IFACE_XAML_WINDOW, Payload, S_OK, Value,
    alloc_object, inspectable_slot, read_hstring, write_hstring_out,
};
use crate::{HandlerContext, WinApiHandlerResult};

use super::{NodeId, Rect, Size, properties};

// ── Guest-facing entry points ──────────────────────────────────────────

/// Dispatch one slot on `IDependencyObject`, `IUIElement`, `IFrameworkElement`,
/// `IPanel`, or `IVector<UIElement>`.
pub(crate) fn dispatch_element_slot(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    if iface == IFACE_ELEMENT_COLLECTION {
        let Some(panel) = ctx
            .state
            .winrt()
            .payload(this)
            .and_then(|payload| match payload {
                Payload::XamlChildren(panel) => Some(*panel),
                _ => None,
            })
        else {
            return ctx.finish(E_NOINTERFACE);
        };
        return dispatch_children_slot(ctx, panel, slot);
    }
    let Some(Payload::Xaml(node)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let node = *node;
    match iface {
        IFACE_DEPENDENCY_OBJECT => dispatch_dependency_object(ctx, node, slot),
        IFACE_UI_ELEMENT => dispatch_ui_element(ctx, node, slot),
        IFACE_FRAMEWORK_ELEMENT => dispatch_framework_element(ctx, node, slot),
        IFACE_PANEL => dispatch_panel(ctx, node, slot),
        _ => ctx.finish(E_NOINTERFACE),
    }
}

/// `IDependencyObject`: 6 `GetValue`, 7 `SetValue`, 8 `ClearValue`,
/// 9 `ReadLocalValue`, 10 `GetAnimationBaseValue`, 11 `get_Dispatcher`.
fn dispatch_dependency_object(
    ctx: &mut HandlerContext<'_>,
    node: NodeId,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        6 | 9 | 10 => {
            let id = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let value = ctx
                .state
                .winrt()
                .xaml
                .get_by_id(node, id)
                .cloned()
                .unwrap_or(Value::Empty);
            let object = services::property_object(&mut *ctx.engine, ctx.state, value)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, object)?;
            ctx.finish(S_OK)
        }
        7 => {
            let id = arg_u32(ctx, 1)?;
            let source = arg(ctx, 2)?;
            let value = match ctx.state.winrt().payload(source) {
                Some(Payload::Property(value)) => value.clone(),
                _ => Value::Empty,
            };
            ctx.state.winrt().xaml.set_by_id(node, id, value);
            ctx.finish(S_OK)
        }
        8 => {
            let id = arg_u32(ctx, 1)?;
            ctx.state.winrt().xaml.clear_by_id(node, id);
            ctx.finish(S_OK)
        }
        11 => {
            let out = arg(ctx, 1)?;
            write_u64_out(ctx, out, 0)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IUIElement` (102 slots): 6 `get_DesiredSize`, 23 `get_RenderSize`,
/// 41–90 events (`add_` at odd slots), 91 `Measure(Size)`, 92 `Arrange(Rect)`.
fn dispatch_ui_element(
    ctx: &mut HandlerContext<'_>,
    node: NodeId,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 6: get_DesiredSize(Size *out) — two `float`s.
        6 => {
            let out = arg(ctx, 1)?;
            let size = ctx.state.winrt().xaml.desired(node);
            write_size_f32(ctx, out, size.width as f32, size.height as f32)
        }
        // 23: get_RenderSize(Size *out) — two `float`s.
        23 => {
            let out = arg(ctx, 1)?;
            let arranged = ctx.state.winrt().xaml.arranged(node);
            write_size_f32(ctx, out, arranged.width as f32, arranged.height as f32)
        }
        // 41–90: 25 events, `add_` at odd slots, `remove_` at even slots.
        41..=90 if slot % 2 == 1 => {
            let token_out = arg(ctx, 2)?;
            write_u64_out(ctx, token_out, 0)
        }
        41..=90 => ctx.finish(S_OK),
        // 91: Measure(Size available) — 8-byte struct `{ f32 w, f32 h }` in RDX.
        91 => {
            let raw = arg(ctx, 1)?;
            let width = f64::from(f32::from_bits(raw as u32));
            let height = f64::from(f32::from_bits((raw >> 32) as u32));
            ctx.state
                .winrt()
                .xaml
                .measure(node, Size::new(width, height));
            ctx.finish(S_OK)
        }
        // 92: Arrange(Rect finalRect) — 16-byte struct passed by pointer in RDX.
        92 => {
            let ptr = arg(ctx, 1)?;
            if ptr == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut bytes = [0_u8; 16];
            read_bytes(&mut *ctx.engine, ptr, &mut bytes)?;
            let x = f64::from(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
            let y = f64::from(f32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]));
            let width = f64::from(f32::from_le_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11],
            ]));
            let height = f64::from(f32::from_le_bytes([
                bytes[12], bytes[13], bytes[14], bytes[15],
            ]));
            ctx.state
                .winrt()
                .xaml
                .arrange(node, Rect::new(x, y, width, height));
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IFrameworkElement` (53 slots): 13 `get_ActualWidth`, 14 `get_ActualHeight`,
/// 15–18 `Width`/`Height`, 31/32 `Margin`, 33/34 `Name`, 40 `get_Parent`,
/// 43–50 four events (`add_` at odd slots).
fn dispatch_framework_element(
    ctx: &mut HandlerContext<'_>,
    node: NodeId,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        13 | 14 => {
            let out = arg(ctx, 1)?;
            let arranged = ctx.state.winrt().xaml.arranged(node);
            let value = if slot == 13 {
                arranged.width
            } else {
                arranged.height
            };
            write_u64_out(ctx, out, value.to_bits())
        }
        15 | 17 => {
            let out = arg(ctx, 1)?;
            let property = if slot == 15 {
                properties::WIDTH
            } else {
                properties::HEIGHT
            };
            let value = match ctx.state.winrt().xaml.get(node, property) {
                Some(Value::F64(number)) => *number,
                _ => f64::NAN,
            };
            write_u64_out(ctx, out, value.to_bits())
        }
        16 | 18 => {
            let value = arg_f64(ctx, 1)?;
            let property = if slot == 16 {
                properties::WIDTH
            } else {
                properties::HEIGHT
            };
            ctx.state
                .winrt()
                .xaml
                .set(node, property, Value::F64(value));
            ctx.finish(S_OK)
        }
        // 31: get_Margin(Thickness *out) — four `double`s (Left, Top, Right, Bottom).
        31 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let margin = match ctx.state.winrt().xaml.get(node, properties::MARGIN) {
                Some(Value::F64(number)) => *number,
                _ => 0.0,
            };
            let bits = margin.to_le_bytes();
            let mut bytes = [0_u8; 32];
            for chunk in bytes.as_chunks_mut::<8>().0 {
                *chunk = bits;
            }
            write_bytes(&mut *ctx.engine, out, &bytes)?;
            ctx.finish(S_OK)
        }
        // 32: put_Margin(Thickness value) — 32-byte struct passed by pointer in RDX.
        32 => {
            let ptr = arg(ctx, 1)?;
            if ptr == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut bytes = [0_u8; 8];
            read_bytes(&mut *ctx.engine, ptr, &mut bytes)?;
            let left = f64::from_le_bytes(bytes);
            ctx.state
                .winrt()
                .xaml
                .set(node, properties::MARGIN, Value::F64(left));
            ctx.finish(S_OK)
        }
        33 => {
            let name = ctx
                .state
                .winrt()
                .xaml
                .element(node)
                .map_or_else(String::new, |element| element.name.clone());
            let out = arg(ctx, 1)?;
            let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, &name)?;
            ctx.finish(code)
        }
        34 => {
            let name_arg = arg(ctx, 1)?;
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            if let Some(element) = ctx.state.winrt().xaml.element_mut_guest(node) {
                element.name = name;
            }
            ctx.finish(S_OK)
        }
        40 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            match ctx.state.winrt().xaml.parent(node) {
                Some(parent) => {
                    let object = alloc_object(
                        &mut *ctx.engine,
                        ctx.state,
                        IFACE_DEPENDENCY_OBJECT,
                        "Windows.UI.Xaml.DependencyObject",
                        Payload::Xaml(parent),
                    )?;
                    if object == 0 {
                        return ctx.finish(E_OUTOFMEMORY);
                    }
                    write_u64(&mut *ctx.engine, out, object)?;
                }
                None => write_u64(&mut *ctx.engine, out, 0)?,
            }
            ctx.finish(S_OK)
        }
        // 43–50: 4 events, `add_` at odd slots, `remove_` at even slots.
        43..=50 if slot % 2 == 1 => {
            let token_out = arg(ctx, 2)?;
            write_u64_out(ctx, token_out, 0)
        }
        43..=50 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IPanel`: 6 `get_Children`, 7/8 `Background`, 9 `get_IsItemsHost`,
/// 10/11 `ChildrenTransitions`.
fn dispatch_panel(
    ctx: &mut HandlerContext<'_>,
    node: NodeId,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        6 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let object = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_ELEMENT_COLLECTION,
                "Windows.UI.Xaml.Controls.UIElementCollection",
                Payload::XamlChildren(node),
            )?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, object)?;
            ctx.finish(S_OK)
        }
        7 | 10 => {
            let out = arg(ctx, 1)?;
            write_u64_out(ctx, out, 0)
        }
        8 | 11 => ctx.finish(S_OK),
        9 => {
            let out = arg(ctx, 1)?;
            write_bool_out(ctx, out, false)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IVector<UIElement>` (`UIElementCollection`): 6 `GetAt`, 7 `get_Size`,
/// 8 `GetView`, 9 `IndexOf`, 10 `SetAt`, 11 `InsertAt`, 12 `RemoveAt`,
/// 13 `Append`, 14 `RemoveAtEnd`, 15 `Clear`, 16 `GetMany`, 17 `ReplaceAll`.
fn dispatch_children_slot(
    ctx: &mut HandlerContext<'_>,
    panel: NodeId,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        6 => {
            let index = usize::try_from(arg_u32(ctx, 1)?).unwrap_or(usize::MAX);
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(child) = ctx.state.winrt().xaml.children(panel).get(index).copied() else {
                return ctx.finish(E_BOUNDS);
            };
            let (class, parent_node) = (
                ctx.state
                    .winrt()
                    .xaml
                    .element(child)
                    .map_or("Windows.UI.Xaml.UIElement", |element| {
                        element.kind.type_name()
                    })
                    .to_owned(),
                child,
            );
            let object = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_UI_ELEMENT,
                &class,
                Payload::Xaml(parent_node),
            )?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, object)?;
            ctx.finish(S_OK)
        }
        7 => {
            let count = ctx.state.winrt().xaml.children(panel).len();
            let out = arg(ctx, 1)?;
            write_u32_out(ctx, out, u32::try_from(count).unwrap_or(u32::MAX))
        }
        9 => {
            let target = arg(ctx, 1)?;
            let index_out = arg(ctx, 2)?;
            let found_out = arg(ctx, 3)?;
            if found_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let winrt = ctx.state.winrt();
            let found = match winrt.payload(target) {
                Some(Payload::Xaml(child)) => {
                    let child = *child;
                    winrt
                        .xaml
                        .children(panel)
                        .iter()
                        .position(|id| *id == child)
                }
                _ => None,
            };
            if let Some(pos) = found {
                if index_out != 0 {
                    write_u32(&mut *ctx.engine, index_out, u32::try_from(pos).unwrap_or(0))?;
                }
                write_bool_out(ctx, found_out, true)
            } else {
                write_bool_out(ctx, found_out, false)
            }
        }
        12 => {
            let index = usize::try_from(arg_u32(ctx, 1)?).unwrap_or(usize::MAX);
            if ctx.state.winrt().xaml.remove_child_at(panel, index) {
                ctx.finish(S_OK)
            } else {
                ctx.finish(E_BOUNDS)
            }
        }
        13 => {
            let child_object = arg(ctx, 1)?;
            let child_node = match ctx.state.winrt().payload(child_object) {
                Some(Payload::Xaml(child)) => *child,
                _ => return ctx.finish(E_INVALIDARG),
            };
            ctx.state.winrt().xaml.append_child(panel, child_node);
            ctx.finish(S_OK)
        }
        14 => {
            let len = ctx.state.winrt().xaml.children(panel).len();
            if len == 0 {
                return ctx.finish(E_BOUNDS);
            }
            ctx.state.winrt().xaml.remove_child_at(panel, len - 1);
            ctx.finish(S_OK)
        }
        15 => {
            ctx.state.winrt().xaml.clear_children(panel);
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Write a `Windows.Foundation.Size` (two `float`s) to an out-parameter.
fn write_size_f32(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    width: f32,
    height: f32,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut bytes = [0_u8; 8];
    bytes[0..4].copy_from_slice(&width.to_le_bytes());
    bytes[4..8].copy_from_slice(&height.to_le_bytes());
    write_bytes(&mut *ctx.engine, out, &bytes)?;
    ctx.finish(S_OK)
}

/// `XamlReader.Load(HSTRING xml, IInspectable **out)`.
pub(crate) fn reader_load(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let xml_arg = arg(ctx, 1)?;
    let xml = read_hstring(&mut *ctx.engine, xml_arg)?;
    let out = arg(ctx, 2)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let loaded = ctx.state.winrt().xaml.load(&xml);
    let node = match loaded {
        Ok(node) => node,
        Err(_) => return ctx.finish(E_INVALIDARG),
    };
    let class = ctx
        .state
        .winrt()
        .xaml
        .element(node)
        .map_or("Windows.UI.Xaml.DependencyObject", |element| {
            element.kind.type_name()
        })
        .to_owned();
    let object = alloc_object(
        &mut *ctx.engine,
        ctx.state,
        IFACE_DEPENDENCY_OBJECT,
        &class,
        Payload::Xaml(node),
    )?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `Application.Current`.
pub(crate) fn current_application(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    host_object(ctx, IFACE_XAML_APPLICATION, "Windows.UI.Xaml.Application")
}

/// `Window.Current`.
pub(crate) fn current_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    host_object(ctx, IFACE_XAML_WINDOW, "Windows.UI.Xaml.Window")
}

/// Allocate the `Application` / `Window` singleton at `arg(1)`.
fn host_object(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    class: &str,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx, 1)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let object = alloc_object(&mut *ctx.engine, ctx.state, iface, class, Payload::XamlHost)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `IFACE_XAML_APPLICATION` (`IApplication`) and `IFACE_XAML_WINDOW` (`IWindow`).
pub(crate) fn dispatch_host_slot(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    let out = arg(ctx, 1)?;
    match iface {
        // `IApplication`: 6/7 Resources, 8 DebugSettings, 9/10 RequestedTheme,
        // 11–16 three events (`add_` at odd slots), 17 Exit.
        IFACE_XAML_APPLICATION => match slot {
            6 | 8 => write_u64_out(ctx, out, 0),
            7 | 10 | 17 => ctx.finish(S_OK),
            // ApplicationTheme: 0 Light, 1 Dark.
            9 => write_u32_out(ctx, out, u32::from(crate::dark_mode::host_is_dark())),
            11..=16 if slot % 2 == 1 => {
                let token_out = arg(ctx, 2)?;
                write_u64_out(ctx, token_out, 0)
            }
            11..=16 => ctx.finish(S_OK),
            _ => ctx.finish(E_NOTIMPL),
        },
        // `IWindow`: 6 Bounds, 7 Visible, 8/9 Content, 10 CoreWindow,
        // 11 Dispatcher, 12–19 four events (`add_` at even slots), 20 Activate,
        // 21 Close.
        _ => match slot {
            6 => {
                if out == 0 {
                    return ctx.finish(E_POINTER);
                }
                let display = ctx.state.display;
                let scale = crate::dpi::host_scale();
                let width = (f64::from(display.width) / scale) as f32;
                let height = (f64::from(display.height) / scale) as f32;
                let mut bytes = [0_u8; 16];
                bytes[8..12].copy_from_slice(&width.to_le_bytes());
                bytes[12..16].copy_from_slice(&height.to_le_bytes());
                write_bytes(&mut *ctx.engine, out, &bytes)?;
                ctx.finish(S_OK)
            }
            7 => write_bool_out(ctx, out, true),
            8 | 11 => write_u64_out(ctx, out, 0),
            9 | 20 | 21 => ctx.finish(S_OK),
            10 => {
                if out == 0 {
                    return ctx.finish(E_POINTER);
                }
                let cw = alloc_object(
                    &mut *ctx.engine,
                    ctx.state,
                    IFACE_CORE_WINDOW,
                    "Windows.UI.Core.CoreWindow",
                    Payload::CoreWindow,
                )?;
                if cw == 0 {
                    return ctx.finish(E_OUTOFMEMORY);
                }
                write_u64(&mut *ctx.engine, out, cw)?;
                ctx.finish(S_OK)
            }
            12..=19 if slot % 2 == 0 => {
                let token_out = arg(ctx, 2)?;
                write_u64_out(ctx, token_out, 0)
            }
            12..=19 => ctx.finish(S_OK),
            _ => ctx.finish(E_NOTIMPL),
        },
    }
}
