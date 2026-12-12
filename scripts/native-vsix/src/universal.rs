use crate::extension_build::{parse_host_index, HOST_INDEX, MAX_HOST_FILE};
use crate::{
    check_native_runtime, component_file_sets, copy_exact, entry_name, invalid, metadata, options,
    output_path, runtime_assembly::open_input, RuntimeManifest, Target, MAX_HELPER, MAX_RUNTIME,
};
use roxmltree::{Document, ParsingOptions};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use zip::{ZipArchive, ZipWriter};

const TARGETS: [&str; 3] = ["darwin-arm64", "win32-x64", "linux-x64"];
const TYPES: &str = "[Content_Types].xml";
const VSIX: &str = "extension.vsixmanifest";
const PRODUCT: &str = "extension/package.json";
const RUNTIME: &str = "extension/runtime/";
const INDEX: &str = "extension/runtime/manifest.json";
const TYPES_NAMESPACE: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const VSIX_NAMESPACE: &str = "http://schemas.microsoft.com/developer/vsx-schema/2011";
const MAX_COMPONENT: u64 = 1024 * 1024 * 1024;
const MAX_ENTRY: u64 = 256 * 1024 * 1024;
const MAX_SPECIAL: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;

struct Entry {
    index: usize,
    size: u64,
    mode: u32,
    digest: String,
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TypeKind {
    Default,
    Override,
}

type TypeDefinitions = BTreeMap<(TypeKind, String), (String, String)>;

struct Component {
    target: Target,
    version: String,
    archive: ZipArchive<File>,
    files: BTreeMap<String, Entry>,
    types: TypeDefinitions,
    manifest: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentVerification {
    pub target: &'static str,
    pub version: String,
    pub files: usize,
    pub executable_sha256: String,
    pub desktop_helper_sha256: Option<String>,
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 512
        && !name
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b'\\' || b == b':')
        && name.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn xml(bytes: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| invalid("invalid UTF-8 in component XML"))
}

fn parse_xml(text: &str) -> io::Result<Document<'_>> {
    Document::parse_with_options(
        text,
        ParsingOptions {
            nodes_limit: 4096,
            ..ParsingOptions::default()
        },
    )
    .map_err(|error| invalid(format!("invalid component XML: {error}")))
}

fn universal_manifest(text: &str, target: &str, version: &str) -> io::Result<String> {
    let document = parse_xml(text)?;
    let root = document.root_element();
    let namespace = root.tag_name().namespace();
    if !root.has_tag_name("PackageManifest") || !matches!(namespace, None | Some(VSIX_NAMESPACE)) {
        return Err(invalid("unsupported VSIX manifest root"));
    }
    let mut identities = root
        .descendants()
        .filter(|node| node.has_tag_name("Identity"));
    let Some(identity) = identities.next() else {
        return Err(invalid("VSIX manifest has no identity"));
    };
    if identities.next().is_some()
        || !identity
            .parent_element()
            .is_some_and(|parent| parent.has_tag_name("Metadata") && parent.parent() == Some(root))
        || identity.tag_name().namespace() != namespace
        || identity.attribute("Id") != Some("agentdesklink")
        || identity.attribute("Publisher") != Some("agentdesklink")
        || identity.attribute("TargetPlatform") != Some(target)
    {
        return Err(invalid("VSIX identity or target mismatch"));
    }
    if identity.attribute("Version") != Some(version) {
        return Err(invalid("VSIX version mismatch"));
    }
    let mut target_attributes = identity
        .attributes()
        .filter(|attribute| attribute.name() == "TargetPlatform");
    let platform = target_attributes
        .next()
        .ok_or_else(|| invalid("missing VSIX target attribute"))?;
    if platform.namespace().is_some() || target_attributes.next().is_some() {
        return Err(invalid("ambiguous VSIX target attribute"));
    }
    let mut result = text.to_owned();
    result.replace_range(platform.range(), "");
    Ok(result)
}

fn relocate(name: &str, target: &str) -> String {
    if let Some(relative) = name.strip_prefix(RUNTIME) {
        format!("{RUNTIME}{target}/{relative}")
    } else {
        name.to_owned()
    }
}

fn insert_type(
    types: &mut TypeDefinitions,
    kind: TypeKind,
    name: String,
    mime: String,
) -> io::Result<()> {
    let key = (kind, name.to_ascii_lowercase());
    if let Some((_, previous)) = types.get(&key) {
        if previous != &mime {
            return Err(invalid(format!("conflicting content types for {name}")));
        }
    } else {
        types.insert(key, (name, mime));
    }
    Ok(())
}

fn content_types(
    text: &str,
    target: &str,
    files: &BTreeMap<String, Entry>,
) -> io::Result<TypeDefinitions> {
    let doc = parse_xml(text)?;
    let root = doc.root_element();
    if !root.has_tag_name((TYPES_NAMESPACE, "Types")) {
        return Err(invalid("unsupported content types XML root"));
    }
    let mut result = BTreeMap::new();
    for node in root.children().filter(|node| node.is_element()) {
        let mime = node
            .attribute("ContentType")
            .filter(|mime| !mime.is_empty() && mime.len() <= 256)
            .ok_or_else(|| invalid("missing or invalid content type"))?;
        let (kind, name) = if node.has_tag_name((TYPES_NAMESPACE, "Default")) {
            let extension = node
                .attribute("Extension")
                .filter(|extension| {
                    !extension.is_empty()
                        && extension.len() <= 64
                        && extension
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                })
                .ok_or_else(|| invalid("missing or invalid content type extension"))?;
            (TypeKind::Default, extension.to_owned())
        } else if node.has_tag_name((TYPES_NAMESPACE, "Override")) {
            let part = node
                .attribute("PartName")
                .and_then(|path| path.strip_prefix('/'))
                .filter(|part| safe_name(part) && files.contains_key(*part))
                .ok_or_else(|| invalid("invalid content type part path"))?;
            (TypeKind::Override, format!("/{}", relocate(part, target)))
        } else {
            return Err(invalid("unknown content type element"));
        };
        insert_type(&mut result, kind, name, mime.to_owned())?;
    }
    Ok(result)
}

fn merged_content_types(components: &[Component]) -> io::Result<String> {
    let mut types = BTreeMap::new();
    for component in components {
        for (&(kind, _), (name, mime)) in &component.types {
            insert_type(&mut types, kind, name.clone(), mime.clone())?;
        }
    }
    let mut xml =
        format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Types xmlns=\"{TYPES_NAMESPACE}\">");
    for ((kind, _), (name, mime)) in types {
        let (tag, attr) = match kind {
            TypeKind::Default => ("Default", "Extension"),
            TypeKind::Override => ("Override", "PartName"),
        };
        write!(
            xml,
            "<{tag} {attr}=\"{}\" ContentType=\"{}\"/>",
            metadata::escape(&name)?,
            metadata::escape(&mime)?
        )
        .unwrap();
    }
    xml.push_str("</Types>\n");
    Ok(xml)
}

fn scan(path: &Path, expected_version: Option<&str>, buffer: &mut [u8]) -> io::Result<Component> {
    let (file, _) = open_input(path, MAX_COMPONENT)?;
    let mut archive = ZipArchive::new(file)?;
    if archive.len() > MAX_ENTRIES {
        return Err(invalid("component entry budget exceeded"));
    }
    let mut seen = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut special = BTreeMap::new();
    let mut directories = Vec::new();
    let mut total = 0_u64;
    let host_name = entry_name(HOST_INDEX);
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        let raw = std::str::from_utf8(entry.name_raw())
            .map_err(|_| invalid("non-UTF-8 ZIP entry name"))?;
        let directory = raw.ends_with('/');
        let name = raw.strip_suffix('/').unwrap_or(raw).to_owned();
        if !safe_name(&name) {
            return Err(invalid(format!("unsafe ZIP path: {name}")));
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(invalid(format!(
                "duplicate or case-colliding ZIP path: {name}"
            )));
        }
        let mode = entry.unix_mode().unwrap_or(0);
        let kind = mode & 0o170000;
        if kind == 0o120000 {
            return Err(invalid(format!("archive symlink is forbidden: {name}")));
        }
        let expected_kind = if directory { 0o040000 } else { 0o100000 };
        if kind != 0 && kind != expected_kind {
            return Err(invalid(format!("unsupported ZIP entry type: {name}")));
        }
        if directory {
            if entry.size() != 0 {
                return Err(invalid(format!("nonempty ZIP directory entry: {name}")));
            }
            directories.push(name);
            continue;
        }
        let size = entry.size();
        if size > MAX_ENTRY || total + size > MAX_COMPONENT {
            return Err(invalid(format!("component size budget exceeded: {name}")));
        }
        total += size;
        let digest = if matches!(name.as_str(), TYPES | VSIX | PRODUCT | INDEX) || name == host_name
        {
            if size > MAX_SPECIAL {
                return Err(invalid(format!(
                    "component metadata size budget exceeded: {name}"
                )));
            }
            let mut bytes = Vec::with_capacity(size as usize);
            let digest = copy_exact(entry, size, &name, true, &mut bytes, buffer)?.unwrap();
            special.insert(name.clone(), bytes);
            digest
        } else {
            copy_exact(entry, size, &name, true, &mut io::sink(), buffer)?.unwrap()
        };
        files.insert(
            name,
            Entry {
                index,
                size,
                mode,
                digest,
            },
        );
    }

    let get = |name: &str| -> io::Result<&[u8]> {
        special
            .get(name)
            .map(Vec::as_slice)
            .ok_or_else(|| invalid(format!("missing component metadata: {name}")))
    };
    let runtime: RuntimeManifest = serde_json::from_slice(get(INDEX)?)
        .map_err(|error| invalid(format!("invalid native runtime manifest: {error}")))?;
    let target = Target::parse(&runtime.target)
        .ok_or_else(|| invalid("unsupported native component target"))?;
    let (sha256, helper) = check_native_runtime(runtime, target)?;
    let product: Value = serde_json::from_slice(get(PRODUCT)?)
        .map_err(|error| invalid(format!("invalid product manifest: {error}")))?;
    if product["name"] != "agentdesklink"
        || product["publisher"] != "agentdesklink"
        || product["agentdesklinkProfile"] != "native"
        || product.get("bin").is_some()
        || product.get("dependencies").is_some_and(|value| {
            !value.is_null() && !value.as_object().is_some_and(|map| map.is_empty())
        })
    {
        return Err(invalid("native product identity or profile mismatch"));
    }
    let version = product["version"]
        .as_str()
        .filter(|version| version.len() <= 128 && semver::Version::parse(version).is_ok())
        .ok_or_else(|| invalid("invalid component product version"))?;
    if expected_version.is_some_and(|expected| version != expected) {
        return Err(invalid("product version mismatch"));
    }
    let host = parse_host_index(
        special
            .get(&host_name)
            .ok_or_else(|| invalid("missing VS Code host asset index"))?,
    )?;
    let (required, allowed) = component_file_sets(target, helper.is_some());
    let allowed: BTreeSet<_> = allowed.iter().map(|name| entry_name(name)).collect();
    for name in files.keys() {
        if !matches!(name.as_str(), TYPES | VSIX) && !allowed.contains(name) {
            return Err(invalid(format!("unexpected native component path: {name}")));
        }
    }
    for name in directories {
        let prefix = format!("{name}/");
        if !allowed.iter().any(|file| file.starts_with(&prefix)) {
            return Err(invalid(format!(
                "unexpected native component directory: {name}"
            )));
        }
    }
    for name in required {
        let name = entry_name(&name);
        if files.get(&name).is_none_or(|entry| entry.size == 0) {
            return Err(invalid(format!("missing or empty component file: {name}")));
        }
    }
    for (name, digest) in host {
        let entry = &files[&entry_name(&name)];
        if entry.size > MAX_HOST_FILE || entry.digest != digest {
            return Err(invalid(format!("invalid VS Code host asset: {name}")));
        }
    }
    let verify_program = |name: &str, digest: &str, limit: u64| -> io::Result<()> {
        let Some(entry) = files
            .get(&format!("{RUNTIME}{name}"))
            .filter(|entry| entry.size <= limit && entry.digest == digest)
        else {
            return Err(invalid(format!("invalid native {name} size or checksum")));
        };
        if target.unix_executables() && entry.mode & 0o100 == 0 {
            return Err(invalid(format!(
                "native {name} lacks owner execute permission"
            )));
        }
        Ok(())
    };
    verify_program(target.executable, &sha256, MAX_RUNTIME)?;
    if let Some(helper) = helper {
        verify_program(&helper.executable, &helper.sha256, MAX_HELPER)?;
    }
    let manifest = universal_manifest(xml(get(VSIX)?)?, target.name, version)?;
    let types = content_types(xml(get(TYPES)?)?, target.name, &files)?;
    Ok(Component {
        target,
        version: version.to_owned(),
        archive,
        files,
        types,
        manifest,
    })
}

/// Verify the archived files and runtime digests of a single native component in place.
pub fn verify_component(
    path: &Path,
    expected_target: Option<Target>,
    expected_version: Option<&str>,
    require_desktop_helper: bool,
) -> io::Result<ComponentVerification> {
    let mut buffer = vec![0; 64 * 1024];
    let component = scan(path, expected_version, &mut buffer)?;
    let target = component.target;
    if let Some(expected) = expected_target.filter(|expected| expected.name != target.name) {
        return Err(invalid(format!(
            "component target mismatch: expected {}, found {}",
            expected.name, target.name
        )));
    }
    let desktop_helper_sha256 = component
        .files
        .get(&format!("{RUNTIME}{}", target.helper))
        .map(|entry| entry.digest.clone());
    if require_desktop_helper && desktop_helper_sha256.is_none() {
        return Err(invalid("native component is missing its desktop helper"));
    }
    Ok(ComponentVerification {
        target: target.name,
        version: component.version,
        files: component.files.len(),
        executable_sha256: component.files[&format!("{RUNTIME}{}", target.executable)]
            .digest
            .clone(),
        desktop_helper_sha256,
    })
}

fn shared(component: &Component) -> BTreeMap<&str, (&str, u64)> {
    component
        .files
        .iter()
        .filter(|(name, _)| !name.starts_with(RUNTIME) && !matches!(name.as_str(), TYPES | VSIX))
        .map(|(name, entry)| (name.as_str(), (entry.digest.as_str(), entry.size)))
        .collect()
}

pub fn assemble_universal(components: &[PathBuf], version: &str, output: &Path) -> io::Result<()> {
    if components.len() != TARGETS.len() {
        return Err(invalid(
            "exactly three native component VSIX paths are required",
        ));
    }
    if semver::Version::parse(version).is_err() || version.contains('+') {
        return Err(invalid("invalid universal product version"));
    }
    let output = output_path(output)?;
    let mut buffer = vec![0; 64 * 1024];
    let mut by_target = BTreeMap::new();
    for path in components {
        let component = scan(path, Some(version), &mut buffer)
            .map_err(|error| invalid(format!("{}: {error}", path.display())))?;
        let target = component.target.name;
        if !TARGETS.contains(&target) {
            return Err(invalid(format!(
                "{}: unsupported universal component target",
                path.display()
            )));
        }
        if by_target.insert(target, component).is_some() {
            return Err(invalid(format!("duplicate component target: {target}")));
        }
    }
    let mut ordered = TARGETS
        .iter()
        .map(|target| {
            by_target
                .remove(target)
                .ok_or_else(|| invalid(format!("missing component target: {target}")))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let first = &ordered[0];
    let common = shared(first);
    for component in &ordered[1..] {
        let other = shared(component);
        if let Some(name) = common
            .keys()
            .chain(other.keys())
            .find(|name| common.get(*name) != other.get(*name))
        {
            return Err(invalid(format!("shared file conflict: {name}")));
        }
    }

    let mut temporary = tempfile::NamedTempFile::new_in(output.parent().unwrap())?;
    let mut zip = ZipWriter::new(BufWriter::new(temporary.as_file_mut()));
    let index = json!({"schemaVersion": 3, "targets": TARGETS}).to_string() + "\n";
    for (name, bytes) in [
        (TYPES, merged_content_types(&ordered)?),
        (VSIX, first.manifest.clone()),
        (INDEX, index),
    ] {
        zip.start_file(name, options(false))?;
        zip.write_all(bytes.as_bytes())?;
    }
    for (position, component) in ordered.iter_mut().enumerate() {
        for (name, entry) in &component.files {
            if matches!(name.as_str(), TYPES | VSIX)
                || (position != 0 && !name.starts_with(RUNTIME))
            {
                continue;
            }
            let archive_name = relocate(name, component.target.name);
            let permissions = match entry.mode & 0o777 {
                0 => 0o644,
                mode => mode,
            };
            zip.start_file(archive_name, options(false).unix_permissions(permissions))?;
            let reader = component.archive.by_index(entry.index)?;
            let copied = copy_exact(reader, entry.size, name, true, &mut zip, &mut buffer)?;
            if copied.as_deref() != Some(entry.digest.as_str()) {
                return Err(invalid(format!(
                    "component changed during assembly: {name}"
                )));
            }
        }
    }
    zip.finish()?.flush()?;
    drop(zip);
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(output)
        .map_err(|failure| failure.error)?;
    Ok(())
}
