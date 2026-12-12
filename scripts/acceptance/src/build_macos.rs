//! `adl-acceptance build-macos`: build only the owned acceptance applications and the production
//! AX helper. The test apps stay Swift; no GUI application is launched.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub const INFO_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>local.agentdesklink.business</string>
<key>CFBundleExecutable</key><string>ADLBusiness</string>
<key>CFBundleName</key><string>AgentDeskLink Business Acceptance</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><true/>
</dict></plist>
"#;

fn run(program: &str, args: &[&std::ffi::OsStr]) -> Result<(), String> {
    let status = Command::new(program).args(args).status().map_err(|e| format!("{program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} failed ({status})"))
    }
}

fn swiftc_args(base: &Path, sources: &[&str], output: &Path) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = ["-swift-version", "5", "-O"].iter().map(Into::into).collect();
    args.extend(sources.iter().map(|s| base.join(s).into_os_string()));
    args.push("-o".into());
    args.push(output.into());
    args
}

pub fn build(root: &Path) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err("This fixture build requires macOS".into());
    }
    let base = root.join("native/macos-ax");
    let build_dir = base.join("build");
    let bundle = build_dir.join("ADLBusiness.app");
    let executable = bundle.join("Contents/MacOS/ADLBusiness");
    fs::create_dir_all(bundle.join("Contents/MacOS")).map_err(|e| e.to_string())?;
    let helper = build_dir.join("adl-macos-ax-helper");
    let arch = if std::env::consts::ARCH == "aarch64" { "arm64" } else { "x86_64" };
    let script = base.join("build-helper.sh");
    run(
        "bash",
        &[script.as_os_str(), arch.as_ref(), helper.as_os_str(), build_dir.join("rust").as_os_str()],
    )?;
    let monitor = build_dir.join("adl-concurrency-monitor");
    for (sources, output) in
        [(&["tools/concurrency-monitor.swift"][..], &monitor), (&["tools/business-fixture/main.swift"][..], &executable)]
    {
        let args = swiftc_args(&base, sources, output);
        let refs: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();
        run("swiftc", &refs)?;
    }
    fs::write(bundle.join("Contents/Info.plist"), INFO_PLIST).map_err(|e| e.to_string())?;
    for path in [&helper, &monitor, &bundle] {
        let path: &PathBuf = path;
        run("codesign", &["--force".as_ref(), "--sign".as_ref(), "-".as_ref(), path.as_os_str()])?;
    }
    println!("Built owned macOS acceptance fixtures. No GUI application was launched.");
    Ok(())
}
