use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};

use anyhow::{Context, bail};

/// The same counting program as the service on a PC uses.
const SOURCE: &str = "../daemon/bpf/appscope.bpf.c";

/// Not with libbpf-cargo as in the service: that links the result, which gives
/// it a longer BTF header than aya can pass on to Linux.
fn main() -> anyhow::Result<()> {
    println!("cargo:rerun-if-changed=../daemon/bpf");
    let out = PathBuf::from(env::var_os("OUT_DIR").context("OUT_DIR is not set")?);
    let include = out.join("include");
    fs::create_dir_all(include.join("bpf"))?;
    for (name, text) in libbpf_sys::API_HEADERS {
        fs::write(include.join("bpf").join(name), text)?;
    }
    let result = Command::new("clang")
        .args([
            "-g",
            "-O2",
            "-target",
            "bpf",
            "-fno-stack-protector",
            "-Wall",
            "-Werror",
        ])
        // The BTF is needed, but not the rest of the debug information.
        .arg("-gsplit-dwarf")
        // Kernel 7.0 embeds tagged structs anonymously, which needs this extension.
        .args(["-fms-extensions", "-Wno-microsoft-anon-tag"])
        // The helper only exists for this processor.
        .args(["-D__TARGET_ARCH_x86", "-c", SOURCE, "-I"])
        .arg(&include)
        .arg("-o")
        .arg(out.join("appscope.bpf.o"))
        .output()
        .context("cannot start clang; is it installed?")?;
    if !result.status.success() {
        bail!(
            "cannot compile {SOURCE}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    Ok(())
}
