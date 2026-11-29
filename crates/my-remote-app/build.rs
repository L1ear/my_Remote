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
        let app_manifest = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>
"#;
        let mut res = winresource::WindowsResource::new();
        if icon_path.exists() {
            res.set_icon_with_id(&icon_path.to_string_lossy(), "1");
        }
        res.set_manifest(app_manifest);
        res.set("ProductName", "Lucidesk");
        res.set("FileDescription", "Lucidesk 澄屏 - Cross-Platform 4:4:4 P2P Remote Desktop");
        res.set("LegalCopyright", "Copyright (c) Lucidesk Contributors");
        match res.compile() {
            Ok(()) => {
                if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
                    println!("cargo:rustc-link-arg=/MANIFEST:NO");
                }
            }
            Err(e) => {
                println!("cargo:warning=failed to embed Windows icon/manifest resource: {e}");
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
