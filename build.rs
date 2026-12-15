fn main() {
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
