/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::DOMMatrixBinding::DOMMatrix2DInit;
use crate::dom::bindings::codegen::Bindings::SVGTransformListBinding::SVGTransformListMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::node::NodeTraits;
use crate::dom::svg::svganimatedtransformlist::SVGAnimatedTransformList;
use crate::dom::svg::svgtransform::{SVGTransform, TransformValue};
use crate::dom::window::Window;

/// <https://svgwg.org/svg2-draft/coords.html#InterfaceSVGTransformList>
///
/// The `baseVal` or `animVal` of an `SVGAnimatedTransformList`. Its items reflect the
/// element's attribute: before each use the list is synchronized with the attribute's
/// current value (held items keep their identity and take the new values, extra items are
/// detached, new ones appended), and every change made through the list or one of its
/// items is serialized back into the attribute, which is what reaches the screen.
///
/// <https://svgwg.org/svg2-draft/types.html#TermListInterface>
#[dom_struct]
pub(crate) struct SVGTransformList {
    reflector_: Reflector,
    animated: Dom<SVGAnimatedTransformList>,
    /// An `animVal` list, which cannot be modified.
    read_only: bool,
    items: DomRefCell<Vec<Dom<SVGTransform>>>,
    /// The attribute value the items were last synchronized with (`None`: absent).
    synced_value: DomRefCell<Option<String>>,
    synced_once: Cell<bool>,
}

impl SVGTransformList {
    fn new_inherited(animated: &SVGAnimatedTransformList, read_only: bool) -> SVGTransformList {
        SVGTransformList {
            reflector_: Reflector::new(),
            animated: Dom::from_ref(animated),
            read_only,
            items: Default::default(),
            synced_value: Default::default(),
            synced_once: Cell::new(false),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        animated: &SVGAnimatedTransformList,
        read_only: bool,
    ) -> DomRoot<SVGTransformList> {
        reflect_dom_object(
            cx,
            Box::new(SVGTransformList::new_inherited(animated, read_only)),
            window,
        )
    }

    fn window(&self) -> DomRoot<Window> {
        self.animated.element().owner_window()
    }

    /// <https://svgwg.org/svg2-draft/types.html#TermSynchronizeList>: brings the items up to
    /// date with the attribute when it changed since the last look. An invalid value is the
    /// empty list.
    pub(crate) fn synchronize(&self, cx: &mut JSContext) {
        let current = self.animated.attribute_value();
        if self.synced_once.get() && *self.synced_value.borrow() == current {
            return;
        }
        let values = current
            .as_deref()
            .and_then(TransformValue::parse_list)
            .unwrap_or_default();
        self.synced_once.set(true);
        *self.synced_value.borrow_mut() = current;

        let held = self.items.borrow().len();
        if held > values.len() {
            // Step 4.1: only the items past the new length are detached.
            for item in self.items.borrow_mut().drain(values.len()..) {
                item.detach();
            }
        }
        let window = self.window();
        for (index, value) in values.into_iter().enumerate() {
            let existing = self.items.borrow().get(index).map(|item| item.as_rooted());
            match existing {
                Some(item) => item.set_value(value),
                None => {
                    let item = SVGTransform::new(cx, &window, value);
                    item.attach(self, self.read_only);
                    self.items.borrow_mut().push(Dom::from_ref(&*item));
                },
            }
        }
    }

    /// Serializes the items into the reflected attribute (and remembers that value, so
    /// the next synchronize keeps the items as they are).
    pub(crate) fn write_back(&self, cx: &mut JSContext) {
        let values: Vec<TransformValue> = self
            .items
            .borrow()
            .iter()
            .map(|item| item.value())
            .collect();
        self.animated
            .set_attribute_value(cx, TransformValue::serialize_list(&values));
        *self.synced_value.borrow_mut() = self.animated.attribute_value();
        self.synced_once.set(true);
    }

    fn check_writable(&self) -> ErrorResult {
        if self.read_only {
            return Err(Error::NoModificationAllowed(Some(
                "This SVGTransformList is read only".into(),
            )));
        }
        Ok(())
    }

    /// The item to put in this list for `new_item`: itself when detached, else a copy
    /// (an item already in a list, or read only, is copied).
    fn adopt(&self, cx: &mut JSContext, new_item: &SVGTransform) -> DomRoot<SVGTransform> {
        let item = if new_item.list().is_some() || new_item.is_read_only() {
            SVGTransform::new(cx, &self.window(), new_item.value())
        } else {
            DomRoot::from_ref(new_item)
        };
        item.attach(self, self.read_only);
        item
    }

    fn detach_all(&self) {
        for item in self.items.borrow_mut().drain(..) {
            item.detach();
        }
    }

    fn item(&self, index: u32) -> Option<DomRoot<SVGTransform>> {
        self.items
            .borrow()
            .get(index as usize)
            .map(|item| item.as_rooted())
    }

    fn len(&self) -> u32 {
        self.items.borrow().len() as u32
    }
}

impl SVGTransformListMethods<crate::DomTypeHolder> for SVGTransformList {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGNameList__length>
    fn Length(&self, cx: &mut JSContext) -> u32 {
        self.synchronize(cx);
        self.len()
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGNameList__numberOfItems>
    fn NumberOfItems(&self, cx: &mut JSContext) -> u32 {
        self.synchronize(cx);
        self.len()
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGNameList__clear>
    fn Clear(&self, cx: &mut JSContext) -> ErrorResult {
        self.check_writable()?;
        self.synchronize(cx);
        self.detach_all();
        self.write_back(cx);
        Ok(())
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGNameList__initialize>
    fn Initialize(
        &self,
        cx: &mut JSContext,
        new_item: &SVGTransform,
    ) -> Fallible<DomRoot<SVGTransform>> {
        self.check_writable()?;
        self.synchronize(cx);
        // Copy first: new_item may be one of this list's own items.
        let item = self.adopt(cx, new_item);
        self.detach_all();
        item.attach(self, self.read_only);
        self.items.borrow_mut().push(Dom::from_ref(&*item));
        self.write_back(cx);
        Ok(item)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGNameList__getItem>
    fn GetItem(&self, cx: &mut JSContext, index: u32) -> Fallible<DomRoot<SVGTransform>> {
        self.synchronize(cx);
        self.item(index)
            .ok_or(Error::IndexSize(Some("Index out of range".into())))
    }

    /// The indexed getter (`list[i]`).
    fn IndexedGetter(&self, cx: &mut JSContext, index: u32) -> Option<DomRoot<SVGTransform>> {
        self.synchronize(cx);
        self.item(index)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGNameList__insertItemBefore>
    fn InsertItemBefore(
        &self,
        cx: &mut JSContext,
        new_item: &SVGTransform,
        index: u32,
    ) -> Fallible<DomRoot<SVGTransform>> {
        self.check_writable()?;
        self.synchronize(cx);
        let item = self.adopt(cx, new_item);
        let index = (index as usize).min(self.items.borrow().len());
        self.items.borrow_mut().insert(index, Dom::from_ref(&*item));
        self.write_back(cx);
        Ok(item)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGNameList__replaceItem>
    fn ReplaceItem(
        &self,
        cx: &mut JSContext,
        new_item: &SVGTransform,
        index: u32,
    ) -> Fallible<DomRoot<SVGTransform>> {
        self.check_writable()?;
        self.synchronize(cx);
        if index >= self.len() {
            return Err(Error::IndexSize(Some("Index out of range".into())));
        }
        let item = self.adopt(cx, new_item);
        let old = std::mem::replace(
            &mut self.items.borrow_mut()[index as usize],
            Dom::from_ref(&*item),
        );
        // `adopt` copies an item that is already in a list, so `old` is never `item`.
        old.detach();
        self.write_back(cx);
        Ok(item)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGNameList__removeItem>
    fn RemoveItem(&self, cx: &mut JSContext, index: u32) -> Fallible<DomRoot<SVGTransform>> {
        self.check_writable()?;
        self.synchronize(cx);
        if index >= self.len() {
            return Err(Error::IndexSize(Some("Index out of range".into())));
        }
        let item = self.items.borrow_mut().remove(index as usize).as_rooted();
        item.detach();
        self.write_back(cx);
        Ok(item)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGNameList__appendItem>
    fn AppendItem(
        &self,
        cx: &mut JSContext,
        new_item: &SVGTransform,
    ) -> Fallible<DomRoot<SVGTransform>> {
        self.check_writable()?;
        self.synchronize(cx);
        let item = self.adopt(cx, new_item);
        self.items.borrow_mut().push(Dom::from_ref(&*item));
        self.write_back(cx);
        Ok(item)
    }

    /// The indexed setter (`list[i] = item`), as replaceItem.
    fn IndexedSetter(
        &self,
        cx: &mut JSContext,
        index: u32,
        new_item: &SVGTransform,
    ) -> ErrorResult {
        self.ReplaceItem(cx, new_item, index).map(|_| ())
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__createSVGTransformFromMatrix>
    fn CreateSVGTransformFromMatrix(
        &self,
        cx: &mut JSContext,
        matrix: &DOMMatrix2DInit,
    ) -> Fallible<DomRoot<SVGTransform>> {
        SVGTransform::from_matrix_init(cx, &self.window(), matrix)
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransformList__consolidate>
    fn Consolidate(&self, cx: &mut JSContext) -> Fallible<Option<DomRoot<SVGTransform>>> {
        self.check_writable()?;
        self.synchronize(cx);
        if self.len() == 0 {
            return Ok(None);
        }
        // The list's matrices multiplied in order, M0 * M1 * ... (the last applies first).
        // euclid's `a.then(&b)` applies a, then b: so start from the last item.
        let p = self
            .items
            .borrow()
            .iter()
            .rev()
            .map(|item| item.value().to_transform2d())
            .reduce(|first, next| first.then(&next))
            .unwrap();
        let item = SVGTransform::new(
            cx,
            &self.window(),
            TransformValue::matrix([p.m11, p.m12, p.m21, p.m22, p.m31, p.m32]),
        );
        self.detach_all();
        item.attach(self, self.read_only);
        self.items.borrow_mut().push(Dom::from_ref(&*item));
        self.write_back(cx);
        Ok(Some(item))
    }
}
