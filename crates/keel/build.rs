fn main() {
    if std::env::var("TARGET").as_deref() == Ok("aarch64-apple-darwin") {
        // Chained fixups let dyld apply relocations as pages are loaded.
        // The arm64 macOS deployment floor is 11, which supports this format.
        println!("cargo::rustc-link-arg-bin=keel=-Wl,-fixup_chains");
    }
}
