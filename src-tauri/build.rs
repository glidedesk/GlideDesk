fn main() {
    // ScreenCaptureKit is used for this computer's sound (media/audio.rs). Its Rust
    // binding ships a small Swift bridge, and linking Swift code needs the Swift
    // runtime libraries. The binding adds that rpath for its own crate only, which
    // does not reach this binary, so add it here: on macOS the runtime lives in the
    // OS (reachable as /usr/lib/swift), and an older Swift toolchain keeps its
    // copies under the Command Line Tools or Xcode.
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-env-changed=DEVELOPER_DIR");
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");

        if let Ok(output) = std::process::Command::new("xcode-select").arg("-p").output() {
            if output.status.success() {
                let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
                for path in [
                    format!("{root}/usr/lib/swift/macosx"),
                    format!("{root}/usr/lib/swift-5.5/macosx"),
                    format!("{root}/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/macosx"),
                ] {
                    if std::path::Path::new(&path).is_dir() {
                        println!("cargo:rustc-link-search=native={path}");
                        println!("cargo:rustc-link-arg=-Wl,-rpath,{path}");
                    }
                }
            }
        }
    }

    // BS-26 Phase 1: generate Rust protobuf / gRPC stubs from proto/glidedesk.proto
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let proto_root = manifest_dir.join("../proto");
    let proto_file = proto_root.join("glidedesk.proto");
    let out_dir = manifest_dir.join("src/proto");
    std::fs::create_dir_all(&out_dir).expect("failed to create src/proto");
    if std::env::var_os("PROTOC").is_none() {
        let brew_protoc = std::path::Path::new("/opt/homebrew/bin/protoc");
        if brew_protoc.exists() {
            std::env::set_var("PROTOC", brew_protoc);
        }
    }
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .out_dir(&out_dir)
        .compile_protos(&[&proto_file], &[&proto_root])
        .expect("tonic-build: failed to compile glidedesk.proto");

    tauri_build::build()
}
