fn main() {
    #[cfg(target_os = "windows")]
    {
        use std::path::PathBuf;
        println!("cargo:rerun-if-changed=build.rs");

        let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
        let profile = std::env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());

        // Locate target/<profile> directory
        let mut target_profile_dir = None;
        let mut cur = out_dir.as_path();
        while let Some(parent) = cur.parent() {
            if parent.ends_with(&profile) {
                target_profile_dir = Some(parent.to_path_buf());
                break;
            }
            cur = parent;
        }

        let arch_dir = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
            Ok("aarch64") => "arm64",
            Ok("x86") => "i686",
            _ => "x86_64",
        };
        let third_party = manifest_dir
            .join("../../vendor/easytier/easytier/third_party")
            .join(arch_dir);

        if let Some(dst_dir) = target_profile_dir {
            for file in ["wintun.dll", "Packet.dll"] {
                let src = third_party.join(file);
                let dst = dst_dir.join(file);
                if src.exists() {
                    let _ = std::fs::copy(&src, &dst);
                }
            }
        }
    }
}
