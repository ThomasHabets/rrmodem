fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=proto/rrmodem.proto");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    prost_build::Config::new()
        .file_descriptor_set_path(out.join("descriptor.bin"))
        .compile_protos(&["proto/rrmodem.proto"], &["proto"])
}
