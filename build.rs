fn main() {
    slint_build::compile("ui/flyout.slint").expect("compile flyout UI");
    // Opt in to version 6 of the common controls so native dialogs use the
    // current Windows visual style instead of the classic one. Applied to
    // tests too, which create the dialogs.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' \
             name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
             processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
}
