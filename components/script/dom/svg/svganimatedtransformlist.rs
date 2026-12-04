/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::LocalName;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::SVGAnimatedTransformListBinding::SVGAnimatedTransformListMethods;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::element::Element;
use crate::dom::node::NodeTraits;
use crate::dom::svg::svgreflectedattribute::{attribute_value, set_attribute_value};
use crate::dom::svg::svgtransformlist::SVGTransformList;

/// <https://svgwg.org/svg2-draft/coords.html#InterfaceSVGAnimatedTransformList>
///
/// Reflects `transform`, `gradientTransform` or `patternTransform`. Without SMIL, `animVal`
/// is a read-only list with the base value; it is a distinct object from `baseVal`.
#[dom_struct]
pub(crate) struct SVGAnimatedTransformList {
    reflector_: Reflector,
    element: Dom<Element>,
    /// The reflected content attribute.
    #[no_trace]
    attribute: LocalName,
    base_val: MutNullableDom<SVGTransformList>,
    anim_val: MutNullableDom<SVGTransformList>,
}

impl SVGAnimatedTransformList {
    fn new_inherited(element: &Element, attribute: LocalName) -> SVGAnimatedTransformList {
        SVGAnimatedTransformList {
            reflector_: Reflector::new(),
            element: Dom::from_ref(element),
            attribute,
            base_val: Default::default(),
            anim_val: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        element: &Element,
        attribute: LocalName,
    ) -> DomRoot<SVGAnimatedTransformList> {
        reflect_dom_object(
            cx,
            Box::new(SVGAnimatedTransformList::new_inherited(element, attribute)),
            &*element.owner_window(),
        )
    }

    pub(crate) fn element(&self) -> &Element {
        &self.element
    }

    pub(crate) fn attribute_value(&self) -> Option<String> {
        attribute_value(&self.element, &self.attribute)
    }

    pub(crate) fn set_attribute_value(&self, cx: &mut JSContext, value: String) {
        set_attribute_value(cx, &self.element, &self.attribute, value);
    }
}

impl SVGAnimatedTransformListMethods<crate::DomTypeHolder> for SVGAnimatedTransformList {
    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGAnimatedTransformList__baseVal>
    fn BaseVal(&self, cx: &mut JSContext) -> DomRoot<SVGTransformList> {
        self.base_val
            .or_init(|| SVGTransformList::new(cx, &self.element.owner_window(), self, false))
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGAnimatedTransformList__animVal>
    fn AnimVal(&self, cx: &mut JSContext) -> DomRoot<SVGTransformList> {
        self.anim_val
            .or_init(|| SVGTransformList::new(cx, &self.element.owner_window(), self, true))
    }
}
