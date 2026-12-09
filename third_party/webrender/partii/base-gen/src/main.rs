/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Partii (optb, 2026-12-09): every program WebRender can create, from its own shader table.
//!
//! `get_shader_features` is the table WebRender asserts every program it creates against
//! (renderer/shade.rs LazilyCompiledShader::new), so the union over every flag combination is a
//! superset of what `Shaders::precache_all` enumerates on any device; the runtime keeps the lines
//! whose program its own precache list holds. DEBUG is left out: debug programs are never in the
//! precache list. Output: `name<TAB>features` (features sorted, comma-joined), sorted, unique, then
//! `MAX_VERTEX_TEXTURE_WIDTH<TAB>n`.

use std::collections::BTreeSet;
use webrender_build::shader_features::{get_shader_features, ShaderFeatureFlags as F};
use webrender_build::MAX_VERTEX_TEXTURE_WIDTH;

fn main() {
    let optional = [
        F::ADVANCED_BLEND_EQUATION,
        F::DUAL_SOURCE_BLENDING,
        F::DITHERING,
        F::TEXTURE_EXTERNAL,
        F::TEXTURE_EXTERNAL_ESSL1,
        F::TEXTURE_EXTERNAL_BT709,
    ];
    let mut out = BTreeSet::new();
    for api in [F::GL, F::GLES] {
        for bits in 0u32 .. (1 << optional.len()) {
            let mut flags = api;
            for (i, f) in optional.iter().enumerate() {
                if bits & (1 << i) != 0 {
                    flags |= *f;
                }
            }
            for (name, list) in get_shader_features(flags) {
                for features in list {
                    out.insert(format!("{name}\t{features}"));
                }
            }
        }
    }
    for line in out {
        println!("{line}");
    }
    println!("MAX_VERTEX_TEXTURE_WIDTH\t{MAX_VERTEX_TEXTURE_WIDTH}");
}
