use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/Ryft.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest_directory = std::env::var("CARGO_MANIFEST_DIR")
        .unwrap_or_else(|error| panic!("CARGO_MANIFEST_DIR isn't set: {error}"));
    let out_directory = PathBuf::from(
        std::env::var("OUT_DIR").unwrap_or_else(|error| panic!("OUT_DIR isn't set: {error}")),
    );
    // rc.exe resolves relative icon paths against its working directory.
    let icon = Path::new(&manifest_directory)
        .join("..")
        .join("..")
        .join("assets")
        .join("Ryft.ico");
    let icon = icon.display().to_string().replace('\\', "\\\\");
    let resource = out_directory.join("ryft.rc");
    std::fs::write(&resource, format!("1 ICON \"{icon}\"\n"))
        .unwrap_or_else(|error| panic!("couldn't write {}: {error}", resource.display()));
    embed_resource::compile(&resource, embed_resource::NONE)
        .manifest_optional()
        .unwrap_or_else(|error| panic!("couldn't embed Ryft's icon: {error}"));
}
