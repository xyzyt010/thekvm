fn main() {
    slint_build::compile("ui/app.slint").unwrap();

    // Windows version resource: named product identity instead of an
    // anonymous binary in verdict dialogs, plus per-monitor DPI
    // awareness so a 125%-scaled display does not bitmap-stretch the
    // window (same reasoning as kvm-ui/build.rs).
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
            .map(|part| {
                if part.is_empty() {
                    "0".to_owned()
                } else {
                    part
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        let mut resource = winres::WindowsResource::new();
        resource
            .set("ProductName", "TheKVM UI Variant B")
            .set("FileDescription", "TheKVM cross-device control UI — variant B (command deck, screens-only)")
            .set("CompanyName", "TheKVM project")
            .set("OriginalFilename", "kvm-ui-alt-b.exe")
            .set("LegalCopyright", "GPL-3.0-or-later, TheKVM project")
            .set("ProductVersion", &version)
            .set("FileVersion", &numeric);
        resource.set_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="*" name="TheKVM.kvm-ui-alt-b" type="win32"/>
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
        // Product icon embedded in the exe: the multi-size setup.ico the
        // Windows installer already ships (../../packaging/...).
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
