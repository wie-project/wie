//! Windows Toast Notifications (`Windows.UI.Notifications.*`) and XML DOM
//! (`Windows.Data.Xml.Dom.*`) WinRT host stack.
//!
//! Apps such as GitHub Desktop (`desktop-notifications`) and Electron build
//! toast payloads either via `ToastNotificationManager::GetTemplateContent` +
//! DOM mutation (`GetElementsByTagName`, `CreateTextNode`, `AppendChild`,
//! `CreateAttribute`, `SetNamedItem`) or via `XmlDocument::LoadXml`, then pass
//! the document to `ToastNotificationFactory::CreateToastNotification` and
//! `ToastNotifier::Show`. `Show` extracts `<text>` elements from the document
//! and forwards them to [`crate::desktop::notify_toast`].

use anyhow::Result;
use foldhash::HashMap;

use crate::guest_memory::write_u64;
use crate::{HandlerContext, WinApiHandlerResult};

use super::registry::StaticsOp;
use super::services::{
    self, action_result_at, arg, arg_u32, hstring_out, write_bool_out, write_u32_out, write_u64_out,
};
use super::{
    E_BOUNDS, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER,
    IFACE_TOAST_NOTIFICATION, IFACE_TOAST_NOTIFICATION_HISTORY, IFACE_TOAST_NOTIFICATION_HISTORY2,
    IFACE_TOAST_NOTIFICATION2, IFACE_TOAST_NOTIFIER, IFACE_XML_ATTRIBUTE, IFACE_XML_DOCUMENT,
    IFACE_XML_DOCUMENT_IO, IFACE_XML_ELEMENT, IFACE_XML_NAMED_NODE_MAP, IFACE_XML_NODE,
    IFACE_XML_NODE_LIST, IFACE_XML_NODE_SELECTOR, IFACE_XML_NODE_SERIALIZER, IFACE_XML_TEXT,
    Payload, S_OK, Value, alloc_object, inspectable_slot, read_hstring,
};

/// Handle into [`NotificationState::xml_nodes`].
pub(crate) type XmlNodeId = u32;

/// Handle into [`NotificationState::toasts`].
pub(crate) type ToastId = u32;

/// What kind of XML DOM node a [`XmlNode`] represents.
#[derive(Debug, Clone)]
pub(crate) enum XmlNodeKind {
    Document,
    Element {
        tag: String,
        /// Attribute node ids owned by this element.
        attributes: Vec<XmlNodeId>,
    },
    Text(String),
    Attribute {
        name: String,
        value: String,
    },
}

/// One node in the host-side XML DOM arena.
#[derive(Debug, Clone)]
pub(crate) struct XmlNode {
    pub(crate) owner_doc: XmlNodeId,
    pub(crate) parent: Option<XmlNodeId>,
    pub(crate) children: Vec<XmlNodeId>,
    pub(crate) kind: XmlNodeKind,
}

/// Host-side state of one `ToastNotification`.
#[derive(Debug, Clone)]
pub(crate) struct ToastRecord {
    pub(crate) doc_node: XmlNodeId,
    pub(crate) tag: String,
    pub(crate) group: String,
    pub(crate) app_id: String,
    pub(crate) suppress_popup: bool,
    pub(crate) shown: bool,
}

/// Host-side XML DOM and toast notification store inside [`super::WinrtState`].
#[derive(Debug, Default)]
pub(crate) struct NotificationState {
    xml_nodes: HashMap<XmlNodeId, XmlNode>,
    next_xml_id: XmlNodeId,
    toasts: HashMap<ToastId, ToastRecord>,
    next_toast_id: ToastId,
    next_event_token: u64,
}

impl NotificationState {
    fn alloc_xml_id(&mut self) -> XmlNodeId {
        self.next_xml_id = self.next_xml_id.saturating_add(1);
        self.next_xml_id
    }

    pub(crate) fn create_document(&mut self) -> XmlNodeId {
        let id = self.alloc_xml_id();
        self.xml_nodes.insert(
            id,
            XmlNode {
                owner_doc: id,
                parent: None,
                children: Vec::new(),
                kind: XmlNodeKind::Document,
            },
        );
        id
    }

    pub(crate) fn create_element(&mut self, owner_doc: XmlNodeId, tag: String) -> XmlNodeId {
        let id = self.alloc_xml_id();
        self.xml_nodes.insert(
            id,
            XmlNode {
                owner_doc,
                parent: None,
                children: Vec::new(),
                kind: XmlNodeKind::Element {
                    tag,
                    attributes: Vec::new(),
                },
            },
        );
        id
    }

    pub(crate) fn create_text(&mut self, owner_doc: XmlNodeId, text: String) -> XmlNodeId {
        let id = self.alloc_xml_id();
        self.xml_nodes.insert(
            id,
            XmlNode {
                owner_doc,
                parent: None,
                children: Vec::new(),
                kind: XmlNodeKind::Text(text),
            },
        );
        id
    }

    pub(crate) fn create_attribute(
        &mut self,
        owner_doc: XmlNodeId,
        name: String,
        value: String,
    ) -> XmlNodeId {
        let id = self.alloc_xml_id();
        self.xml_nodes.insert(
            id,
            XmlNode {
                owner_doc,
                parent: None,
                children: Vec::new(),
                kind: XmlNodeKind::Attribute { name, value },
            },
        );
        id
    }

    pub(crate) fn node(&self, id: XmlNodeId) -> Option<&XmlNode> {
        self.xml_nodes.get(&id)
    }

    pub(crate) fn append_child(&mut self, parent_id: XmlNodeId, child_id: XmlNodeId) {
        if let Some(old_parent) = self.xml_nodes.get(&child_id).and_then(|n| n.parent)
            && let Some(old) = self.xml_nodes.get_mut(&old_parent)
        {
            old.children.retain(|&id| id != child_id);
        }
        if let Some(child) = self.xml_nodes.get_mut(&child_id) {
            child.parent = Some(parent_id);
        }
        if let Some(parent) = self.xml_nodes.get_mut(&parent_id) {
            parent.children.push(child_id);
        }
    }

    pub(crate) fn remove_child(&mut self, parent_id: XmlNodeId, child_id: XmlNodeId) -> bool {
        let Some(parent) = self.xml_nodes.get_mut(&parent_id) else {
            return false;
        };
        let before = parent.children.len();
        parent.children.retain(|&id| id != child_id);
        if parent.children.len() == before {
            return false;
        }
        if let Some(child) = self.xml_nodes.get_mut(&child_id) {
            child.parent = None;
        }
        true
    }

    pub(crate) fn set_attribute(&mut self, element_id: XmlNodeId, name: &str, value: &str) {
        let Some(owner_doc) = self.xml_nodes.get(&element_id).map(|n| n.owner_doc) else {
            return;
        };
        let existing = self.find_attribute(element_id, name);
        if let Some(attr_id) = existing {
            if let Some(node) = self.xml_nodes.get_mut(&attr_id)
                && let XmlNodeKind::Attribute {
                    value: ref mut v, ..
                } = node.kind
            {
                *v = value.to_owned();
            }
            return;
        }
        let attr_id = self.create_attribute(owner_doc, name.to_owned(), value.to_owned());
        self.set_attribute_node(element_id, attr_id);
    }

    pub(crate) fn set_attribute_node(
        &mut self,
        element_id: XmlNodeId,
        attr_id: XmlNodeId,
    ) -> Option<XmlNodeId> {
        let attr_name = match self.xml_nodes.get(&attr_id).map(|n| &n.kind) {
            Some(XmlNodeKind::Attribute { name, .. }) => name.clone(),
            _ => return None,
        };
        let prev = self.find_attribute(element_id, &attr_name);
        if let Some(node) = self.xml_nodes.get_mut(&element_id)
            && let XmlNodeKind::Element { attributes, .. } = &mut node.kind
        {
            if let Some(prev_id) = prev {
                attributes.retain(|&id| id != prev_id);
            }
            attributes.push(attr_id);
        }
        if let Some(attr) = self.xml_nodes.get_mut(&attr_id) {
            attr.parent = Some(element_id);
        }
        prev
    }

    pub(crate) fn find_attribute(&self, element_id: XmlNodeId, name: &str) -> Option<XmlNodeId> {
        let attrs = match self.xml_nodes.get(&element_id).map(|n| &n.kind) {
            Some(XmlNodeKind::Element { attributes, .. }) => attributes,
            _ => return None,
        };
        attrs.iter().copied().find(|&id| {
            matches!(
                self.xml_nodes.get(&id).map(|n| &n.kind),
                Some(XmlNodeKind::Attribute { name: n, .. }) if n == name
            )
        })
    }

    pub(crate) fn remove_attribute(
        &mut self,
        element_id: XmlNodeId,
        name: &str,
    ) -> Option<XmlNodeId> {
        let found = self.find_attribute(element_id, name)?;
        if let Some(node) = self.xml_nodes.get_mut(&element_id)
            && let XmlNodeKind::Element { attributes, .. } = &mut node.kind
        {
            attributes.retain(|&id| id != found);
        }
        if let Some(attr) = self.xml_nodes.get_mut(&found) {
            attr.parent = None;
        }
        Some(found)
    }

    pub(crate) fn document_element(&self, doc_id: XmlNodeId) -> Option<XmlNodeId> {
        let doc = self.xml_nodes.get(&doc_id)?;
        doc.children.iter().copied().find(|&id| {
            matches!(
                self.xml_nodes.get(&id).map(|n| &n.kind),
                Some(XmlNodeKind::Element { .. })
            )
        })
    }

    pub(crate) fn elements_by_tag(&self, root_id: XmlNodeId, tag: &str) -> Vec<XmlNodeId> {
        let mut out = Vec::new();
        self.collect_elements_by_tag(root_id, tag, false, &mut out);
        out
    }

    fn collect_elements_by_tag(
        &self,
        node_id: XmlNodeId,
        tag: &str,
        include_self: bool,
        out: &mut Vec<XmlNodeId>,
    ) {
        let Some(node) = self.xml_nodes.get(&node_id) else {
            return;
        };
        if include_self
            && let XmlNodeKind::Element { tag: ref name, .. } = node.kind
            && (tag == "*" || name == tag)
        {
            out.push(node_id);
        }
        for &child in &node.children {
            self.collect_elements_by_tag(child, tag, true, out);
        }
    }

    /// Simple XPath lookup covering toast patterns (`/toast`, `/toast/visual/binding`,
    /// `//text`, `toast`, `binding/text`, etc.).
    pub(crate) fn select_nodes(&self, root_id: XmlNodeId, xpath: &str) -> Vec<XmlNodeId> {
        let trimmed = xpath.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if let Some(rest) = trimmed.strip_prefix("//") {
            let tag = rest.split('/').next().unwrap_or("");
            let tag_only = tag.split('[').next().unwrap_or(tag);
            return self.elements_by_tag(root_id, tag_only);
        }
        let mut current = vec![root_id];
        let segments = trimmed.trim_start_matches('/').split('/');
        for seg in segments {
            if seg.is_empty() || seg == "." {
                continue;
            }
            let tag_only = seg.split('[').next().unwrap_or(seg);
            let mut next = Vec::new();
            for id in current {
                if let Some(node) = self.xml_nodes.get(&id) {
                    for &child in &node.children {
                        if let Some(XmlNode {
                            kind: XmlNodeKind::Element { tag, .. },
                            ..
                        }) = self.xml_nodes.get(&child)
                            && (tag_only == "*" || tag == tag_only)
                        {
                            next.push(child);
                        }
                    }
                }
            }
            current = next;
        }
        current
    }

    pub(crate) fn inner_text(&self, node_id: XmlNodeId) -> String {
        let mut out = String::new();
        self.collect_text(node_id, &mut out);
        out
    }

    fn collect_text(&self, node_id: XmlNodeId, out: &mut String) {
        let Some(node) = self.xml_nodes.get(&node_id) else {
            return;
        };
        match &node.kind {
            XmlNodeKind::Text(s) => out.push_str(s),
            XmlNodeKind::Attribute { value, .. } => out.push_str(value),
            XmlNodeKind::Document | XmlNodeKind::Element { .. } => {
                for &child in &node.children {
                    self.collect_text(child, out);
                }
            }
        }
    }

    pub(crate) fn serialize_xml(&self, node_id: XmlNodeId) -> String {
        let mut out = String::new();
        self.write_xml(node_id, &mut out);
        out
    }

    fn write_xml(&self, node_id: XmlNodeId, out: &mut String) {
        let Some(node) = self.xml_nodes.get(&node_id) else {
            return;
        };
        match &node.kind {
            XmlNodeKind::Document => {
                for &child in &node.children {
                    self.write_xml(child, out);
                }
            }
            XmlNodeKind::Text(s) => out.push_str(&escape_xml(s)),
            XmlNodeKind::Attribute { name, value } => {
                out.push_str(name);
                out.push_str("=\"");
                out.push_str(&escape_xml(value));
                out.push('"');
            }
            XmlNodeKind::Element { tag, attributes } => {
                out.push('<');
                out.push_str(tag);
                for &attr_id in attributes {
                    if let Some(XmlNode {
                        kind: XmlNodeKind::Attribute { name, value },
                        ..
                    }) = self.xml_nodes.get(&attr_id)
                    {
                        out.push(' ');
                        out.push_str(name);
                        out.push_str("=\"");
                        out.push_str(&escape_xml(value));
                        out.push('"');
                    }
                }
                if node.children.is_empty() {
                    out.push_str("/>");
                } else {
                    out.push('>');
                    for &child in &node.children {
                        self.write_xml(child, out);
                    }
                    out.push_str("</");
                    out.push_str(tag);
                    out.push('>');
                }
            }
        }
    }

    /// Replace `doc_id`'s children by parsing `xml`.
    pub(crate) fn load_xml(&mut self, doc_id: XmlNodeId, xml: &str) -> bool {
        if let Some(doc) = self.xml_nodes.get_mut(&doc_id) {
            doc.children.clear();
        }
        parse_xml_into(self, doc_id, xml)
    }

    pub(crate) fn create_toast(&mut self, doc_node: XmlNodeId) -> ToastId {
        self.next_toast_id = self.next_toast_id.saturating_add(1);
        let id = self.next_toast_id;
        self.toasts.insert(
            id,
            ToastRecord {
                doc_node,
                tag: String::new(),
                group: String::new(),
                app_id: String::new(),
                suppress_popup: false,
                shown: false,
            },
        );
        id
    }

    pub(crate) fn toast(&self, id: ToastId) -> Option<&ToastRecord> {
        self.toasts.get(&id)
    }

    pub(crate) fn toast_mut(&mut self, id: ToastId) -> Option<&mut ToastRecord> {
        self.toasts.get_mut(&id)
    }

    pub(crate) fn next_token(&mut self) -> u64 {
        self.next_event_token = self.next_event_token.saturating_add(1);
        self.next_event_token
    }

    pub(crate) fn extract_toast_title_and_body(&self, doc_id: XmlNodeId) -> (String, String) {
        let texts: Vec<String> = self
            .elements_by_tag(doc_id, "text")
            .into_iter()
            .map(|id| self.inner_text(id))
            .filter(|s| !s.is_empty())
            .collect();
        match texts.split_first() {
            Some((first, rest)) => (first.clone(), rest.join("\n")),
            None => (String::new(), String::new()),
        }
    }
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Lightweight recursive-descent XML parser for toast notification payloads.
fn parse_xml_into(store: &mut NotificationState, doc_id: XmlNodeId, xml: &str) -> bool {
    let mut rest = xml.trim();
    let mut stack: Vec<XmlNodeId> = vec![doc_id];
    let mut saw_element = false;

    while !rest.is_empty() {
        if let Some(after_lt) = rest.strip_prefix('<') {
            if let Some(after_decl) = after_lt.strip_prefix("<?") {
                let Some((_, tail)) = after_decl.split_once("?>") else {
                    return false;
                };
                rest = tail;
                continue;
            }
            if let Some(after_comment) = after_lt.strip_prefix("<!--") {
                let Some((_, tail)) = after_comment.split_once("-->") else {
                    return false;
                };
                rest = tail;
                continue;
            }
            if let Some(after_cdata) = after_lt.strip_prefix("<![CDATA[") {
                let Some((content, tail)) = after_cdata.split_once("]]>") else {
                    return false;
                };
                if let Some(&parent) = stack.last() {
                    let text_id = store.create_text(doc_id, content.to_owned());
                    store.append_child(parent, text_id);
                }
                rest = tail;
                continue;
            }
            if let Some(after_close) = after_lt.strip_prefix('/') {
                let Some((_, tail)) = after_close.split_once('>') else {
                    return false;
                };
                if stack.len() > 1 {
                    stack.pop();
                }
                rest = tail;
                continue;
            }
            let Some((tag_body, tail)) = after_lt.split_once('>') else {
                return false;
            };
            let (tag_body, self_closing) = match tag_body.strip_suffix('/') {
                Some(stripped) => (stripped.trim(), true),
                None => (tag_body.trim(), false),
            };
            let (tag_name, attr_str) = match tag_body.find(char::is_whitespace) {
                Some(idx) => {
                    let (head, tail) = tag_body.split_at_checked(idx).unwrap_or((tag_body, ""));
                    (head, tail.trim())
                }
                None => (tag_body, ""),
            };
            if tag_name.is_empty() {
                return false;
            }
            let elem_id = store.create_element(doc_id, tag_name.to_owned());
            for (k, v) in parse_attributes(attr_str) {
                store.set_attribute(elem_id, &k, &v);
            }
            if let Some(&parent) = stack.last() {
                store.append_child(parent, elem_id);
            }
            saw_element = true;
            if !self_closing {
                stack.push(elem_id);
            }
            rest = tail;
        } else {
            let (text, tail) = match rest.find('<') {
                Some(idx) => rest.split_at_checked(idx).unwrap_or((rest, "")),
                None => (rest, ""),
            };
            if !text.trim().is_empty()
                && let Some(&parent) = stack.last()
                && parent != doc_id
            {
                let text_id = store.create_text(doc_id, unescape_xml(text));
                store.append_child(parent, text_id);
            }
            rest = tail;
        }
    }
    saw_element
}

fn parse_attributes(mut input: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    while !input.is_empty() {
        input = input.trim_start();
        let Some((name, after_eq)) = input.split_once('=') else {
            break;
        };
        let name = name.trim();
        let after_eq = after_eq.trim_start();
        let Some(quote) = after_eq.chars().next().filter(|&c| c == '"' || c == '\'') else {
            break;
        };
        let after_quote = after_eq.get(1..).unwrap_or("");
        let Some((val, tail)) = after_quote.split_once(quote) else {
            break;
        };
        if !name.is_empty() {
            attrs.push((name.to_owned(), unescape_xml(val)));
        }
        input = tail;
    }
    attrs
}

/// Standard `ToastTemplateType` XML templates (enum values 0..=7).
fn toast_template_xml(template_type: u32) -> &'static str {
    match template_type {
        // ToastImageAndText01
        0 => {
            r#"<toast><visual><binding template="ToastImageAndText01"><image id="1" src=""/><text id="1"></text></binding></visual></toast>"#
        }
        // ToastImageAndText02
        1 => {
            r#"<toast><visual><binding template="ToastImageAndText02"><image id="1" src=""/><text id="1"></text><text id="2"></text></binding></visual></toast>"#
        }
        // ToastImageAndText03
        2 => {
            r#"<toast><visual><binding template="ToastImageAndText03"><image id="1" src=""/><text id="1"></text><text id="2"></text></binding></visual></toast>"#
        }
        // ToastImageAndText04
        3 => {
            r#"<toast><visual><binding template="ToastImageAndText04"><image id="1" src=""/><text id="1"></text><text id="2"></text><text id="3"></text></binding></visual></toast>"#
        }
        // ToastText01
        4 => {
            r#"<toast><visual><binding template="ToastText01"><text id="1"></text></binding></visual></toast>"#
        }
        // ToastText02
        5 => {
            r#"<toast><visual><binding template="ToastText02"><text id="1"></text><text id="2"></text></binding></visual></toast>"#
        }
        // ToastText03
        6 => {
            r#"<toast><visual><binding template="ToastText03"><text id="1"></text><text id="2"></text></binding></visual></toast>"#
        }
        // ToastText04
        _ => {
            r#"<toast><visual><binding template="ToastText04"><text id="1"></text><text id="2"></text><text id="3"></text></binding></visual></toast>"#
        }
    }
}

// ── Object allocation helpers ──────────────────────────────────────────

pub(crate) fn alloc_xml_document(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    doc_id: XmlNodeId,
) -> Result<u64> {
    alloc_object(
        engine,
        state,
        IFACE_XML_DOCUMENT,
        "Windows.Data.Xml.Dom.XmlDocument",
        Payload::XmlNode(doc_id),
    )
}

fn alloc_xml_node_as(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    node_id: XmlNodeId,
    iface: u16,
) -> Result<u64> {
    let class = match state.winrt().notifications.node(node_id).map(|n| &n.kind) {
        Some(XmlNodeKind::Document) => "Windows.Data.Xml.Dom.XmlDocument",
        Some(XmlNodeKind::Element { .. }) => "Windows.Data.Xml.Dom.XmlElement",
        Some(XmlNodeKind::Text(_)) => "Windows.Data.Xml.Dom.XmlText",
        Some(XmlNodeKind::Attribute { .. }) => "Windows.Data.Xml.Dom.XmlAttribute",
        None => "Windows.Data.Xml.Dom.XmlNode",
    };
    alloc_object(engine, state, iface, class, Payload::XmlNode(node_id))
}

fn alloc_xml_node_list(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    nodes: Vec<XmlNodeId>,
) -> Result<u64> {
    alloc_object(
        engine,
        state,
        IFACE_XML_NODE_LIST,
        "Windows.Data.Xml.Dom.XmlNodeList",
        Payload::XmlNodeList(nodes),
    )
}

fn alloc_xml_named_node_map(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    element_id: XmlNodeId,
) -> Result<u64> {
    alloc_object(
        engine,
        state,
        IFACE_XML_NAMED_NODE_MAP,
        "Windows.Data.Xml.Dom.XmlNamedNodeMap",
        Payload::XmlNamedNodeMap(element_id),
    )
}

// ── Statics dispatch ───────────────────────────────────────────────────

/// Dispatch `ToastNotificationManager` and `ToastNotificationFactory` statics.
pub(crate) fn dispatch_statics(
    ctx: &mut HandlerContext<'_>,
    op: StaticsOp,
) -> Result<WinApiHandlerResult> {
    match op {
        StaticsOp::ToastCreateNotifier => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let app_id = ctx
                .state
                .desktop()
                .app_user_model_id
                .clone()
                .unwrap_or_default();
            let notifier = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_TOAST_NOTIFIER,
                "Windows.UI.Notifications.ToastNotifier",
                Payload::ToastNotifier(app_id),
            )?;
            if notifier == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, notifier)?;
            ctx.finish(S_OK)
        }
        StaticsOp::ToastCreateNotifierWithId => {
            let app_id_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let app_id = read_hstring(&mut *ctx.engine, app_id_arg)?;
            let notifier = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_TOAST_NOTIFIER,
                "Windows.UI.Notifications.ToastNotifier",
                Payload::ToastNotifier(app_id),
            )?;
            if notifier == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, notifier)?;
            ctx.finish(S_OK)
        }
        StaticsOp::ToastGetTemplateContent => {
            let template_type = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let doc_id = ctx.state.winrt().notifications.create_document();
            ctx.state
                .winrt()
                .notifications
                .load_xml(doc_id, toast_template_xml(template_type));
            let doc = alloc_xml_document(&mut *ctx.engine, ctx.state, doc_id)?;
            if doc == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, doc)?;
            ctx.finish(S_OK)
        }
        StaticsOp::ToastHistory => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let history = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_TOAST_NOTIFICATION_HISTORY,
                "Windows.UI.Notifications.ToastNotificationHistory",
                Payload::ToastHistory,
            )?;
            if history == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, history)?;
            ctx.finish(S_OK)
        }
        StaticsOp::ToastCreateNotification => {
            let content_ptr = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let doc_node = match ctx.state.winrt().payload(content_ptr) {
                Some(Payload::XmlNode(id)) => *id,
                _ => return ctx.finish(E_INVALIDARG),
            };
            let toast_id = ctx.state.winrt().notifications.create_toast(doc_node);
            let toast = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_TOAST_NOTIFICATION,
                "Windows.UI.Notifications.ToastNotification",
                Payload::ToastNotification(toast_id),
            )?;
            if toast == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, toast)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── Object slot dispatch ───────────────────────────────────────────────

pub(crate) fn dispatch_object_slot(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    match iface {
        IFACE_XML_DOCUMENT => dispatch_xml_document(ctx, slot),
        IFACE_XML_DOCUMENT_IO => dispatch_xml_document_io(ctx, slot),
        IFACE_XML_NODE => dispatch_xml_node(ctx, slot),
        IFACE_XML_NODE_SERIALIZER => dispatch_xml_node_serializer(ctx, slot),
        IFACE_XML_NODE_SELECTOR => dispatch_xml_node_selector(ctx, slot),
        IFACE_XML_ELEMENT => dispatch_xml_element(ctx, slot),
        IFACE_XML_ATTRIBUTE => dispatch_xml_attribute(ctx, slot),
        IFACE_XML_TEXT => dispatch_xml_text(ctx, slot),
        IFACE_XML_NODE_LIST => dispatch_xml_node_list(ctx, slot),
        IFACE_XML_NAMED_NODE_MAP => dispatch_xml_named_node_map(ctx, slot),
        IFACE_TOAST_NOTIFIER => dispatch_toast_notifier(ctx, slot),
        IFACE_TOAST_NOTIFICATION => dispatch_toast_notification(ctx, slot),
        IFACE_TOAST_NOTIFICATION2 => dispatch_toast_notification2(ctx, slot),
        IFACE_TOAST_NOTIFICATION_HISTORY => dispatch_toast_history(ctx, slot),
        IFACE_TOAST_NOTIFICATION_HISTORY2 => dispatch_toast_history2(ctx, slot),
        _ => ctx.finish(E_NOINTERFACE),
    }
}

fn xml_node_id(ctx: &mut HandlerContext<'_>, obj: u64) -> Option<XmlNodeId> {
    match ctx.state.winrt().payload(obj) {
        Some(Payload::XmlNode(id)) => Some(*id),
        _ => None,
    }
}

/// `IXmlDocument` (slots 6..=22).
fn dispatch_xml_document(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(doc_id) = xml_node_id(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 8: get_DocumentElement(IXmlElement **out)
        8 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(root_id) = ctx.state.winrt().notifications.document_element(doc_id) else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(S_OK);
            };
            let elem = alloc_xml_node_as(&mut *ctx.engine, ctx.state, root_id, IFACE_XML_ELEMENT)?;
            if elem == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, elem)?;
            ctx.finish(S_OK)
        }
        // 9: CreateElement(HSTRING tagName, IXmlElement **out)
        9 => {
            let tag_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let tag = read_hstring(&mut *ctx.engine, tag_arg)?;
            let id = ctx.state.winrt().notifications.create_element(doc_id, tag);
            let elem = alloc_xml_node_as(&mut *ctx.engine, ctx.state, id, IFACE_XML_ELEMENT)?;
            if elem == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, elem)?;
            ctx.finish(S_OK)
        }
        // 11: CreateTextNode(HSTRING data, IXmlText **out)
        11 => {
            let text_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let data = read_hstring(&mut *ctx.engine, text_arg)?;
            let id = ctx.state.winrt().notifications.create_text(doc_id, data);
            let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, id, IFACE_XML_TEXT)?;
            if obj == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, obj)?;
            ctx.finish(S_OK)
        }
        // 14: CreateAttribute(HSTRING name, IXmlAttribute **out)
        14 => {
            let name_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            let id = ctx
                .state
                .winrt()
                .notifications
                .create_attribute(doc_id, name, String::new());
            let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, id, IFACE_XML_ATTRIBUTE)?;
            if obj == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, obj)?;
            ctx.finish(S_OK)
        }
        // 16: GetElementsByTagName(HSTRING tagName, IXmlNodeList **out)
        16 => {
            let tag_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let tag = read_hstring(&mut *ctx.engine, tag_arg)?;
            let nodes = ctx
                .state
                .winrt()
                .notifications
                .elements_by_tag(doc_id, &tag);
            let list = alloc_xml_node_list(&mut *ctx.engine, ctx.state, nodes)?;
            if list == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, list)?;
            ctx.finish(S_OK)
        }
        // 18: get_DocumentUri(HSTRING *out)
        18 => {
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, "")
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IXmlDocumentIO` (slots 6..=8).
fn dispatch_xml_document_io(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(doc_id) = xml_node_id(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 6: LoadXml(HSTRING xml), 7: LoadXmlWithSettings(HSTRING xml, IXmlLoadSettings *)
        6 | 7 => {
            let xml_arg = arg(ctx, 1)?;
            let xml = read_hstring(&mut *ctx.engine, xml_arg)?;
            if ctx.state.winrt().notifications.load_xml(doc_id, &xml) {
                ctx.finish(S_OK)
            } else {
                ctx.finish(E_INVALIDARG)
            }
        }
        // 8: SaveToFileAsync(IStorageFile *, IAsyncAction **out)
        8 => {
            let out = arg(ctx, 2)?;
            action_result_at(ctx, out, Ok(()))
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IXmlNode` (slots 6..=28).
fn dispatch_xml_node(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(node_id) = xml_node_id(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 6: get_NodeValue(IInspectable **out)
        6 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let val = match ctx
                .state
                .winrt()
                .notifications
                .node(node_id)
                .map(|n| &n.kind)
            {
                Some(XmlNodeKind::Text(s)) | Some(XmlNodeKind::Attribute { value: s, .. }) => {
                    Some(s.clone())
                }
                _ => None,
            };
            let Some(text) = val else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(S_OK);
            };
            let prop = services::property_object(&mut *ctx.engine, ctx.state, Value::Str(text))?;
            if prop == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, prop)?;
            ctx.finish(S_OK)
        }
        // 7: put_NodeValue(IInspectable *value)
        7 => {
            let val_ptr = arg(ctx, 1)?;
            let text = match ctx.state.winrt().payload(val_ptr) {
                Some(Payload::Property(Value::Str(s))) => s.clone(),
                _ => String::new(),
            };
            if let Some(node) = ctx.state.winrt().notifications.xml_nodes.get_mut(&node_id) {
                match &mut node.kind {
                    XmlNodeKind::Text(s) => *s = text,
                    XmlNodeKind::Attribute { value, .. } => *value = text,
                    _ => {}
                }
            }
            ctx.finish(S_OK)
        }
        // 8: get_NodeType(NodeType *out)
        8 => {
            let out = arg(ctx, 1)?;
            let kind = match ctx
                .state
                .winrt()
                .notifications
                .node(node_id)
                .map(|n| &n.kind)
            {
                Some(XmlNodeKind::Element { .. }) => 1,
                Some(XmlNodeKind::Attribute { .. }) => 2,
                Some(XmlNodeKind::Text(_)) => 3,
                Some(XmlNodeKind::Document) => 9,
                None => 0,
            };
            write_u32_out(ctx, out, kind)
        }
        // 9: get_NodeName(HSTRING *out)
        9 => {
            let out = arg(ctx, 1)?;
            let name = match ctx
                .state
                .winrt()
                .notifications
                .node(node_id)
                .map(|n| &n.kind)
            {
                Some(XmlNodeKind::Document) => "#document".to_owned(),
                Some(XmlNodeKind::Element { tag, .. }) => tag.clone(),
                Some(XmlNodeKind::Text(_)) => "#text".to_owned(),
                Some(XmlNodeKind::Attribute { name, .. }) => name.clone(),
                None => String::new(),
            };
            hstring_out(ctx, out, &name)
        }
        // 10: get_ParentNode(IXmlNode **out)
        10 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(parent_id) = ctx
                .state
                .winrt()
                .notifications
                .node(node_id)
                .and_then(|n| n.parent)
            else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(S_OK);
            };
            let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, parent_id, IFACE_XML_NODE)?;
            if obj == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, obj)?;
            ctx.finish(S_OK)
        }
        // 11: get_ChildNodes(IXmlNodeList **out)
        11 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let children = ctx
                .state
                .winrt()
                .notifications
                .node(node_id)
                .map(|n| n.children.clone())
                .unwrap_or_default();
            let list = alloc_xml_node_list(&mut *ctx.engine, ctx.state, children)?;
            if list == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, list)?;
            ctx.finish(S_OK)
        }
        // 12: get_FirstChild, 13: get_LastChild
        12 | 13 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let child_id = ctx.state.winrt().notifications.node(node_id).and_then(|n| {
                if slot == 12 {
                    n.children.first().copied()
                } else {
                    n.children.last().copied()
                }
            });
            let Some(child_id) = child_id else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(S_OK);
            };
            let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, child_id, IFACE_XML_NODE)?;
            if obj == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, obj)?;
            ctx.finish(S_OK)
        }
        // 16: get_Attributes(IXmlNamedNodeMap **out)
        16 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let is_elem = matches!(
                ctx.state
                    .winrt()
                    .notifications
                    .node(node_id)
                    .map(|n| &n.kind),
                Some(XmlNodeKind::Element { .. })
            );
            if !is_elem {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(S_OK);
            }
            let map = alloc_xml_named_node_map(&mut *ctx.engine, ctx.state, node_id)?;
            if map == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, map)?;
            ctx.finish(S_OK)
        }
        // 17: HasChildNodes(BOOLEAN *out)
        17 => {
            let out = arg(ctx, 1)?;
            let has = ctx
                .state
                .winrt()
                .notifications
                .node(node_id)
                .is_some_and(|n| !n.children.is_empty());
            write_bool_out(ctx, out, has)
        }
        // 18: get_OwnerDocument(IXmlDocument **out)
        18 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(doc_id) = ctx
                .state
                .winrt()
                .notifications
                .node(node_id)
                .map(|n| n.owner_doc)
            else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(S_OK);
            };
            let doc = alloc_xml_document(&mut *ctx.engine, ctx.state, doc_id)?;
            if doc == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, doc)?;
            ctx.finish(S_OK)
        }
        // 21: RemoveChild(IXmlNode *child, IXmlNode **removed)
        21 => {
            let child_ptr = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            let Some(child_id) = xml_node_id(ctx, child_ptr) else {
                return ctx.finish(E_INVALIDARG);
            };
            ctx.state
                .winrt()
                .notifications
                .remove_child(node_id, child_id);
            if out != 0 {
                let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, child_id, IFACE_XML_NODE)?;
                write_u64(&mut *ctx.engine, out, obj)?;
            }
            ctx.finish(S_OK)
        }
        // 22: AppendChild(IXmlNode *newChild, IXmlNode **appended)
        22 => {
            let child_ptr = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            let Some(child_id) = xml_node_id(ctx, child_ptr) else {
                return ctx.finish(E_INVALIDARG);
            };
            ctx.state
                .winrt()
                .notifications
                .append_child(node_id, child_id);
            if out != 0 {
                let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, child_id, IFACE_XML_NODE)?;
                write_u64(&mut *ctx.engine, out, obj)?;
            }
            ctx.finish(S_OK)
        }
        // 27: Normalize()
        27 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IXmlNodeSerializer` (slots 6..=8).
fn dispatch_xml_node_serializer(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(node_id) = xml_node_id(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 6: GetXml(HSTRING *out)
        6 => {
            let out = arg(ctx, 1)?;
            let xml = ctx.state.winrt().notifications.serialize_xml(node_id);
            hstring_out(ctx, out, &xml)
        }
        // 7: get_InnerText(HSTRING *out)
        7 => {
            let out = arg(ctx, 1)?;
            let text = ctx.state.winrt().notifications.inner_text(node_id);
            hstring_out(ctx, out, &text)
        }
        // 8: put_InnerText(HSTRING value)
        8 => {
            let text_arg = arg(ctx, 1)?;
            let text = read_hstring(&mut *ctx.engine, text_arg)?;
            let owner_doc = ctx
                .state
                .winrt()
                .notifications
                .node(node_id)
                .map_or(node_id, |n| n.owner_doc);
            if let Some(node) = ctx.state.winrt().notifications.xml_nodes.get_mut(&node_id) {
                match &mut node.kind {
                    XmlNodeKind::Text(s) => {
                        *s = text;
                        return ctx.finish(S_OK);
                    }
                    XmlNodeKind::Attribute { value, .. } => {
                        *value = text;
                        return ctx.finish(S_OK);
                    }
                    _ => node.children.clear(),
                }
            }
            let text_id = ctx.state.winrt().notifications.create_text(owner_doc, text);
            ctx.state
                .winrt()
                .notifications
                .append_child(node_id, text_id);
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IXmlNodeSelector` (slots 6..=9).
fn dispatch_xml_node_selector(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(node_id) = xml_node_id(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 6: SelectSingleNode(xpath, out), 8: SelectSingleNodeNS(xpath, ns, out)
        6 | 8 => {
            let xpath_arg = arg(ctx, 1)?;
            let out = arg(ctx, if slot == 6 { 2 } else { 3 })?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let xpath = read_hstring(&mut *ctx.engine, xpath_arg)?;
            let matches = ctx
                .state
                .winrt()
                .notifications
                .select_nodes(node_id, &xpath);
            let Some(&first) = matches.first() else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(S_OK);
            };
            let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, first, IFACE_XML_NODE)?;
            if obj == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, obj)?;
            ctx.finish(S_OK)
        }
        // 7: SelectNodes(xpath, out), 9: SelectNodesNS(xpath, ns, out)
        7 | 9 => {
            let xpath_arg = arg(ctx, 1)?;
            let out = arg(ctx, if slot == 7 { 2 } else { 3 })?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let xpath = read_hstring(&mut *ctx.engine, xpath_arg)?;
            let matches = ctx
                .state
                .winrt()
                .notifications
                .select_nodes(node_id, &xpath);
            let list = alloc_xml_node_list(&mut *ctx.engine, ctx.state, matches)?;
            if list == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, list)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IXmlElement` (slots 6..=18).
fn dispatch_xml_element(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(elem_id) = xml_node_id(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 6: get_TagName(HSTRING *out)
        6 => {
            let out = arg(ctx, 1)?;
            let tag = match ctx
                .state
                .winrt()
                .notifications
                .node(elem_id)
                .map(|n| &n.kind)
            {
                Some(XmlNodeKind::Element { tag, .. }) => tag.clone(),
                _ => String::new(),
            };
            hstring_out(ctx, out, &tag)
        }
        // 7: GetAttribute(HSTRING name, HSTRING *out)
        7 => {
            let name_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            let value = ctx
                .state
                .winrt()
                .notifications
                .find_attribute(elem_id, &name)
                .and_then(|id| ctx.state.winrt().notifications.node(id))
                .and_then(|n| match &n.kind {
                    XmlNodeKind::Attribute { value, .. } => Some(value.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            hstring_out(ctx, out, &value)
        }
        // 8: SetAttribute(HSTRING name, HSTRING value)
        8 => {
            let name_arg = arg(ctx, 1)?;
            let val_arg = arg(ctx, 2)?;
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            let value = read_hstring(&mut *ctx.engine, val_arg)?;
            ctx.state
                .winrt()
                .notifications
                .set_attribute(elem_id, &name, &value);
            ctx.finish(S_OK)
        }
        // 9: RemoveAttribute(HSTRING name)
        9 => {
            let name_arg = arg(ctx, 1)?;
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            ctx.state
                .winrt()
                .notifications
                .remove_attribute(elem_id, &name);
            ctx.finish(S_OK)
        }
        // 10: GetAttributeNode(HSTRING name, IXmlAttribute **out)
        10 => {
            let name_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            let Some(attr_id) = ctx
                .state
                .winrt()
                .notifications
                .find_attribute(elem_id, &name)
            else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(S_OK);
            };
            let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, attr_id, IFACE_XML_ATTRIBUTE)?;
            write_u64(&mut *ctx.engine, out, obj)?;
            ctx.finish(S_OK)
        }
        // 11: SetAttributeNode(IXmlAttribute *attr, IXmlAttribute **prev)
        11 => {
            let attr_ptr = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            let Some(attr_id) = xml_node_id(ctx, attr_ptr) else {
                return ctx.finish(E_INVALIDARG);
            };
            let prev = ctx
                .state
                .winrt()
                .notifications
                .set_attribute_node(elem_id, attr_id);
            if out != 0 {
                let prev_obj = match prev {
                    Some(id) => {
                        alloc_xml_node_as(&mut *ctx.engine, ctx.state, id, IFACE_XML_ATTRIBUTE)?
                    }
                    None => 0,
                };
                write_u64(&mut *ctx.engine, out, prev_obj)?;
            }
            ctx.finish(S_OK)
        }
        // 13: GetElementsByTagName(HSTRING tagName, IXmlNodeList **out)
        13 => {
            let tag_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let tag = read_hstring(&mut *ctx.engine, tag_arg)?;
            let nodes = ctx
                .state
                .winrt()
                .notifications
                .elements_by_tag(elem_id, &tag);
            let list = alloc_xml_node_list(&mut *ctx.engine, ctx.state, nodes)?;
            if list == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, list)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IXmlAttribute` (slots 6..=9).
fn dispatch_xml_attribute(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(attr_id) = xml_node_id(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 6: get_Name(HSTRING *out)
        6 => {
            let out = arg(ctx, 1)?;
            let name = match ctx
                .state
                .winrt()
                .notifications
                .node(attr_id)
                .map(|n| &n.kind)
            {
                Some(XmlNodeKind::Attribute { name, .. }) => name.clone(),
                _ => String::new(),
            };
            hstring_out(ctx, out, &name)
        }
        // 7: get_Specified(BOOLEAN *out)
        7 => {
            let out = arg(ctx, 1)?;
            write_bool_out(ctx, out, true)
        }
        // 8: get_Value(HSTRING *out)
        8 => {
            let out = arg(ctx, 1)?;
            let val = match ctx
                .state
                .winrt()
                .notifications
                .node(attr_id)
                .map(|n| &n.kind)
            {
                Some(XmlNodeKind::Attribute { value, .. }) => value.clone(),
                _ => String::new(),
            };
            hstring_out(ctx, out, &val)
        }
        // 9: put_Value(HSTRING value)
        9 => {
            let val_arg = arg(ctx, 1)?;
            let val = read_hstring(&mut *ctx.engine, val_arg)?;
            if let Some(node) = ctx.state.winrt().notifications.xml_nodes.get_mut(&attr_id)
                && let XmlNodeKind::Attribute { value, .. } = &mut node.kind
            {
                *value = val;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IXmlText` (slot 6: `SplitText`).
fn dispatch_xml_text(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    if slot != 6 {
        return ctx.finish(E_NOTIMPL);
    }
    let out = arg(ctx, 2)?;
    if out != 0 {
        write_u64(&mut *ctx.engine, out, 0)?;
    }
    ctx.finish(E_NOTIMPL)
}

/// `IXmlNodeList` (slots 6..=7: `get_Length`, `Item`).
fn dispatch_xml_node_list(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::XmlNodeList(nodes)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let nodes = nodes.clone();
    match slot {
        // 6: get_Length(UINT32 *out)
        6 => {
            let out = arg(ctx, 1)?;
            write_u32_out(ctx, out, u32::try_from(nodes.len()).unwrap_or(u32::MAX))
        }
        // 7: Item(UINT32 index, IXmlNode **out)
        7 => {
            let index = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(&node_id) = usize::try_from(index).ok().and_then(|i| nodes.get(i)) else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(E_BOUNDS);
            };
            let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, node_id, IFACE_XML_NODE)?;
            if obj == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, obj)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IXmlNamedNodeMap` (slots 6..=13).
fn dispatch_xml_named_node_map(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::XmlNamedNodeMap(elem_id)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let elem_id = *elem_id;
    let attrs = match ctx
        .state
        .winrt()
        .notifications
        .node(elem_id)
        .map(|n| &n.kind)
    {
        Some(XmlNodeKind::Element { attributes, .. }) => attributes.clone(),
        _ => Vec::new(),
    };
    match slot {
        // 6: get_Length(UINT32 *out)
        6 => {
            let out = arg(ctx, 1)?;
            write_u32_out(ctx, out, u32::try_from(attrs.len()).unwrap_or(u32::MAX))
        }
        // 7: Item(UINT32 index, IXmlNode **out)
        7 => {
            let index = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(&attr_id) = usize::try_from(index).ok().and_then(|i| attrs.get(i)) else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(E_BOUNDS);
            };
            let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, attr_id, IFACE_XML_NODE)?;
            write_u64(&mut *ctx.engine, out, obj)?;
            ctx.finish(S_OK)
        }
        // 8: GetNamedItem(HSTRING name, IXmlNode **out)
        8 => {
            let name_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            let Some(attr_id) = ctx
                .state
                .winrt()
                .notifications
                .find_attribute(elem_id, &name)
            else {
                write_u64(&mut *ctx.engine, out, 0)?;
                return ctx.finish(S_OK);
            };
            let obj = alloc_xml_node_as(&mut *ctx.engine, ctx.state, attr_id, IFACE_XML_NODE)?;
            write_u64(&mut *ctx.engine, out, obj)?;
            ctx.finish(S_OK)
        }
        // 9: SetNamedItem(IXmlNode *node, IXmlNode **prev)
        9 => {
            let node_ptr = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            let Some(attr_id) = xml_node_id(ctx, node_ptr) else {
                return ctx.finish(E_INVALIDARG);
            };
            let prev = ctx
                .state
                .winrt()
                .notifications
                .set_attribute_node(elem_id, attr_id);
            if out != 0 {
                let prev_obj = match prev {
                    Some(id) => alloc_xml_node_as(&mut *ctx.engine, ctx.state, id, IFACE_XML_NODE)?,
                    None => 0,
                };
                write_u64(&mut *ctx.engine, out, prev_obj)?;
            }
            ctx.finish(S_OK)
        }
        // 10: RemoveNamedItem(HSTRING name, IXmlNode **prev)
        10 => {
            let name_arg = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            let prev = ctx
                .state
                .winrt()
                .notifications
                .remove_attribute(elem_id, &name);
            if out != 0 {
                let prev_obj = match prev {
                    Some(id) => alloc_xml_node_as(&mut *ctx.engine, ctx.state, id, IFACE_XML_NODE)?,
                    None => 0,
                };
                write_u64(&mut *ctx.engine, out, prev_obj)?;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IToastNotifier` (slots 6..=11).
fn dispatch_toast_notifier(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let app_id = match ctx.state.winrt().payload(this) {
        Some(Payload::ToastNotifier(id)) => id.clone(),
        _ => return ctx.finish(E_NOINTERFACE),
    };
    match slot {
        // 6: Show(IToastNotification *notification)
        6 => {
            let toast_ptr = arg(ctx, 1)?;
            let Some(Payload::ToastNotification(toast_id)) = ctx.state.winrt().payload(toast_ptr)
            else {
                return ctx.finish(E_INVALIDARG);
            };
            let toast_id = *toast_id;
            let (title, body, suppress) = {
                let notifications = &mut ctx.state.winrt().notifications;
                let Some(record) = notifications.toast_mut(toast_id) else {
                    return ctx.finish(E_INVALIDARG);
                };
                record.shown = true;
                record.app_id = app_id;
                let doc_id = record.doc_node;
                let suppress = record.suppress_popup;
                let (title, body) = notifications.extract_toast_title_and_body(doc_id);
                (title, body, suppress)
            };
            if !suppress && (!title.is_empty() || !body.is_empty()) {
                crate::desktop::notify_toast(ctx.state, title, body);
            }
            ctx.finish(S_OK)
        }
        // 7: Hide(IToastNotification *notification)
        7 => {
            let toast_ptr = arg(ctx, 1)?;
            if let Some(Payload::ToastNotification(toast_id)) = ctx.state.winrt().payload(toast_ptr)
            {
                let toast_id = *toast_id;
                if let Some(record) = ctx.state.winrt().notifications.toast_mut(toast_id) {
                    record.shown = false;
                }
            }
            ctx.finish(S_OK)
        }
        // 8: get_Setting(NotificationSetting *out) — 0 = NotificationSetting::Enabled
        8 => {
            let out = arg(ctx, 1)?;
            write_u32_out(ctx, out, 0)
        }
        // 9: AddToSchedule, 10: RemoveFromSchedule
        9 | 10 => ctx.finish(S_OK),
        // 11: GetScheduledToastNotifications(IVectorView **out)
        11 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let vec = services::vector_object(&mut *ctx.engine, ctx.state, Vec::new())?;
            if vec == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, vec)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IToastNotification` (slots 6..=14).
fn dispatch_toast_notification(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::ToastNotification(toast_id)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let toast_id = *toast_id;
    match slot {
        // 6: get_Content(IXmlDocument **out)
        6 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(doc_id) = ctx
                .state
                .winrt()
                .notifications
                .toast(toast_id)
                .map(|t| t.doc_node)
            else {
                return ctx.finish(E_INVALIDARG);
            };
            let doc = alloc_xml_document(&mut *ctx.engine, ctx.state, doc_id)?;
            if doc == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, doc)?;
            ctx.finish(S_OK)
        }
        // 7: put_ExpirationTime
        7 => ctx.finish(S_OK),
        // 8: get_ExpirationTime
        8 => {
            let out = arg(ctx, 1)?;
            write_u64_out(ctx, out, 0)
        }
        // 9: add_Dismissed, 11: add_Activated, 13: add_Failed
        9 | 11 | 13 => {
            let token_out = arg(ctx, 2)?;
            let token = ctx.state.winrt().notifications.next_token();
            write_u64_out(ctx, token_out, token)
        }
        // 10: remove_Dismissed, 12: remove_Activated, 14: remove_Failed
        10 | 12 | 14 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IToastNotification2` (slots 6..=11).
fn dispatch_toast_notification2(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::ToastNotification(toast_id)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let toast_id = *toast_id;
    match slot {
        // 6: put_Tag
        6 => {
            let val_arg = arg(ctx, 1)?;
            let val = read_hstring(&mut *ctx.engine, val_arg)?;
            if let Some(t) = ctx.state.winrt().notifications.toast_mut(toast_id) {
                t.tag = val;
            }
            ctx.finish(S_OK)
        }
        // 7: get_Tag
        7 => {
            let out = arg(ctx, 1)?;
            let val = ctx
                .state
                .winrt()
                .notifications
                .toast(toast_id)
                .map(|t| t.tag.clone())
                .unwrap_or_default();
            hstring_out(ctx, out, &val)
        }
        // 8: put_Group
        8 => {
            let val_arg = arg(ctx, 1)?;
            let val = read_hstring(&mut *ctx.engine, val_arg)?;
            if let Some(t) = ctx.state.winrt().notifications.toast_mut(toast_id) {
                t.group = val;
            }
            ctx.finish(S_OK)
        }
        // 9: get_Group
        9 => {
            let out = arg(ctx, 1)?;
            let val = ctx
                .state
                .winrt()
                .notifications
                .toast(toast_id)
                .map(|t| t.group.clone())
                .unwrap_or_default();
            hstring_out(ctx, out, &val)
        }
        // 10: put_SuppressPopup
        10 => {
            let suppress = arg_u32(ctx, 1)? != 0;
            if let Some(t) = ctx.state.winrt().notifications.toast_mut(toast_id) {
                t.suppress_popup = suppress;
            }
            ctx.finish(S_OK)
        }
        // 11: get_SuppressPopup
        11 => {
            let out = arg(ctx, 1)?;
            let suppress = ctx
                .state
                .winrt()
                .notifications
                .toast(toast_id)
                .is_some_and(|t| t.suppress_popup);
            write_bool_out(ctx, out, suppress)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IToastNotificationHistory` (slots 6..=12).
fn dispatch_toast_history(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    match slot {
        // 6: RemoveGroup(group), 7: RemoveGroupWithId(group, appId)
        6 | 7 => {
            let group_arg = arg(ctx, 1)?;
            let group = read_hstring(&mut *ctx.engine, group_arg)?;
            for record in ctx.state.winrt().notifications.toasts.values_mut() {
                if record.group == group {
                    record.shown = false;
                }
            }
            ctx.finish(S_OK)
        }
        // 8: RemoveGroupedTagWithId(tag, group, appId), 9: RemoveGroupedTag(tag, group)
        8 | 9 => {
            let tag_arg = arg(ctx, 1)?;
            let group_arg = arg(ctx, 2)?;
            let tag = read_hstring(&mut *ctx.engine, tag_arg)?;
            let group = read_hstring(&mut *ctx.engine, group_arg)?;
            for record in ctx.state.winrt().notifications.toasts.values_mut() {
                if record.tag == tag && record.group == group {
                    record.shown = false;
                }
            }
            ctx.finish(S_OK)
        }
        // 10: Remove(tag)
        10 => {
            let tag_arg = arg(ctx, 1)?;
            let tag = read_hstring(&mut *ctx.engine, tag_arg)?;
            for record in ctx.state.winrt().notifications.toasts.values_mut() {
                if record.tag == tag {
                    record.shown = false;
                }
            }
            ctx.finish(S_OK)
        }
        // 11: Clear(), 12: ClearWithId(appId)
        11 | 12 => {
            for record in ctx.state.winrt().notifications.toasts.values_mut() {
                record.shown = false;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IToastNotificationHistory2` (slots 6..=7: `GetHistory`, `GetHistoryWithId`).
fn dispatch_toast_history2(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let out = match slot {
        6 => arg(ctx, 1)?,
        7 => arg(ctx, 2)?,
        _ => return ctx.finish(E_NOTIMPL),
    };
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let shown_ids: Vec<ToastId> = ctx
        .state
        .winrt()
        .notifications
        .toasts
        .iter()
        .filter_map(|(&id, rec)| rec.shown.then_some(id))
        .collect();
    let mut items = Vec::with_capacity(shown_ids.len());
    for id in shown_ids {
        let obj = alloc_object(
            &mut *ctx.engine,
            ctx.state,
            IFACE_TOAST_NOTIFICATION,
            "Windows.UI.Notifications.ToastNotification",
            Payload::ToastNotification(id),
        )?;
        if obj == 0 {
            return ctx.finish(E_OUTOFMEMORY);
        }
        items.push(Value::Object(obj));
    }
    let vec = services::vector_object(&mut *ctx.engine, ctx.state, items)?;
    if vec == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, vec)?;
    ctx.finish(S_OK)
}
