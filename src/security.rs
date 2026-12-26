use quick_xml::Reader;
use quick_xml::events::Event;
use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;
use zip::ZipArchive;

/// Hard security & DoS bounds for untrusted PPTX archives, XML parts, and assets.
pub const MAX_ZIP_ENTRIES: usize = 10_000;
pub const MAX_ZIP_ENTRY_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB
pub const MAX_ZIP_TOTAL_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB
pub const MAX_XML_PART_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB
pub const MAX_ASSET_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB
/// Guard against extreme compression bombs on entries larger than 1 MiB.
pub const MAX_COMPRESSION_RATIO: f64 = 200.0;
pub const RATIO_CHECK_MIN_BYTES: u64 = 1024 * 1024;

pub const MAX_XML_DEPTH: usize = 256;
pub const MAX_CANVAS_PT: f32 = 10_000.0;
pub const MAX_IMAGE_DIM: u32 = 16_384;
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;
pub const MAX_SLIDES: usize = 2_000;
pub const MAX_NODE_DEPTH: usize = 64;
pub const MAX_TOTAL_NODES: usize = 10_000;
pub const MAX_TABLE_CELLS: usize = 50_000;
pub const MAX_CARDS_COLUMNS: u16 = 64;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum SecurityError {
    #[error("unsafe archive entry path rejected: '{0}'")]
    UnsafeArchivePath(String),
    #[error("archive entry count {count} exceeds limit {limit}")]
    TooManyEntries { count: usize, limit: usize },
    #[error("archive entry '{name}' exceeds max uncompressed size ({limit} bytes)")]
    EntryTooLarge { name: String, limit: u64 },
    #[error("archive total uncompressed size exceeds limit ({limit} bytes)")]
    TotalSizeExceeded { limit: u64 },
    #[error("suspicious compression ratio ({ratio:.1}x) on archive entry '{name}'")]
    CompressionBomb { name: String, ratio: f64 },
    #[error("DTD declaration is forbidden in OOXML/SVG part '{0}'")]
    ForbiddenDtd(String),
    #[error("XML nesting depth exceeds {limit} in '{part}'")]
    XmlTooDeep { part: String, limit: usize },
    #[error("malformed XML in '{part}': {reason}")]
    MalformedXml { part: String, reason: String },
    #[error("invalid UTF-8 in '{part}'")]
    InvalidUtf8 { part: String },
    #[error("unsafe hyperlink URL rejected: '{0}'")]
    UnsafeUrl(String),
    #[error("unsafe asset path rejected: '{0}'")]
    UnsafeAssetPath(String),
    #[error("asset path '{path}' escapes configured asset root '{root}'")]
    AssetOutsideRoot { path: String, root: String },
    #[error("file '{path}' exceeds max allowed size ({limit} bytes)")]
    FileTooLarge { path: String, limit: u64 },
    #[error("OPC relationship target '{target}' escapes package root from '{source_part}'")]
    TargetEscapesPackage { source_part: String, target: String },
    #[error("ZIP error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Tracks cumulative uncompressed bytes read across an entire ZIP archive.
#[derive(Debug, Default, Clone, Copy)]
pub struct ZipBudget {
    pub bytes_read: u64,
    pub max_total: u64,
}

impl ZipBudget {
    pub const fn standard() -> Self {
        Self {
            bytes_read: 0,
            max_total: MAX_ZIP_TOTAL_BYTES,
        }
    }

    pub fn consume(&mut self, n: u64) -> Result<(), SecurityError> {
        self.bytes_read = self.bytes_read.saturating_add(n);
        if self.bytes_read > self.max_total {
            return Err(SecurityError::TotalSizeExceeded {
                limit: self.max_total,
            });
        }
        Ok(())
    }
}

/// Validate a ZIP entry name against Zip Slip (path traversal, absolute paths, drive letters, NUL, backslashes).
pub fn validate_zip_entry_name(name: &str) -> Result<String, SecurityError> {
    if name.is_empty() || name.contains('\0') || name.contains('\\') {
        return Err(SecurityError::UnsafeArchivePath(name.to_string()));
    }
    if name.starts_with('/') {
        return Err(SecurityError::UnsafeArchivePath(name.to_string()));
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(SecurityError::UnsafeArchivePath(name.to_string()));
    }
    let is_dir = name.ends_with('/');
    let trimmed = if is_dir {
        &name[..name.len() - 1]
    } else {
        name
    };
    if trimmed.is_empty() {
        return Err(SecurityError::UnsafeArchivePath(name.to_string()));
    }
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || is_windows_reserved_name(seg) {
            return Err(SecurityError::UnsafeArchivePath(name.to_string()));
        }
    }
    let p = Path::new(trimmed);
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return Err(SecurityError::UnsafeArchivePath(name.to_string())),
        }
    }
    Ok(name.to_string())
}

/// Validate that every entry in `archive` is within entry-count limits and has a safe relative name.
pub fn scan_archive_names<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
) -> Result<Vec<String>, SecurityError> {
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(SecurityError::TooManyEntries {
            count: archive.len(),
            limit: MAX_ZIP_ENTRIES,
        });
    }
    let mut names = Vec::with_capacity(archive.len());
    let mut seen_lower = std::collections::HashSet::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let raw_name = entry.name()?.into_owned();
        if raw_name.ends_with('/') {
            let _ = validate_zip_entry_name(&raw_name)?;
            continue;
        }
        let clean = validate_zip_entry_name(&raw_name)?;
        if !seen_lower.insert(clean.to_ascii_lowercase()) {
            return Err(SecurityError::UnsafeArchivePath(format!(
                "duplicate archive entry (case-insensitive): {clean}"
            )));
        }
        names.push(clean);
    }
    Ok(names)
}

pub(crate) fn is_windows_reserved_name(seg: &str) -> bool {
    let stem = seg
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.']);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Read a single ZIP entry with hard per-entry, total-budget, and compression-ratio limits.
/// Does NOT trust the declared ZIP header `size()` alone.
pub fn read_zip_entry_bounded<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    max_entry_bytes: u64,
    budget: &mut ZipBudget,
) -> Result<Vec<u8>, SecurityError> {
    validate_zip_entry_name(name)?;
    let mut file = archive.by_name(name)?;
    let compressed = file.compressed_size();
    let declared = file.size();
    if declared > max_entry_bytes {
        return Err(SecurityError::EntryTooLarge {
            name: name.to_string(),
            limit: max_entry_bytes,
        });
    }
    let cap = declared.min(1024 * 1024) as usize;
    let mut buf = Vec::with_capacity(cap);
    let mut limited = (&mut file).take(max_entry_bytes.saturating_add(1));
    limited.read_to_end(&mut buf)?;
    let actual = buf.len() as u64;
    if actual > max_entry_bytes {
        return Err(SecurityError::EntryTooLarge {
            name: name.to_string(),
            limit: max_entry_bytes,
        });
    }
    if actual >= RATIO_CHECK_MIN_BYTES {
        let denom = compressed.max(1) as f64;
        let ratio = actual as f64 / denom;
        if ratio > MAX_COMPRESSION_RATIO {
            return Err(SecurityError::CompressionBomb {
                name: name.to_string(),
                ratio,
            });
        }
    }
    budget.consume(actual)?;
    Ok(buf)
}

/// Read a UTF-8 XML ZIP entry with bounds, UTF-8 check, and optional DTD/well-formedness check.
pub fn read_zip_xml<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    budget: &mut ZipBudget,
) -> Result<String, SecurityError> {
    let bytes = read_zip_entry_bounded(archive, name, MAX_XML_PART_BYTES, budget)?;
    let xml = String::from_utf8(bytes).map_err(|_| SecurityError::InvalidUtf8 {
        part: name.to_string(),
    })?;
    reject_xml_dtd_and_check_depth(&xml, name)?;
    Ok(xml)
}

/// Reject `<!DOCTYPE` (forbidden by ECMA-376 Part 2 §9.1.4) and verify XML nesting depth & well-formedness.
pub fn reject_xml_dtd_and_check_depth(xml: &str, part: &str) -> Result<(), SecurityError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = true;
    let mut depth = 0usize;
    loop {
        match reader.read_event() {
            Ok(Event::DocType(_)) => return Err(SecurityError::ForbiddenDtd(part.to_string())),
            Ok(Event::Start(_)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(SecurityError::XmlTooDeep {
                        part: part.to_string(),
                        limit: MAX_XML_DEPTH,
                    });
                }
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => {
                return Err(SecurityError::MalformedXml {
                    part: part.to_string(),
                    reason: e.to_string(),
                });
            }
        }
    }
    if depth != 0 {
        return Err(SecurityError::MalformedXml {
            part: part.to_string(),
            reason: format!("unclosed XML element(s): depth={depth}"),
        });
    }
    Ok(())
}

/// Strip XML 1.0 illegal control characters (keeping `\t`, `\n`, `\r`) so emitted XML cannot corrupt PowerPoint.
pub fn sanitize_xml_text(s: &str) -> Cow<'_, str> {
    let is_illegal = |c: char| -> bool {
        let u = c as u32;
        (u <= 0x08)
            || u == 0x0B
            || u == 0x0C
            || (0x0E..=0x1F).contains(&u)
            || u == 0xFFFE
            || u == 0xFFFF
    };
    if s.chars().any(is_illegal) {
        Cow::Owned(s.chars().filter(|&c| !is_illegal(c)).collect())
    } else {
        Cow::Borrowed(s)
    }
}

/// Resolve an OPC relationship `Target` relative to the owning part (e.g. `ppt/slides/slide1.xml` + `../media/image1.png`).
/// Returns a normalized package-relative path without a leading `/`.
pub fn resolve_opc_target(source_part: &str, target: &str) -> Result<String, SecurityError> {
    if target.is_empty() || target.contains('\0') || target.contains('\\') {
        return Err(SecurityError::TargetEscapesPackage {
            source_part: source_part.to_string(),
            target: target.to_string(),
        });
    }
    // Strip optional URL fragment (e.g. `slide2.xml#256`).
    let clean = target.split('#').next().unwrap_or(target);
    if clean.is_empty() {
        return Ok(source_part.to_string());
    }
    let mut stack: Vec<&str> = Vec::new();
    if let Some(abs) = clean.strip_prefix('/') {
        for seg in abs.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    return Err(SecurityError::TargetEscapesPackage {
                        source_part: source_part.to_string(),
                        target: target.to_string(),
                    });
                }
                s => stack.push(s),
            }
        }
    } else {
        if let Some((dir, _)) = source_part.rsplit_once('/') {
            for seg in dir.split('/') {
                if !seg.is_empty() {
                    stack.push(seg);
                }
            }
        }
        for seg in clean.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    if stack.pop().is_none() {
                        return Err(SecurityError::TargetEscapesPackage {
                            source_part: source_part.to_string(),
                            target: target.to_string(),
                        });
                    }
                }
                s => stack.push(s),
            }
        }
    }
    if stack.is_empty() {
        return Err(SecurityError::TargetEscapesPackage {
            source_part: source_part.to_string(),
            target: target.to_string(),
        });
    }
    let joined = stack.join("/");
    validate_zip_entry_name(&joined)
}

/// Convert a `.rels` path (e.g. `ppt/slides/_rels/slide1.xml.rels` or `_rels/.rels`) back to its owning source part.
pub fn owner_part_for_rels(rels_path: &str) -> Option<String> {
    if rels_path == "_rels/.rels" {
        return Some(String::new());
    }
    let without_ext = rels_path.strip_suffix(".rels")?;
    let (prefix, file) = without_ext.rsplit_once("/_rels/")?;
    Some(format!("{prefix}/{file}"))
}

/// Compute the `.rels` path for an OPC part (e.g. `ppt/slides/slide1.xml` -> `ppt/slides/_rels/slide1.xml.rels`).
pub fn rels_path_for_part(part: &str) -> String {
    if part.is_empty() {
        return "_rels/.rels".to_string();
    }
    match part.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part}.rels"),
    }
}

/// Allow only safe hyperlink URL schemes (`https://`, `http://`, `mailto:`, or internal `#anchor`).
pub fn validate_hyperlink_url(url: &str) -> Result<(), SecurityError> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(|c| c.is_control()) {
        return Err(SecurityError::UnsafeUrl(url.to_string()));
    }
    if trimmed.starts_with('#') {
        return Ok(());
    }
    let lc = trimmed.to_ascii_lowercase();
    if lc.starts_with("https://") || lc.starts_with("http://") || lc.starts_with("mailto:") {
        return Ok(());
    }
    Err(SecurityError::UnsafeUrl(url.to_string()))
}

/// Resolve a local asset path safely (rejects NUL and URL schemes; enforces `asset_root` containment when set).
pub fn resolve_asset_path(
    raw: &str,
    base_dir: &Path,
    asset_root: Option<&Path>,
) -> Result<PathBuf, SecurityError> {
    if raw.is_empty() || raw.contains('\0') || raw.chars().any(|c| c.is_control()) {
        return Err(SecurityError::UnsafeAssetPath(raw.to_string()));
    }
    let lc = raw.trim().to_ascii_lowercase();
    for scheme in [
        "http://",
        "https://",
        "file://",
        "ftp://",
        "data:",
        "javascript:",
    ] {
        if lc.starts_with(scheme) {
            return Err(SecurityError::UnsafeAssetPath(raw.to_string()));
        }
    }
    let p = Path::new(raw);
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    };
    let canon = fs::canonicalize(&candidate)?;
    if let Some(root) = asset_root {
        let canon_root = fs::canonicalize(root)?;
        if !canon.starts_with(&canon_root) {
            return Err(SecurityError::AssetOutsideRoot {
                path: raw.to_string(),
                root: root.display().to_string(),
            });
        }
    }
    Ok(canon)
}

/// Read a local file with an upper size limit before allocation.
pub fn read_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, SecurityError> {
    let meta = fs::metadata(path)?;
    if meta.len() > max_bytes {
        return Err(SecurityError::FileTooLarge {
            path: path.display().to_string(),
            limit: max_bytes,
        });
    }
    let file = File::open(path)?;
    let mut buf = Vec::with_capacity(meta.len().min(4 * 1024 * 1024) as usize);
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(SecurityError::FileTooLarge {
            path: path.display().to_string(),
            limit: max_bytes,
        });
    }
    Ok(buf)
}

/// Write `data` atomically to `path` via a unique sibling temp file and rename.
pub fn write_file_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        fs::create_dir_all(dir)?;
    }
    let dir = parent.unwrap_or_else(|| Path::new("."));
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{fname}.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}
