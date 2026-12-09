use std::{
    env,
    error::Error,
    path::{Path, PathBuf},
};

const PROTO_INCLUDE_ROOT: &str = "proto";
const PROTO_SOURCE_ROOT: &str = "proto/solti";

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={PROTO_INCLUDE_ROOT}");

    let source_root = Path::new(PROTO_SOURCE_ROOT);
    if !source_root.is_dir() {
        return Err(format!(
            "expected proto directory '{}'; run `task proto/vendor`",
            source_root.display(),
        )
        .into());
    }

    let protos = collect_proto_files(source_root)?;
    if protos.is_empty() {
        return Err(format!("no .proto files found under '{PROTO_SOURCE_ROOT}'").into());
    }
    for proto in &protos {
        println!("cargo:rerun-if-changed={}", proto.display());
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let mut prost = tonic_prost_build::Config::new();
    prost.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);

    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .bytes(".solti.task.v1.OutputChunk.line")
        .emit_rerun_if_changed(false)
        .out_dir(&out_dir)
        .compile_with_config(prost, &protos, &[PathBuf::from(PROTO_INCLUDE_ROOT)])?;

    Ok(())
}

fn collect_proto_files(root: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut protos = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                pending.push(path);
            } else if file_type.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension == "proto")
            {
                protos.push(path);
            }
        }
    }
    protos.sort();
    Ok(protos)
}
