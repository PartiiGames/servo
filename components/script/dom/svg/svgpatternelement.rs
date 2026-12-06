/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name};
use js::context::JSContext;
use js::rust::HandleObject;
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::SVGPatternElementBinding::SVGPatternElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::document::Document;
use crate::dom::node::Node;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::svg::svganimatedtransformlist::SVGAnimatedTransformList;
use crate::dom::svg::svgelement::SVGElement;

#[dom_struct]
pub(crate) struct SVGPatternElement {
    svgelement: SVGElement,
    pattern_transform: MutNullableDom<SVGAnimatedTransformList>,
}

impl SVGPatternElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGPatternElement {
        SVGPatternElement {
            svgelement: SVGElement::new_inherited_with_state(
                ElementState::empty(),
                local_name,
                prefix,
                document,
            ),
            pattern_transform: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGPatternElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(SVGPatternElement::new_inherited(
                local_name, prefix, document,
            )),
            document,
            proto,
        )
    }
}

impl SVGPatternElementMethods<crate::DomTypeHolder> for SVGPatternElement {
    /// <https://svgwg.org/svg2-draft/pservers.html#__svg__SVGPatternElement__patternTransform>
    fn PatternTransform(&self, cx: &mut JSContext) -> DomRoot<SVGAnimatedTransformList> {
        self.pattern_transform.or_init(|| {
            SVGAnimatedTransformList::new(cx, self.upcast(), local_name!("patternTransform"))
        })
    }
}

impl VirtualMethods for SVGPatternElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGElement>() as &dyn VirtualMethods)
    }
}
