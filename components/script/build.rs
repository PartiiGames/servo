/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::env;
use std::path::{Path, PathBuf};

/// Bump when the stencil encoder's options or the cache layout change (export cache, 2026-12-08).
const PARTII_XDR_FORMAT: u32 = 1;

/// The Partii build id (see `PARTII_BUILD_ID` in runtime/script_runtime.rs). The SpiderMonkey
/// archive's sha256 comes from `PARTII_MOZJS_SHA256`, or else from a `MOZJS_ARCHIVE` file named
/// `...<sha256>.tar.gz` (how tools/gc/pre-pin.sh, pre-local.sh and mozjs-fetch.sh name them);
/// the runtime commit from `PARTII_RUNTIME_COMMIT`. Unknown parts are "none". A build with fork
/// patches applied on top of the pinned fork (export-job.sh, job-input/fork-patches) sets
/// `PARTII_FORK_PATCHES` to the sha256 of the sorted patch files, adding ";patches=<sha256>"
/// ("none" if it isn't a sha256); without that variable the id has no patches part.
fn partii_build_id() -> String {
    for v in [
        "PARTII_MOZJS_SHA256",
        "MOZJS_ARCHIVE",
        "PARTII_RUNTIME_COMMIT",
        "PARTII_FORK_PATCHES",
    ] {
        println!("cargo::rerun-if-env-changed={v}");
    }
    let is_hex =
        |s: &str, n: usize| s.len() == n && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let mozjs = env::var("PARTII_MOZJS_SHA256")
        .ok()
        .filter(|s| is_hex(s, 64))
        .or_else(|| {
            let archive = env::var("MOZJS_ARCHIVE").ok()?;
            let name = Path::new(&archive).file_name()?.to_str()?.strip_suffix(".tar.gz")?;
            let tail = name.rsplit('-').next()?;
            is_hex(tail, 64).then(|| tail.to_owned())
        })
        .unwrap_or_else(|| "none".to_owned());
    let rt = env::var("PARTII_RUNTIME_COMMIT")
        .ok()
        .filter(|s| is_hex(s, 40))
        .unwrap_or_else(|| "none".to_owned());
    let patches = match env::var("PARTII_FORK_PATCHES") {
        Ok(p) if is_hex(&p, 64) => format!(";patches={p}"),
        Ok(_) => ";patches=none".to_owned(),
        Err(_) => String::new(),
    };
    format!("partii;xdr={PARTII_XDR_FORMAT};mozjs={mozjs};rt={rt}{patches}")
}

fn main() {
    println!("cargo::rustc-env=PARTII_BUILD_ID={}", partii_build_id());
    // copy include! files from script_bindings's OUT_DIR, to script's OUT_DIR
    // this is done to bypass limitation of Rust Analyzer: https://github.com/rust-lang/rust-analyzer/issues/17040
    let script_bindings_out_dir =
        PathBuf::from(env::var_os("DEP_SCRIPT_BINDINGS_CRATE_OUT_DIR").unwrap());
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    // copy concrete files
    [
        "InterfaceTypes.rs",
        "DomTypeHolder.rs",
        "InterfaceObjectMap.rs",
        "ConcreteInheritTypes.rs",
        "UnionTypes.rs",
        "InterfaceObjectMapPhf.rs",
        "ContentEventHandlerNames.rs",
    ]
    .iter()
    .map(Path::new)
    .for_each(|file| {
        println!(
            "cargo::rerun-if-changed={}",
            script_bindings_out_dir.join(file).display()
        );
        std::fs::copy(
            script_bindings_out_dir.join(file),
            out_dir.join(file.file_name().unwrap()),
        )
        .unwrap();
    });
    // copy ConcreteBindings folder
    let _ = std::fs::create_dir(out_dir.join("ConcreteBindings"));
    let script_concrete_bindings_out_dir = script_bindings_out_dir.join("ConcreteBindings");
    println!(
        "cargo::rerun-if-changed={}",
        script_concrete_bindings_out_dir.display()
    );
    std::fs::read_dir(script_concrete_bindings_out_dir)
        .unwrap()
        .filter_map(|res| res.map(|e| e.path()).ok())
        .filter(|path| path.is_file())
        .for_each(|file| {
            std::fs::copy(
                &file,
                out_dir
                    .join("ConcreteBindings")
                    .join(file.file_name().unwrap()),
            )
            .unwrap();
        });
}
