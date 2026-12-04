/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::fmt;

use dom_struct::dom_struct;
use euclid::default::{Transform2D, Transform3D};
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::DOMMatrixBinding::DOMMatrix2DInit;
use crate::dom::bindings::codegen::Bindings::SVGTransformBinding::SVGTransformMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::dommatrix::DOMMatrix;
use crate::dom::dommatrixreadonly::{DOMMatrixReadOnly, dommatrix2dinit_to_matrix};
use crate::dom::svg::svgreflectedattribute::parse_number_prefix;
use crate::dom::svg::svgtransformlist::SVGTransformList;
use crate::dom::window::Window;

/// The transform function of an `SVGTransform`; the discriminants are the
/// `SVG_TRANSFORM_*` constants.
///
/// <https://svgwg.org/svg2-draft/coords.html#InterfaceSVGTransform>
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TransformKind {
    Matrix = 1,
    Translate = 2,
    Scale = 3,
    Rotate = 4,
    SkewX = 5,
    SkewY = 6,
}

/// The value of an `SVGTransform`: its type, its matrix (`a b c d e f`), its angle and,
/// for a rotation, its center (kept so the attribute serializes as it was given).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TransformValue {
    pub(crate) kind: TransformKind,
    pub(crate) matrix: [f64; 6],
    pub(crate) angle: f32,
    pub(crate) center: (f32, f32),
}

impl TransformValue {
    /// `matrix(1 0 0 1 0 0)`: what `createSVGTransform()` returns.
    pub(crate) fn identity() -> TransformValue {
        TransformValue::matrix([1., 0., 0., 1., 0., 0.])
    }

    pub(crate) fn matrix(matrix: [f64; 6]) -> TransformValue {
        TransformValue {
            kind: TransformKind::Matrix,
            matrix,
            angle: 0.,
            center: (0., 0.),
        }
    }

    pub(crate) fn translate(tx: f32, ty: f32) -> TransformValue {
        TransformValue {
            kind: TransformKind::Translate,
            matrix: [1., 0., 0., 1., tx as f64, ty as f64],
            angle: 0.,
            center: (0., 0.),
        }
    }

    pub(crate) fn scale(sx: f32, sy: f32) -> TransformValue {
        TransformValue {
            kind: TransformKind::Scale,
            matrix: [sx as f64, 0., 0., sy as f64, 0., 0.],
            angle: 0.,
            center: (0., 0.),
        }
    }

    /// `rotate(angle cx cy)`: translate(cx, cy) rotate(angle) translate(-cx, -cy).
    pub(crate) fn rotate(angle: f32, cx: f32, cy: f32) -> TransformValue {
        let radians = (angle as f64).to_radians();
        let (sin, cos) = radians.sin_cos();
        let (x, y) = (cx as f64, cy as f64);
        TransformValue {
            kind: TransformKind::Rotate,
            matrix: [
                cos,
                sin,
                -sin,
                cos,
                x - cos * x + sin * y,
                y - sin * x - cos * y,
            ],
            angle,
            center: (cx, cy),
        }
    }

    pub(crate) fn skew_x(angle: f32) -> TransformValue {
        TransformValue {
            kind: TransformKind::SkewX,
            matrix: [1., 0., (angle as f64).to_radians().tan(), 1., 0., 0.],
            angle,
            center: (0., 0.),
        }
    }

    pub(crate) fn skew_y(angle: f32) -> TransformValue {
        TransformValue {
            kind: TransformKind::SkewY,
            matrix: [1., (angle as f64).to_radians().tan(), 0., 1., 0., 0.],
            angle,
            center: (0., 0.),
        }
    }

    /// Whether every matrix component is finite. A non-finite value is never written to
    /// the attribute (`matrix(NaN ...)` would not parse back).
    pub(crate) fn is_finite(&self) -> bool {
        self.matrix.iter().all(|v| v.is_finite())
    }

    pub(crate) fn to_transform2d(self) -> Transform2D<f64> {
        let [a, b, c, d, e, f] = self.matrix;
        Transform2D::new(a, b, c, d, e, f)
    }

    fn to_transform3d(self) -> Transform3D<f64> {
        self.to_transform2d().to_3d()
    }

    /// Parses an SVG `<transform-list>` (the `transform`, `gradientTransform` and
    /// `patternTransform` attributes). `None` when the value is invalid; an empty or
    /// all-whitespace value, and `none`, are the empty list.
    ///
    /// <https://svgwg.org/svg2-draft/coords.html#TransformProperty>
    pub(crate) fn parse_list(input: &str) -> Option<Vec<TransformValue>> {
        let mut rest = skip_wsp(input).trim_end_matches(WSP);
        let mut list = Vec::new();
        if rest == "none" {
            return Some(list);
        }
        while !rest.is_empty() {
            if !list.is_empty() {
                // comma-wsp between two transform functions: wsp*, at most one comma, wsp*.
                if let Some(after) = rest.strip_prefix(',') {
                    rest = skip_wsp(after);
                }
            }
            let name_end = rest
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(rest.len());
            let name = &rest[..name_end];
            rest = skip_wsp(&rest[name_end..]);
            rest = rest.strip_prefix('(')?;
            let mut args = Vec::with_capacity(6);
            rest = skip_wsp(rest);
            while !rest.starts_with(')') {
                if !args.is_empty() {
                    if let Some(after) = rest.strip_prefix(',') {
                        rest = skip_wsp(after);
                        // A comma must be followed by a number: `translate(1,)` is invalid.
                        if rest.starts_with(')') {
                            return None;
                        }
                    }
                }
                let (value, after) = parse_number_prefix(rest)?;
                args.push(value);
                let after_wsp = skip_wsp(after);
                // Two numbers need a separator unless the second starts with a sign or a dot.
                if after_wsp.len() == after.len() && !after.starts_with([',', ')', '-', '+', '.']) {
                    return None;
                }
                rest = after_wsp;
                if args.len() > 6 {
                    return None;
                }
            }
            rest = skip_wsp(&rest[1..]);
            list.push(match (name, args.as_slice()) {
                ("matrix", &[a, b, c, d, e, f]) => TransformValue::matrix([
                    a as f64, b as f64, c as f64, d as f64, e as f64, f as f64,
                ]),
                ("translate", &[tx]) => TransformValue::translate(tx, 0.),
                ("translate", &[tx, ty]) => TransformValue::translate(tx, ty),
                ("scale", &[s]) => TransformValue::scale(s, s),
                ("scale", &[sx, sy]) => TransformValue::scale(sx, sy),
                ("rotate", &[angle]) => TransformValue::rotate(angle, 0., 0.),
                ("rotate", &[angle, cx, cy]) => TransformValue::rotate(angle, cx, cy),
                ("skewX", &[angle]) => TransformValue::skew_x(angle),
                ("skewY", &[angle]) => TransformValue::skew_y(angle),
                _ => return None,
            });
        }
        Some(list)
    }

    /// The `<transform-list>` text for `list`, as written back to the attribute.
    pub(crate) fn serialize_list(list: &[TransformValue]) -> String {
        list.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Numbers that came from a `float` print as that float ("0.1", not "0.10000000149011612").
fn float(value: f64) -> f32 {
    value as f32
}

impl fmt::Display for TransformValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, f] = self.matrix;
        match self.kind {
            TransformKind::Matrix => write!(
                formatter,
                "matrix({} {} {} {} {} {})",
                float(a),
                float(b),
                float(c),
                float(d),
                float(e),
                float(f)
            ),
            TransformKind::Translate => {
                write!(formatter, "translate({} {})", float(e), float(f))
            },
            TransformKind::Scale => write!(formatter, "scale({} {})", float(a), float(d)),
            TransformKind::Rotate if self.center == (0., 0.) => {
                write!(formatter, "rotate({})", self.angle)
            },
            TransformKind::Rotate => write!(
                formatter,
                "rotate({} {} {})",
                self.angle, self.center.0, self.center.1
            ),
            TransformKind::SkewX => write!(formatter, "skewX({})", self.angle),
            TransformKind::SkewY => write!(formatter, "skewY({})", self.angle),
        }
    }
}

const WSP: [char; 5] = [' ', '\t', '\n', '\r', '\x0C'];

/// The `matrix` value for a `DOMMatrix2DInit` (`setMatrix`, `createSVGTransformFromMatrix`).
/// SVG 2 defers to `DOMMatrix.fromMatrix`, which takes non-finite members, but such a value
/// cannot be written to the attribute: a TypeError, as Gecko throws for these.
pub(crate) fn matrix_value(init: &DOMMatrix2DInit) -> Fallible<TransformValue> {
    let m = dommatrix2dinit_to_matrix(init)?;
    let value = TransformValue::matrix([m.m11, m.m12, m.m21, m.m22, m.m31, m.m32]);
    if !value.is_finite() {
        return Err(Error::Type(
            c"The matrix has a non-finite value.".to_owned(),
        ));
    }
    Ok(value)
}

fn skip_wsp(input: &str) -> &str {
    input.trim_start_matches(WSP)
}

/// <https://svgwg.org/svg2-draft/coords.html#InterfaceSVGTransform>
///
/// Detached (made by `createSVGTransform()`, or taken out of a list) it holds its own
/// value. In a list it is one of that list's items: a change made through it goes to the
/// list, which writes the reflected attribute.
#[dom_struct]
pub(crate) struct SVGTransform {
    reflector_: Reflector,
    #[no_trace]
    #[ignore_malloc_size_of = "plain data"]
    value: Cell<TransformValue>,
    /// The `matrix` object, made on first use and kept in step with `value`.
    matrix: MutNullableDom<DOMMatrix>,
    /// The list this item is in, if it is not detached.
    list: MutNullableDom<SVGTransformList>,
    /// Items of an `animVal` list are read only.
    read_only: Cell<bool>,
}

impl SVGTransform {
    fn new_inherited(value: TransformValue) -> SVGTransform {
        SVGTransform {
            reflector_: Reflector::new(),
            value: Cell::new(value),
            matrix: Default::default(),
            list: Default::default(),
            read_only: Cell::new(false),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        value: TransformValue,
    ) -> DomRoot<SVGTransform> {
        reflect_dom_object(cx, Box::new(SVGTransform::new_inherited(value)), window)
    }

    /// A detached `matrix` transform from a `DOMMatrix2DInit` (`createSVGTransformFromMatrix`).
    pub(crate) fn from_matrix_init(
        cx: &mut JSContext,
        window: &Window,
        init: &DOMMatrix2DInit,
    ) -> Fallible<DomRoot<SVGTransform>> {
        Ok(SVGTransform::new(cx, window, matrix_value(init)?))
    }

    pub(crate) fn value(&self) -> TransformValue {
        self.value.get()
    }

    /// Sets the value and brings the matrix object (if made) up to date in place.
    pub(crate) fn set_value(&self, value: TransformValue) {
        self.value.set(value);
        if let Some(matrix) = self.matrix.get() {
            let matrix = matrix.upcast::<DOMMatrixReadOnly>();
            matrix.set_matrix(value.to_transform3d());
            matrix.set_is2D(true);
        }
    }

    pub(crate) fn list(&self) -> Option<DomRoot<SVGTransformList>> {
        self.list.get()
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only.get()
    }

    /// Puts this item in `list` (read only when that list is an `animVal`).
    pub(crate) fn attach(&self, list: &SVGTransformList, read_only: bool) {
        self.list.set(Some(list));
        self.read_only.set(read_only);
    }

    /// <https://svgwg.org/svg2-draft/types.html#TermDetach>: it keeps its value.
    pub(crate) fn detach(&self) {
        self.list.set(None);
        self.read_only.set(false);
    }

    /// Changes the value as script asked: refused on a read-only item; for an item in a
    /// list, the list is brought up to date with its attribute first and written back after.
    fn change(&self, cx: &mut JSContext, value: TransformValue) -> ErrorResult {
        if self.read_only.get() {
            return Err(Error::NoModificationAllowed(None));
        }
        if let Some(list) = self.list.get() {
            list.synchronize(cx);
        }
        self.set_value(value);
        if let Some(list) = self.list.get() {
            list.write_back(cx);
        }
        Ok(())
    }

    /// The matrix object was changed through `DOMMatrix`: this becomes a `matrix`
    /// transform with those components.
    ///
    /// <https://svgwg.org/svg2-draft/coords.html#TransformMatrixObject>
    pub(crate) fn matrix_changed(&self, cx: &mut JSContext, matrix: &Transform3D<f64>) {
        let value = TransformValue::matrix([
            matrix.m11, matrix.m12, matrix.m21, matrix.m22, matrix.m41, matrix.m42,
        ]);
        if self.read_only.get() || !value.is_finite() {
            // An animVal item cannot change, and a non-finite matrix cannot be written to
            // the attribute: put the matrix object back to the item's value.
            self.set_value(self.value.get());
            return;
        }
        if let Some(list) = self.list.get() {
            list.synchronize(cx);
        }
        // set_value, not value.set: the re-read above may have changed the other components
        // of the matrix object, which must match what is written back.
        self.set_value(value);
        if let Some(list) = self.list.get() {
            list.write_back(cx);
        }
    }
}

impl SVGTransformMethods<crate::DomTypeHolder> for SVGTransform {
    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransform__type>
    fn Type(&self) -> u16 {
        self.value.get().kind as u16
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransform__matrix>
    fn Matrix(&self, cx: &mut JSContext) -> DomRoot<DOMMatrix> {
        if let Some(matrix) = self.matrix.get() {
            return matrix;
        }
        let global = self.global();
        let matrix = DOMMatrix::new(cx, &global, true, self.value.get().to_transform3d());
        matrix.set_svg_transform(self);
        self.matrix.set(Some(&matrix));
        matrix
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransform__angle>
    fn Angle(&self) -> Finite<f32> {
        Finite::wrap(self.value.get().angle)
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransform__setMatrix>
    fn SetMatrix(&self, cx: &mut JSContext, matrix: &DOMMatrix2DInit) -> ErrorResult {
        if self.read_only.get() {
            return Err(Error::NoModificationAllowed(None));
        }
        let value = matrix_value(matrix)?;
        self.change(cx, value)
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransform__setTranslate>
    fn SetTranslate(&self, cx: &mut JSContext, tx: Finite<f32>, ty: Finite<f32>) -> ErrorResult {
        self.change(cx, TransformValue::translate(*tx, *ty))
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransform__setScale>
    fn SetScale(&self, cx: &mut JSContext, sx: Finite<f32>, sy: Finite<f32>) -> ErrorResult {
        self.change(cx, TransformValue::scale(*sx, *sy))
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransform__setRotate>
    fn SetRotate(
        &self,
        cx: &mut JSContext,
        angle: Finite<f32>,
        cx_: Finite<f32>,
        cy: Finite<f32>,
    ) -> ErrorResult {
        self.change(cx, TransformValue::rotate(*angle, *cx_, *cy))
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransform__setSkewX>
    fn SetSkewX(&self, cx: &mut JSContext, angle: Finite<f32>) -> ErrorResult {
        self.change(cx, TransformValue::skew_x(*angle))
    }

    /// <https://svgwg.org/svg2-draft/coords.html#__svg__SVGTransform__setSkewY>
    fn SetSkewY(&self, cx: &mut JSContext, angle: Finite<f32>) -> ErrorResult {
        self.change(cx, TransformValue::skew_y(*angle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_serializes() {
        let list = TransformValue::parse_list("scale(2, 2) translate(10 10)").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].kind, TransformKind::Scale);
        assert_eq!(
            TransformValue::serialize_list(&list),
            "scale(2 2) translate(10 10)"
        );
        assert_eq!(TransformValue::parse_list(" none ").unwrap().len(), 0);
        assert_eq!(TransformValue::parse_list("").unwrap().len(), 0);
        assert!(TransformValue::parse_list("translate(1,2) foo(3)").is_none());
        assert!(TransformValue::parse_list("rotate(1 2)").is_none());
        let r = TransformValue::parse_list("rotate(90)").unwrap()[0];
        assert!((r.matrix[1] - 1.).abs() < 1e-12 && r.matrix[0].abs() < 1e-12);
        assert_eq!(r.to_string(), "rotate(90)");
        let m = TransformValue::parse_list("matrix(1,2,3,4,5,6),translate(-1-2)").unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[1].matrix[4], -1.);
        assert_eq!(m[1].matrix[5], -2.);
    }

    #[test]
    fn whitespace_and_commas() {
        assert_eq!(TransformValue::parse_list("none ").unwrap().len(), 0);
        assert_eq!(TransformValue::parse_list("\t none \n").unwrap().len(), 0);
        assert_eq!(
            TransformValue::parse_list(" translate(1) ").unwrap().len(),
            1
        );
        assert!(TransformValue::parse_list("translate(1,)").is_none());
        assert!(TransformValue::parse_list("translate(1, )").is_none());
        assert!(TransformValue::parse_list("none translate(1)").is_none());
    }

    #[test]
    fn matrix_serializes_as_float() {
        let m = TransformValue::parse_list("matrix(0.1 0.2 0.3 0.4 0.5 0.6)").unwrap();
        assert_eq!(
            TransformValue::serialize_list(&m),
            "matrix(0.1 0.2 0.3 0.4 0.5 0.6)"
        );
    }

    #[test]
    fn non_finite() {
        assert!(TransformValue::identity().is_finite());
        assert!(!TransformValue::matrix([f64::NAN, 0., 0., 1., 0., 0.]).is_finite());
        assert!(!TransformValue::matrix([1., 0., 0., 1., f64::INFINITY, 0.]).is_finite());
    }
}
