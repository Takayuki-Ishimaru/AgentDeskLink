use crate::manifest;
use flate2::read::DeflateDecoder;
use rawzip::{
    CompressionMethod, RECOMMENDED_BUFFER_SIZE, ReaderAt, ZipArchive, ZipArchiveEntryWayfinder,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek, SeekFrom},
};

const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXPANDED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CENTRAL_BYTES: u32 = 4 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: u16 = 4096;
const MAX_PACKAGE_BYTES: u64 = 128 * 1024;
const MAX_MANIFEST_BYTES: u64 = 8 * 1024;
const MAX_RUNTIME_BYTES: u64 = 128 * 1024 * 1024;
const MAX_HELPER_BYTES: u64 = 64 * 1024 * 1024;
const PACKAGE: &str = "extension/package.json";
const MANIFEST: &str = "extension/runtime/manifest.json";

fn ordinary_component_archive(source: &mut (impl Read + Seek)) -> Option<(u64, usize)> {
    let len = source.seek(SeekFrom::End(0)).ok()?;
    if !(22..=MAX_ARCHIVE_BYTES).contains(&len) {
        return None;
    }
    // Bound central-directory work before asking the ZIP reader to allocate
    // its index. Component VSIXs do not require ZIP64 or split archives.
    let tail_len = len.min(42 + u64::from(u16::MAX)) as usize;
    source.seek(SeekFrom::End(-(tail_len as i64))).ok()?;
    let mut tail = vec![0; tail_len];
    source.read_exact(&mut tail).ok()?;
    let (offset, end) = tail.windows(22).enumerate().rev().find(|(i, entry)| {
        entry.starts_with(b"PK\x05\x06")
            && i + 22 + usize::from(u16::from_le_bytes([entry[20], entry[21]])) == tail_len
    })?;
    let count = u16::from_le_bytes([end[10], end[11]]);
    let central_size = u32::from_le_bytes(end[12..16].try_into().ok()?);
    let central_offset = u32::from_le_bytes(end[16..20].try_into().ok()?);
    if end[4..8] != [0, 0, 0, 0]
        || end[8..10] != end[10..12]
        || !(1..=MAX_ARCHIVE_ENTRIES).contains(&count)
        || central_size < u32::from(count) * 46
        || central_size > MAX_CENTRAL_BYTES
        || (offset >= 20 && tail[offset - 20..].starts_with(b"PK\x06\x07"))
        || u64::from(central_offset) + u64::from(central_size)
            != len - tail_len as u64 + offset as u64
    {
        return None;
    }
    Some((u64::from(central_offset), usize::from(count)))
}

fn acceptable_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && name
            .strip_suffix('/')
            .unwrap_or(name)
            .split('/')
            .all(|part| !part.is_empty() && !part.ends_with(['.', ' ']))
}

struct FileEntry {
    wayfinder: ZipArchiveEntryWayfinder,
    compression: CompressionMethod,
    length: u64,
    compressed: u64,
}

fn read_entry<R: ReaderAt, T>(
    archive: &ZipArchive<R>,
    file: &FileEntry,
    limit: u64,
    read: impl FnOnce(&mut dyn Read) -> Option<T>,
) -> Option<T> {
    if !(1..=limit).contains(&file.length) || file.compressed > limit {
        return None;
    }
    let entry = archive.get_entry(file.wayfinder).ok()?;
    match file.compression {
        CompressionMethod::STORE => {
            read(&mut entry.verifying_reader(entry.reader()).take(limit + 1))
        }
        CompressionMethod::DEFLATE => read(
            &mut entry
                .verifying_reader(DeflateDecoder::new(entry.reader()))
                .take(limit + 1),
        ),
        _ => None,
    }
}

fn read_text<R: ReaderAt>(archive: &ZipArchive<R>, file: &FileEntry, limit: u64) -> Option<String> {
    read_entry(archive, file, limit, |reader| {
        let mut text = String::new();
        reader.read_to_string(&mut text).ok()?;
        (text.len() as u64 == file.length).then_some(text)
    })
}

fn verify_file<R: ReaderAt>(
    archive: &ZipArchive<R>,
    files: &HashMap<String, FileEntry>,
    path: &str,
    digest: &str,
    limit: u64,
) -> Option<()> {
    let file = files.get(&format!("extension/runtime/{path}"))?;
    read_entry(archive, file, limit, |reader| {
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 64 * 1024];
        let mut length = 0u64;
        loop {
            let read = reader.read(&mut buffer).ok()?;
            if read == 0 {
                break;
            }
            length += read as u64;
            if length > file.length {
                return None;
            }
            hash.update(&buffer[..read]);
        }
        (length == file.length && format!("{:x}", hash.finalize()) == digest).then_some(())
    })
}

fn inspect(mut source: impl Read + Seek, request: &[u8], max_expanded_bytes: u64) -> Option<()> {
    let expected: Value = serde_json::from_slice(request).ok()?;
    let platform = expected["platform"].as_str()?;
    let target = manifest::host(&expected).ok()?;
    let version = expected["version"].as_str()?;
    let (directory_offset, expected_count) = ordinary_component_archive(&mut source)?;
    let mut buffer = vec![0; RECOMMENDED_BUFFER_SIZE];
    let archive = ZipArchive::from_seekable(source, &mut buffer).ok()?;
    if archive.directory_offset() != directory_offset {
        return None;
    }
    let mut entries = archive.entries(&mut buffer);
    let mut local_buffer = vec![0; RECOMMENDED_BUFFER_SIZE];
    let mut names = HashSet::new();
    let mut files = HashMap::new();
    let mut ranges = Vec::new();
    let mut expanded_bytes = 0u64;
    while let Some(file) = entries.next_entry().ok()? {
        let raw_name = file.file_path();
        let name = std::str::from_utf8(raw_name.as_ref()).ok()?;
        let flags = file.flags();
        let compression = file.compression_method();
        let kind = if file.is_dir() { 0o040000 } else { 0o100000 };
        let mode = file.mode().value() & 0o170000;
        let folded = name.trim_end_matches('/').to_lowercase();
        if names.len() >= expected_count
            || !acceptable_name(name)
            || (mode != 0 && mode != kind)
            || flags.is_encrypted()
            || flags.is_masked()
            || !matches!(
                compression,
                CompressionMethod::STORE | CompressionMethod::DEFLATE
            )
            || folded
                .split('/')
                .any(|part| part == "node_modules" || part == "node" || part == "node.exe")
            || folded == "extension/dist/src/server.js"
            || !names.insert(folded)
        {
            return None;
        }
        let wayfinder = file.wayfinder();
        let entry = archive.get_entry(wayfinder).ok()?;
        let local = entry.local_header(&mut local_buffer).ok()?;
        let (start, end) = entry.compressed_data_range();
        let length = file.uncompressed_size_hint();
        let compressed = file.compressed_size_hint();
        expanded_bytes = expanded_bytes.checked_add(length)?;
        // ZIP readers may resolve names from either header. Require them to
        // agree before handing the original file to the installer.
        if local.file_path().as_ref() != raw_name.as_ref()
            || local.flags() != flags
            || local.compression_method() != compression
            || (!flags.has_data_descriptor()
                && (local.crc32() != file.crc32()
                    || local.uncompressed_size_hint() != length
                    || local.compressed_size_hint() != compressed))
            || end > directory_offset
            || start <= file.local_header_offset()
            || end.checked_sub(start)? != compressed
            || (file.is_dir() && length != 0)
            || expanded_bytes > max_expanded_bytes
        {
            return None;
        }
        ranges.push((file.local_header_offset(), end));
        if !file.is_dir() {
            files.insert(
                name.to_owned(),
                FileEntry {
                    wayfinder,
                    compression,
                    length,
                    compressed,
                },
            );
        }
    }
    ranges.sort_unstable();
    if names.len() != expected_count || ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return None;
    }
    let product: Value = serde_json::from_str(&read_text(
        &archive,
        files.get(PACKAGE)?,
        MAX_PACKAGE_BYTES,
    )?)
    .ok()?;
    if product["name"] != "agentdesklink"
        || product["publisher"] != "agentdesklink"
        || product["version"] != version
        || product["agentdesklinkProfile"] != "native"
        || product
            .get("dependencies")
            .is_some_and(|value| value.as_object().is_none_or(|deps| !deps.is_empty()))
    {
        return None;
    }
    let manifest = manifest::parse(&json!({
        "text": read_text(&archive, files.get(MANIFEST)?, MAX_MANIFEST_BYTES)?,
        "platform": platform,
        "target": target,
        "child": true
    }))
    .ok()?;
    let component = manifest.get("manifest")?;
    if component["schemaVersion"] != 4 {
        return None;
    }
    verify_file(
        &archive,
        &files,
        component["executable"].as_str()?,
        component["sha256"].as_str()?,
        MAX_RUNTIME_BYTES,
    )?;
    if !component["helper"].is_null() {
        let helper = &component["helper"];
        verify_file(
            &archive,
            &files,
            helper["executable"].as_str()?,
            helper["sha256"].as_str()?,
            MAX_HELPER_BYTES,
        )?;
    }
    Some(())
}

pub fn verify_native_update_archive(source: impl Read + Seek, request: &[u8]) -> bool {
    inspect(source, request, MAX_EXPANDED_BYTES).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::{CompressionMethod, ZipWriter, write::FileOptions};

    fn fixture(
        changed_product: impl FnOnce(&mut Value),
        changed_runtime: impl FnOnce(&mut Value),
        extra: &[(&str, &[u8])],
    ) -> Vec<u8> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let options = FileOptions::default().compression_method(CompressionMethod::Deflated);
        let mut product = json!({
            "name": "agentdesklink", "publisher": "agentdesklink", "version": "2.0.0",
            "agentdesklinkProfile": "native",
        });
        let mut runtime = json!({
            "schemaVersion": 4, "target": "linux-x64", "executable": "agentdesklink",
            "sha256": format!("{:x}", Sha256::digest(b"fixture")), "helper": null,
        });
        changed_product(&mut product);
        changed_runtime(&mut runtime);
        for (entry, data) in [
            (PACKAGE, product.to_string()),
            (MANIFEST, runtime.to_string()),
            ("extension/runtime/agentdesklink", "fixture".to_owned()),
        ] {
            zip.start_file(entry, options).unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
        for &(name, bytes) in extra {
            zip.start_file(name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn check(bytes: Vec<u8>, max_expanded_bytes: u64) -> bool {
        inspect(
            Cursor::new(bytes),
            br#"{"platform":"linux","arch":"x64","version":"2.0.0"}"#,
            max_expanded_bytes,
        )
        .is_some()
    }

    #[test]
    fn validates_native_archive_metadata_exactly() {
        let check = |bytes| check(bytes, MAX_EXPANDED_BYTES);
        assert!(check(fixture(|_| {}, |_| {}, &[])));
        assert!(!check(fixture(
            |product| product["agentdesklinkProfile"] = json!("compatibility"),
            |_| {},
            &[],
        )));
        assert!(!check(fixture(
            |_| {},
            |runtime| runtime["target"] = json!("linux-arm64"),
            &[],
        )));
        assert!(!check(fixture(
            |_| {},
            |_| {},
            &[("extension/PACKAGE.JSON", b"extra")],
        )));
        assert!(!check(fixture(
            |_| {},
            |_| {},
            &[("extension/runtime/Node", b"extra")],
        )));
    }

    #[test]
    fn total_expansion_includes_unrelated_entries() {
        const BUDGET: u64 = 1024;
        let oversized = fixture(|_| {}, |_| {}, &[("extension/media/extra", &[0; 4096])]);
        assert!(oversized.len() < BUDGET as usize);
        assert!(!check(oversized, BUDGET));
        assert!(check(
            fixture(|_| {}, |_| {}, &[("extension/media/first", &[0; 512])]),
            BUDGET,
        ));
        assert!(!check(
            fixture(
                |_| {},
                |_| {},
                &[
                    ("extension/media/first", &[0; 512]),
                    ("extension/media/second", &[0; 512]),
                ],
            ),
            BUDGET,
        ));
    }
}
