//! `windows.ui.xaml.dll`: the retained UI engine.
//!
//! A XAML guest builds a tree of `DependencyObject`s, sets dependency
//! properties on them, and lets the framework measure and arrange the tree. WIE
//! implements all three parts host-side:
//!
//! | part | where |
//! |---|---|
//! | the dependency-property store | [`XamlState::set`] / [`XamlState::get`], keyed by [`DependencyProperty`] |
//! | the markup parser | [`XamlState::load`] — a small XML reader plus the type/attribute mapping |
//! | layout | [`XamlState::measure`] and [`XamlState::arrange`], two passes like WPF's |
//!
//! # The layout contract
//!
//! `Measure(available)` reports the size the element wants *within* that
//! availability and records it as its desired size; `Arrange(rect)` places the
//! element and recurses into its children. A panel that never had `Measure`
//! called still arranges correctly, because `Arrange` measures with the rect's
//! size first — the same recovery WPF performs, and the reason a guest that
//! skips `Measure` on an offscreen subtree still lays out.
//!
//! Text measurement is deterministic and font-free: [`CHAR_WIDTH`] per
//! character and [`LINE_HEIGHT`] per line. WIE has no glyph metrics for the
//! guest's font stack, and a measurement that changed with the host's installed
//! fonts would make a layout test unstateable — which is worth more here than a
//! hundredth of an inch of accuracy.
//!
//! # What is not here
//!
//! No rendering (there is no XAML rasteriser), no animation, no
//! `RoutedEvent` bubbling, no templates, no styles. A guest that asks for a
//! visual tree gets one it can measure, arrange and read back; nothing paints
//! it, which is also true of every other host surface in WIE that has no
//! window.

use anyhow::{Result, bail};
use foldhash::HashMap;

use super::Value;

/// Width of one character in device-independent pixels, for every glyph.
pub(crate) const CHAR_WIDTH: f64 = 8.0;

/// Height of one line of text in device-independent pixels.
pub(crate) const LINE_HEIGHT: f64 = 16.0;

/// Default padding inside a [`ElementKind::Button`].
const BUTTON_PADDING: (f64, f64) = (12.0, 5.0);

/// Smallest a [`ElementKind::Button`] measures, matching the default control.
const BUTTON_MINIMUM: (f64, f64) = (75.0, 23.0);

/// Default width of a [`ElementKind::TextBox`] with no `Width` set.
const TEXT_BOX_WIDTH: f64 = 200.0;

/// Identifier of one element in [`XamlState`].
pub(crate) type NodeId = u32;

/// The element types the parser knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElementKind {
    /// `Grid` — rows and columns from `RowDefinitions` / `ColumnDefinitions`.
    Grid,
    /// `StackPanel` — children packed along `Orientation`.
    StackPanel,
    /// `Canvas` — children at their explicit `Canvas.Left` / `Canvas.Top`.
    Canvas,
    /// `Border` — one child plus `Padding`.
    Border,
    /// `TextBlock` — text measured at [`CHAR_WIDTH`] × [`LINE_HEIGHT`].
    TextBlock,
    /// `Button` — text plus padding, with a control minimum.
    Button,
    /// `TextBox` — one line, [`TEXT_BOX_WIDTH`] unless `Width` is set.
    TextBox,
    /// `Image` — stretches into its slot.
    Image,
    /// `SwapChainPanel` — stretches, and is what a D3D guest parents its
    /// swapchain to.
    SwapChainPanel,
    /// `Page` — a plain container.
    Page,
}

impl ElementKind {
    /// The type name a tag or `Object` attribute spells.
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "Grid" => Some(Self::Grid),
            "StackPanel" => Some(Self::StackPanel),
            "Canvas" => Some(Self::Canvas),
            "Border" => Some(Self::Border),
            "TextBlock" => Some(Self::TextBlock),
            "Button" => Some(Self::Button),
            "TextBox" => Some(Self::TextBox),
            "Image" => Some(Self::Image),
            "SwapChainPanel" => Some(Self::SwapChainPanel),
            "Page" | "UserControl" | "ContentControl" => Some(Self::Page),
            _ => None,
        }
    }

    /// The type name reported by `GetTypeName`.
    fn type_name(self) -> &'static str {
        match self {
            Self::Grid => "Grid",
            Self::StackPanel => "StackPanel",
            Self::Canvas => "Canvas",
            Self::Border => "Border",
            Self::TextBlock => "TextBlock",
            Self::Button => "Button",
            Self::TextBox => "TextBox",
            Self::Image => "Image",
            Self::SwapChainPanel => "SwapChainPanel",
            Self::Page => "Page",
        }
    }
}

/// A width and a height in device-independent pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Size {
    /// Width.
    pub(crate) width: f64,
    /// Height.
    pub(crate) height: f64,
}

impl Size {
    /// A size.
    #[must_use]
    pub(crate) const fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

/// A rectangle in a parent's coordinate space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rect {
    /// Left edge.
    pub(crate) x: f64,
    /// Top edge.
    pub(crate) y: f64,
    /// Width.
    pub(crate) width: f64,
    /// Height.
    pub(crate) height: f64,
}

impl Rect {
    /// A rectangle.
    #[must_use]
    pub(crate) const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// The rectangle as a [`Size`].
    #[must_use]
    pub(crate) const fn size(self) -> Size {
        Size::new(self.width, self.height)
    }
}

/// A dependency property: the type that registered it plus its name.
///
/// The pair *is* the identity — that is what makes `Grid.Row` and
/// `Canvas.Row` different properties — and [`Self::id`] folds it into the
/// `u32` the store is keyed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DependencyProperty {
    /// The registering type (`"FrameworkElement"`, `"Grid"`, …).
    pub(crate) owner: &'static str,
    /// The property name (`"Width"`, `"Row"`, …).
    pub(crate) name: &'static str,
}

impl DependencyProperty {
    /// The FNV-1a fold of `owner.name` — stable across runs and builds, which
    /// a `DefaultHasher` would not be.
    #[must_use]
    pub(crate) fn id(self) -> u32 {
        let mut hash: u32 = 0x811C_9DC5;
        for byte in self
            .owner
            .bytes()
            .chain(core::iter::once(b'.'))
            .chain(self.name.bytes())
        {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        // Zero is the "unset" key in no table, but keeping ids non-zero makes a
        // store probe read the same way as an object handle.
        if hash == 0 { 1 } else { hash }
    }
}

/// The well-known properties the parser and the layout engine use.
pub(crate) mod properties {
    use super::DependencyProperty;

    /// `FrameworkElement.Width`.
    pub(crate) const WIDTH: DependencyProperty = DependencyProperty {
        owner: "FrameworkElement",
        name: "Width",
    };
    /// `FrameworkElement.Height`.
    pub(crate) const HEIGHT: DependencyProperty = DependencyProperty {
        owner: "FrameworkElement",
        name: "Height",
    };
    /// `FrameworkElement.Margin`.
    pub(crate) const MARGIN: DependencyProperty = DependencyProperty {
        owner: "FrameworkElement",
        name: "Margin",
    };
    /// `TextBlock.Text`.
    pub(crate) const TEXT: DependencyProperty = DependencyProperty {
        owner: "TextBlock",
        name: "Text",
    };
    /// `StackPanel.Orientation` (`0` vertical, `1` horizontal).
    pub(crate) const ORIENTATION: DependencyProperty = DependencyProperty {
        owner: "StackPanel",
        name: "Orientation",
    };
    /// `Grid.Row`.
    pub(crate) const GRID_ROW: DependencyProperty = DependencyProperty {
        owner: "Grid",
        name: "Row",
    };
    /// `Grid.Column`.
    pub(crate) const GRID_COLUMN: DependencyProperty = DependencyProperty {
        owner: "Grid",
        name: "Column",
    };
    /// `Grid.RowDefinitions` as `"Auto,*"`.
    pub(crate) const ROW_DEFINITIONS: DependencyProperty = DependencyProperty {
        owner: "Grid",
        name: "RowDefinitions",
    };
    /// `Grid.ColumnDefinitions` as `"2*,Auto"`.
    pub(crate) const COLUMN_DEFINITIONS: DependencyProperty = DependencyProperty {
        owner: "Grid",
        name: "ColumnDefinitions",
    };
    /// `Canvas.Left`.
    pub(crate) const CANVAS_LEFT: DependencyProperty = DependencyProperty {
        owner: "Canvas",
        name: "Left",
    };
    /// `Canvas.Top`.
    pub(crate) const CANVAS_TOP: DependencyProperty = DependencyProperty {
        owner: "Canvas",
        name: "Top",
    };
    /// `Border.Padding` (uniform).
    pub(crate) const PADDING: DependencyProperty = DependencyProperty {
        owner: "Border",
        name: "Padding",
    };
}

/// One element in the retained tree.
#[derive(Debug, Clone)]
pub(crate) struct Element {
    /// What kind of element this is.
    pub(crate) kind: ElementKind,
    /// `x:Name` (`""` when unnamed).
    pub(crate) name: String,
    /// The dependency-property store.
    values: HashMap<u32, Value>,
    children: Vec<NodeId>,
    parent: Option<NodeId>,
    desired: Size,
    arranged: Rect,
    measured: bool,
    /// Row content extents from the measure pass, so `arrange` resolves `Auto`
    /// rows to what they actually measured instead of to zero.
    measured_rows: Vec<f64>,
    /// Column content extents from the measure pass.
    measured_columns: Vec<f64>,
}

impl Element {
    fn new(kind: ElementKind) -> Self {
        Self {
            kind,
            name: String::new(),
            values: HashMap::default(),
            children: Vec::new(),
            parent: None,
            desired: Size::new(0.0, 0.0),
            arranged: Rect::new(0.0, 0.0, 0.0, 0.0),
            measured: false,
            measured_rows: Vec::new(),
            measured_columns: Vec::new(),
        }
    }
}

/// The XAML engine's host state: the element tree and its property store.
#[derive(Debug, Default)]
pub(crate) struct XamlState {
    nodes: Vec<Element>,
}

impl XamlState {
    /// Append an element and return its id — what `ActivateInstance` uses for
    /// `Windows.UI.Xaml.Controls.*`.
    pub(crate) fn create_element(&mut self, kind: ElementKind, _class: &str) -> NodeId {
        self.nodes.push(Element::new(kind));
        u32::try_from(self.nodes.len().saturating_sub(1)).unwrap_or(u32::MAX)
    }

    /// One element.
    #[must_use]
    pub(crate) fn element(&self, id: NodeId) -> Option<&Element> {
        self.nodes.get(usize::try_from(id).ok()?)
    }

    /// One element, mutably.
    fn element_mut(&mut self, id: NodeId) -> Option<&mut Element> {
        self.nodes.get_mut(usize::try_from(id).ok()?)
    }

    /// Set dependency property `property` on `id`.
    pub(crate) fn set(&mut self, id: NodeId, property: DependencyProperty, value: Value) {
        if let Some(element) = self.element_mut(id) {
            element.values.insert(property.id(), value);
        }
    }

    /// Read dependency property `property` from `id`.
    #[must_use]
    pub(crate) fn get(&self, id: NodeId, property: DependencyProperty) -> Option<&Value> {
        self.element(id)?.values.get(&property.id())
    }

    /// Read a numeric property.
    fn number(&self, id: NodeId, property: DependencyProperty) -> Option<f64> {
        match self.get(id, property) {
            Some(Value::F64(number)) => Some(*number),
            Some(Value::U32(number)) => Some(f64::from(*number)),
            Some(Value::I32(number)) => Some(f64::from(*number)),
            _ => None,
        }
    }

    /// Read a text property.
    fn text(&self, id: NodeId, property: DependencyProperty) -> Option<&str> {
        match self.get(id, property) {
            Some(Value::Str(text)) => Some(text.as_str()),
            _ => None,
        }
    }

    /// The children of `id`.
    #[must_use]
    pub(crate) fn children(&self, id: NodeId) -> &[NodeId] {
        self.element(id)
            .map_or(&[], |element| element.children.as_slice())
    }

    /// `AppendChild(child)`.
    pub(crate) fn append_child(&mut self, parent: NodeId, child: NodeId) {
        if parent == child {
            return;
        }
        if let Some(element) = self.element_mut(child) {
            if element.parent.is_some() {
                return;
            }
            element.parent = Some(parent);
        }
        if let Some(element) = self.element_mut(parent) {
            element.children.push(child);
        }
    }

    /// The parent of `id`.
    #[must_use]
    pub(crate) fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.element(id)?.parent
    }

    /// The arranged rectangle of `id` after [`Self::arrange`].
    #[must_use]
    pub(crate) fn arranged(&self, id: NodeId) -> Rect {
        self.element(id)
            .map_or(Rect::new(0.0, 0.0, 0.0, 0.0), |element| element.arranged)
    }

    /// The desired size `id` reported from [`Self::measure`].
    #[must_use]
    pub(crate) fn desired(&self, id: NodeId) -> Size {
        self.element(id)
            .map_or(Size::new(0.0, 0.0), |element| element.desired)
    }

    /// First pass: report and record the size `id` wants within `available`.
    pub(crate) fn measure(&mut self, id: NodeId, available: Size) -> Size {
        let Some(element) = self.element(id) else {
            return Size::new(0.0, 0.0);
        };
        let kind = element.kind;
        let margin = self.number(id, properties::MARGIN).unwrap_or(0.0);
        let explicit_width = self.number(id, properties::WIDTH);
        let explicit_height = self.number(id, properties::HEIGHT);
        let inner_available = Size::new(
            available.width - 2.0 * margin,
            available.height - 2.0 * margin,
        );
        let mut size = match kind {
            ElementKind::Grid => self.measure_grid(id, inner_available),
            ElementKind::StackPanel => self.measure_stack(id, inner_available),
            ElementKind::Canvas => self.measure_canvas(id, inner_available),
            ElementKind::Border => self.measure_border(id, inner_available),
            ElementKind::TextBlock => self.measure_text(id, inner_available, false),
            ElementKind::Button => self.measure_text(id, inner_available, true),
            ElementKind::TextBox => {
                let width = explicit_width
                    .unwrap_or(TEXT_BOX_WIDTH)
                    .min(inner_available.width);
                Size::new(width, LINE_HEIGHT + 2.0 * 3.0)
            }
            ElementKind::Image | ElementKind::SwapChainPanel => Size::new(
                explicit_width.unwrap_or(inner_available.width).max(0.0),
                explicit_height.unwrap_or(inner_available.height).max(0.0),
            ),
            ElementKind::Page => self.measure_page(id, inner_available),
        };
        if let Some(width) = explicit_width {
            size.width = width;
        }
        if let Some(height) = explicit_height {
            size.height = height;
        }
        if size.width.is_finite() {
            size.width = size.width.max(0.0) + 2.0 * margin;
        } else {
            size.width = 0.0;
        }
        if size.height.is_finite() {
            size.height = size.height.max(0.0) + 2.0 * margin;
        } else {
            size.height = 0.0;
        }
        if let Some(element) = self.element_mut(id) {
            element.desired = size;
            element.measured = true;
        }
        size
    }

    /// Second pass: place `id` at `rect` and recurse into its children.
    pub(crate) fn arrange(&mut self, id: NodeId, rect: Rect) {
        let Some(element) = self.element(id) else {
            return;
        };
        // An element arranged without a measure (a subtree built after the
        // last layout pass) measures with the rect it was given first.
        let unmeasured = !element.measured;
        let kind = element.kind;
        let margin = self.number(id, properties::MARGIN).unwrap_or(0.0);
        if unmeasured {
            self.measure(id, rect.size());
        }
        if let Some(element) = self.element_mut(id) {
            element.arranged = rect;
        }
        let inner = Rect::new(
            rect.x + margin,
            rect.y + margin,
            (rect.width - 2.0 * margin).max(0.0),
            (rect.height - 2.0 * margin).max(0.0),
        );
        match kind {
            ElementKind::Grid => self.arrange_grid(id, inner),
            ElementKind::StackPanel => self.arrange_stack(id, inner),
            ElementKind::Canvas => self.arrange_canvas(id, inner),
            ElementKind::Border => self.arrange_border(id, inner),
            _ => self.arrange_children_stretched(id, inner),
        }
    }

    // ── Panels ─────────────────────────────────────────────────────────

    fn measure_page(&mut self, id: NodeId, available: Size) -> Size {
        let mut size = Size::new(0.0, 0.0);
        for child in self.children(id).to_vec() {
            let child_size = self.measure(child, available);
            size.width = size.width.max(child_size.width);
            size.height = size.height.max(child_size.height);
        }
        size
    }

    fn measure_stack(&mut self, id: NodeId, available: Size) -> Size {
        let horizontal = self.number(id, properties::ORIENTATION).unwrap_or(0.0) >= 1.0;
        let mut width: f64 = 0.0;
        let mut height: f64 = 0.0;
        for child in self.children(id).to_vec() {
            let child_size = self.measure(child, available);
            if horizontal {
                width += child_size.width;
                height = height.max(child_size.height);
            } else {
                width = width.max(child_size.width);
                height += child_size.height;
            }
        }
        Size::new(width, height)
    }

    fn measure_canvas(&mut self, id: NodeId, available: Size) -> Size {
        let mut width: f64 = 0.0;
        let mut height: f64 = 0.0;
        for child in self.children(id).to_vec() {
            let child_size = self.measure(child, available);
            let left = self.number(child, properties::CANVAS_LEFT).unwrap_or(0.0);
            let top = self.number(child, properties::CANVAS_TOP).unwrap_or(0.0);
            width = width.max(left + child_size.width);
            height = height.max(top + child_size.height);
        }
        Size::new(width, height)
    }

    fn measure_border(&mut self, id: NodeId, available: Size) -> Size {
        let padding = self.number(id, properties::PADDING).unwrap_or(0.0);
        let inner = Size::new(
            (available.width - 2.0 * padding).max(0.0),
            (available.height - 2.0 * padding).max(0.0),
        );
        let mut size = Size::new(0.0, 0.0);
        if let Some(child) = self.children(id).first().copied() {
            let child_size = self.measure(child, inner);
            size = Size::new(
                child_size.width + 2.0 * padding,
                child_size.height + 2.0 * padding,
            );
        }
        size
    }

    fn measure_text(&mut self, id: NodeId, available: Size, is_button: bool) -> Size {
        let text = self.text(id, properties::TEXT).unwrap_or("").to_owned();
        let lines: Vec<&str> = text.split('\n').collect();
        let longest = lines
            .iter()
            .map(|line| u32::try_from(line.chars().count()).unwrap_or(0))
            .max()
            .unwrap_or(0);
        let text_width = f64::from(longest) * CHAR_WIDTH;
        let line_count = u32::try_from(lines.len()).unwrap_or(1).max(1);
        let text_height = f64::from(line_count) * LINE_HEIGHT;
        if !is_button {
            return Size::new(
                if available.width.is_finite() {
                    text_width.min(available.width)
                } else {
                    text_width
                },
                text_height,
            );
        }
        let width = (text_width + 2.0 * BUTTON_PADDING.0).max(BUTTON_MINIMUM.0);
        let height = (text_height + 2.0 * BUTTON_PADDING.1).max(BUTTON_MINIMUM.1);
        Size::new(width, height)
    }

    fn measure_grid(&mut self, id: NodeId, available: Size) -> Size {
        let rows = self.grid_definitions(id, properties::ROW_DEFINITIONS);
        let columns = self.grid_definitions(id, properties::COLUMN_DEFINITIONS);
        let mut row_content = vec![0.0_f64; rows.len()];
        let mut column_content = vec![0.0_f64; columns.len()];
        for child in self.children(id).to_vec() {
            let row = self.grid_index(child, properties::GRID_ROW, rows.len());
            let column = self.grid_index(child, properties::GRID_COLUMN, columns.len());
            let child_size = self.measure(child, available);
            if let Some(extent) = row_content.get_mut(row) {
                *extent = extent.max(child_size.height);
            }
            if let Some(extent) = column_content.get_mut(column) {
                *extent = extent.max(child_size.width);
            }
        }
        // The grid's own desired size is what every row and column wants: a
        // fixed extent contributes its length, an `Auto` its content, and a star
        // the content it actually had (a star only stretches in `arrange`, where
        // the final width is known).
        let height: f64 = rows
            .iter()
            .enumerate()
            .map(|(index, extent)| match extent {
                GridExtent::Fixed(length) => *length,
                _ => row_content.get(index).copied().unwrap_or(0.0),
            })
            .sum();
        let width: f64 = columns
            .iter()
            .enumerate()
            .map(|(index, extent)| match extent {
                GridExtent::Fixed(length) => *length,
                _ => column_content.get(index).copied().unwrap_or(0.0),
            })
            .sum();
        if let Some(element) = self.element_mut(id) {
            element.measured_rows = row_content;
            element.measured_columns = column_content;
        }
        Size::new(width, height)
    }

    /// Parse a `RowDefinitions` / `ColumnDefinitions` string into extents.
    ///
    /// `Auto` is content-sized, `*` and `2*` are weighted shares, and a bare
    /// number is a fixed device-independent size. An empty definition list is
    /// one star row, which is what a `Grid` with no definitions is.
    fn grid_definitions(&self, id: NodeId, property: DependencyProperty) -> Vec<GridExtent> {
        let text = self.text(id, property).unwrap_or("");
        let mut extents: Vec<GridExtent> = text
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| {
                if part.eq_ignore_ascii_case("auto") {
                    GridExtent::Auto
                } else if let Some(weight) = part.strip_suffix('*') {
                    let weight = weight.trim().parse::<f64>().unwrap_or(1.0);
                    GridExtent::Star(if weight > 0.0 { weight } else { 1.0 })
                } else {
                    GridExtent::Fixed(part.parse::<f64>().unwrap_or(0.0))
                }
            })
            .collect();
        if extents.is_empty() {
            extents.push(GridExtent::Star(1.0));
        }
        extents
    }

    /// The row or column a child claims, clamped into range.
    fn grid_index(&self, child: NodeId, property: DependencyProperty, count: usize) -> usize {
        let raw = self.number(child, property).unwrap_or(0.0);
        let index = usize::try_from(raw.max(0.0) as u64).unwrap_or(0);
        index.min(count.saturating_sub(1))
    }

    fn arrange_children_stretched(&mut self, id: NodeId, inner: Rect) {
        for child in self.children(id).to_vec() {
            self.arrange(child, inner);
        }
    }

    fn arrange_stack(&mut self, id: NodeId, inner: Rect) {
        let horizontal = self.number(id, properties::ORIENTATION).unwrap_or(0.0) >= 1.0;
        let mut offset = 0.0;
        for child in self.children(id).to_vec() {
            let size = self.desired(child);
            if horizontal {
                self.arrange(
                    child,
                    Rect::new(inner.x + offset, inner.y, size.width, inner.height),
                );
                offset += size.width;
            } else {
                self.arrange(
                    child,
                    Rect::new(inner.x, inner.y + offset, inner.width, size.height),
                );
                offset += size.height;
            }
        }
    }

    fn arrange_canvas(&mut self, id: NodeId, inner: Rect) {
        for child in self.children(id).to_vec() {
            let size = self.desired(child);
            let left = self.number(child, properties::CANVAS_LEFT).unwrap_or(0.0);
            let top = self.number(child, properties::CANVAS_TOP).unwrap_or(0.0);
            self.arrange(
                child,
                Rect::new(inner.x + left, inner.y + top, size.width, size.height),
            );
        }
    }

    fn arrange_border(&mut self, id: NodeId, inner: Rect) {
        let padding = self.number(id, properties::PADDING).unwrap_or(0.0);
        let Some(child) = self.children(id).first().copied() else {
            return;
        };
        self.arrange(
            child,
            Rect::new(
                inner.x + padding,
                inner.y + padding,
                (inner.width - 2.0 * padding).max(0.0),
                (inner.height - 2.0 * padding).max(0.0),
            ),
        );
    }

    fn arrange_grid(&mut self, id: NodeId, inner: Rect) {
        let rows = self.grid_definitions(id, properties::ROW_DEFINITIONS);
        let columns = self.grid_definitions(id, properties::COLUMN_DEFINITIONS);
        let (row_content, column_content) = self.element(id).map_or_else(
            || (Vec::new(), Vec::new()),
            |element| {
                (
                    element.measured_rows.clone(),
                    element.measured_columns.clone(),
                )
            },
        );
        let row_extents = grid_extents(&rows, inner.height, &row_content);
        let column_extents = grid_extents(&columns, inner.width, &column_content);
        for child in self.children(id).to_vec() {
            let row = self.grid_index(child, properties::GRID_ROW, rows.len());
            let column = self.grid_index(child, properties::GRID_COLUMN, columns.len());
            let x = inner.x + column_extents.iter().take(column).sum::<f64>();
            let y = inner.y + row_extents.iter().take(row).sum::<f64>();
            let width = column_extents.get(column).copied().unwrap_or(inner.width);
            let height = row_extents.get(row).copied().unwrap_or(inner.height);
            self.arrange(child, Rect::new(x, y, width, height));
        }
    }

    // ── Markup ─────────────────────────────────────────────────────────

    /// Parse `xml` and append its element tree, returning the root.
    ///
    /// The error text is what a guest sees in the `E_INVALIDARG` a failed
    /// `XamlReader.Load` reports, so it names the tag or attribute at fault.
    pub(crate) fn load(&mut self, xml: &str) -> Result<NodeId> {
        let raw = parse_xml(xml)?;
        self.build(&raw)
    }

    fn build(&mut self, raw: &RawNode) -> Result<NodeId> {
        let local = local_name(&raw.tag);
        let Some(kind) = ElementKind::from_name(local) else {
            bail!("XAML type {local} is not implemented by WIE");
        };
        let id = self.create_element(kind, local);
        for (name, value) in &raw.attributes {
            self.apply_attribute(id, name, value)?;
        }
        let text = raw.text.trim();
        if !text.is_empty() && kind == ElementKind::TextBlock {
            self.set(id, properties::TEXT, Value::Str(text.to_owned()));
        }
        for child in &raw.children {
            let child_id = self.build(child)?;
            self.append_child(id, child_id);
        }
        Ok(id)
    }

    fn apply_attribute(&mut self, id: NodeId, name: &str, value: &str) -> Result<()> {
        match name {
            "x:Name" | "Name" => {
                if let Some(element) = self.element_mut(id) {
                    element.name = value.to_owned();
                }
            }
            "Width" => self.set(id, properties::WIDTH, Value::F64(parse_length(value)?)),
            "Height" => self.set(id, properties::HEIGHT, Value::F64(parse_length(value)?)),
            "Margin" => self.set(id, properties::MARGIN, Value::F64(parse_length(value)?)),
            "Padding" => self.set(id, properties::PADDING, Value::F64(parse_length(value)?)),
            "Text" => self.set(id, properties::TEXT, Value::Str(value.to_owned())),
            "Orientation" => {
                let horizontal = value.eq_ignore_ascii_case("Horizontal");
                self.set(
                    id,
                    properties::ORIENTATION,
                    Value::U32(u32::from(horizontal)),
                );
            }
            "Grid.Row" => self.set(id, properties::GRID_ROW, Value::F64(parse_length(value)?)),
            "Grid.Column" => self.set(
                id,
                properties::GRID_COLUMN,
                Value::F64(parse_length(value)?),
            ),
            "RowDefinitions" | "Grid.RowDefinitions" => self.set(
                id,
                properties::ROW_DEFINITIONS,
                Value::Str(value.to_owned()),
            ),
            "ColumnDefinitions" | "Grid.ColumnDefinitions" => self.set(
                id,
                properties::COLUMN_DEFINITIONS,
                Value::Str(value.to_owned()),
            ),
            "Canvas.Left" => self.set(
                id,
                properties::CANVAS_LEFT,
                Value::F64(parse_length(value)?),
            ),
            "Canvas.Top" => self.set(id, properties::CANVAS_TOP, Value::F64(parse_length(value)?)),
            // Namespace declarations and the presentation attributes WIE has no
            // use for (colours, fonts, styles) are accepted and dropped: a
            // markup file that paints nothing is still a markup file a guest
            // expects `Load` to accept.
            other => {
                if other.starts_with("xmlns") || other.contains(':') {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// Resolve each extent of a grid to a device-independent length.
///
/// A fixed extent keeps its length, an `Auto` one takes the content extent the
/// measure pass recorded for it, and the star extents split whatever the other
/// two left of `total`.
fn grid_extents(definitions: &[GridExtent], total: f64, content: &[f64]) -> Vec<f64> {
    let fixed_total: f64 = definitions
        .iter()
        .enumerate()
        .map(|(index, extent)| match extent {
            GridExtent::Fixed(length) => *length,
            GridExtent::Auto => content.get(index).copied().unwrap_or(0.0),
            GridExtent::Star(_) => 0.0,
        })
        .sum();
    let star_weight: f64 = definitions
        .iter()
        .filter_map(|extent| match extent {
            GridExtent::Star(weight) => Some(*weight),
            _ => None,
        })
        .sum();
    let star_space = if star_weight > 0.0 && total.is_finite() {
        (total - fixed_total).max(0.0)
    } else {
        0.0
    };
    definitions
        .iter()
        .enumerate()
        .map(|(index, extent)| match extent {
            GridExtent::Fixed(length) => *length,
            GridExtent::Auto => content.get(index).copied().unwrap_or(0.0),
            GridExtent::Star(weight) => star_space * weight / star_weight,
        })
        .collect()
}

/// One grid extent: content-sized, a weighted share, or a fixed length.
#[derive(Debug, Clone, Copy, PartialEq)]
enum GridExtent {
    Fixed(f64),
    Auto,
    Star(f64),
}

// The markup reader lives in its own module: parsing and layout share no
// state, and the reader is the half with no guest ABI in it.
mod parser;

use parser::{RawNode, local_name, parse_length, parse_xml};

mod guest;

pub(crate) use guest::{
    current_application, current_window, dispatch_element_slot, dispatch_host_slot, reader_load,
};

/// The engine the guest-visible types are built on, for tests and diagnostics.
impl XamlState {
    /// Read a property by its numeric id (the `GetValue` encoding).
    pub(crate) fn get_by_id(&self, id: NodeId, property: u32) -> Option<&Value> {
        self.element(id)?.values.get(&property)
    }

    /// Write a property by its numeric id (the `SetValue` encoding).
    pub(crate) fn set_by_id(&mut self, id: NodeId, property: u32, value: Value) {
        if let Some(element) = self.element_mut(id) {
            element.values.insert(property, value);
        }
    }

    /// Remove a property by its numeric id (`ClearValue`).
    pub(crate) fn clear_by_id(&mut self, id: NodeId, property: u32) {
        if let Some(element) = self.element_mut(id) {
            element.values.remove(&property);
        }
    }

    /// Whether `id` is a `Panel` subclass (`IPanel`).
    #[must_use]
    pub(crate) fn is_panel(&self, id: NodeId) -> bool {
        self.element(id).is_some_and(|element| {
            matches!(
                element.kind,
                ElementKind::Grid
                    | ElementKind::StackPanel
                    | ElementKind::Canvas
                    | ElementKind::SwapChainPanel
            )
        })
    }

    /// Mutable access to one element's name — the only field a slot writes
    /// directly rather than through the property store.
    pub(crate) fn element_mut_guest(&mut self, id: NodeId) -> Option<&mut Element> {
        self.element_mut(id)
    }

    /// Remove the child at `index` from `parent`.
    pub(crate) fn remove_child_at(&mut self, parent: NodeId, index: usize) -> bool {
        let Some(child) = self.element_mut(parent).and_then(|element| {
            (index < element.children.len()).then(|| element.children.remove(index))
        }) else {
            return false;
        };
        if let Some(element) = self.element_mut(child) {
            element.parent = None;
        }
        true
    }

    /// Remove every child of `parent`.
    pub(crate) fn clear_children(&mut self, parent: NodeId) {
        let removed = self
            .element_mut(parent)
            .map(|element| core::mem::take(&mut element.children))
            .unwrap_or_default();
        for child in removed {
            if let Some(element) = self.element_mut(child) {
                element.parent = None;
            }
        }
    }
}
