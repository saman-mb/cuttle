fn main() {
    println!("cargo:rerun-if-changed=assets/macos/Info.plist");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // Standalone launch agents have no app bundle to supply their privacy purpose.
        let plist = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/macos/Info.plist");
        for arg in ["-sectcreate", "__TEXT", "__info_plist", plist] {
            println!("cargo:rustc-link-arg-bin=cuttle=-Xlinker");
            println!("cargo:rustc-link-arg-bin=cuttle={arg}");
        }
    }
}
