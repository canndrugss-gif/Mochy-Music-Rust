// rust-engine — Mochy Music's Rust audio engine (GPL-3.0)
//
// Internal helper binary: runs the uniffi bindgen. The uniffi-bindgen-cli
// crate is not published for current uniffi versions, so we carry this
// two-liner instead, pinned to whatever uniffi version Cargo.toml uses.

fn main() {
    uniffi::uniffi_bindgen_main()
}
