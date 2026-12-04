/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use script::test::svgtransform::{TransformKind, TransformValue};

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
