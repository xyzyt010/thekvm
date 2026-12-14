fn main() {
    slint_build::compile("ui/app.slint").unwrap();
    // Windows version resource: named product identity + canonical icon,
    // same treatment as kvm-ui/build.rs (failure is non-fatal there too).
    #[cfg(target_os = "windows")]
    {
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
        let numeric = version
            .split('.')
            .map(|part| {
                part.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .map(|part| if part.is_empty() { "0".to_owned() } else { part })
            .collect::<Vec<_>>()
            .join(",");
        let mut resource = winres::WindowsResource::new();
        resource
            .set("ProductName", "TheKVM")
            .set("FileDescription", "TheKVM desktop UI — Variant A (light minimal prototype)")
            .set("CompanyName", "TheKVM project")
            .set("OriginalFilename", "thekvm-alt-a.exe")
            .set("LegalCopyright", "GPL-3.0-or-later, TheKVM project")
            .set("ProductVersion", &version)
            .set("FileVersion", &numeric);
        // Per-monitor DPI awareness, same manifest rationale as kvm-ui:
        // without it Windows bitmap-stretches the window on scaled displays.
        resource.set_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="*" name="TheKVM.alt-a" type="win32"/>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
    </windowsSettings>
  </application>
</assembly>"#,
        );
        let icon_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/windows/assets/setup.ico");
        if icon_path.exists() {
            resource.set_icon(icon_path.to_str().unwrap_or_default());
        }
        if let Err(error) = resource.compile() {
            eprintln!("winres version resource failed: {error:#}");
        }
    }
}
