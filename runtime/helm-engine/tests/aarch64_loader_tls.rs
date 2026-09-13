#![allow(missing_docs)]
use helm_engine::{loader::load_elf, FlatMem};

const FISH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/aarch64/binaries/fish"
);

#[test]
fn fish_loader_exposes_tls_metadata() {
    // `fish` is an optional downloaded asset (`fish-shell` in
    // scripts/resources.json, fetched by scripts/manage-assets.sh), not
    // something checked into the tree. Skip rather than fail when it is
    // absent, so a clean checkout has a green suite, while still asserting the
    // real PT_TLS values whenever the asset has been fetched.
    if !std::path::Path::new(FISH).is_file() {
        eprintln!("skipping: {FISH} not present (run scripts/manage-assets.sh)");
        return;
    }

    let mut mem = FlatMem::new(0, 1 << 20);
    let loaded = load_elf(
        FISH,
        &["fish", "--no-config", "-c", "echo hello"],
        &["HOME=/tmp", "LANG=C"],
        &mut mem,
    )
    .expect("load fish elf");

    let tls = loaded.tls_info.expect("expected PT_TLS metadata for fish");
    assert_eq!(tls.template_vaddr, 0x0000_0000_00f4_d6f0);
    assert_eq!(tls.file_size, 0x20);
    assert_eq!(tls.mem_size, 0x98);
    assert_eq!(tls.align, 0x8);
}
