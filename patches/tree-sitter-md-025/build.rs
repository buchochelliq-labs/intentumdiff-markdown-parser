fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let target = std::env::var("TARGET").unwrap_or_default();
    if target == "wasm32-wasip2" {
        println!("cargo:rustc-link-lib=static=tree_sitter_md_025");
        println!("cargo:rustc-link-search=native={}/lib", manifest);
        println!("cargo:rerun-if-changed=lib/libtree_sitter_md_025.a");
        return;
    }

    // Both grammars ship in this crate; each compiles against its own src dir.
    let mut cfg = cc::Build::new();
    cfg.std("c11")
        .include("common")
        .include("tree-sitter-markdown/src")
        .include("tree-sitter-markdown-inline/src");
    if std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default() == "msvc" {
        cfg.flag("-utf-8");
    }
    cfg.file("tree-sitter-markdown/src/parser.c")
        .file("tree-sitter-markdown/src/scanner.c")
        .file("tree-sitter-markdown-inline/src/parser.c")
        .file("tree-sitter-markdown-inline/src/scanner.c")
        .compile("tree_sitter_md_025");
    println!("cargo:rerun-if-changed=tree-sitter-markdown/src");
    println!("cargo:rerun-if-changed=tree-sitter-markdown-inline/src");
}
