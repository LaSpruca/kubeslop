//! Gives the Windows program its icon and the details Explorer shows about it.

use std::{env, error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let template = "../../packaging/windows/kubeslop.rc";
    let icons = "../../assets/icon";
    println!("cargo:rerun-if-changed={template}");
    println!("cargo:rerun-if-changed={icons}/kubeslop.ico");
    if env::var("CARGO_CFG_TARGET_OS")? != "windows" {
        return Ok(());
    }
    let part = |name: &str| env::var(format!("CARGO_PKG_VERSION_{name}"));
    let numbers = format!("{},{},{},0", part("MAJOR")?, part("MINOR")?, part("PATCH")?);
    // Filled in here because resource compilers disagree about quotes in macros.
    let resources = fs::read_to_string(template)?
        .replace("@NUMBERS@", &numbers)
        .replace("@VERSION@", env!("CARGO_PKG_VERSION"));
    let file = PathBuf::from(env::var("OUT_DIR")?).join("kubeslop.rc");
    fs::write(&file, resources)?;
    embed_resource::compile(&file, embed_resource::ParamsIncludeDirs([icons]))
        .manifest_required()?;
    Ok(())
}
