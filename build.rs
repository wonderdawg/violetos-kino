use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "aarch64".to_string());
    let is_a64 = arch == "aarch64";
    let ff_root = PathBuf::from(if is_a64 {
        "/Users/bigdaddy/.gemini/antigravity/scratch/VioletOS/build/ffmpeg-aarch64"
    } else {
        "/Users/bigdaddy/.gemini/antigravity/scratch/VioletOS/build/ffmpeg-armv7"
    });
    let ff_inc = ff_root.join("out/include");
    let ff_lib = ff_root.join("out/lib");
    let sysroot = ff_root.join("sysroot");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    println!("cargo:rerun-if-changed=src/ffshim.c");

    let cc = env::var(if is_a64 {
        "CC_aarch64_unknown_linux_musl"
    } else {
        "CC_armv7_unknown_linux_musleabihf"
    })
    .unwrap_or_else(|_| {
        "/Users/bigdaddy/Library/Android/sdk/ndk/28.2.13676358/toolchains/llvm/prebuilt/darwin-x86_64/bin/clang"
            .to_string()
    });
    let ar = env::var(if is_a64 {
        "AR_aarch64_unknown_linux_musl"
    } else {
        "AR_armv7_unknown_linux_musleabihf"
    })
    .unwrap_or_else(|_| {
        "/Users/bigdaddy/Library/Android/sdk/ndk/28.2.13676358/toolchains/llvm/prebuilt/darwin-x86_64/bin/llvm-ar"
            .to_string()
    });

    let obj = out_dir.join("ffshim.o");
    let lib = out_dir.join("libffshim.a");

    let mut cmd = Command::new(&cc);
    if is_a64 {
        cmd.args([
            "--target=aarch64-linux-musl",
            "-mcpu=cortex-a53",
            "-mno-outline-atomics",
            "-fPIC",
            "-O3",
            "-funroll-loops",
            "-D_GNU_SOURCE",
        ]);
    } else {
        cmd.args([
            "--target=armv7-linux-musleabihf",
            "-mcpu=cortex-a53",
            "-mfpu=neon",
            "-mfloat-abi=hard",
            "-fPIC",
            "-O3",
            "-funroll-loops",
            "-D_GNU_SOURCE",
        ]);
    }
    let status = cmd
        .arg(format!("--sysroot={}", sysroot.display()))
        .arg(format!("-I{}", ff_inc.display()))
        .arg("-c")
        .arg("src/ffshim.c")
        .arg("-o")
        .arg(&obj)
        .status()
        .expect("failed to invoke clang for ffshim.c");
    assert!(status.success(), "ffshim.c compilation failed");

    let status = Command::new(&ar)
        .args(["rcs"])
        .arg(&lib)
        .arg(&obj)
        .status()
        .expect("failed to invoke llvm-ar");
    assert!(status.success(), "llvm-ar failed");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-search=native={}", ff_lib.display());
    println!("cargo:rustc-link-lib=static=ffshim");
    println!("cargo:rustc-link-lib=static=avformat");
    println!("cargo:rustc-link-lib=static=avcodec");
    println!("cargo:rustc-link-lib=static=swresample");
    println!("cargo:rustc-link-lib=static=avutil");
}
