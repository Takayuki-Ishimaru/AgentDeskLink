use crate::{invalid, Target};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::io;

pub const NATIVE_README: &str = concat!(
    "# AgentDeskLink Native\n\n",
    "Install Chrome, Edge or Chromium to use browser controls.\n\n",
    "Open AgentDeskLink in a trusted VS Code workspace and check the effective permissions and allowed sites and apps. ",
    "A fresh setup enables All operations, which can send writes without a separate confirmation. ",
    "Choose Read only, Standard or Ask for approval to restrict operations.\n\n",
    "Windows uses UI Automation, macOS uses Accessibility, and Linux uses AT-SPI. ",
    "On macOS, desktop control requires Accessibility permission and image capture requires Screen Recording. ",
    "On Linux, desktop control requires AT-SPI2.\n\n",
    "[Installation, updates and known limitations](https://github.com/Takayuki-Ishimaru/AgentDeskLink/tree/main/release-docs)\n",
);

pub fn native_package(package: &[u8]) -> io::Result<Vec<u8>> {
    let mut product: Value = serde_json::from_slice(package)
        .map_err(|error| invalid(format!("project package.json: {error}")))?;
    let vscode = text(&product["engines"], "vscode", 128)?.to_owned();
    let fields = product
        .as_object_mut()
        .ok_or_else(|| invalid("project package.json must be an object"))?;
    for field in ["bin", "dependencies", "devDependencies", "scripts"] {
        fields.remove(field);
    }
    fields.insert(
        "agentdesklinkProfile".to_owned(),
        Value::String("native".to_owned()),
    );
    fields.insert(
        "description".to_owned(),
        Value::String(
            "Native Rust MCP server for configured sites and approved browser and desktop actions"
                .to_owned(),
        ),
    );
    fields.insert(
        "engines".to_owned(),
        serde_json::json!({ "vscode": vscode }),
    );
    let files = [
        "dist/extension/extension.cjs",
        "dist/extension/host-assets.json",
        "runtime/**",
        "config",
        "media",
        "LICENSE",
        "README.md",
    ];
    fields.insert("files".to_owned(), serde_json::json!(files));
    serde_json::to_vec(&product).map_err(|error| invalid(format!("native package.json: {error}")))
}

pub fn content_types(files: impl Iterator<Item = String>) -> String {
    let extensions: BTreeSet<_> = files
        .filter_map(|name| {
            name.rsplit_once('.')
                .map(|(_, ext)| ext.to_ascii_lowercase())
        })
        .collect();
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">",
    );
    // Keep the dot-prefixed extensions that vsce uses for the existing components.
    for (ext, mime) in [
        ("cjs", "application/octet-stream"),
        ("css", "text/css"),
        ("exe", "application/octet-stream"),
        ("js", "application/javascript"),
        ("json", "application/json"),
        ("md", "text/markdown"),
        ("mit", "application/octet-stream"),
        ("png", "image/png"),
        ("svg", "image/svg+xml"),
        ("txt", "text/plain"),
        ("vsixmanifest", "text/xml"),
    ] {
        if ext == "vsixmanifest" || extensions.contains(ext) {
            write!(
                xml,
                "<Default Extension=\".{ext}\" ContentType=\"{mime}\"/>"
            )
            .unwrap();
        }
    }
    xml.push_str("</Types>\n");
    xml
}

fn text<'a>(value: &'a Value, field: &str, max: usize) -> io::Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|str| !str.is_empty() && str.len() <= max)
        .ok_or_else(|| invalid(format!("invalid package field: {field}")))
}

pub(super) fn package_version(product: &Value) -> io::Result<&str> {
    let version = text(product, "version", 128)?;
    semver::Version::parse(version).map_err(|_| invalid("invalid package version"))?;
    Ok(version)
}

pub(super) fn escape(text: &str) -> io::Result<String> {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\t' => escaped.push_str("&#x9;"),
            '\n' => escaped.push_str("&#xA;"),
            '\r' => escaped.push_str("&#xD;"),
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {
                return Err(invalid("invalid XML character in package metadata"))
            }
            ch => escaped.push(ch),
        }
    }
    Ok(escaped)
}

pub fn vsix_manifest(package: &[u8], target: Target) -> io::Result<String> {
    let product: Value =
        serde_json::from_slice(package).map_err(|e| invalid(format!("package.json: {e}")))?;
    if text(&product, "name", 128)? != "agentdesklink"
        || text(&product, "publisher", 128)? != "agentdesklink"
        || text(&product, "agentdesklinkProfile", 32)? != "native"
        || text(&product, "main", 128)? != "./dist/extension/extension.cjs"
        || text(&product, "icon", 128)? != "media/extension-icon.png"
        || product.get("bin").is_some()
        || product
            .get("dependencies")
            .is_some_and(|value| !value.as_object().is_some_and(|map| map.is_empty()))
    {
        return Err(invalid(
            "invalid native product identity, profile, or package entry points",
        ));
    }
    let version = package_version(&product)?;
    let engines = &product["engines"];
    if engines.as_object().is_none_or(|fields| fields.len() != 1) {
        return Err(invalid(
            "the native package must declare only the VS Code engine",
        ));
    }
    let engine = escape(text(engines, "vscode", 128)?)?;
    let title = escape(text(&product, "displayName", 256)?)?;
    let description = escape(text(&product, "description", 4096)?)?;
    let mut branding = String::new();
    if let Some(banner) = product.get("galleryBanner") {
        let color = escape(text(banner, "color", 32)?)?;
        let theme = escape(text(banner, "theme", 16)?)?;
        write!(
            branding,
            r#"<Property Id="Microsoft.VisualStudio.Services.Branding.Color" Value="{color}"/>
            <Property Id="Microsoft.VisualStudio.Services.Branding.Theme" Value="{theme}"/>"#
        )
        .unwrap();
    }
    let platform = target.name;
    Ok(format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<PackageManifest Version="2.0.0" xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011" xmlns:d="http://schemas.microsoft.com/developer/vsx-schema-design/2011">
    <Metadata>
        <Identity Language="en-US" Id="agentdesklink" Version="{version}" Publisher="agentdesklink" TargetPlatform="{platform}"/>
        <DisplayName>{title}</DisplayName>
        <Description xml:space="preserve">{description}</Description>
        <Tags>rust</Tags>
        <Categories></Categories>
        <GalleryFlags>Public</GalleryFlags>
        <Properties>
            <Property Id="Microsoft.VisualStudio.Code.Engine" Value="{engine}"/>
            <Property Id="Microsoft.VisualStudio.Code.ExtensionDependencies" Value=""/>
            <Property Id="Microsoft.VisualStudio.Code.ExtensionPack" Value=""/>
            <Property Id="Microsoft.VisualStudio.Code.ExtensionKind" Value="workspace"/>
            <Property Id="Microsoft.VisualStudio.Code.LocalizedLanguages" Value=""/>
            <Property Id="Microsoft.VisualStudio.Code.EnabledApiProposals" Value=""/>
            <Property Id="Microsoft.VisualStudio.Code.ExecutesCode" Value="true"/>
            {branding}
            <Property Id="Microsoft.VisualStudio.Services.GitHubFlavoredMarkdown" Value="true"/>
            <Property Id="Microsoft.VisualStudio.Services.Content.Pricing" Value="Free"/>
        </Properties>
        <License>extension/LICENSE.txt</License>
        <Icon>extension/media/extension-icon.png</Icon>
    </Metadata>
    <Installation>
        <InstallationTarget Id="Microsoft.VisualStudio.Code"/>
    </Installation>
    <Dependencies/>
    <Assets>
        <Asset Type="Microsoft.VisualStudio.Code.Manifest" Path="extension/package.json" Addressable="true"/>
        <Asset Type="Microsoft.VisualStudio.Services.Content.Details" Path="extension/readme.md" Addressable="true"/>
        <Asset Type="Microsoft.VisualStudio.Services.Content.License" Path="extension/LICENSE.txt" Addressable="true"/>
        <Asset Type="Microsoft.VisualStudio.Services.Icons.Default" Path="extension/media/extension-icon.png" Addressable="true"/>
    </Assets>
</PackageManifest>
"#
    ))
}
