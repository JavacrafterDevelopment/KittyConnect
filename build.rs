// TailCat runs inside Portside as a single shared library built from
// voip-helper/ (github.com/tailscale/tailcat), instead of unpacking and
// spawning external tailcat.exe / kc-voip.exe processes:
//
// - Windows: vendor/portside_net.dll (built by tools/build-tailcat-lib.ps1,
//   bundled beside KittyConnect.exe and verified by SHA-256 at load time).
// - macOS: vendor/macos/libportside_net.dylib (built universal by
//   tools/build-tailcat-macos.sh and bundled into Contents/Frameworks/).
//
// Other systems aren't shipped and embed/require nothing (tests load
// vendor/<os>/libportside_net.* when present).

#[path = "src/api/sha256.rs"]
#[allow(dead_code)]
mod sha256;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/tailcat.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS");
    let need: &[(&str, &str)] = match target_os.as_deref() {
        Ok("windows") => &[
            ("vendor/portside_net.dll", "Run build.ps1 or tools/build-tailcat-lib.ps1 (needs Go + MinGW gcc)."),
        ],
        Ok("macos") => &[
            ("vendor/macos/libportside_net.dylib", "Run tools/build-tailcat-macos.sh (needs Go)."),
        ],
        _ => &[],
    };
    for (path, fix) in need {
        println!("cargo:rerun-if-changed={path}");
        if !std::path::Path::new(path).is_file() {
            panic!("{path} is missing. {fix}");
        }
    }
    if target_os.as_deref() == Ok("windows") {
        let dll = std::fs::read("vendor/portside_net.dll").expect("vendor/portside_net.dll");
        let got = sha256::hex(&dll);
        println!("cargo:rustc-env=PORTSIDE_NET_SHA256={got}");

        // The app manifest (Windows 10/11 support): without it the library's
        // Go code panics and takes the app down. See the file's comment.
        // Cargo gives it to the exe and to its unit-test binary alike.
        const MANIFEST: &str = "assets/KittyConnect.exe.manifest";
        println!("cargo:rerun-if-changed={MANIFEST}");
        embed_manifest::embed_manifest_file(MANIFEST).expect("couldn't embed the Windows app manifest");
    }
}
