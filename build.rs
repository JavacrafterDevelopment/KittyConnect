// TailCat is embedded into Portside, so the build needs it in vendor/:
//
// - Windows: the official tailcat.exe (build.ps1 downloads it and checks its
//   hash). It must be exactly the official program: its SHA-256 has to be
//   OFFICIAL_SHA256 in src/tailcat.rs, or nothing is built.
// - macOS: tailcat, built from TailCat's source by
//   tools/build-tailcat-macos.sh (build-macos.sh runs it; needs Go), since
//   TailCat publishes no macOS build.
//
// Other systems aren't shipped and embed nothing (the tests still run there).

#[path = "src/api/sha256.rs"]
#[allow(dead_code)]
mod sha256;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/tailcat.rs");
    let need: &[(&str, &str)] = match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("windows") => &[("vendor/tailcat.exe", "Run build.ps1, which downloads and verifies it.")],
        Ok("macos") => &[("vendor/macos/tailcat", "Run tools/build-tailcat-macos.sh (needs Go).")],
        _ => &[],
    };
    for (path, fix) in need {
        println!("cargo:rerun-if-changed={path}");
        if !std::path::Path::new(path).exists() {
            panic!("{path} is missing. {fix}");
        }
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        official_only();
    }
}

/// Refuses to embed any tailcat.exe but TailCat's own release.
fn official_only() {
    let src = std::fs::read_to_string("src/tailcat.rs").expect("src/tailcat.rs");
    let pin = src
        .lines()
        .find_map(|l| l.trim().strip_prefix("pub const OFFICIAL_SHA256: &str = \"")?.strip_suffix("\";"))
        .expect("OFFICIAL_SHA256 in src/tailcat.rs");
    let exe = std::fs::read("vendor/tailcat.exe").expect("vendor/tailcat.exe");
    let got = sha256::hex(&exe);
    if got != pin {
        panic!(
            "vendor/tailcat.exe isn't the official TailCat release (its SHA-256 is {got}, not {pin}). \
             Delete it and run tools/fetch-tailcat.ps1, which downloads and checks the official one."
        );
    }
}
