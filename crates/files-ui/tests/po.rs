// SPDX-License-Identifier: GPL-3.0-only
//! (O2) Files' translations stay in step with its `@tr` strings and never repeat the kit's.
#[test]
fn translations_fit_the_ui() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    neoui_kit::po::check(&dir.join("po"), &[&dir.join("ui")]);
}
