/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, expect(crown::unrooted_must_root))]

use std::cell::Cell;
use std::io;

use html5ever::buffer_queue::BufferQueue;
use html5ever::serialize::TraversalScope::IncludeNode;
use html5ever::serialize::{AttrRef, Serialize, Serializer, TraversalScope};
use html5ever::tokenizer::{Tokenizer as HtmlTokenizer, TokenizerOpts};
use html5ever::tree_builder::{QuirksMode as HTML5EverQuirksMode, TreeBuilder, TreeBuilderOpts};
use html5ever::{Namespace, QualName, local_name, ns};
use markup5ever::TokenizerResult;
use script_bindings::script_runtime::temp_cx;
use script_bindings::trace::CustomTraceable;
use servo_url::ServoUrl;
use style::attr::AttrValue;
use style::context::QuirksMode as StyleContextQuirksMode;
use xml5ever::LocalName;

use crate::dom::bindings::codegen::Bindings::HTMLTemplateElementBinding::HTMLTemplateElementMethods;
use crate::dom::bindings::codegen::Bindings::ShadowRootBinding::ShadowRootMode;
use crate::dom::bindings::codegen::GenericBindings::ShadowRootBinding::ShadowRoot_Binding::ShadowRootMethods;
use crate::dom::bindings::inheritance::{Castable, CharacterDataTypeId, NodeTypeId};
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::documenttype::DocumentType;
use crate::dom::element::Element;
use crate::dom::html::htmlscriptelement::HTMLScriptElement;
use crate::dom::html::htmltemplateelement::HTMLTemplateElement;
use crate::dom::node::Node;
use crate::dom::processinginstruction::ProcessingInstruction;
use crate::dom::servoparser::{ParsingAlgorithm, Sink};
use crate::dom::shadowroot::ShadowRoot;

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Tokenizer {
    #[ignore_malloc_size_of = "Defined in html5ever"]
    inner: HtmlTokenizer<TreeBuilder<Dom<Node>, Sink>>,
}

impl Tokenizer {
    pub(crate) fn new(
        document: &Document,
        url: ServoUrl,
        fragment_context: Option<super::FragmentContext>,
        parsing_algorithm: ParsingAlgorithm,
    ) -> Self {
        let custom_element_reaction_stack = document.custom_element_reaction_stack();
        let sink = Sink {
            base_url: url,
            document: Dom::from_ref(document),
            current_line: Cell::new(1),
            script: Default::default(),
            parsing_algorithm,
            custom_element_reaction_stack,
        };

        let quirks_mode = match document.quirks_mode() {
            StyleContextQuirksMode::Quirks => HTML5EverQuirksMode::Quirks,
            StyleContextQuirksMode::LimitedQuirks => HTML5EverQuirksMode::LimitedQuirks,
            StyleContextQuirksMode::NoQuirks => HTML5EverQuirksMode::NoQuirks,
        };

        let options = TreeBuilderOpts {
            scripting_enabled: document.scripting_enabled(),
            iframe_srcdoc: document.url().as_str() == "about:srcdoc",
            quirks_mode,
            ..Default::default()
        };

        let inner = if let Some(fragment_context) = fragment_context {
            let tree_builder = TreeBuilder::new_for_fragment(
                sink,
                Dom::from_ref(fragment_context.context_elem),
                fragment_context.form_elem.map(Dom::from_ref),
                options,
            );

            let tokenizer_options = TokenizerOpts {
                initial_state: Some(tree_builder.tokenizer_state_for_context_elem(
                    fragment_context.context_element_allows_scripting,
                )),
                ..Default::default()
            };

            HtmlTokenizer::new(tree_builder, tokenizer_options)
        } else {
            HtmlTokenizer::new(TreeBuilder::new(sink, options), Default::default())
        };

        Tokenizer { inner }
    }

    pub(crate) fn feed(&self, input: &BufferQueue) -> TokenizerResult<DomRoot<HTMLScriptElement>> {
        match self.inner.feed(input) {
            TokenizerResult::Done => TokenizerResult::Done,
            TokenizerResult::Script(script) => {
                TokenizerResult::Script(DomRoot::from_ref(script.downcast().unwrap()))
            },
            TokenizerResult::EncodingIndicator(encoding) => {
                TokenizerResult::EncodingIndicator(encoding)
            },
        }
    }

    pub(crate) fn end(&self) {
        self.inner.end();
    }

    pub(crate) fn url(&self) -> &ServoUrl {
        &self.inner.sink.sink.base_url
    }

    pub(crate) fn set_plaintext_state(&self) {
        self.inner.set_plaintext_state();
    }

    pub(crate) fn get_current_line(&self) -> u32 {
        self.inner.sink.sink.current_line.get() as u32
    }
}

/// <https://html.spec.whatwg.org/multipage/#html-fragment-serialisation-algorithm>
fn start_element<S: Serializer>(element: &Element, serializer: &mut S) -> io::Result<()> {
    let name = QualName::new(
        None,
        element.namespace().clone(),
        element.local_name().clone(),
    );

    let mut attributes = vec![];

    // The "is" value of an element is treated as if it was an attribute and it is serialized before all
    // other attributes. If the element already has an "is" attribute then the "is" value is ignored.
    if !element.has_attribute(&LocalName::from("is")) &&
        let Some(is_value) = element.get_is()
    {
        let qualified_name = QualName::new(None, ns!(), LocalName::from("is"));

        attributes.push((qualified_name, AttrValue::String(is_value.to_string())));
    }

    // Collect all the "normal" attributes
    attributes.extend(element.attrs().borrow().iter().map(|attr| {
        let qname = QualName::new(None, attr.namespace().clone(), attr.local_name().clone());
        let value = attr.value().clone();
        (qname, value)
    }));

    let attr_refs = attributes.iter().map(|(qname, value)| {
        let ar: AttrRef = (qname, &**value);
        ar
    });
    serializer.start_elem(name, attr_refs)?;
    Ok(())
}

enum SerializationCommand {
    OpenElement(DomRoot<Element>),
    CloseElement(QualName),
    SerializeNonelement(DomRoot<Node>),
    SerializeShadowRoot(DomRoot<ShadowRoot>),
}

struct SerializationIterator {
    stack: Vec<SerializationCommand>,

    /// Whether or not shadow roots should be serialized
    serialize_shadow_roots: bool,

    /// List of shadow root objects that should be serialized
    shadow_roots: Vec<DomRoot<ShadowRoot>>,
}

impl SerializationIterator {
    fn new(
        cx: &mut js::context::JSContext,
        node: &Node,
        skip_first: bool,
        serialize_shadow_roots: bool,
        shadow_roots: Vec<DomRoot<ShadowRoot>>,
    ) -> SerializationIterator {
        let mut ret = SerializationIterator {
            stack: vec![],
            serialize_shadow_roots,
            shadow_roots,
        };
        if skip_first || node.is::<DocumentFragment>() || node.is::<Document>() {
            ret.handle_node_contents(cx, node);
        } else {
            ret.push_node(node);
        }
        ret
    }

    fn handle_node_contents(&mut self, cx: &mut js::context::JSContext, node: &Node) {
        if node.downcast::<Element>().is_some_and(Element::is_void) {
            return;
        }

        if let Some(template_element) = node.downcast::<HTMLTemplateElement>() {
            for child in template_element.Content(cx).upcast::<Node>().rev_children() {
                self.push_node(&child);
            }
        } else {
            for child in node.rev_children() {
                self.push_node(&child);
            }
        }

        if let Some(shadow_root) = node.downcast::<Element>().and_then(Element::shadow_root) {
            let should_be_serialized = (self.serialize_shadow_roots && shadow_root.Serializable()) ||
                self.shadow_roots.contains(&shadow_root);
            if !shadow_root.is_user_agent_widget() && should_be_serialized {
                self.stack
                    .push(SerializationCommand::SerializeShadowRoot(shadow_root));
            }
        }
    }

    fn push_node(&mut self, node: &Node) {
        let Some(element) = node.downcast::<Element>() else {
            self.stack.push(SerializationCommand::SerializeNonelement(
                DomRoot::from_ref(node),
            ));
            return;
        };

        self.stack
            .push(SerializationCommand::OpenElement(DomRoot::from_ref(
                element,
            )));
    }
}

impl Iterator for SerializationIterator {
    type Item = SerializationCommand;

    #[expect(unsafe_code)]
    fn next(&mut self) -> Option<SerializationCommand> {
        // TODO: https://github.com/servo/servo/issues/42839
        let mut cx = unsafe { temp_cx() };
        let cx = &mut cx;
        let res = self.stack.pop()?;

        match &res {
            SerializationCommand::OpenElement(element) => {
                let name = QualName::new(
                    None,
                    element.namespace().clone(),
                    element.local_name().clone(),
                );
                self.stack.push(SerializationCommand::CloseElement(name));
                self.handle_node_contents(cx, element.upcast());
            },
            SerializationCommand::SerializeShadowRoot(shadow_root) => {
                self.stack
                    .push(SerializationCommand::CloseElement(QualName::new(
                        None,
                        ns!(),
                        local_name!("template"),
                    )));
                self.handle_node_contents(cx, shadow_root.upcast());
            },
            _ => {},
        }

        Some(res)
    }
}

/// <https://html.spec.whatwg.org/multipage/#html-fragment-serialisation-algorithm>
pub(crate) fn serialize_html_fragment<S: Serializer>(
    cx: &mut js::context::JSContext,
    node: &Node,
    serializer: &mut S,
    traversal_scope: TraversalScope,
    serialize_shadow_roots: bool,
    shadow_roots: Vec<DomRoot<ShadowRoot>>,
) -> io::Result<()> {
    let iter = SerializationIterator::new(
        cx,
        node,
        traversal_scope != IncludeNode,
        serialize_shadow_roots,
        shadow_roots,
    );

    for cmd in iter {
        match cmd {
            SerializationCommand::OpenElement(n) => {
                start_element(&n, serializer)?;
            },
            SerializationCommand::CloseElement(name) => {
                serializer.end_elem(name)?;
            },
            SerializationCommand::SerializeNonelement(n) => match n.type_id() {
                NodeTypeId::DocumentType => {
                    let doctype = n.downcast::<DocumentType>().unwrap();
                    serializer.write_doctype(&doctype.name().str())?;
                },

                NodeTypeId::CharacterData(CharacterDataTypeId::Text(_)) => {
                    let cdata = n.downcast::<CharacterData>().unwrap();
                    serializer.write_text(&cdata.data())?;
                },

                NodeTypeId::CharacterData(CharacterDataTypeId::Comment) => {
                    let cdata = n.downcast::<CharacterData>().unwrap();
                    serializer.write_comment(&cdata.data())?;
                },

                NodeTypeId::CharacterData(CharacterDataTypeId::ProcessingInstruction) => {
                    let pi = n.downcast::<ProcessingInstruction>().unwrap();
                    let data = pi.upcast::<CharacterData>().data();
                    serializer.write_processing_instruction(&pi.target().str(), &data)?;
                },

                NodeTypeId::DocumentFragment(_) | NodeTypeId::Attr => {},

                NodeTypeId::Document(_) => panic!("Can't serialize Document node itself"),
                NodeTypeId::Element(_) => panic!("Element shouldn't appear here"),
            },
            SerializationCommand::SerializeShadowRoot(shadow_root) => {
                // Shadow roots are serialized as template elements with a fixed set of
                // attributes. Because these template elements don't actually exist in the DOM
                // we have to make up a vector of attributes ourselves.
                let mut attributes = vec![];
                let mut push_attribute = |name, value| {
                    let qualified_name = QualName::new(None, ns!(), LocalName::from(name));
                    attributes.push((qualified_name, value))
                };

                let mode = if shadow_root.Mode() == ShadowRootMode::Open {
                    "open"
                } else {
                    "closed"
                };
                push_attribute("shadowrootmode", mode);

                if shadow_root.DelegatesFocus() {
                    push_attribute("shadowrootdelegatesfocus", "");
                }

                if shadow_root.Serializable() {
                    push_attribute("shadowrootserializable", "");
                }

                if shadow_root.Clonable() {
                    push_attribute("shadowrootclonable", "");
                }

                let name = QualName::new(None, ns!(), local_name!("template"));
                serializer.start_elem(name, attributes.iter().map(|(a, b)| (a, *b)))?;
            },
        }
    }

    Ok(())
}

pub(crate) struct HtmlSerialize<'a> {
    node: &'a Node,
}

impl<'a> HtmlSerialize<'a> {
    pub(crate) fn new(node: &'a Node) -> HtmlSerialize<'a> {
        HtmlSerialize { node }
    }
}

impl Serialize for HtmlSerialize<'_> {
    #[expect(unsafe_code)]
    fn serialize<S>(&self, serializer: &mut S, traversal_scope: TraversalScope) -> io::Result<()>
    where
        S: Serializer,
    {
        // TODO: https://github.com/servo/servo/issues/42839
        let mut cx = unsafe { temp_cx() };
        let cx = &mut cx;
        serialize_html_fragment(cx, self.node, serializer, traversal_scope, false, vec![])
    }
}

/// Partii (MotionMark step 2d): writes the same bytes as `xml5ever::serialize::XmlSerializer`
/// driven by `serialize_html_fragment` (Servo's `Node::xml_serialize`), quirks included, but
/// straight into one `String`: no `QualName` per tag, no copy of every attribute value, no
/// formatter call per character, no namespace map allocations.
///
/// Servo hands xml5ever names without prefixes, so its namespace maps only ever hold the
/// unprefixed entry: one `Option<Namespace>` per open element here. As in xml5ever:
/// - a start tag pushes an empty level, then the element's namespace is looked up from the
///   innermost level that has one, and set on the new level if it differs (written as `xmlns`);
/// - each attribute's namespace is looked up and set the same way, after the `xmlns` was
///   written (so it is never written, but children see it);
/// - an end tag pops its level, then looks up (and maybe sets on the parent) its namespace again;
/// - attribute values escape `&`, `'`, `"`; text escapes `&`, `<`, `>`; comments, processing
///   instructions and doctypes are written raw; attributes are written by local name only.
///
/// `tests/unit/script/xml_serialize.rs` runs both on fuzzed input and compares the bytes.
pub struct FastXmlWriter {
    out: String,
    namespaces: Vec<Option<Namespace>>,
}

impl FastXmlWriter {
    pub fn with_capacity(capacity: usize) -> FastXmlWriter {
        FastXmlWriter {
            out: String::with_capacity(capacity),
            namespaces: Vec::new(),
        }
    }

    pub fn finish(self) -> String {
        self.out
    }

    fn find_or_insert_namespace(&mut self, namespace: &Namespace) {
        if namespace.is_empty() {
            return;
        }
        let found = self
            .namespaces
            .iter()
            .rev()
            .find_map(|level| level.as_ref())
            .is_some_and(|innermost| innermost == namespace);
        if !found && let Some(level) = self.namespaces.last_mut() {
            *level = Some(namespace.clone());
        }
    }

    pub fn start_elem<'a>(
        &mut self,
        namespace: &Namespace,
        local_name: &str,
        attributes: impl Iterator<Item = (&'a Namespace, &'a str, &'a str)>,
    ) {
        self.namespaces.push(None);
        self.out.push('<');
        self.find_or_insert_namespace(namespace);
        self.out.push_str(local_name);
        if let Some(Some(declared)) = self.namespaces.last() {
            self.out.push_str(" xmlns=\"");
            self.out.push_str(declared);
            self.out.push('"');
        }
        for (attribute_namespace, attribute_name, value) in attributes {
            self.out.push(' ');
            self.find_or_insert_namespace(attribute_namespace);
            self.out.push_str(attribute_name);
            self.out.push_str("=\"");
            self.push_escaped(value, true);
            self.out.push('"');
        }
        self.out.push('>');
    }

    pub fn end_elem(&mut self, namespace: &Namespace, local_name: &str) {
        self.namespaces.pop();
        self.out.push_str("</");
        self.find_or_insert_namespace(namespace);
        self.out.push_str(local_name);
        self.out.push('>');
    }

    pub fn write_text(&mut self, text: &str) {
        self.push_escaped(text, false);
    }

    pub fn write_comment(&mut self, text: &str) {
        self.out.push_str("<!--");
        self.out.push_str(text);
        self.out.push_str("-->");
    }

    pub fn write_doctype(&mut self, name: &str) {
        self.out.push_str("<!DOCTYPE ");
        self.out.push_str(name);
        self.out.push('>');
    }

    pub fn write_processing_instruction(&mut self, target: &str, data: &str) {
        self.out.push_str("<?");
        self.out.push_str(target);
        self.out.push(' ');
        self.out.push_str(data);
        self.out.push_str("?>");
    }

    fn push_escaped(&mut self, text: &str, attribute_mode: bool) {
        let bytes = text.as_bytes();
        let mut start = 0;
        for (index, byte) in bytes.iter().enumerate() {
            let replacement = match byte {
                b'&' => "&amp;",
                b'\'' if attribute_mode => "&apos;",
                b'"' if attribute_mode => "&quot;",
                b'<' if !attribute_mode => "&lt;",
                b'>' if !attribute_mode => "&gt;",
                _ => continue,
            };
            // Only ASCII bytes are replaced, so `index` is always a char boundary.
            self.out.push_str(&text[start..index]);
            self.out.push_str(replacement);
            start = index + 1;
        }
        self.out.push_str(&text[start..]);
    }
}

/// How deep `serialize_xml_fast` recurses before handing the node to `Node::xml_serialize`.
const FAST_XML_SERIALIZE_MAX_DEPTH: usize = 256;

/// Partii (MotionMark step 2d): `node.xml_serialize(IncludeNode)` through `FastXmlWriter`, for an
/// element. `None` for what it doesn't cover (then use `Node::xml_serialize`): a `<template>`
/// (its contents live elsewhere), an element with an `is` value but no `is` attribute, a document
/// node, or a tree deeper than `FAST_XML_SERIALIZE_MAX_DEPTH`.
pub(crate) fn serialize_xml_fast(element: &Element) -> Option<String> {
    let mut writer = FastXmlWriter::with_capacity(1024);
    write_element_fast(&mut writer, element, 0)?;
    Some(writer.finish())
}

fn write_element_fast(writer: &mut FastXmlWriter, element: &Element, depth: usize) -> Option<()> {
    if depth > FAST_XML_SERIALIZE_MAX_DEPTH || element.is::<HTMLTemplateElement>() {
        return None;
    }
    if element.get_is().is_some() && !element.has_attribute(&LocalName::from("is")) {
        return None;
    }
    {
        let attributes = element.attrs().borrow();
        let values: Vec<_> = attributes.iter().map(|attribute| attribute.value()).collect();
        writer.start_elem(
            element.namespace(),
            element.local_name(),
            attributes
                .iter()
                .zip(values.iter())
                .map(|(attribute, value)| {
                    (
                        attribute.namespace(),
                        &**attribute.local_name(),
                        &***value,
                    )
                }),
        );
    }
    if !element.is_void() {
        for child in element.upcast::<Node>().children() {
            match child.type_id() {
                NodeTypeId::Element(_) => {
                    write_element_fast(writer, child.downcast::<Element>()?, depth + 1)?
                },
                NodeTypeId::CharacterData(CharacterDataTypeId::Text(_)) => {
                    writer.write_text(&child.downcast::<CharacterData>()?.data())
                },
                NodeTypeId::CharacterData(CharacterDataTypeId::Comment) => {
                    writer.write_comment(&child.downcast::<CharacterData>()?.data())
                },
                NodeTypeId::CharacterData(CharacterDataTypeId::ProcessingInstruction) => {
                    let instruction = child.downcast::<ProcessingInstruction>()?;
                    let data = instruction.upcast::<CharacterData>().data();
                    writer.write_processing_instruction(&instruction.target().str(), &data);
                },
                NodeTypeId::DocumentType => {
                    writer.write_doctype(&child.downcast::<DocumentType>()?.name().str())
                },
                NodeTypeId::DocumentFragment(_) | NodeTypeId::Attr => {},
                NodeTypeId::Document(_) => return None,
            }
        }
    }
    writer.end_elem(element.namespace(), element.local_name());
    Some(())
}

/// Partii: `PARTII_SVG_SERIALIZE_CHECK=1` makes every `serialize_xml_checked` also run
/// `Node::xml_serialize` and compare the bytes: a corpus diff test of the two paths on real
/// pages (WPT, MotionMark). It prints `PARTII-SVG-SERIALIZE-CHECK` lines on stderr: every
/// mismatch, and a count of the compared serializations at 1, 2, 4, 8, ...
fn serialize_check_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("PARTII_SVG_SERIALIZE_CHECK").is_some_and(|v| v == "1"))
}

/// Partii: an element's XML serialization (`IncludeNode`), through `serialize_xml_fast` when it
/// covers the tree, else `Node::xml_serialize`. See `serialize_check_enabled` for the diff check.
pub(crate) fn serialize_xml_checked(element: &Element) -> Option<String> {
    let fast = serialize_xml_fast(element);
    if !serialize_check_enabled() {
        return match fast {
            Some(fast) => Some(fast),
            None => element
                .upcast::<Node>()
                .xml_serialize(IncludeNode)
                .ok()
                .map(Into::into),
        };
    }
    static COMPARED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static MISMATCHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let old: Option<String> = element
        .upcast::<Node>()
        .xml_serialize(IncludeNode)
        .ok()
        .map(Into::into);
    let Some(fast) = fast else {
        eprintln!("PARTII-SVG-SERIALIZE-CHECK fallback (not covered by the fast path)");
        return old;
    };
    let compared = COMPARED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if old.as_deref() != Some(fast.as_str()) {
        let mismatches = MISMATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let old_text = old.as_deref().unwrap_or("<xml_serialize failed>");
        let at = old_text
            .bytes()
            .zip(fast.bytes())
            .position(|(a, b)| a != b)
            .unwrap_or(old_text.len().min(fast.len()));
        let snippet = |text: &str| -> String {
            text.char_indices()
                .filter(|(i, _)| *i + 60 >= at && *i < at + 120)
                .map(|(_, c)| c)
                .collect::<String>()
                .escape_debug()
                .to_string()
        };
        eprintln!(
            "PARTII-SVG-SERIALIZE-CHECK MISMATCH #{mismatches} of {compared}: lengths old {} fast {}, first difference at byte {at}: old \"{}\" fast \"{}\"",
            old_text.len(),
            fast.len(),
            snippet(old_text),
            snippet(&fast),
        );
    }
    if compared.is_power_of_two() {
        eprintln!(
            "PARTII-SVG-SERIALIZE-CHECK compared {compared} mismatches {}",
            MISMATCHES.load(std::sync::atomic::Ordering::Relaxed)
        );
    }
    // Keep the old path's result in check mode: the page renders as before either way.
    old
}
