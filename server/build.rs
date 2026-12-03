fn main() {
    let root = "server/vendor/threatexchange";
    let sources = [
        "pdq/cpp/hashing/pdqhashing.cpp",
        "pdq/cpp/hashing/torben.cpp",
        "pdq/cpp/downscaling/downscaling.cpp",
        "pdq/cpp/common/pdqhashtypes.cpp",
    ];
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .include(root)
        .define("_USE_MATH_DEFINES", None);
    for source in sources {
        build.file(format!("{root}/{source}"));
    }
    build.file("server/pdq_adapter.cpp").compile("meta_pdq");
    println!("cargo:rerun-if-changed={root}");
    println!("cargo:rerun-if-changed=server/pdq_adapter.cpp");
}
