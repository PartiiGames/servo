/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use atomic_refcell::AtomicRefCell;
use cssparser::Parser;
use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::SVGElementData;
use servo_url::ServoUrl;
use style::attr::AttrValue;
use style::color::AbsoluteColor;
use style::parser::ParserContext;
use style::stylesheets::Origin;
use style::values::specified::LengthPercentage;
use style_traits::{ParsingMode, ToCss};
use uuid::Uuid;
use xml5ever::serialize::TraversalScope;

use crate::dom::bindings::codegen::Bindings::DOMMatrixBinding::DOMMatrix2DInit;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::SVGSVGElementBinding::SVGSVGElementMethods;
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::dommatrix::DOMMatrix;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{
    ChildrenMutation, CloneChildrenFlag, Node, NodeDamage, NodeTraits, UnbindContext,
};
use crate::dom::servoparser::html::serialize_xml_checked;
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;
use crate::dom::svg::svgtransform::{SVGTransform, TransformValue};

#[dom_struct]
pub(crate) struct SVGSVGElement {
    svggraphicselement: SVGGraphicsElement,
    #[no_trace]
    uuid: Uuid,
    // The key of the XML source of the subtree rooted at this SVG element in the image cache
    // (Partii: a short `partii-svg:` URL named after the source, see `serialize_and_cache_subtree`;
    // it was a base64 `data:` URL of the whole source). This is cached to avoid recomputation on
    // each layout and must be invalidated when the subtree changes.
    #[no_trace]
    cached_serialized_data_url: AtomicRefCell<Option<Result<ServoUrl, ()>>>,
    /// Partii: the element's CSS `color` when it was serialized; the serialized root carries
    /// it as its `color` attribute, so `currentColor` in the SVG resolves to it.
    #[no_trace]
    #[ignore_malloc_size_of = "Copy color"]
    serialized_color: AtomicRefCell<Option<AbsoluteColor>>,
}

impl SVGSVGElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGSVGElement {
        SVGSVGElement {
            svggraphicselement: SVGGraphicsElement::new_inherited(local_name, prefix, document),
            uuid: Uuid::new_v4(),
            cached_serialized_data_url: Default::default(),
            serialized_color: Default::default(),
        }
    }

    #[cfg_attr(crown, allow(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGSVGElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(SVGSVGElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    pub(crate) fn serialize_and_cache_subtree(&self, cx: &mut js::context::JSContext) {
        // Partii: serialized again without an invalidation (its `color` changed): the image cache
        // source of the previous serialization is released first.
        if let Some(Ok(previous)) = self.cached_serialized_data_url.borrow_mut().take() {
            let owner_window = self.owner_window();
            owner_window
                .image_cache()
                .release_svg_source(&previous, owner_window.origin().immutable());
        }

        // Partii: the SVG is rasterized on its own, where `currentColor` would be black; give
        // its root the element's CSS `color`.
        let color = self
            .upcast::<Element>()
            .style_without_reflow()
            .map(|style| style.get_inherited_text().color);
        *self.serialized_color.borrow_mut() = color;

        let xml_source = match self.serialize_without_clone(color) {
            Some(xml_source) => Ok(xml_source),
            None => self.serialize_clone(cx, color),
        };
        let Ok(xml_source) = xml_source else {
            *self.cached_serialized_data_url.borrow_mut() = Some(Err(()));
            return;
        };

        // Partii (MotionMark step 2b): the source goes to the image cache as bytes, instead of a
        // base64 `data:` URL of the whole source that was then parsed as a URL, hashed as a cache
        // key, fetched and base64-decoded again. The cache names it (`partii-svg:<SHA-256>`):
        // like the `data:` URL, the same source is the same key and a changed one a new key.
        let owner_window = self.owner_window();
        let origin = owner_window.origin().immutable().clone();
        let url = owner_window
            .image_cache()
            .add_svg_source(origin, xml_source.into_bytes());
        *self.cached_serialized_data_url.borrow_mut() = Some(Ok(url));
    }

    /// Serialize the live subtree when it needs no rewriting: no `<use>` to inline and no
    /// `color` attribute on the root to replace. Cloning the subtree first was the larger
    /// part of the cost (new nodes and reflectors, then GC tracing them). Returns `None`
    /// when the clone path is needed.
    fn serialize_without_clone(&self, color: Option<AbsoluteColor>) -> Option<String> {
        let element = self.upcast::<Element>();
        if element.has_attribute(&local_name!("color")) {
            return None;
        }
        let node = self.upcast::<Node>();
        if node.traverse_preorder(ShadowIncluding::No).any(|node| {
            node.downcast::<Element>()
                .is_some_and(|element| element.local_name() == &local_name!("use"))
        }) {
            return None;
        }
        // Partii (MotionMark step 2d): the same bytes as `Node::xml_serialize`, written directly.
        let xml_source = serialize_xml_checked(element)?;
        let Some(color) = color else {
            return Some(xml_source);
        };
        // Add the color attribute to the root start tag, as the clone path does with
        // `set_attribute`. Only for an unprefixed root tag; anything else takes the clone path.
        if !xml_source.starts_with("<svg") ||
            !matches!(xml_source.as_bytes().get(4), Some(b' ' | b'>' | b'/'))
        {
            return None;
        }
        let value = color
            .to_css_string()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('"', "&quot;");
        let mut with_color = String::with_capacity(xml_source.len() + value.len() + 9);
        with_color.push_str("<svg color=\"");
        with_color.push_str(&value);
        with_color.push('"');
        with_color.push_str(&xml_source[4..]);
        Some(with_color)
    }

    /// Clone the subtree, inline `<use>` references into the clone, set the root's `color`
    /// and serialize the clone.
    fn serialize_clone(
        &self,
        cx: &mut JSContext,
        color: Option<AbsoluteColor>,
    ) -> Result<String, ()> {
        let document_fragment = self.owner_document().CreateDocumentFragment(cx);
        let cloned_node = Node::clone(
            cx,
            self.upcast(),
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        if document_fragment
            .upcast::<Node>()
            .AppendChild(cx, &cloned_node)
            .is_err()
        {
            error!("Unable to clone SVG tree");
            return Err(());
        }

        self.process_use_elements(cx, &cloned_node);

        if let (Some(color), Some(root)) = (color, cloned_node.downcast::<Element>()) {
            root.set_attribute(
                cx,
                &local_name!("color"),
                AttrValue::String(color.to_css_string()),
            );
        }

        let xml_source = match cloned_node.downcast::<Element>() {
            Some(root) => serialize_xml_checked(root),
            None => cloned_node
                .xml_serialize(TraversalScope::IncludeNode)
                .ok()
                .map(Into::into),
        };
        xml_source.ok_or(())
    }

    fn process_use_elements(&self, cx: &mut JSContext, root_node: &Node) {
        for node in root_node.traverse_preorder(ShadowIncluding::No) {
            if let Some(element) = node.downcast::<Element>() &&
                element.local_name() == &local_name!("use")
            {
                self.process_single_use_element(cx, element, root_node)
            }
        }
    }

    fn process_single_use_element(
        &self,
        cx: &mut JSContext,
        use_element: &Element,
        root_node: &Node,
    ) {
        let href = use_element.get_string_attribute(&local_name!("href"));
        let Some(id_string) = href.str().strip_prefix("#").map(DOMString::from) else {
            return;
        };

        let document = self.upcast::<Node>().owner_doc();
        let Some(referenced_element) = document.GetElementById(cx, id_string) else {
            return;
        };
        let referenced_node = referenced_element.upcast::<Node>();

        // Don't use this node if it doesn't have an `<svg>` ancestor.
        if !referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| ancestor.is::<SVGSVGElement>())
        {
            return;
        };

        // Don't use this node if it already exists within the same `<svg>` element.
        if referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| *ancestor == self.upcast())
        {
            return;
        };

        let cloned_node = Node::clone(
            cx,
            referenced_node,
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        let _ = root_node.AppendChild(cx, &cloned_node);
    }

    /// Whether a serialization (or a failed attempt) is cached, i.e. there is something
    /// for `invalidate_cached_serialized_subtree_and_rasterization_result` to drop.
    pub(crate) fn has_cached_serialization(&self) -> bool {
        self.cached_serialized_data_url.borrow().is_some()
    }

    pub(crate) fn invalidate_cached_serialized_subtree_and_rasterization_result(
        &self,
        no_gc: &NoGC,
    ) {
        let owner_window = self.owner_window();
        owner_window
            .image_cache()
            .evict_rasterized_image(&self.uuid);
        if let Some(Ok(url)) = &*self.cached_serialized_data_url.borrow() {
            owner_window.layout_mut().remove_cached_image(url);
            owner_window
                .image_cache()
                .release_svg_source(url, owner_window.origin().immutable());
        }

        *self.cached_serialized_data_url.borrow_mut() = None;
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
    }
}

impl SVGSVGElementMethods<crate::DomTypeHolder> for SVGSVGElement {
    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__createSVGMatrix>
    fn CreateSVGMatrix(&self, cx: &mut JSContext) -> DomRoot<DOMMatrix> {
        DOMMatrix::new(
            cx,
            &self.global(),
            true,
            euclid::default::Transform3D::identity(),
        )
    }

    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__createSVGTransform>
    fn CreateSVGTransform(&self, cx: &mut JSContext) -> DomRoot<SVGTransform> {
        SVGTransform::new(cx, &self.owner_window(), TransformValue::identity())
    }

    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__createSVGTransformFromMatrix>
    fn CreateSVGTransformFromMatrix(
        &self,
        cx: &mut JSContext,
        matrix: &DOMMatrix2DInit,
    ) -> Fallible<DomRoot<SVGTransform>> {
        SVGTransform::from_matrix_init(cx, &self.owner_window(), matrix)
    }
}

impl<'dom> LayoutDom<'dom, SVGSVGElement> {
    pub(crate) fn data(self) -> SVGElementData<'dom> {
        let svg_id = self.unsafe_get().uuid;
        let element = self.upcast::<Element>();
        let width = element.get_attr_for_layout(&ns!(), &local_name!("width"));
        let height = element.get_attr_for_layout(&ns!(), &local_name!("height"));
        let view_box = element.get_attr_for_layout(&ns!(), &local_name!("viewBox"));
        SVGElementData {
            source: self
                .unsafe_get()
                .cached_serialized_data_url
                .borrow()
                .clone(),
            serialized_color: *self.unsafe_get().serialized_color.borrow(),
            width,
            height,
            view_box,
            svg_id,
        }
    }
}

impl VirtualMethods for SVGSVGElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("width") | &local_name!("height") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match *name {
            local_name!("width") | local_name!("height") => {
                let value = &value.str();
                let parser = &mut Parser::new(value);
                let doc = self.owner_document();
                let url = doc.url().into_url().into();
                let context = ParserContext::new(
                    Origin::Author,
                    &url,
                    None,
                    ParsingMode::ALLOW_UNITLESS_LENGTH,
                    doc.quirks_mode(),
                    /* namespaces = */ Default::default(),
                    None,
                    None,
                    /* attr_taint = */ Default::default(),
                );
                let val = LengthPercentage::parse_quirky(
                    &context,
                    parser,
                    style::values::specified::AllowQuirks::Always,
                );
                AttrValue::LengthPercentage(value.to_string(), val.ok())
            },
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        if let Some(super_type) = self.super_type() {
            super_type.children_changed(cx, mutation);
        }

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }

    fn unbind_from_tree(&self, cx: &mut js::context::JSContext, context: &UnbindContext<'_>) {
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }
}
