fn main() {
    #[cfg(target_os = "windows")]
    {
        use std::path::PathBuf;
        println!("cargo:rerun-if-changed=build.rs");

        let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let crate_icon = manifest_dir.join("assets/icon.ico");
        let icon_path = if crate_icon.exists() {
            crate_icon
        } else {
            manifest_dir.join("../../assets/icon.ico")
        };
        println!("cargo:rerun-if-changed={}", icon_path.display());
        if icon_path.exists() {
            let mut res = winresource::WindowsResource::new();
            res.set_icon_with_id(&icon_path.to_string_lossy(), "1");
            res.set("ProductName", "Lucidesk");
            res.set("FileDescription", "Lucidesk 澄屏 - Cross-Platform 4:4:4 P2P Remote Desktop");
            res.set("LegalCopyright", "Copyright (c) Lucidesk Contributors");
            if let Err(e) = res.compile() {
                println!("cargo:warning=failed to embed Windows icon/version resource: {e}");
            }
        }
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
