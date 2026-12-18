fn main() {
    package(
        "witness.tar",
        "sovereignty-witness",
        Some(WORKSPACE),
        WITNESS_FILES,
    )
    .expect("Package witness source");
    package("examples.tar", "deploy", None, DEPLOYMENT_EXAMPLES)
        .expect("Package public deployment examples");
    println!("cargo:rerun-if-changed=src/jpeg_resize.c");
    let jpeg = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("libjpeg")
        .expect("Install libjpeg-turbo and its pkg-config development files");
    cc::Build::new()
        .includes(&jpeg.include_paths)
        .file("src/jpeg_resize.c")
        .compile("muni_jpeg_resize");
    pkg_config::probe_library("libjpeg").expect("Link libjpeg-turbo after the JPEG adapter");
}

// Ship the exact verifier sources alongside the protocol they understand.
// Use an explicit list so no local data, credentials or unrelated source
// can be included by accident. Normalized metadata makes the tar reproducible.
const DEPLOYMENT_EXAMPLES: &[&str] = &[
    "deploy/muni.service",
    "deploy/muni-native-https.conf",
    "deploy/muni-nginx.conf",
    "deploy/muni-certbot-hook.sh",
    "deploy/witnessd@.service",
    "deploy/com.goblinreactor.muni-witness.plist",
];

const WORKSPACE: &[u8] = br#"[workspace]
members = ["crates/audit-protocol", "crates/witness"]
resolver = "3"
"#;
const WITNESS_FILES: &[&str] = &[
    "LICENSE",
    "NOTICE",
    "Cargo.lock",
    "docs/public-audit-v1.md",
    "crates/audit-protocol/Cargo.toml",
    "crates/audit-protocol/src/lib.rs",
    "crates/audit-protocol/src/signing.rs",
    "crates/audit-protocol/src/traffic.rs",
    "crates/audit-protocol/src/wire.rs",
    "crates/witness/Cargo.toml",
    "crates/witness/src/lib.rs",
    "crates/witness/src/payload.rs",
    "crates/witness/src/bin/witnessctl.rs",
    "crates/witness/src/bin/witnessd.rs",
];

fn package(
    filename: &str,
    prefix: &str,
    manifest: Option<&[u8]>,
    files: &[&str],
) -> std::io::Result<()> {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let mut archive = tar::Builder::new(std::fs::File::create(out.join(filename))?);
    let mut append = |name: &str, data: &[u8]| {
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        archive.append_data(&mut header, format!("{prefix}/{name}"), data)
    };
    if let Some(bytes) = manifest {
        append("Cargo.toml", bytes)?;
    }
    for path in files {
        println!("cargo:rerun-if-changed={path}");
        append(
            path.strip_prefix("deploy/").unwrap_or(path),
            &std::fs::read(path)?,
        )?;
    }
    archive.finish()
}
