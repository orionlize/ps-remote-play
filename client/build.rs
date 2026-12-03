// SPDX-License-Identifier: AGPL-3.0-only
//! Records the git commit for the About page (AGPL section 13: the page links
//! to the source of the exact version that is running), builds the stream's
//! C glue (FFmpeg, Opus, SDL3), and compiles the video shaders to SPIR-V.

use std::path::{Path, PathBuf};
use std::process::Command;

const LIBS: &[&str] = &["libavcodec", "libavutil", "opus", "sdl3"];

fn native() {
    let mut build = cc::Build::new();
    build.file("csrc/native.c").warnings(true);
    let found: Vec<_> = LIBS
        .iter()
        .map(|lib| {
            pkg_config::Config::new()
                .cargo_metadata(false)
                .probe(lib)
                .unwrap_or_else(|e| panic!("{lib} is needed for the stream: {e}"))
        })
        .collect();
    for dir in found.iter().flat_map(|l| &l.include_paths) {
        build.include(dir);
    }
    build.compile("psnative");
    // After the static glue, so the linker still wants these when it gets
    // to them.
    for lib in &found {
        for dir in &lib.link_paths {
            println!("cargo:rustc-link-search=native={}", dir.display());
        }
        for name in &lib.libs {
            println!("cargo:rustc-link-lib={name}");
        }
    }
}

fn shaders() {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for name in ["video.vert", "video.frag", "video_nv12.frag", "hud.frag"] {
        let src = Path::new("shaders").join(name);
        let dst = out.join(format!("{name}.spv"));
        let ok = Command::new("glslc")
            .args(["--target-env=vulkan1.1", "-O", "-Werror"])
            .arg(&src)
            .arg("-o")
            .arg(&dst)
            .status()
            .or_else(|_| {
                Command::new("glslangValidator")
                    .args(["-V", "--target-env", "vulkan1.1"])
                    .arg(&src)
                    .arg("-o")
                    .arg(&dst)
                    .status()
            })
            .unwrap_or_else(|e| panic!("glslc or glslangValidator is needed: {e}"));
        assert!(ok.success(), "compiling {name} failed");
    }
}

fn git(args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// A release's source tarball has no `.git`: `packaging/source-tarball.sh`
/// writes the commit and its date to `.source-commit` at its root instead.
/// It wins over git, which in an unpacked tarball may answer for whatever
/// repository the build happens inside (an AUR checkout, say).
fn tarball_commit() -> Option<(String, String)> {
    let text = std::fs::read_to_string("../.source-commit").ok()?;
    let mut words = text.split_whitespace();
    Some((words.next()?.to_owned(), words.next()?.to_owned()))
}

fn git_commit() -> (String, String) {
    let commit = git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "unknown".into());
    // The commit's date, not the build's, so the string is reproducible.
    let date = git(&["log", "-1", "--format=%cs"]).unwrap_or_else(|| "unknown".into());
    let dirty = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| !o.stdout.is_empty());
    let commit = if dirty {
        format!("{commit}-dirty")
    } else {
        commit
    };
    (commit, date)
}

fn main() {
    native();
    shaders();
    let (commit, date) = tarball_commit().unwrap_or_else(git_commit);
    // Packages give the release's version (from the tag); else Cargo.toml's.
    let version = std::env::var("TETHER_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").unwrap());
    // cc and pkg-config print rerun-if-env-changed, which turns off cargo's
    // default of rerunning on any change in the package; so watch the whole
    // package, which is often enough for an informational string (in a
    // worktree `.git` is a file, so watching `.git/HEAD` would not work).
    for path in ["src", "csrc", "shaders", "build.rs", "Cargo.toml"] {
        println!("cargo:rerun-if-changed={path}");
    }
    // Only if there is one: a missing path would rerun this every build.
    if Path::new("../.source-commit").exists() {
        println!("cargo:rerun-if-changed=../.source-commit");
    }
    println!("cargo:rerun-if-env-changed=TETHER_VERSION");
    println!("cargo:rustc-env=CLIENT_VERSION={version}");
    println!("cargo:rustc-env=CLIENT_GIT_COMMIT={commit}");
    println!("cargo:rustc-env=CLIENT_GIT_DATE={date}");
}
