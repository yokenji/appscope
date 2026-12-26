use std::env;
use std::path::PathBuf;

use anyhow::Context;
use libbpf_cargo::SkeletonBuilder;

fn main() -> anyhow::Result<()> {
    println!("cargo:rerun-if-changed=bpf");
    let out = PathBuf::from(env::var_os("OUT_DIR").context("OUT_DIR is not set")?);
    for name in ["appscope", "files"] {
        let source = format!("bpf/{name}.bpf.c");
        SkeletonBuilder::new()
            .source(&source)
            .clang_args([
                "-Wall",
                "-Werror",
                // Kernel 7.0 embeds tagged structs anonymously, which needs this extension.
                "-fms-extensions",
                "-Wno-microsoft-anon-tag",
            ])
            .build_and_generate(out.join(format!("{name}.skel.rs")))
            .with_context(|| format!("cannot compile {source}"))?;
    }
    Ok(())
}
