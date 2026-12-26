//! File loading, multi-file concatenation, transparent archive/stream decompression,
//! clipboard byte loading, and atomic file saving (FO-1..FO-5, FO-13..FO-15, FS-1..FS-8).

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use bzip2_rs::DecoderReader as Bz2Decoder;
use flate2::read::GzDecoder;
use ruzstd::decoding::StreamingDecoder as ZstdDecoder;
use sevenz_rust2::{ArchiveReader as SevenZReader, EntryDecision, Password};
use tar::Archive as TarArchive;
use tempfile::NamedTempFile;
use zip::ZipArchive;

use crate::error::IoError;
use crate::record::{Record, SaveTerminator, SourceTerminator};
use crate::scanner::{
    load_records_from_reader, load_records_from_reader_with_limit, LoadOutput, MllpEnvelope,
    ScannerConfig,
};

/// User-editable list of file open/save dialog filter patterns (FO-1, FO-2, FS-3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFilterList {
    patterns: Vec<String>,
    active_index: usize,
}

impl Default for FileFilterList {
    fn default() -> Self {
        Self {
            patterns: vec![
                "*.*".to_string(),
                "*.dat".to_string(),
                "*.txt".to_string(),
                "*.hl7".to_string(),
            ],
            active_index: 0,
        }
    }
}

impl FileFilterList {
    /// Return all configured filter patterns.
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Return the currently active filter pattern.
    pub fn active_pattern(&self) -> &str {
        self.patterns
            .get(self.active_index)
            .map(String::as_str)
            .unwrap_or("*.*")
    }

    /// Select the active filter by index.
    pub fn set_active_index(&mut self, index: usize) -> bool {
        if index < self.patterns.len() {
            self.active_index = index;
            true
        } else {
            false
        }
    }

    /// Add a new filter pattern. Unlimited depth; rejects empty or duplicate patterns (FO-2).
    pub fn add_pattern(&mut self, pattern: impl Into<String>) -> Result<(), IoError> {
        let trimmed = pattern.into().trim().to_string();
        if trimmed.is_empty()
            || self
                .patterns
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&trimmed))
        {
            return Err(IoError::InvalidFilterPattern { pattern: trimmed });
        }
        self.patterns.push(trimmed);
        Ok(())
    }

    /// Remove a filter pattern by value. Returns `true` if removed.
    pub fn remove_pattern(&mut self, pattern: &str) -> bool {
        if let Some(pos) = self
            .patterns
            .iter()
            .position(|existing| existing.eq_ignore_ascii_case(pattern))
        {
            self.patterns.remove(pos);
            if pos < self.active_index {
                self.active_index -= 1;
            } else if self.active_index >= self.patterns.len() && !self.patterns.is_empty() {
                self.active_index = self.patterns.len() - 1;
            }
            true
        } else {
            false
        }
    }
}

/// Progress update emitted during multi-file or large-file loads (FO-13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadProgress {
    /// Number of files completed so far.
    pub files_done: usize,
    /// Total number of files to load.
    pub total_files: usize,
    /// Cumulative bytes read across completed files.
    pub bytes_read: u64,
}

/// Output of loading one or more files in memory (FO-3, FO-14, D-2).
#[derive(Debug)]
pub struct MultiLoadOutput {
    /// All records concatenated in lexicographic file order.
    pub records: Vec<Record>,
    /// Sorted list of source file paths actually loaded.
    pub loaded_paths: Vec<PathBuf>,
    /// `true` if any file contained non-HL7 data.
    pub saw_non_hl7: bool,
    /// `true` if loading aborted early on non-HL7 data in `Strict` mode (FO-11).
    pub aborted_on_non_hl7: bool,
    /// `true` if loading was canceled via the cancel flag (FO-13).
    pub canceled: bool,
    /// Total uncompressed/stream bytes read.
    pub total_bytes_read: u64,
}

/// Options controlling record serialization on save (FS-4, FS-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SaveOptions {
    /// Segment terminator policy (`Preserve`, `Cr`, `CrLf`, `Lf`) (FS-5).
    pub term_mode: SaveTerminator,
    /// Optional MLLP disk envelope wrapping (`SB + record + ED + EB`) (FS-4).
    pub disk_envelope: Option<MllpEnvelope>,
}

/// Maximum decompressed bytes read from a single compressed stream or archive entry (512 MiB) to
/// guard against decompression bombs.
pub const MAX_DECOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum cumulative decompressed bytes read across all entries of a multi-entry archive (2 GiB).
pub const MAX_TOTAL_ARCHIVE_DECOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Compression codec wrapping a file or tar stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionCodec {
    /// Uncompressed stream.
    None,
    /// Gzip (`.gz`).
    Gz,
    /// Bzip2 (`.bz2`).
    Bz2,
    /// XZ / LZMA2 (`.xz`).
    Xz,
    /// Zstandard (`.zst`).
    Zst,
}

/// Detected container or compression format for an input file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedFormat {
    /// Uncompressed plain file.
    Plain,
    /// Unsupported legacy `.Z` (LZW compress) format.
    UnsupportedCompressZ,
    /// Single-stream compressed file (`.gz`, `.bz2`, `.xz`, `.zst`).
    SingleStream(CompressionCodec),
    /// `.zip` archive.
    Zip,
    /// `.tar` or compressed tarball (`.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`, `.tar.xz`/`.txz`, `.tar.zst`/`.tzst`).
    Tar(CompressionCodec),
    /// `.7z` archive.
    SevenZ,
}

/// Detect container/compression format from the file name's extension (including compound
/// extensions such as `.tar.gz` and `.tar.zst`). Returns `None` if no known archive/compressed
/// extension is present.
pub fn detect_format_by_extension(path: &Path) -> Option<DetectedFormat> {
    // Reject uppercase `.Z` explicitly (FO-5, D-6).
    if path.extension() == Some(std::ffi::OsStr::new("Z")) {
        return Some(DetectedFormat::UnsupportedCompressZ);
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())?
        .to_ascii_lowercase();

    if file_name.ends_with(".tar.gz") || file_name.ends_with(".tgz") {
        return Some(DetectedFormat::Tar(CompressionCodec::Gz));
    }
    if file_name.ends_with(".tar.bz2") || file_name.ends_with(".tbz2") {
        return Some(DetectedFormat::Tar(CompressionCodec::Bz2));
    }
    if file_name.ends_with(".tar.xz") || file_name.ends_with(".txz") {
        return Some(DetectedFormat::Tar(CompressionCodec::Xz));
    }
    if file_name.ends_with(".tar.zst") || file_name.ends_with(".tzst") {
        return Some(DetectedFormat::Tar(CompressionCodec::Zst));
    }

    let ext = path.extension().and_then(|e| e.to_str())?;
    if ext.eq_ignore_ascii_case("tar") {
        Some(DetectedFormat::Tar(CompressionCodec::None))
    } else if ext.eq_ignore_ascii_case("zip") {
        Some(DetectedFormat::Zip)
    } else if ext.eq_ignore_ascii_case("7z") {
        Some(DetectedFormat::SevenZ)
    } else if ext.eq_ignore_ascii_case("gz") {
        Some(DetectedFormat::SingleStream(CompressionCodec::Gz))
    } else if ext.eq_ignore_ascii_case("bz2") {
        Some(DetectedFormat::SingleStream(CompressionCodec::Bz2))
    } else if ext.eq_ignore_ascii_case("xz") {
        Some(DetectedFormat::SingleStream(CompressionCodec::Xz))
    } else if ext.eq_ignore_ascii_case("zst") {
        Some(DetectedFormat::SingleStream(CompressionCodec::Zst))
    } else {
        None
    }
}

/// Detect container/compression format from magic bytes when unambiguous.
pub fn detect_format_from_magic(magic: &[u8]) -> Option<DetectedFormat> {
    if magic.starts_with(&[0x1F, 0x9D]) {
        Some(DetectedFormat::UnsupportedCompressZ)
    } else if magic.starts_with(&[0x1F, 0x8B]) {
        Some(DetectedFormat::SingleStream(CompressionCodec::Gz))
    } else if magic.starts_with(b"BZh") {
        Some(DetectedFormat::SingleStream(CompressionCodec::Bz2))
    } else if magic.starts_with(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00]) {
        Some(DetectedFormat::SingleStream(CompressionCodec::Xz))
    } else if magic.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        Some(DetectedFormat::SingleStream(CompressionCodec::Zst))
    } else if magic.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        Some(DetectedFormat::SevenZ)
    } else if magic.starts_with(&[0x50, 0x4B, 0x03, 0x04]) {
        Some(DetectedFormat::Zip)
    } else {
        None
    }
}

/// Detect container/compression format by extension first, falling back to magic bytes.
pub fn detect_format_with_magic(path: &Path) -> Result<DetectedFormat, IoError> {
    let magic = peek_magic_bytes(path)?;
    // Always reject .Z magic even if extension was renamed.
    if magic.starts_with(&[0x1F, 0x9D]) {
        return Ok(DetectedFormat::UnsupportedCompressZ);
    }
    if let Some(fmt) = detect_format_by_extension(path) {
        return Ok(fmt);
    }
    Ok(detect_format_from_magic(&magic).unwrap_or(DetectedFormat::Plain))
}

/// Return `true` if `path` has a recognized compressed-stream or archive extension.
pub fn is_compressed_or_archive_extension(path: &Path) -> bool {
    matches!(
        detect_format_by_extension(path),
        Some(
            DetectedFormat::SingleStream(_)
                | DetectedFormat::Zip
                | DetectedFormat::Tar(_)
                | DetectedFormat::SevenZ
        )
    )
}

/// Return `true` if `path` is a multi-entry archive (`.zip`, `.tar*`, or `.7z`) by extension or
/// magic bytes.
pub fn is_multi_entry_archive(path: &Path) -> bool {
    if matches!(
        detect_format_by_extension(path),
        Some(DetectedFormat::Zip | DetectedFormat::Tar(_) | DetectedFormat::SevenZ)
    ) {
        return true;
    }
    peek_magic_bytes(path)
        .ok()
        .and_then(|m| detect_format_from_magic(&m))
        .is_some_and(|fmt| {
            matches!(
                fmt,
                DetectedFormat::Zip | DetectedFormat::Tar(_) | DetectedFormat::SevenZ
            )
        })
}

struct XzReader {
    pipe: Option<std::io::PipeReader>,
    worker: Option<JoinHandle<Result<(), lzma_rs::error::Error>>>,
    sticky_err: Option<String>,
}

impl XzReader {
    fn new<R: BufRead + Send + 'static>(mut input: R) -> std::io::Result<Self> {
        let (rx, mut tx) = std::io::pipe()?;
        let worker = std::thread::spawn(move || lzma_rs::xz_decompress(&mut input, &mut tx));
        Ok(Self {
            pipe: Some(rx),
            worker: Some(worker),
            sticky_err: None,
        })
    }
}

impl Read for XzReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(ref msg) = self.sticky_err {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                msg.clone(),
            ));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let Some(pipe) = self.pipe.as_mut() else {
            return Ok(0);
        };
        let n = pipe.read(buf)?;
        if n == 0 {
            self.pipe = None;
            if let Some(handle) = self.worker.take() {
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        self.sticky_err = Some(msg.clone());
                        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, msg));
                    }
                    Err(_) => {
                        let msg = "xz decoder thread panicked".to_string();
                        self.sticky_err = Some(msg.clone());
                        return Err(std::io::Error::other(msg));
                    }
                }
            }
        }
        Ok(n)
    }
}

/// Open a streaming decoder for the given `CompressionCodec` over `file`.
pub(crate) fn open_stream_decoder(
    file: File,
    codec: CompressionCodec,
    path: &Path,
) -> Result<Box<dyn Read + Send>, IoError> {
    let reader = BufReader::new(file);
    match codec {
        CompressionCodec::None => Ok(Box::new(reader)),
        CompressionCodec::Gz => Ok(Box::new(GzDecoder::new(reader))),
        CompressionCodec::Bz2 => Ok(Box::new(Bz2Decoder::new(reader))),
        CompressionCodec::Xz => {
            let xz = XzReader::new(reader).map_err(|source| IoError::FileIo {
                path: path.to_path_buf(),
                source,
            })?;
            Ok(Box::new(xz))
        }
        CompressionCodec::Zst => {
            let zst = ZstdDecoder::new(reader).map_err(|e| IoError::Archive {
                path: path.to_path_buf(),
                message: e.to_string(),
            })?;
            Ok(Box::new(zst))
        }
    }
}

/// List non-directory regular entry names inside a multi-entry archive (`.zip`, `.tar*`, `.7z`).
pub fn list_archive_entries(path: &Path) -> Result<Vec<String>, IoError> {
    let fmt = detect_format_with_magic(path)?;
    match fmt {
        DetectedFormat::Zip => {
            let file = File::open(path).map_err(|source| IoError::FileIo {
                path: path.to_path_buf(),
                source,
            })?;
            let mut archive = ZipArchive::new(file).map_err(|e| IoError::Zip {
                path: path.to_path_buf(),
                message: e.to_string(),
            })?;
            let mut entries = Vec::new();
            for i in 0..archive.len() {
                let entry = archive.by_index(i).map_err(|e| IoError::Zip {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                })?;
                if !entry.is_dir() {
                    entries.push(entry.name().replace('\\', "/"));
                }
            }
            Ok(entries)
        }
        DetectedFormat::Tar(codec) => {
            let file = File::open(path).map_err(|source| IoError::FileIo {
                path: path.to_path_buf(),
                source,
            })?;
            let stream = open_stream_decoder(file, codec, path)?;
            let mut archive = TarArchive::new(stream);
            let mut entries = Vec::new();
            let iter = archive.entries().map_err(|e| IoError::Archive {
                path: path.to_path_buf(),
                message: e.to_string(),
            })?;
            for entry_res in iter {
                let entry = entry_res.map_err(|e| IoError::Archive {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                })?;
                if entry.header().entry_type().is_file() {
                    let name = entry
                        .path()
                        .map_err(|e| IoError::Archive {
                            path: path.to_path_buf(),
                            message: e.to_string(),
                        })?
                        .to_string_lossy()
                        .replace('\\', "/");
                    entries.push(name);
                }
            }
            Ok(entries)
        }
        DetectedFormat::SevenZ => {
            let archive =
                SevenZReader::open(path, Password::empty()).map_err(|e| IoError::Archive {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                })?;
            let entries = archive
                .archive()
                .files
                .iter()
                .filter(|f| !f.is_directory())
                .map(|f| f.name().replace('\\', "/"))
                .collect();
            Ok(entries)
        }
        _ => Err(IoError::Archive {
            path: path.to_path_buf(),
            message: "not a multi-entry archive".to_string(),
        }),
    }
}

/// List non-directory entry names inside a `.zip` or multi-entry archive (FO-4, D-5).
///
/// Compatibility wrapper around [`list_archive_entries`].
pub fn list_zip_entries(path: &Path) -> Result<Vec<String>, IoError> {
    list_archive_entries(path)
}

/// Load specific entries (or the first regular entry if `entry_names` is `None`)
/// from a multi-entry archive (`.zip`, `.tar*`, `.7z`) by streaming decompression (FO-4, D-5).
pub fn load_archive_entries(
    path: &Path,
    entry_names: Option<&[String]>,
    config: ScannerConfig,
    cancel: &AtomicBool,
) -> Result<LoadOutput, IoError> {
    load_archive_entries_with_limit(path, entry_names, config, cancel, None)
}

/// Bounded variant of [`load_archive_entries`] that stops after parsing `max_messages` total records.
pub fn load_archive_entries_with_limit(
    path: &Path,
    entry_names: Option<&[String]>,
    config: ScannerConfig,
    cancel: &AtomicBool,
    max_messages: Option<usize>,
) -> Result<LoadOutput, IoError> {
    load_archive_entries_with_caps(
        path,
        entry_names,
        config,
        cancel,
        max_messages,
        MAX_DECOMPRESSED_BYTES,
        MAX_TOTAL_ARCHIVE_DECOMPRESSED_BYTES,
    )
}

fn load_archive_entries_with_caps(
    path: &Path,
    entry_names: Option<&[String]>,
    config: ScannerConfig,
    cancel: &AtomicBool,
    max_messages: Option<usize>,
    per_entry_cap: u64,
    total_archive_cap: u64,
) -> Result<LoadOutput, IoError> {
    match detect_format_with_magic(path)? {
        DetectedFormat::Zip => load_zip_entries_with_caps(
            path,
            entry_names,
            config,
            cancel,
            max_messages,
            per_entry_cap,
            total_archive_cap,
        ),
        DetectedFormat::Tar(codec) => load_tar_entries_with_caps(
            path,
            codec,
            entry_names,
            config,
            cancel,
            max_messages,
            per_entry_cap,
            total_archive_cap,
        ),
        DetectedFormat::SevenZ => load_7z_entries_with_caps(
            path,
            entry_names,
            config,
            cancel,
            max_messages,
            per_entry_cap,
            total_archive_cap,
        ),
        _ => Err(IoError::Archive {
            path: path.to_path_buf(),
            message: "not a multi-entry archive".to_string(),
        }),
    }
}

fn merge_load_output(
    all_records: &mut Vec<Record>,
    combined_summary: &mut crate::scanner::ScannerSummary,
    aborted_on_non_hl7: &mut bool,
    out: LoadOutput,
) -> bool {
    combined_summary.bytes_read = combined_summary
        .bytes_read
        .saturating_add(out.summary.bytes_read);
    combined_summary.saw_non_hl7 |= out.summary.saw_non_hl7;
    combined_summary.saw_mllp_envelope |= out.summary.saw_mllp_envelope;
    if combined_summary.detected_terminator == SourceTerminator::Unknown {
        combined_summary.detected_terminator = out.summary.detected_terminator;
    }
    all_records.extend(out.records);
    if out.aborted_on_non_hl7 {
        *aborted_on_non_hl7 = true;
        return true;
    }
    false
}

fn load_zip_entries_with_caps(
    path: &Path,
    entry_names: Option<&[String]>,
    config: ScannerConfig,
    cancel: &AtomicBool,
    max_messages: Option<usize>,
    per_entry_cap: u64,
    total_archive_cap: u64,
) -> Result<LoadOutput, IoError> {
    let file = File::open(path).map_err(|source| IoError::FileIo {
        path: path.to_path_buf(),
        source,
    })?;
    let mut archive = ZipArchive::new(file).map_err(|e| IoError::Zip {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;

    let targets: Vec<String> = match entry_names {
        Some(names) => names.to_vec(),
        None => {
            let mut first = None;
            for i in 0..archive.len() {
                let entry = archive.by_index(i).map_err(|e| IoError::Zip {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                })?;
                if !entry.is_dir() {
                    first = Some(entry.name().to_string());
                    break;
                }
            }
            first.into_iter().collect()
        }
    };

    let mut all_records = Vec::new();
    let mut combined_summary = crate::scanner::ScannerSummary::default();
    let mut aborted_on_non_hl7 = false;

    for name in targets {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let remaining_budget = total_archive_cap.saturating_sub(combined_summary.bytes_read);
        if remaining_budget == 0 {
            return Err(IoError::Archive {
                path: path.to_path_buf(),
                message: format!(
                    "total archive decompression limit ({total_archive_cap} bytes) exceeded"
                ),
            });
        }
        let remaining_msgs = match max_messages {
            Some(limit) => {
                let rem = limit.saturating_sub(all_records.len());
                if rem == 0 {
                    break;
                }
                Some(rem)
            }
            None => None,
        };
        let entry = archive.by_name(&name).map_err(|e| IoError::Zip {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        let entry_cap = per_entry_cap.min(remaining_budget);
        let out = load_records_from_reader_with_limit(
            BufReader::new(std::io::Read::take(entry, entry_cap)),
            config,
            cancel,
            remaining_msgs,
        )?;
        if merge_load_output(
            &mut all_records,
            &mut combined_summary,
            &mut aborted_on_non_hl7,
            out,
        ) {
            break;
        }
    }

    Ok(LoadOutput {
        records: all_records,
        summary: combined_summary,
        aborted_on_non_hl7,
    })
}

#[allow(clippy::too_many_arguments)]
fn load_tar_entries_with_caps(
    path: &Path,
    codec: CompressionCodec,
    entry_names: Option<&[String]>,
    config: ScannerConfig,
    cancel: &AtomicBool,
    max_messages: Option<usize>,
    per_entry_cap: u64,
    total_archive_cap: u64,
) -> Result<LoadOutput, IoError> {
    let file = File::open(path).map_err(|source| IoError::FileIo {
        path: path.to_path_buf(),
        source,
    })?;
    let stream = open_stream_decoder(file, codec, path)?;
    let mut archive = TarArchive::new(stream);

    let target_set: Option<HashSet<String>> =
        entry_names.map(|names| names.iter().map(|n| n.replace('\\', "/")).collect());

    let mut all_records = Vec::new();
    let mut combined_summary = crate::scanner::ScannerSummary::default();
    let mut aborted_on_non_hl7 = false;

    let iter = archive.entries().map_err(|e| IoError::Archive {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;
    for entry_res in iter {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let entry = entry_res.map_err(|e| IoError::Archive {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        // Ignore directories and non-regular tar entries (symlinks, hardlinks, devices, etc.).
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let entry_name = entry
            .path()
            .map_err(|e| IoError::Archive {
                path: path.to_path_buf(),
                message: e.to_string(),
            })?
            .to_string_lossy()
            .replace('\\', "/");

        if let Some(ref set) = target_set {
            if !set.contains(&entry_name) {
                continue;
            }
        }

        let remaining_budget = total_archive_cap.saturating_sub(combined_summary.bytes_read);
        if remaining_budget == 0 {
            return Err(IoError::Archive {
                path: path.to_path_buf(),
                message: format!(
                    "total archive decompression limit ({total_archive_cap} bytes) exceeded"
                ),
            });
        }
        let remaining_msgs = match max_messages {
            Some(limit) => {
                let rem = limit.saturating_sub(all_records.len());
                if rem == 0 {
                    break;
                }
                Some(rem)
            }
            None => None,
        };

        let entry_cap = per_entry_cap.min(remaining_budget);
        let out = load_records_from_reader_with_limit(
            BufReader::new(std::io::Read::take(entry, entry_cap)),
            config,
            cancel,
            remaining_msgs,
        )?;
        let aborted = merge_load_output(
            &mut all_records,
            &mut combined_summary,
            &mut aborted_on_non_hl7,
            out,
        );
        // Default mode (entry_names == None) loads only the first regular entry.
        if aborted || target_set.is_none() {
            break;
        }
    }

    Ok(LoadOutput {
        records: all_records,
        summary: combined_summary,
        aborted_on_non_hl7,
    })
}

fn load_7z_entries_with_caps(
    path: &Path,
    entry_names: Option<&[String]>,
    config: ScannerConfig,
    cancel: &AtomicBool,
    max_messages: Option<usize>,
    per_entry_cap: u64,
    total_archive_cap: u64,
) -> Result<LoadOutput, IoError> {
    let mut archive =
        SevenZReader::open(path, Password::empty()).map_err(|e| IoError::Archive {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;

    let target_set: Option<HashSet<String>> =
        entry_names.map(|names| names.iter().map(|n| n.replace('\\', "/")).collect());

    let mut all_records = Vec::new();
    let mut combined_summary = crate::scanner::ScannerSummary::default();
    let mut aborted_on_non_hl7 = false;
    let mut budget_exceeded = false;
    let mut scan_err: Option<IoError> = None;

    archive
        .for_each_entries_with_decision(|entry, reader| {
            if cancel.load(Ordering::Relaxed) {
                return Ok(EntryDecision::Stop);
            }
            if entry.is_directory() {
                return Ok(EntryDecision::Continue);
            }
            let entry_name = entry.name().replace('\\', "/");
            if let Some(ref set) = target_set {
                if !set.contains(&entry_name) {
                    return Ok(EntryDecision::Continue);
                }
            }

            let remaining_budget = total_archive_cap.saturating_sub(combined_summary.bytes_read);
            if remaining_budget == 0 {
                budget_exceeded = true;
                return Ok(EntryDecision::Stop);
            }
            let remaining_msgs = match max_messages {
                Some(limit) => {
                    let rem = limit.saturating_sub(all_records.len());
                    if rem == 0 {
                        return Ok(EntryDecision::Stop);
                    }
                    Some(rem)
                }
                None => None,
            };

            let entry_cap = per_entry_cap.min(remaining_budget);
            match load_records_from_reader_with_limit(
                BufReader::new(std::io::Read::take(reader, entry_cap)),
                config,
                cancel,
                remaining_msgs,
            ) {
                Ok(out) => {
                    let aborted = merge_load_output(
                        &mut all_records,
                        &mut combined_summary,
                        &mut aborted_on_non_hl7,
                        out,
                    );
                    if aborted || target_set.is_none() {
                        Ok(EntryDecision::Stop)
                    } else {
                        Ok(EntryDecision::Continue)
                    }
                }
                Err(err) => {
                    scan_err = Some(IoError::Scan(err));
                    Ok(EntryDecision::Stop)
                }
            }
        })
        .map_err(|e| IoError::Archive {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;

    if let Some(err) = scan_err {
        return Err(err);
    }
    if budget_exceeded {
        return Err(IoError::Archive {
            path: path.to_path_buf(),
            message: format!(
                "total archive decompression limit ({total_archive_cap} bytes) exceeded"
            ),
        });
    }

    Ok(LoadOutput {
        records: all_records,
        summary: combined_summary,
        aborted_on_non_hl7,
    })
}

/// Load specific entries (or the first non-directory entry if `entry_names` is `None`)
/// from a `.zip` or multi-entry archive by streaming decompression (FO-4, D-5).
///
/// Compatibility wrapper around [`load_archive_entries`].
pub fn load_zip_entries(
    path: &Path,
    entry_names: Option<&[String]>,
    config: ScannerConfig,
    cancel: &AtomicBool,
) -> Result<LoadOutput, IoError> {
    load_archive_entries(path, entry_names, config, cancel)
}

/// Bounded variant of [`load_zip_entries`] that stops after parsing `max_messages` total records.
///
/// Compatibility wrapper around [`load_archive_entries_with_limit`].
pub fn load_zip_entries_with_limit(
    path: &Path,
    entry_names: Option<&[String]>,
    config: ScannerConfig,
    cancel: &AtomicBool,
    max_messages: Option<usize>,
) -> Result<LoadOutput, IoError> {
    load_archive_entries_with_limit(path, entry_names, config, cancel, max_messages)
}

/// Load a single file from disk with transparent stream/archive decompression and `.Z` rejection
/// (FO-4, FO-5, FO-6..FO-11, FO-14, D-5, D-6).
pub fn load_file(
    path: &Path,
    config: ScannerConfig,
    cancel: &AtomicBool,
) -> Result<LoadOutput, IoError> {
    load_file_with_limit(path, config, cancel, None)
}

/// Bounded variant of [`load_file`] that stops scanning once `max_messages` records are parsed.
pub fn load_file_with_limit(
    path: &Path,
    config: ScannerConfig,
    cancel: &AtomicBool,
    max_messages: Option<usize>,
) -> Result<LoadOutput, IoError> {
    match detect_format_with_magic(path)? {
        DetectedFormat::UnsupportedCompressZ => Err(IoError::UnsupportedCompressFormat {
            path: path.to_path_buf(),
        }),
        DetectedFormat::SingleStream(codec) => {
            let file = File::open(path).map_err(|source| IoError::FileIo {
                path: path.to_path_buf(),
                source,
            })?;
            let decoder = open_stream_decoder(file, codec, path)?;
            Ok(load_records_from_reader_with_limit(
                BufReader::new(std::io::Read::take(decoder, MAX_DECOMPRESSED_BYTES)),
                config,
                cancel,
                max_messages,
            )?)
        }
        DetectedFormat::Zip | DetectedFormat::Tar(_) | DetectedFormat::SevenZ => {
            load_archive_entries_with_limit(path, None, config, cancel, max_messages)
        }
        DetectedFormat::Plain => {
            let file = File::open(path).map_err(|source| IoError::FileIo {
                path: path.to_path_buf(),
                source,
            })?;
            Ok(load_records_from_reader_with_limit(
                BufReader::new(file),
                config,
                cancel,
                max_messages,
            )?)
        }
    }
}

/// Multi-select open: sort paths lexicographically by name, concatenate all records in memory,
/// report progress, and respect cancellation (FO-3, FO-13, FO-14, G-4, D-2).
pub fn load_files<F>(
    paths: &[PathBuf],
    config: ScannerConfig,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<MultiLoadOutput, IoError>
where
    F: FnMut(LoadProgress),
{
    let mut sorted = paths.to_vec();
    sorted.sort_by(|a, b| {
        let name_a = a.file_name().unwrap_or_else(|| a.as_os_str());
        let name_b = b.file_name().unwrap_or_else(|| b.as_os_str());
        name_a.cmp(name_b).then_with(|| a.cmp(b))
    });

    let total_files = sorted.len();
    let mut records = Vec::new();
    let mut loaded_paths = Vec::with_capacity(total_files);
    let mut saw_non_hl7 = false;
    let mut aborted_on_non_hl7 = false;
    let mut total_bytes_read = 0u64;

    for (idx, path) in sorted.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(MultiLoadOutput {
                records,
                loaded_paths,
                saw_non_hl7,
                aborted_on_non_hl7,
                canceled: true,
                total_bytes_read,
            });
        }

        let out = load_file(&path, config, cancel)?;
        total_bytes_read += out.summary.bytes_read;
        saw_non_hl7 |= out.summary.saw_non_hl7;
        records.extend(out.records);
        loaded_paths.push(path);

        on_progress(LoadProgress {
            files_done: idx + 1,
            total_files,
            bytes_read: total_bytes_read,
        });

        if out.aborted_on_non_hl7 {
            aborted_on_non_hl7 = true;
            break;
        }
    }

    Ok(MultiLoadOutput {
        records,
        loaded_paths,
        saw_non_hl7,
        aborted_on_non_hl7,
        canceled: cancel.load(Ordering::Relaxed),
        total_bytes_read,
    })
}

/// Load records from raw in-memory bytes (e.g. clipboard paste, FO-15).
///
/// Marks records with `SourceTerminator::Unknown` so `SAVE-TERM = Preserve` emits CRLF (FS-5).
pub fn load_from_bytes(bytes: &[u8], config: ScannerConfig) -> Result<LoadOutput, IoError> {
    let cancel = AtomicBool::new(false);
    let mut out = load_records_from_reader(BufReader::new(bytes), config, &cancel)?;
    for rec in &mut out.records {
        rec.set_source_terminator(SourceTerminator::Unknown);
    }
    Ok(out)
}

/// Atomically save all `records` to `path` via a temp file in the destination directory + rename
/// (FS-1, FS-4, FS-5, FS-6, FS-7).
pub fn save_records_atomic(
    path: &Path,
    records: &[Record],
    opts: SaveOptions,
) -> Result<(), IoError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let temp = NamedTempFile::new_in(parent).map_err(|source| IoError::FileIo {
        path: path.to_path_buf(),
        source,
    })?;

    {
        let mut writer = BufWriter::new(temp.as_file());
        for rec in records {
            rec.write_to(&mut writer, opts.term_mode, opts.disk_envelope)
                .map_err(|source| IoError::FileIo {
                    path: path.to_path_buf(),
                    source,
                })?;
        }
        writer.flush().map_err(|source| IoError::FileIo {
            path: path.to_path_buf(),
            source,
        })?;
    }

    temp.persist(path).map_err(|err| IoError::AtomicPersist {
        path: path.to_path_buf(),
        source: err.error,
    })?;

    Ok(())
}

/// Atomically write raw `bytes` to `path` via a temp file in the destination directory + rename.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), IoError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let temp = NamedTempFile::new_in(parent).map_err(|source| IoError::FileIo {
        path: path.to_path_buf(),
        source,
    })?;

    {
        let mut writer = BufWriter::new(temp.as_file());
        writer.write_all(bytes).map_err(|source| IoError::FileIo {
            path: path.to_path_buf(),
            source,
        })?;
        writer.flush().map_err(|source| IoError::FileIo {
            path: path.to_path_buf(),
            source,
        })?;
    }

    temp.persist(path).map_err(|err| IoError::AtomicPersist {
        path: path.to_path_buf(),
        source: err.error,
    })?;

    Ok(())
}

/// Atomically save only the records at `indices` (preserving selection order, skipping out-of-bounds)
/// (FS-1, FS-7).
pub fn save_selected_records_atomic(
    path: &Path,
    records: &[Record],
    indices: &[usize],
    opts: SaveOptions,
) -> Result<(), IoError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let temp = NamedTempFile::new_in(parent).map_err(|source| IoError::FileIo {
        path: path.to_path_buf(),
        source,
    })?;

    {
        let mut writer = BufWriter::new(temp.as_file());
        for &idx in indices {
            if let Some(rec) = records.get(idx) {
                rec.write_to(&mut writer, opts.term_mode, opts.disk_envelope)
                    .map_err(|source| IoError::FileIo {
                        path: path.to_path_buf(),
                        source,
                    })?;
            }
        }
        writer.flush().map_err(|source| IoError::FileIo {
            path: path.to_path_buf(),
            source,
        })?;
    }

    temp.persist(path).map_err(|err| IoError::AtomicPersist {
        path: path.to_path_buf(),
        source: err.error,
    })?;

    Ok(())
}

fn peek_magic_bytes(path: &Path) -> Result<Vec<u8>, IoError> {
    let mut file = File::open(path).map_err(|source| IoError::FileIo {
        path: path.to_path_buf(),
        source,
    })?;
    let mut buf = [0u8; 8];
    let n = file.read(&mut buf).map_err(|source| IoError::FileIo {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(buf[..n].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter};
    use tempfile::TempDir;

    const SAMPLE_MSG: &[u8] =
        b"MSH|^~\\&|SEND|FAC|RECV|FAC|20260101120000||ADT^A01|MSG001|P|2.5\rPID|1||12345||DOE^JANE\r";

    #[test]
    fn decompression_bomb_caps_enforced_per_entry_and_total_archive() {
        let dir = TempDir::new().unwrap();
        let cancel = AtomicBool::new(false);
        let cfg = ScannerConfig::default();

        // Build a .tar with two 86-byte HL7 entries
        let tar_path = dir.path().join("bomb.tar");
        {
            let file = File::create(&tar_path).unwrap();
            let mut builder = tar::Builder::new(file);
            for name in ["a.hl7", "b.hl7"] {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(SAMPLE_MSG.len() as u64);
                hdr.set_mode(0o644);
                hdr.set_cksum();
                builder.append_data(&mut hdr, name, SAMPLE_MSG).unwrap();
            }
            builder.finish().unwrap();
        }

        // Per-entry cap smaller than entry length truncates entry
        let out_entry_cap = load_archive_entries_with_caps(
            &tar_path,
            Some(&["a.hl7".to_string()]),
            cfg,
            &cancel,
            None,
            40,
            1024,
        )
        .unwrap();
        assert!(out_entry_cap.summary.bytes_read <= 40);

        // Total-archive cap exhausted after first entry -> error on second entry
        let err_total_cap = load_archive_entries_with_caps(
            &tar_path,
            Some(&["a.hl7".to_string(), "b.hl7".to_string()]),
            cfg,
            &cancel,
            None,
            500,
            SAMPLE_MSG.len() as u64,
        );
        assert!(matches!(err_total_cap, Err(IoError::Archive { .. })));

        // Same total-archive cap check for .7z
        let sz_path = dir.path().join("bomb.7z");
        {
            let mut writer = ArchiveWriter::create(&sz_path).unwrap();
            for name in ["a.hl7", "b.hl7"] {
                writer
                    .push_archive_entry(ArchiveEntry::new_file(name), Some(SAMPLE_MSG))
                    .unwrap();
            }
            writer.finish().unwrap();
        }
        let err_7z_cap = load_archive_entries_with_caps(
            &sz_path,
            Some(&["a.hl7".to_string(), "b.hl7".to_string()]),
            cfg,
            &cancel,
            None,
            500,
            SAMPLE_MSG.len() as u64,
        );
        assert!(matches!(err_7z_cap, Err(IoError::Archive { .. })));

        // Same total-archive cap check for .zip
        let zip_path = dir.path().join("bomb.zip");
        {
            let file = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            for name in ["a.hl7", "b.hl7"] {
                zw.start_file(name, opts).unwrap();
                zw.write_all(SAMPLE_MSG).unwrap();
            }
            zw.finish().unwrap();
        }
        let err_zip_cap = load_archive_entries_with_caps(
            &zip_path,
            Some(&["a.hl7".to_string(), "b.hl7".to_string()]),
            cfg,
            &cancel,
            None,
            500,
            SAMPLE_MSG.len() as u64,
        );
        assert!(matches!(err_zip_cap, Err(IoError::Archive { .. })));
    }
}
