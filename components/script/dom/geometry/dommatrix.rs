/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use dom_struct::dom_struct;
use euclid::default::Transform3D;
use js::context::{JSContext, NoGC};
use js::rust::{CustomAutoRooterGuard, HandleObject};
use js::typedarray::{Float32Array, Float64Array};
use rustc_hash::FxHashMap;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::str::DOMString;
use servo_base::id::{DomMatrixId, DomMatrixIndex};
use servo_constellation_traits::DomMatrix;

use crate::dom::bindings::codegen::Bindings::DOMMatrixBinding::{DOMMatrixInit, DOMMatrixMethods};
use crate::dom::bindings::codegen::Bindings::DOMMatrixReadOnlyBinding::DOMMatrixReadOnlyMethods;
use crate::dom::bindings::codegen::UnionTypes::StringOrUnrestrictedDoubleSequence;
use crate::dom::bindings::error;
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::serializable::Serializable;
use crate::dom::bindings::structuredclone::StructuredData;
use crate::dom::dommatrixreadonly::{
    DOMMatrixReadOnly, dommatrixinit_to_matrix, entries_to_matrix, transform_to_matrix,
};
use crate::dom::globalscope::GlobalScope;
use crate::dom::svg::svgtransform::SVGTransform;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct DOMMatrix {
    parent: DOMMatrixReadOnly,
    /// Partii: the `SVGTransform` whose `matrix` this is, if any. Changing this matrix
    /// changes that transform (and, through its list, the reflected attribute).
    /// <https://svgwg.org/svg2-draft/coords.html#TransformMatrixObject>
    svg_transform: MutNullableDom<SVGTransform>,
}

#[expect(non_snake_case)]
impl DOMMatrix {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        is2D: bool,
        matrix: Transform3D<f64>,
    ) -> DomRoot<Self> {
        Self::new_with_proto(cx, global, None, is2D, matrix)
    }

    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        is2D: bool,
        matrix: Transform3D<f64>,
    ) -> DomRoot<Self> {
        let dommatrix = Self::new_inherited(is2D, matrix);
        reflect_dom_object_with_proto(cx, Box::new(dommatrix), global, proto)
    }

    pub(crate) fn new_inherited(is2D: bool, matrix: Transform3D<f64>) -> Self {
        DOMMatrix {
            parent: DOMMatrixReadOnly::new_inherited(is2D, matrix),
            svg_transform: Default::default(),
        }
    }

    /// Makes this the `matrix` object of `transform` (an `SVGTransform`'s matrix object).
    pub(crate) fn set_svg_transform(&self, transform: &SVGTransform) {
        self.svg_transform.set(Some(transform));
    }

    /// After a change made through this object: tell the `SVGTransform` it belongs to.
    fn notify_svg_transform(&self, cx: &mut JSContext) {
        if let Some(transform) = self.svg_transform.get() {
            let matrix = *self.parent.matrix();
            transform.matrix_changed(cx, &matrix);
        }
    }

    pub(crate) fn from_readonly(
        global: &GlobalScope,
        ro: &DOMMatrixReadOnly,
        cx: &mut JSContext,
    ) -> DomRoot<Self> {
        Self::new(cx, global, ro.is2D(), *ro.matrix())
    }
}

#[expect(non_snake_case)]
impl DOMMatrixMethods<crate::DomTypeHolder> for DOMMatrix {
    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-dommatrixreadonly>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: Option<StringOrUnrestrictedDoubleSequence>,
    ) -> Fallible<DomRoot<Self>> {
        if init.is_none() {
            return Ok(Self::new_with_proto(
                cx,
                global,
                proto,
                true,
                Transform3D::identity(),
            ));
        }
        match init.unwrap() {
            StringOrUnrestrictedDoubleSequence::String(ref s) => {
                if !global.is::<Window>() {
                    return Err(error::Error::Type(
                        c"String constructor is only supported in the main thread.".to_owned(),
                    ));
                }
                if s.is_empty() {
                    return Ok(Self::new(cx, global, true, Transform3D::identity()));
                }
                transform_to_matrix(&s.str())
                    .map(|(is2D, matrix)| Self::new_with_proto(cx, global, proto, is2D, matrix))
            },
            StringOrUnrestrictedDoubleSequence::UnrestrictedDoubleSequence(ref entries) => {
                entries_to_matrix(&entries[..])
                    .map(|(is2D, matrix)| Self::new_with_proto(cx, global, proto, is2D, matrix))
            },
        }
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-frommatrix>
    fn FromMatrix(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        other: &DOMMatrixInit,
    ) -> Fallible<DomRoot<Self>> {
        dommatrixinit_to_matrix(other).map(|(is2D, matrix)| Self::new(cx, global, is2D, matrix))
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-fromfloat32array>
    fn FromFloat32Array(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        array: CustomAutoRooterGuard<Float32Array>,
    ) -> Fallible<DomRoot<DOMMatrix>> {
        let vec: Vec<f64> = array
            .to_vec()
            .unwrap_or_default()
            .iter()
            .map(|&x| x as f64)
            .collect();
        DOMMatrix::Constructor(
            cx,
            global,
            None,
            Some(StringOrUnrestrictedDoubleSequence::UnrestrictedDoubleSequence(vec)),
        )
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-fromfloat64array>
    fn FromFloat64Array(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        array: CustomAutoRooterGuard<Float64Array>,
    ) -> Fallible<DomRoot<DOMMatrix>> {
        let vec: Vec<f64> = array.to_vec().unwrap_or_default();
        DOMMatrix::Constructor(
            cx,
            global,
            None,
            Some(StringOrUnrestrictedDoubleSequence::UnrestrictedDoubleSequence(vec)),
        )
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m11>
    fn M11(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M11()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m11>
    fn SetM11(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m11(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m12>
    fn M12(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M12()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m12>
    fn SetM12(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m12(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m13>
    fn M13(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M13()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m13>
    fn SetM13(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m13(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m14>
    fn M14(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M14()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m14>
    fn SetM14(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m14(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m21>
    fn M21(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M21()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m21>
    fn SetM21(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m21(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m22>
    fn M22(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M22()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m22>
    fn SetM22(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m22(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m23>
    fn M23(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M23()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m23>
    fn SetM23(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m23(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m24>
    fn M24(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M24()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m24>
    fn SetM24(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m24(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m31>
    fn M31(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M31()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m31>
    fn SetM31(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m31(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m32>
    fn M32(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M32()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m32>
    fn SetM32(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m32(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m33>
    fn M33(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M33()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m33>
    fn SetM33(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m33(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m34>
    fn M34(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M34()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m34>
    fn SetM34(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m34(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m41>
    fn M41(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M41()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m41>
    fn SetM41(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m41(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m42>
    fn M42(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M42()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m42>
    fn SetM42(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m42(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m43>
    fn M43(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M43()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m43>
    fn SetM43(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m43(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m44>
    fn M44(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().M44()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-m44>
    fn SetM44(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m44(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-a>
    fn A(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().A()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-a>
    fn SetA(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m11(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-b>
    fn B(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().B()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-b>
    fn SetB(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m12(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-c>
    fn C(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().C()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-c>
    fn SetC(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m21(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-d>
    fn D(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().D()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-d>
    fn SetD(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m22(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-e>
    fn E(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().E()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-e>
    fn SetE(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m41(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-f>
    fn F(&self) -> f64 {
        self.upcast::<DOMMatrixReadOnly>().F()
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrixreadonly-f>
    fn SetF(&self, cx: &mut JSContext, value: f64) {
        self.upcast::<DOMMatrixReadOnly>().set_m42(value);
        self.notify_svg_transform(cx);
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-multiplyself>
    fn MultiplySelf(
        &self,
        cx: &mut JSContext,
        other: &DOMMatrixInit,
    ) -> Fallible<DomRoot<DOMMatrix>> {
        // Steps 1-3.
        self.upcast::<DOMMatrixReadOnly>().multiply_self(other)?;
        self.notify_svg_transform(cx);
        // Step 4.
        Ok(DomRoot::from_ref(self))
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-premultiplyself>
    fn PreMultiplySelf(
        &self,
        cx: &mut JSContext,
        other: &DOMMatrixInit,
    ) -> Fallible<DomRoot<DOMMatrix>> {
        // Steps 1-3.
        self.upcast::<DOMMatrixReadOnly>()
            .pre_multiply_self(other)?;
        self.notify_svg_transform(cx);
        // Step 4.
        Ok(DomRoot::from_ref(self))
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-translateself>
    fn TranslateSelf(&self, cx: &mut JSContext, tx: f64, ty: f64, tz: f64) -> DomRoot<DOMMatrix> {
        // Steps 1-2.
        self.upcast::<DOMMatrixReadOnly>()
            .translate_self(tx, ty, tz);
        self.notify_svg_transform(cx);
        // Step 3.
        DomRoot::from_ref(self)
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-scaleself>
    fn ScaleSelf(
        &self,
        cx: &mut JSContext,
        scaleX: f64,
        scaleY: Option<f64>,
        scaleZ: f64,
        originX: f64,
        originY: f64,
        originZ: f64,
    ) -> DomRoot<DOMMatrix> {
        // Steps 1-6.
        self.upcast::<DOMMatrixReadOnly>()
            .scale_self(scaleX, scaleY, scaleZ, originX, originY, originZ);
        self.notify_svg_transform(cx);
        // Step 7.
        DomRoot::from_ref(self)
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-scale3dself>
    fn Scale3dSelf(
        &self,
        cx: &mut JSContext,
        scale: f64,
        originX: f64,
        originY: f64,
        originZ: f64,
    ) -> DomRoot<DOMMatrix> {
        // Steps 1-4.
        self.upcast::<DOMMatrixReadOnly>()
            .scale_3d_self(scale, originX, originY, originZ);
        self.notify_svg_transform(cx);
        // Step 5.
        DomRoot::from_ref(self)
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-rotateself>
    fn RotateSelf(
        &self,
        cx: &mut JSContext,
        rotX: f64,
        rotY: Option<f64>,
        rotZ: Option<f64>,
    ) -> DomRoot<DOMMatrix> {
        // Steps 1-7.
        self.upcast::<DOMMatrixReadOnly>()
            .rotate_self(rotX, rotY, rotZ);
        self.notify_svg_transform(cx);
        // Step 8.
        DomRoot::from_ref(self)
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-rotatefromvectorself>
    fn RotateFromVectorSelf(&self, cx: &mut JSContext, x: f64, y: f64) -> DomRoot<DOMMatrix> {
        // Step 1.
        self.upcast::<DOMMatrixReadOnly>()
            .rotate_from_vector_self(x, y);
        self.notify_svg_transform(cx);
        // Step 2.
        DomRoot::from_ref(self)
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-rotateaxisangleself>
    fn RotateAxisAngleSelf(
        &self,
        cx: &mut JSContext,
        x: f64,
        y: f64,
        z: f64,
        angle: f64,
    ) -> DomRoot<DOMMatrix> {
        // Steps 1-2.
        self.upcast::<DOMMatrixReadOnly>()
            .rotate_axis_angle_self(x, y, z, angle);
        self.notify_svg_transform(cx);
        // Step 3.
        DomRoot::from_ref(self)
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-skewxself>
    fn SkewXSelf(&self, cx: &mut JSContext, sx: f64) -> DomRoot<DOMMatrix> {
        // Step 1.
        self.upcast::<DOMMatrixReadOnly>().skew_x_self(sx);
        self.notify_svg_transform(cx);
        // Step 2.
        DomRoot::from_ref(self)
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-skewyself>
    fn SkewYSelf(&self, cx: &mut JSContext, sy: f64) -> DomRoot<DOMMatrix> {
        // Step 1.
        self.upcast::<DOMMatrixReadOnly>().skew_y_self(sy);
        self.notify_svg_transform(cx);
        // Step 2.
        DomRoot::from_ref(self)
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-invertself>
    fn InvertSelf(&self, cx: &mut JSContext) -> DomRoot<DOMMatrix> {
        // Steps 1-2.
        self.upcast::<DOMMatrixReadOnly>().invert_self();
        self.notify_svg_transform(cx);
        // Step 3.
        DomRoot::from_ref(self)
    }

    /// <https://drafts.csswg.org/geometry-1/#dom-dommatrix-setmatrixvalue>
    fn SetMatrixValue(
        &self,
        cx: &mut JSContext,
        transformList: DOMString,
    ) -> Fallible<DomRoot<DOMMatrix>> {
        // 1. Parse transformList into an abstract matrix, and let
        // matrix and 2dTransform be the result. If the result is failure,
        // then throw a "SyntaxError" DOMException.
        let (is_2d, matrix) = transform_to_matrix(&transformList.str())?;
        // 2. Set is 2D to the value of 2dTransform.
        self.parent.set_is2D(is_2d);
        // 3. Set m11 element through m44 element to the element values of matrix in column-major order.
        self.parent.set_matrix(matrix);

        self.notify_svg_transform(cx);

        // 4. Return the current matrix.
        Ok(DomRoot::from_ref(self))
    }
}

impl Serializable for DOMMatrix {
    type Index = DomMatrixIndex;
    type Data = DomMatrix;

    fn serialize(&self, _no_gc: &NoGC) -> Result<(DomMatrixId, Self::Data), ()> {
        let serialized = if self.parent.is2D() {
            DomMatrix {
                matrix: Transform3D::new(
                    self.M11(),
                    self.M12(),
                    f64::NAN,
                    f64::NAN,
                    self.M21(),
                    self.M22(),
                    f64::NAN,
                    f64::NAN,
                    f64::NAN,
                    f64::NAN,
                    f64::NAN,
                    f64::NAN,
                    self.M41(),
                    self.M42(),
                    f64::NAN,
                    f64::NAN,
                ),
                is_2d: true,
            }
        } else {
            DomMatrix {
                matrix: *self.parent.matrix(),
                is_2d: false,
            }
        };
        Ok((DomMatrixId::new(), serialized))
    }

    fn deserialize(
        cx: &mut JSContext,
        owner: &GlobalScope,
        serialized: Self::Data,
    ) -> Result<DomRoot<Self>, ()>
    where
        Self: Sized,
    {
        if serialized.is_2d {
            Ok(Self::new(
                cx,
                owner,
                true,
                Transform3D::new(
                    serialized.matrix.m11,
                    serialized.matrix.m12,
                    0.0,
                    0.0,
                    serialized.matrix.m21,
                    serialized.matrix.m22,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    1.0,
                    0.0,
                    serialized.matrix.m41,
                    serialized.matrix.m42,
                    0.0,
                    1.0,
                ),
            ))
        } else {
            Ok(Self::new(cx, owner, false, serialized.matrix))
        }
    }

    fn serialized_storage<'a>(
        data: StructuredData<'a, '_>,
    ) -> &'a mut Option<FxHashMap<DomMatrixId, Self::Data>> {
        match data {
            StructuredData::Reader(reader) => &mut reader.matrices,
            StructuredData::Writer(writer) => &mut writer.matrices,
        }
    }
}
