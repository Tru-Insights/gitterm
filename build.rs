fn main() {
    compile_agent_protos();

    #[cfg(target_os = "windows")]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "GitTerm");
        res.set(
            "FileDescription",
            "Git status viewer with integrated terminal",
        );
        res.set("CompanyName", "GitTerm");
        res.compile().unwrap();
    }

    #[cfg(target_os = "macos")]
    {
        // Embed Info.plist so macOS grants microphone permission to the binary
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let plist_path = std::path::Path::new(&manifest_dir).join("Info.plist");
        if plist_path.exists() {
            for binary in ["gitterm-v6", "gitterm-v6-agent"] {
                println!(
                    "cargo:rustc-link-arg-bin={binary}=-Wl,-sectcreate,__TEXT,__info_plist,{}",
                    plist_path.display()
                );
            }
        }
    }
}

fn compile_agent_protos() {
    let proto_file = "proto/gitterm/agent/v6/agent.proto";
    println!("cargo:rerun-if-changed={proto_file}");
    println!("cargo:rerun-if-changed=proto/gitterm/agent/v6");

    let protoc = protoc_bin_vendored::protoc_bin_path().expect("vendored protoc");
    std::env::set_var("PROTOC", &protoc);

    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    tonic_build::configure()
        .build_client(true)
        .build_server(true)
        .file_descriptor_set_path(out.join("agent_v6_descriptor.bin"))
        .compile_protos(&[proto_file], &["proto"])
        .expect("compile gitterm-agent protobufs");

    // The wire contract as it was before Stage 4 (TRU-150), for the
    // additive-change test (`stage4_proto_additive`).
    let fixture = "tests/fixtures/proto/pre-stage4";
    println!("cargo:rerun-if-changed={fixture}");
    let status = std::process::Command::new(&protoc)
        .arg("--include_imports")
        .arg(format!(
            "--descriptor_set_out={}",
            out.join("agent_v6_pre_stage4_descriptor.bin").display()
        ))
        .arg(format!("--proto_path={fixture}"))
        .arg("gitterm/agent/v6/agent.proto")
        .status()
        .expect("run protoc for the pre-Stage 4 descriptor");
    assert!(status.success(), "protoc failed for {fixture}");
}
