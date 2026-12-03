// SPDX-License-Identifier: AGPL-3.0-only
//! Compiles the GLSL compute shaders to SPIR-V with glslc (shaderc), or
//! glslangValidator if glslc is missing.

use std::env;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

const SHADERS: &[&str] = &["downsample", "me", "splat", "cut", "synth"];

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let dir = manifest.join("shaders");
    println!("cargo:rerun-if-changed=shaders");
    for name in SHADERS {
        compile(
            &dir,
            &dir.join(format!("{name}.comp")),
            &out.join(format!("{name}.spv")),
            "vulkan1.1",
            &[],
        );
    }
    // Native FP16 variant of synth.comp for Vulkan 1.2 GPUs with shaderFloat16.
    compile(
        &dir,
        &dir.join("synth.comp"),
        &out.join("synth_f16.spv"),
        "vulkan1.2",
        &["-DUSE_FP16=1"],
    );
}

fn compile(include: &Path, src: &Path, dst: &Path, target_env: &str, defines: &[&str]) {
    let mut include_arg = std::ffi::OsString::from("-I");
    include_arg.push(include);
    let glslc = Command::new("glslc")
        .args([
            format!("--target-env={target_env}"),
            "-O".into(),
            "-Werror".into(),
        ])
        .args(defines)
        .arg(&include_arg)
        .arg(src)
        .arg("-o")
        .arg(dst)
        .status();
    match glslc {
        Ok(status) if status.success() => return,
        Ok(status) => panic!("glslc failed on {} ({status})", src.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => panic!("running glslc: {e}"),
    }
    let glslang = Command::new("glslangValidator")
        .args(["-V", "--target-env", target_env])
        .args(defines)
        .arg(&include_arg)
        .arg(src)
        .arg("-o")
        .arg(dst)
        .status();
    match glslang {
        Ok(status) if status.success() => {}
        Ok(status) => panic!("glslangValidator failed on {} ({status})", src.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => panic!(
            "neither glslc nor glslangValidator found; install shaderc or glslang \
             (Arch: pacman -S shaderc, Debian/Ubuntu: apt install glslc)"
        ),
        Err(e) => panic!("running glslangValidator: {e}"),
    }
}
