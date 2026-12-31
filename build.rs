// build.ps1 makes these first: the noise suppression library, the shaders, and the icons with the version info.
fn main() {
    let obj = format!("{}/obj", std::env::var("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rustc-link-search=native={obj}");
    println!("cargo:rustc-link-lib=static=rnnoise");
    println!("cargo:rustc-link-arg-bins={obj}/app.res");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
    for f in ["rnnoise.lib", "app.res"] { println!("cargo:rerun-if-changed={obj}/{f}"); }
}
