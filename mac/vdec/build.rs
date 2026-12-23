// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The same decoder as build.sh, with its entry called after the sandbox is in place.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn run(command: &mut Command) {
    let status = command.status().unwrap_or_else(|error| panic!("{command:?} did not start: {error}"));
    assert!(status.success(), "{command:?} failed");
}

fn main() {
    for file in [
        "build.rs",
        "guesthouse_vdec.m",
        "vdec_av1.h",
        "vdec_decode.h",
        "vdec_mach.h",
        "vdec_mach_proto.h",
        "vdec_parameters.h",
        "vdec_proto.h",
        "vdec_vp9.h",
        "../../shared/kosm-bus-proto/include/kosm_bus_proto.h",
        "../../shared/kosm-bus-proto/include/kosm_bus_proto_services.h",
    ] {
        println!("cargo:rerun-if-changed={file}");
    }
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").expect("cargo sets OUT_DIR"));
    let object = out.join("guesthouse_vdec.o");
    run(Command::new("xcrun")
        .args(["clang", "-O2", "-Wall", "-Wextra", "-Werror", "-fobjc-arc"])
        .args(["-I../../shared/kosm-bus-proto/include"])
        .args(["-Dmain=guesthouse_vdec_main", "-c", "guesthouse_vdec.m", "-o"])
        .arg(&object));
    run(Command::new("xcrun").args(["ar", "crs"]).arg(out.join("libvdec.a")).arg(object));
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=vdec");
    println!("cargo:rustc-link-lib=compression");
    for framework in ["Foundation", "CoreFoundation", "CoreMedia", "CoreVideo", "IOSurface", "VideoToolbox"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
