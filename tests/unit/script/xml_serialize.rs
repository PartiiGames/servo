/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Partii (MotionMark step 2d): `FastXmlWriter` must write byte for byte what xml5ever's
//! `XmlSerializer` writes for the same calls, as Servo makes them (names without prefixes).
//! Hand-picked cases plus a fuzzed set: escaping (quotes, `&`, `<`, `>`, non-ASCII,
//! CDATA-like text, entity-like text), empty attributes and text, namespaces switching on
//! elements and attributes, comments, processing instructions, doctypes.

use script::test::xml_serialize::FastXmlWriter;
use xml5ever::serialize::{Serializer, XmlSerializer};
use xml5ever::{LocalName, Namespace, QualName};

enum Item {
    Element {
        namespace: Namespace,
        name: String,
        attributes: Vec<(Namespace, String, String)>,
        children: Vec<Item>,
    },
    Text(String),
    Comment(String),
    ProcessingInstruction(String, String),
    Doctype(String),
}

fn write_xml5ever(item: &Item, serializer: &mut XmlSerializer<&mut Vec<u8>>) {
    match item {
        Item::Element {
            namespace,
            name,
            attributes,
            children,
        } => {
            let qual_name = QualName::new(None, namespace.clone(), LocalName::from(&**name));
            let attribute_names: Vec<_> = attributes
                .iter()
                .map(|(namespace, name, value)| {
                    (
                        QualName::new(None, namespace.clone(), LocalName::from(&**name)),
                        value,
                    )
                })
                .collect();
            serializer
                .start_elem(
                    qual_name.clone(),
                    attribute_names
                        .iter()
                        .map(|(name, value)| (name, value.as_str())),
                )
                .unwrap();
            for child in children {
                write_xml5ever(child, serializer);
            }
            serializer.end_elem(qual_name).unwrap();
        },
        Item::Text(text) => serializer.write_text(text).unwrap(),
        Item::Comment(text) => serializer.write_comment(text).unwrap(),
        Item::ProcessingInstruction(target, data) => serializer
            .write_processing_instruction(target, data)
            .unwrap(),
        Item::Doctype(name) => serializer.write_doctype(name).unwrap(),
    }
}

fn write_fast(item: &Item, writer: &mut FastXmlWriter) {
    match item {
        Item::Element {
            namespace,
            name,
            attributes,
            children,
        } => {
            writer.start_elem(
                namespace,
                name,
                attributes
                    .iter()
                    .map(|(namespace, name, value)| (namespace, name.as_str(), value.as_str())),
            );
            for child in children {
                write_fast(child, writer);
            }
            writer.end_elem(namespace, name);
        },
        Item::Text(text) => writer.write_text(text),
        Item::Comment(text) => writer.write_comment(text),
        Item::ProcessingInstruction(target, data) => {
            writer.write_processing_instruction(target, data)
        },
        Item::Doctype(name) => writer.write_doctype(name),
    }
}

fn assert_same(items: &[Item]) {
    let mut bytes = vec![];
    {
        let mut serializer = XmlSerializer::new(&mut bytes);
        for item in items {
            write_xml5ever(item, &mut serializer);
        }
    }
    let old = String::from_utf8(bytes).unwrap();
    let mut writer = FastXmlWriter::with_capacity(16);
    for item in items {
        write_fast(item, &mut writer);
    }
    assert_eq!(writer.finish(), old);
}

const SVG: &str = "http://www.w3.org/2000/svg";
const XHTML: &str = "http://www.w3.org/1999/xhtml";
const XLINK: &str = "http://www.w3.org/1999/xlink";
const XMLNS: &str = "http://www.w3.org/2000/xmlns/";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
const MATHML: &str = "http://www.w3.org/1998/Math/MathML";

fn element(
    namespace: &str,
    name: &str,
    attributes: &[(&str, &str, &str)],
    children: Vec<Item>,
) -> Item {
    Item::Element {
        namespace: Namespace::from(namespace),
        name: name.into(),
        attributes: attributes
            .iter()
            .map(|(namespace, name, value)| {
                (
                    Namespace::from(*namespace),
                    name.to_string(),
                    value.to_string(),
                )
            })
            .collect(),
        children,
    }
}

#[test]
fn hand_picked_cases_match_xml5ever() {
    let text = |s: &str| Item::Text(s.into());
    assert_same(&[element(
        SVG,
        "svg",
        &[
            (XMLNS, "xmlns", SVG),
            (XMLNS, "xlink", XLINK),
            ("", "width", "10"),
            ("", "empty", ""),
        ],
        vec![
            element(
                SVG,
                "use",
                &[(XLINK, "href", "#a&b"), ("", "x", "1")],
                vec![],
            ),
            element(SVG, "rect", &[("", "fill", "url(\"#g\") 'x' <&>")], vec![]),
            element(
                SVG,
                "text",
                &[(XML, "space", "preserve")],
                vec![
                    text("a < b && c > d \"q\" 'q' é 日本 😀"),
                    text("<![CDATA[ x ]]> &amp; &#60;"),
                    text(""),
                ],
            ),
            element(
                SVG,
                "foreignObject",
                &[],
                vec![element(
                    XHTML,
                    "div",
                    &[("", "class", "a b")],
                    vec![element(XHTML, "br", &[], vec![]), text("x")],
                )],
            ),
            element(MATHML, "math", &[], vec![element("", "plain", &[], vec![])]),
            Item::Comment(" a -- <b> & ".into()),
            Item::ProcessingInstruction("pi".into(), "d <&> 'x'".into()),
            Item::Doctype("svg".into()),
            element("", "nons", &[("urn:x", "a", "1")], vec![text("y")]),
            element(SVG, "g", &[], vec![]),
        ],
    )]);
    // Siblings at the top level: an end tag with nothing open left.
    assert_same(&[
        element(SVG, "a", &[], vec![]),
        element(XHTML, "b", &[], vec![]),
    ]);
}

/// A small deterministic generator (xorshift64*), so failures reproduce.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }

    fn string(&mut self) -> String {
        const PIECES: &[&str] = &[
            "a",
            "Z",
            "0",
            " ",
            "\n",
            "\t",
            "&",
            "<",
            ">",
            "\"",
            "'",
            "&amp;",
            "&#x3C;",
            "é",
            "ß",
            "日本",
            "😀",
            "\u{a0}",
            "]]>",
            "<![CDATA[",
            "-->",
            "<!--",
            "?>",
            "=",
            "/",
            "xmlns",
            "#id",
            "url(#a)",
            "",
        ];
        (0..self.below(7)).map(|_| self.pick(PIECES)).collect()
    }

    fn namespace(&mut self) -> Namespace {
        Namespace::from(self.pick(&[
            "", "", SVG, SVG, SVG, XHTML, XLINK, XMLNS, XML, MATHML, "urn:x",
        ]))
    }

    fn item(&mut self, depth: usize) -> Item {
        match self.below(if depth > 4 { 4 } else { 9 }) {
            0 => Item::Text(self.string()),
            1 => Item::Comment(self.string()),
            2 => Item::ProcessingInstruction(
                self.pick(&["xml-stylesheet", "pi", "é"]).into(),
                self.string(),
            ),
            3 if self.below(4) == 0 => Item::Doctype(self.pick(&["svg", "html", ""]).into()),
            3 => Item::Text(self.string()),
            _ => {
                let names = [
                    "svg",
                    "g",
                    "rect",
                    "text",
                    "use",
                    "foreignObject",
                    "div",
                    "br",
                    "x-y",
                    "é",
                    "a",
                ];
                let attribute_names = [
                    "x", "href", "xmlns", "xlink", "d", "style", "space", "data-ü", "class", "is",
                ];
                let attributes = (0..self.below(5))
                    .map(|_| {
                        (
                            self.namespace(),
                            self.pick(&attribute_names).to_string(),
                            self.string(),
                        )
                    })
                    .collect();
                let children = (0..self.below(5)).map(|_| self.item(depth + 1)).collect();
                Item::Element {
                    namespace: self.namespace(),
                    name: self.pick(&names).to_string(),
                    attributes,
                    children,
                }
            },
        }
    }
}

#[test]
fn fuzzed_cases_match_xml5ever() {
    let mut rng = Rng(0x5eed_2d00_cafe_f00d);
    for _ in 0..5000 {
        let items: Vec<_> = (0..1 + rng.below(3)).map(|_| rng.item(0)).collect();
        assert_same(&items);
    }
}
