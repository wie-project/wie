//! The guest-facing half of the XAML engine: the `IWinRT_*` vtable slots of a
//! `DependencyObject`, `Application` and `Window`, and the two statics a guest
//! enters the engine through (`XamlReader.Load`, `Application.Current`).
//!
//! Kept apart from the engine itself so the layout code has no ABI in it: this
//! module translates registers to [`super::XamlState`] calls and back, and holds
//! no state of its own.

use anyhow::Result;

use crate::guest_memory::{write_bytes, write_u64};
use crate::winrt::services::{
    self, arg, arg_f64, arg_u32, write_bool_out, write_u32_out, write_u64_out,
};
use crate::winrt::{
    E_BOUNDS, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER,
    IFACE_XAML_APPLICATION, IFACE_XAML_ELEMENT, IFACE_XAML_WINDOW, Payload, S_OK, Value,
    alloc_object, inspectable_slot, read_hstring, write_hstring_out,
};
use crate::{HandlerContext, WinApiHandlerResult};

use super::{Rect, Size, properties};

// ── Guest-facing entry points ──────────────────────────────────────────

/// `IFACE_XAML_ELEMENT`: the dependency-object and `UIElement` slots.
pub(crate) fn dispatch_element_slot(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::Xaml(node)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let node = *node;
    match slot {
        // 6: get_Name(HSTRING *out) / 7: put_Name(HSTRING name).
        6 => {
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
        7 => {
            let out_arg = arg(ctx, 1)?;
            let name = read_hstring(&mut *ctx.engine, out_arg)?;
            if let Some(element) = ctx.state.winrt().xaml.element_mut_guest(node) {
                element.name = name;
            }
            ctx.finish(S_OK)
        }
        // 8/10: get_Width / get_Height, 9/11: put_Width / put_Height.
        8 | 10 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let property = if slot == 8 {
                properties::WIDTH
            } else {
                properties::HEIGHT
            };
            let value = match ctx.state.winrt().xaml.get(node, property) {
                Some(Value::F64(number)) => *number,
                _ => 0.0,
            };
            write_bytes(&mut *ctx.engine, out, &f64_bits(value))?;
            ctx.finish(S_OK)
        }
        9 | 11 => {
            let value = arg_f64(ctx, 1)?;
            let property = if slot == 9 {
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
        // 12: get_Margin / 13: put_Margin.
        12 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let value = match ctx.state.winrt().xaml.get(node, properties::MARGIN) {
                Some(Value::F64(number)) => *number,
                _ => 0.0,
            };
            write_bytes(&mut *ctx.engine, out, &f64_bits(value))?;
            ctx.finish(S_OK)
        }
        13 => {
            let value = arg_f64(ctx, 1)?;
            ctx.state
                .winrt()
                .xaml
                .set(node, properties::MARGIN, Value::F64(value));
            ctx.finish(S_OK)
        }
        // 14: Measure(Size available, Size *desired).
        14 => {
            let width = arg_f64(ctx, 1)?;
            let height = arg_f64(ctx, 2)?;
            let out = arg(ctx, 3)?;
            let size = ctx
                .state
                .winrt()
                .xaml
                .measure(node, Size::new(width, height));
            if out != 0 {
                let mut bytes = [0_u8; 16];
                bytes[0..8].copy_from_slice(&f64_bits(size.width));
                bytes[8..16].copy_from_slice(&f64_bits(size.height));
                write_bytes(&mut *ctx.engine, out, &bytes)?;
            }
            ctx.finish(S_OK)
        }
        // 15: Arrange(Rect final, Rect *arranged).
        15 => {
            let x = arg_f64(ctx, 1)?;
            let y = arg_f64(ctx, 2)?;
            let width = arg_f64(ctx, 3)?;
            let height = arg_f64(ctx, 4)?;
            ctx.state
                .winrt()
                .xaml
                .arrange(node, Rect::new(x, y, width, height));
            let arranged = ctx.state.winrt().xaml.arranged(node);
            let out = arg(ctx, 5)?;
            if out != 0 {
                let mut bytes = [0_u8; 32];
                bytes[0..8].copy_from_slice(&f64_bits(arranged.x));
                bytes[8..16].copy_from_slice(&f64_bits(arranged.y));
                bytes[16..24].copy_from_slice(&f64_bits(arranged.width));
                bytes[24..32].copy_from_slice(&f64_bits(arranged.height));
                write_bytes(&mut *ctx.engine, out, &bytes)?;
            }
            ctx.finish(S_OK)
        }
        // 16/17: get_ActualWidth / get_ActualHeight.
        16 | 17 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let arranged = ctx.state.winrt().xaml.arranged(node);
            let value = if slot == 16 {
                arranged.width
            } else {
                arranged.height
            };
            write_bytes(&mut *ctx.engine, out, &f64_bits(value))?;
            ctx.finish(S_OK)
        }
        // 18: get_ChildrenCount(UINT32 *out).
        18 => {
            let count = ctx.state.winrt().xaml.children(node).len();
            let out_arg = arg(ctx, 1)?;
            write_u32_out(ctx, out_arg, u32::try_from(count).unwrap_or(u32::MAX))
        }
        // 19: GetChildAt(UINT32 index, IInspectable **out) — the child's
        // element object, allocated on demand from the node id.
        19 => {
            let index = usize::try_from(arg_u32(ctx, 1)?).unwrap_or(usize::MAX);
            let out = arg(ctx, 2)?;
            let Some(child) = ctx.state.winrt().xaml.children(node).get(index).copied() else {
                return ctx.finish(E_BOUNDS);
            };
            let class = ctx
                .state
                .winrt()
                .xaml
                .element(child)
                .map_or("Windows.UI.Xaml.DependencyObject", |element| {
                    element.kind.type_name()
                })
                .to_owned();
            let object = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_XAML_ELEMENT,
                &class,
                Payload::Xaml(child),
            )?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, object)?;
            ctx.finish(S_OK)
        }
        // 20: AppendChild(IInspectable *child).
        20 => {
            let child_object = arg(ctx, 1)?;
            let child_node = match ctx.state.winrt().payload(child_object) {
                Some(Payload::Xaml(child)) => *child,
                _ => return ctx.finish(E_INVALIDARG),
            };
            ctx.state.winrt().xaml.append_child(node, child_node);
            ctx.finish(S_OK)
        }
        // 21: get_Parent(IInspectable **out).
        21 => {
            let out = arg(ctx, 1)?;
            match ctx.state.winrt().xaml.parent(node) {
                Some(parent) => {
                    let object = alloc_object(
                        &mut *ctx.engine,
                        ctx.state,
                        IFACE_XAML_ELEMENT,
                        "Windows.UI.Xaml.DependencyObject",
                        Payload::Xaml(parent),
                    )?;
                    if object == 0 {
                        return ctx.finish(E_OUTOFMEMORY);
                    }
                    write_u64(&mut *ctx.engine, out, object)?;
                }
                None => {
                    if out != 0 {
                        write_u64(&mut *ctx.engine, out, 0)?;
                    }
                }
            }
            ctx.finish(S_OK)
        }
        // 22: GetValue(UINT32 propertyId, IPropertyValue **out).
        22 => {
            let id = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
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
        // 23: SetValue(UINT32 propertyId, IPropertyValue *value).
        23 => {
            let id = arg_u32(ctx, 1)?;
            let source = arg(ctx, 2)?;
            let value = match ctx.state.winrt().payload(source) {
                Some(Payload::Property(value)) => value.clone(),
                _ => Value::Empty,
            };
            ctx.state.winrt().xaml.set_by_id(node, id, value);
            ctx.finish(S_OK)
        }
        // 24: GetTypeName(HSTRING *out).
        24 => {
            let class = ctx
                .state
                .winrt()
                .xaml
                .element(node)
                .map_or("DependencyObject", |element| element.kind.type_name())
                .to_owned();
            let out = arg(ctx, 1)?;
            let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, &class)?;
            ctx.finish(code)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The f64's little-endian bytes, for the ABI's by-value doubles.
fn f64_bits(value: f64) -> [u8; 8] {
    value.to_le_bytes()
}

/// `XamlReader.Load(HSTRING xml, IInspectable **out)`.
pub(crate) fn reader_load(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_arg = arg(ctx, 1)?;
    let xml = read_hstring(&mut *ctx.engine, out_arg)?;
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
        IFACE_XAML_ELEMENT,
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

/// Allocate the `Application` / `Window` singleton at `arg(0)`.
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

/// `IFACE_XAML_APPLICATION` and `IFACE_XAML_WINDOW` slots.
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
        // `IApplication`: 6 `get_Resources`, 7 `get_RequestedTheme`,
        // 8 `Exit`, 9/10 the unhandled-exception events.
        IFACE_XAML_APPLICATION => match slot {
            6 => write_bool_out(ctx, out, false),
            7 => write_u32_out(ctx, out, 0), // ApplicationTheme::Light
            8 => ctx.finish(S_OK),
            9 => write_u64_out(ctx, out, 0),
            _ => ctx.finish(E_NOTIMPL),
        },
        // `IWindow`: 6 `get_Bounds`, 7 `get_Visible`, 8 `get_Content`,
        // 9 `put_Content`, 10 `get_CoreWindow`, 11 `Activate`, 12 `Close`.
        _ => match slot {
            6 => {
                if out == 0 {
                    return ctx.finish(E_POINTER);
                }
                let display = ctx.state.display;
                let mut bytes = [0_u8; 16];
                bytes[0..4].copy_from_slice(&0.0_f32.to_le_bytes());
                bytes[4..8].copy_from_slice(&0.0_f32.to_le_bytes());
                bytes[8..12].copy_from_slice(&display.width.to_le_bytes());
                bytes[12..16].copy_from_slice(&display.height.to_le_bytes());
                write_bytes(&mut *ctx.engine, out, &bytes)?;
                ctx.finish(S_OK)
            }
            7 => write_bool_out(ctx, out, true),
            8 | 10 => write_u64_out(ctx, out, 0),
            9 | 11 | 12 => ctx.finish(S_OK),
            _ => ctx.finish(E_NOTIMPL),
        },
    }
}
