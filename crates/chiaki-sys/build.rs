// SPDX-License-Identifier: AGPL-3.0-only
//! Builds chiaki-ng's protocol library (`lib/`) from the `third_party/chiaki-ng`
//! submodule with `cc`, and generates Rust bindings for it with bindgen.
//!
//! Compared with chiaki-ng's own CMake build this deliberately leaves out:
//! - PSN remote play (NAT hole punching, `lib/src/remote/holepunch.c`) and the
//!   AIA certificate helpers it relies on (`aia.c`, `aia_openssl.c`). We reach
//!   the console over the LAN or Tailscale, so `csrc/stubs.c` replaces them and
//!   curl, json-c, libevent and miniupnpc are not needed.
//! - The FFmpeg and Raspberry Pi decoders: decoding happens in our client.
//! - protoc and nanopb code generation: `generated/takion.pb.{c,h}` are checked
//!   in; `scripts/gen-takion-pb.sh` regenerates them.
//!
//! And it patches a few files (see [`PATCHES`]): so that a session can be
//! given its MTU instead of probing for it, so that the slice-header parser
//! can't spin on malformed input, and to add the M0 experiments' switches
//! (`csrc/testhooks.h`: an uplink cut, fake loss in congestion reports).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// `lib/src` files built into the library, mirroring `lib/CMakeLists.txt`.
const CHIAKI_SOURCES: &[&str] = &[
    "common.c",
    "sock.c",
    "session.c",
    "thread.c",
    "base64.c",
    "http.c",
    "log.c",
    "ctrl.c",
    "rpcrypt.c",
    "takion.c",
    "senkusha.c",
    "streamconnection.c",
    "ecdh.c",
    "launchspec.c",
    "random.c",
    "gkcrypt.c",
    "audio.c",
    "audioreceiver.c",
    "audiosender.c",
    "videoreceiver.c",
    "frameprocessor.c",
    "packetstats.c",
    "discovery.c",
    "congestioncontrol.c",
    "stoppipe.c",
    "reorderqueue.c",
    "discoveryservice.c",
    "feedback.c",
    "feedbacksender.c",
    "controller.c",
    "takionsendbuffer.c",
    "time.c",
    "fec.c",
    "regist.c",
    "opusdecoder.c",
    "opusencoder.c",
    "orientation.c",
    "bitstream.c",
    // session.c and http.c call into RUDP unconditionally; it has no external deps.
    "remote/rudp.c",
    "remote/rudpsendbuffer.c",
];

/// Source edits, applied to copies in OUT_DIR. Each search text must occur
/// exactly once, so a chiaki-ng update that moves the code fails the build
/// instead of silently dropping the patch.
///
/// A preset MTU: whoever sets `session->mtu_in` and `mtu_out` after
/// `chiaki_session_init` (the `chiaki` crate, from the route's interface MTU)
/// keeps them. Senkusha still connects and measures the RTT, but skips its MTU
/// search, which over Tailscale took about 9 s and settled on 1015 although
/// 1280-byte packets pass; and a failed Senkusha no longer swaps an MTU it
/// already has (preset, or both directions measured before a late failure)
/// for its LAN fallback of 1454, which a 1280 tunnel drops.
///
/// A bounded exp-Golomb read in the bitstream parser: the original counts
/// zero bits until it finds a one, and a NAL unit that ends early (cut
/// short, or not what it claims to be) yields only zeros from then on, so it
/// never returns (debug builds assert instead). Given up after 32 zeros, it
/// returns a value every caller rejects or ignores.
///
/// The M0 experiments' switches (`csrc/testhooks.h`, off unless `probe m0`
/// sets them): an uplink cut drops what Takion sends and holds ctrl's
/// messages until it ends; fake loss replaces the congestion report's
/// figures; the LaunchSpec's AFK timeouts can be set. And a log line with
/// what the console's stream info says about timeouts and profiles, which
/// chiaki decodes but drops.
const PATCHES: &[(&str, &[(&str, &str)])] = &[
    (
        "launchspec.c",
        &[
            (
                "#include <stdio.h>\n",
                "#include <stdio.h>\n#include \"testhooks.h\" // ps-streaming\n",
            ),
            (
                "\t\t\t\"\\\"afkTimeout\\\":100,\"\n\t\t\t\"\\\"afkTimeoutDisconnect\\\":100\"\n",
                "\t\t\t\"\\\"afkTimeout\\\":%u,\" // ps-streaming: M0 experiments\n\t\t\t\"\\\"afkTimeoutDisconnect\\\":%u\"\n",
            ),
            (
                "\t\t\tlaunch_spec->bw_kbps_sent, launch_spec->mtu, launch_spec->rtt,\n",
                "\t\t\tlaunch_spec->bw_kbps_sent, launch_spec->mtu, launch_spec->rtt,\n\
                 \t\t\t(unsigned int)ps_test_afk_timeout(), (unsigned int)ps_test_afk_timeout_disconnect(),\n",
            ),
        ],
    ),
    (
        "streamconnection.c",
        &[(
            "\tCHIAKI_LOGI(stream_connection->log, \"StreamConnection received audio header:\");\n",
            "\t{ // ps-streaming: what the stream info says (M0 experiments)\n\
             \t\ttkproto_StreamInfoPayload *si = &msg.stream_info_payload;\n\
             \t\tCHIAKI_LOGI(stream_connection->log, \"StreamConnection stream info: %u video profiles, \"\n\
             \t\t\t\"start_timeout %d, afk_timeout %d, afk_timeout_disconnect %d, congestion_control_interval %d (-1: absent)\",\n\
             \t\t\t(unsigned int)decode_resolutions_context.video_profiles_count,\n\
             \t\t\tsi->has_start_timeout ? (int)si->start_timeout : -1,\n\
             \t\t\tsi->has_afk_timeout ? (int)si->afk_timeout : -1,\n\
             \t\t\tsi->has_afk_timeout_disconnect ? (int)si->afk_timeout_disconnect : -1,\n\
             \t\t\tsi->has_congestion_control_interval ? (int)si->congestion_control_interval : -1);\n\
             \t\tfor(size_t i = 0; i < decode_resolutions_context.video_profiles_count; i++)\n\
             \t\t\tCHIAKI_LOGI(stream_connection->log, \"StreamConnection stream info: profile %u is %ux%u\",\n\
             \t\t\t\t(unsigned int)i, decode_resolutions_context.video_profiles[i].width,\n\
             \t\t\t\tdecode_resolutions_context.video_profiles[i].height);\n\
             \t}\n\
             \tCHIAKI_LOGI(stream_connection->log, \"StreamConnection received audio header:\");\n",
        )],
    ),
    (
        "takion.c",
        &[
            (
                "#include <chiaki/takion.h>\n",
                "#include <chiaki/takion.h>\n#include \"testhooks.h\" // ps-streaming\n",
            ),
            (
                "\tint r = send(takion->sock, buf, buf_size, 0);\n",
                "\tif(ps_test_uplink_cut()) // ps-streaming: an uplink cut (M0 experiments)\n\
                 \t\treturn CHIAKI_ERR_SUCCESS;\n\
                 \tint r = send(takion->sock, buf, buf_size, 0);\n",
            ),
        ],
    ),
    (
        "ctrl.c",
        &[
            (
                "#include <chiaki/ctrl.h>\n",
                "#include <chiaki/ctrl.h>\n#include \"testhooks.h\" // ps-streaming\n",
            ),
            (
                "\tif(!(payload_size == 0 || payload))\n\t\treturn CHIAKI_ERR_INVALID_DATA;\n",
                "\tif(!(payload_size == 0 || payload))\n\t\treturn CHIAKI_ERR_INVALID_DATA;\n\
                 \twhile(ps_test_uplink_cut() && !ctrl->should_stop) // ps-streaming: held, as TCP would\n\
                 \t\tchiaki_stop_pipe_sleep(&ctrl->stop_pipe, 10);\n",
            ),
        ],
    ),
    (
        "congestioncontrol.c",
        &[
            (
                "#include <chiaki/congestioncontrol.h>\n",
                "#include <chiaki/congestioncontrol.h>\n#include \"testhooks.h\" // ps-streaming\n",
            ),
            (
                "\t\tpacket.received = (uint16_t)received;\n",
                "\t\tuint32_t fake = ps_test_fake_loss(); // ps-streaming: M0 experiments\n\
                 \t\tif(fake && total > 0)\n\
                 \t\t{\n\
                 \t\t\tlost = total * fake / 1000;\n\
                 \t\t\treceived = total - lost;\n\
                 \t\t}\n\
                 \t\tpacket.received = (uint16_t)received;\n",
            ),
        ],
    ),
    (
        "bitstream.c",
        &[(
            "#include \"vl_rbsp.h\"\n",
            "#include \"vl_rbsp.h\"\n\
             \n\
             // ps-streaming: an exp-Golomb read that gives up after 32 zero bits.\n\
             static inline unsigned ps_rbsp_ue(struct vl_rbsp *rbsp)\n\
             {\n\
             \tunsigned bits = 0;\n\
             \tvl_rbsp_fillbits(rbsp);\n\
             \twhile(!vl_vlc_get_uimsbf(&rbsp->nal, 1))\n\
             \t\tif(++bits == 32)\n\
             \t\t\treturn ~0u;\n\
             \treturn (1u << bits) - 1 + vl_rbsp_u(rbsp, bits);\n\
             }\n\
             #define vl_rbsp_ue ps_rbsp_ue\n",
        )],
    ),
    (
        "senkusha.c",
        &[(
            "\tuint64_t mtu_timeout_ms = (*rtt_us * 5) / 1000;\n",
            "\tif(*mtu_in && *mtu_out) // ps-streaming: the MTU is preset\n\
             \t{\n\
             \t\tCHIAKI_LOGI(senkusha->log, \"Senkusha skips the MTU tests, preset in %u, out %u\",\n\
             \t\t\t\t(unsigned int)*mtu_in, (unsigned int)*mtu_out);\n\
             \t\tgoto disconnect;\n\
             \t}\n\
             \n\
             \tuint64_t mtu_timeout_ms = (*rtt_us * 5) / 1000;\n",
        )],
    ),
    (
        "session.c",
        &[(
            "\t\tsession->mtu_in = 1454;\n\t\tsession->mtu_out = 1454;\n",
            "\t\tif(!session->mtu_in || !session->mtu_out) // ps-streaming: keep a preset MTU\n\
             \t\t{\n\
             \t\t\tsession->mtu_in = 1454;\n\
             \t\t\tsession->mtu_out = 1454;\n\
             \t\t}\n",
        )],
    ),
];

const NANOPB_SOURCES: &[&str] = &["pb_common.c", "pb_decode.c", "pb_encode.c"];

const JERASURE_SOURCES: &[&str] = &[
    "galois.c",
    "jerasure.c",
    "reed_sol.c",
    "cauchy.c",
    "liberation.c",
];

const GF_COMPLETE_SOURCES: &[&str] = &[
    "gf.c",
    "gf_wgen.c",
    "gf_w4.c",
    "gf_w8.c",
    "gf_w16.c",
    "gf_w32.c",
    "gf_w64.c",
    "gf_w128.c",
    "gf_rand.c",
    "gf_general.c",
    "gf_cpu.c",
];

/// Replaces the `config.h` that chiaki-ng's CMake generates from `lib/config.h.in`.
const CONFIG_H: &str = "\
// Generated by chiaki-sys/build.rs in place of chiaki-ng's lib/config.h.in.
#ifndef CHIAKI_CONFIG_H
#define CHIAKI_CONFIG_H
#define CHIAKI_LIB_ENABLE_OPUS 1
#define CHIAKI_LIB_ENABLE_PI_DECODER 0
#define CHIAKI_LIB_ENABLE_FFMPEG_DECODER 0
#endif // CHIAKI_CONFIG_H
";

/// Holepunch functions that are declared in public headers but not built
/// (session.c's few calls into them land in `csrc/stubs.c`).
const BLOCKED_FUNCTIONS: &str =
    "chiaki_holepunch_.*|chiaki_get_regist_info|chiaki_get_ps_selected_addr|chiaki_get_ps_ctrl_port|chiaki_get_holepunch_sock";

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let chiaki = manifest.join("../../third_party/chiaki-ng");
    let lib = chiaki.join("lib");
    let nanopb = chiaki.join("third-party/nanopb");
    let jerasure = chiaki.join("third-party/jerasure");
    let gf_complete = chiaki.join("third-party/gf-complete");
    let generated = manifest.join("generated");
    let csrc = manifest.join("csrc");

    for required in [
        lib.join("src/session.c"),
        nanopb.join("pb.h"),
        jerasure.join("include/jerasure.h"),
        gf_complete.join("include/gf_complete.h"),
    ] {
        if !required.exists() {
            panic!(
                "{} is missing. Initialize the submodules first:\n  \
                 git submodule update --init third_party/chiaki-ng\n  \
                 git -C third_party/chiaki-ng submodule update --init \
                 third-party/nanopb third-party/jerasure third-party/gf-complete",
                required.display()
            );
        }
    }
    for path in [
        manifest.join("build.rs"),
        manifest.join("wrapper.h"),
        csrc.clone(),
        generated.clone(),
        chiaki.join("CMakeLists.txt"),
        lib.join("src"),
        lib.join("include"),
        nanopb.join("pb.h"),
        nanopb.join("pb_common.h"),
        nanopb.join("pb_decode.h"),
        nanopb.join("pb_encode.h"),
        jerasure.join("src"),
        jerasure.join("include"),
        gf_complete.join("src"),
        gf_complete.join("include"),
    ] {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    for src in NANOPB_SOURCES {
        println!("cargo:rerun-if-changed={}", nanopb.join(src).display());
    }

    let config_dir = out.join("include/chiaki");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("config.h"), CONFIG_H).unwrap();

    // Probe without emitting link flags yet: the system libraries must come
    // after our static libraries on the link line.
    let crypto = pkg_config::Config::new()
        .atleast_version("1.1.1")
        .cargo_metadata(false)
        .probe("libcrypto")
        .expect("OpenSSL libcrypto not found via pkg-config");
    let opus = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("opus")
        .expect("libopus not found via pkg-config");

    let mut includes = vec![
        out.join("include"),
        lib.join("include"),
        generated.clone(),
        nanopb.clone(),
        jerasure.join("include"),
        gf_complete.join("include"),
    ];
    includes.extend(
        crypto
            .include_paths
            .iter()
            .filter(|p| !is_system_include(p))
            .cloned(),
    );
    for path in opus.include_paths.iter().filter(|p| !is_system_include(p)) {
        includes.push(path.clone());
        // chiaki includes <opus/opus.h>; pkg-config points at .../include/opus.
        if let Some(parent) = path.parent().filter(|p| !is_system_include(p)) {
            includes.push(parent.to_path_buf());
        }
    }

    let (major, minor, patch) = chiaki_version(&chiaki.join("CMakeLists.txt"));
    let version = format!("\"{major}.{minor}.{patch}\"");
    let sources = patch_sources(&lib.join("src"), &out.join("patched"));

    // Dependents first, so GNU ld sees each static library after its users.
    c_build(&includes)
        // The patched copies include their neighbours ("utils.h") from here.
        .include(lib.join("src"))
        // aia.h needs the CURL type even though nothing that uses curl is built.
        .include(csrc.join("shim"))
        .define("PB_C99_STATIC_ASSERT", None)
        .define("CHIAKI_VERSION_MAJOR", major.as_str())
        .define("CHIAKI_VERSION_MINOR", minor.as_str())
        .define("CHIAKI_VERSION_PATCH", patch.as_str())
        .define("CHIAKI_VERSION", version.as_str())
        .files(sources)
        .file(generated.join("takion.pb.c"))
        .file(csrc.join("stubs.c"))
        .file(csrc.join("testhooks.c"))
        .include(&csrc)
        .compile("chiaki");
    c_build(std::slice::from_ref(&nanopb))
        .define("PB_C99_STATIC_ASSERT", None)
        .files(NANOPB_SOURCES.iter().map(|f| nanopb.join(f)))
        .compile("chiaki_nanopb");
    c_build(&[jerasure.join("include"), gf_complete.join("include")])
        .files(
            JERASURE_SOURCES
                .iter()
                .map(|f| jerasure.join("src").join(f)),
        )
        .compile("chiaki_jerasure");
    c_build(&[gf_complete.join("include")])
        .files(
            GF_COMPLETE_SOURCES
                .iter()
                .map(|f| gf_complete.join("src").join(f)),
        )
        .compile("chiaki_gf_complete");

    for library in [&crypto, &opus] {
        for path in &library.link_paths {
            println!("cargo:rustc-link-search=native={}", path.display());
        }
        for name in &library.libs {
            println!("cargo:rustc-link-lib={name}");
        }
    }
    println!("cargo:rustc-link-lib=m");
    println!("cargo:rustc-link-lib=pthread");

    bindgen::Builder::default()
        .header(manifest.join("wrapper.h").to_str().unwrap())
        .clang_args(includes.iter().map(|p| format!("-I{}", p.display())))
        .allowlist_function("chiaki_.*")
        // Reports frames the client lost, so the console stops referencing
        // them (the gateway forwards its clients' losses).
        .allowlist_function("stream_connection_send_corrupt_frame")
        // The M0 experiments' switches.
        .allowlist_function("ps_test_.*")
        .allowlist_type("Chiaki.*")
        .allowlist_var("CHIAKI_.*")
        .blocklist_function(BLOCKED_FUNCTIONS)
        .prepend_enum_name(false)
        .derive_default(true)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("bindgen failed")
        .write_to_file(out.join("bindings.rs"))
        .expect("could not write bindings.rs");
}

/// Shared settings for the vendored C code, which we don't maintain: pin the C
/// standard (GCC 15+ defaults to C23) and silence its warnings (`-w`), so only
/// real errors show up. `NDEBUG` as in chiaki-ng's release builds: its slice
/// parser (`bitstream.c`, Mesa's `vl_rbsp.h`) asserts on malformed input,
/// which in a debug build would abort the whole client over one bad frame.
fn c_build(includes: &[PathBuf]) -> cc::Build {
    let mut build = cc::Build::new();
    build
        .std("gnu11")
        .warnings(false)
        .define("NDEBUG", None)
        .includes(includes);
    build
}

/// `CHIAKI_SOURCES` under `src`, with the files in `PATCHES` replaced by
/// patched copies written to `dir`.
fn patch_sources(src: &Path, dir: &Path) -> Vec<PathBuf> {
    fs::create_dir_all(dir).unwrap();
    CHIAKI_SOURCES
        .iter()
        .map(|&name| {
            let original = src.join(name);
            let Some((_, edits)) = PATCHES.iter().find(|(file, _)| *file == name) else {
                return original;
            };
            let mut text = fs::read_to_string(&original).unwrap();
            for (find, replace) in edits.iter() {
                let found = text.matches(find).count();
                assert!(
                    found == 1,
                    "patching {}: expected the text once, found it {found} times:\n{find}",
                    original.display()
                );
                text = text.replacen(find, replace, 1);
            }
            let copy = dir.join(name);
            fs::write(&copy, text).unwrap();
            copy
        })
        .collect()
}

fn is_system_include(path: &Path) -> bool {
    path == Path::new("/usr/include") || path == Path::new("/usr/local/include")
}

/// Reads `set(CHIAKI_VERSION_{MAJOR,MINOR,PATCH} n)` from chiaki-ng's CMakeLists.txt.
fn chiaki_version(cmakelists: &Path) -> (String, String, String) {
    let text = fs::read_to_string(cmakelists).unwrap();
    let get = |name: &str| {
        let prefix = format!("set(CHIAKI_VERSION_{name} ");
        text.lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix(&prefix)?
                    .strip_suffix(')')
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| {
                panic!(
                    "CHIAKI_VERSION_{name} not found in {}",
                    cmakelists.display()
                )
            })
    };
    (get("MAJOR"), get("MINOR"), get("PATCH"))
}
