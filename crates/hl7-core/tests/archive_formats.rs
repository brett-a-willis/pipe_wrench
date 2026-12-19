use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use flate2::write::GzEncoder;
use flate2::Compression;
use hl7_core::{
    detect_format_by_extension, detect_format_with_magic, is_multi_entry_archive,
    list_archive_entries, load_archive_entries, load_archive_entries_with_limit, load_file,
    scan_directory, CompressionCodec, DetectedFormat, DirectoryScanConfig, FileScanStatus, IoError,
    ScannerConfig,
};
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use sevenz_rust2::{ArchiveEntry, ArchiveWriter};
use tempfile::TempDir;

const MSG1: &[u8] =
    b"MSH|^~\\&|SEND|FAC|RECV|FAC|20260101120000||ADT^A01|MSG001|P|2.5\rPID|1||12345||DOE^JANE\r";
const MSG2: &[u8] =
    b"MSH|^~\\&|SEND|FAC|RECV|FAC|20260101120100||ORU^R01|MSG002|P|2.5\rPID|1||67890||SMITH^JOHN\r";

// Minimal pure-Rust bzip2 encoder for programmatic test archive generation.
mod test_bz2 {
    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        bits: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                bits: 0,
            }
        }

        fn write_bits(&mut self, val: u32, count: u8) {
            for i in (0..count).rev() {
                let bit = ((val >> i) & 1) as u8;
                self.cur = (self.cur << 1) | bit;
                self.bits += 1;
                if self.bits == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.bits = 0;
                }
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.bits > 0 {
                self.cur <<= 8 - self.bits;
                self.bytes.push(self.cur);
            }
            self.bytes
        }
    }

    fn bz2_crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= (b as u32) << 24;
            for _ in 0..8 {
                if (crc & 0x8000_0000) != 0 {
                    crc = (crc << 1) ^ 0x04C1_1DB7;
                } else {
                    crc <<= 1;
                }
            }
        }
        !crc
    }

    fn rle1(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < data.len() {
            let b = data[i];
            let mut run = 1usize;
            while i + run < data.len() && data[i + run] == b && run < 255 {
                run += 1;
            }
            if run >= 4 {
                out.extend_from_slice(&[b, b, b, b, (run - 4) as u8]);
            } else {
                for _ in 0..run {
                    out.push(b);
                }
            }
            i += run;
        }
        out
    }

    fn bwt(data: &[u8]) -> (Vec<u8>, u32) {
        let n = data.len();
        let mut idx: Vec<usize> = (0..n).collect();
        idx.sort_by(|&a, &b| {
            for k in 0..n {
                let ca = data[(a + k) % n];
                let cb = data[(b + k) % n];
                if ca != cb {
                    return ca.cmp(&cb);
                }
            }
            a.cmp(&b)
        });
        let mut orig_ptr = 0u32;
        let mut last = Vec::with_capacity(n);
        for (pos, &rot) in idx.iter().enumerate() {
            if rot == 0 {
                orig_ptr = pos as u32;
            }
            last.push(data[(rot + n - 1) % n]);
        }
        (last, orig_ptr)
    }

    pub fn compress(input: &[u8]) -> Vec<u8> {
        let mut bw = BitWriter::new();
        // Header: BZh9
        for &b in b"BZh9" {
            bw.write_bits(b as u32, 8);
        }

        let crc = bz2_crc32(input);
        let rle = rle1(input);
        let (bwt_bytes, orig_ptr) = bwt(&rle);

        // Build symbol map & MTF + RLE0
        let mut in_use = [false; 256];
        for &b in &bwt_bytes {
            in_use[b as usize] = true;
        }
        let mut mtf_list: Vec<u8> = (0..=255u8).filter(|&b| in_use[b as usize]).collect();
        let alpha_size = mtf_list.len() + 2; // RUNA, RUNB, syms..., EOB

        let mut symbols: Vec<u16> = Vec::new();
        let mut run_zeros = 0usize;
        let flush_zeros = |run: &mut usize, syms: &mut Vec<u16>| {
            let mut r = *run;
            while r > 0 {
                if (r & 1) == 1 {
                    syms.push(0); // RUNA
                    r = (r - 1) / 2;
                } else {
                    syms.push(1); // RUNB
                    r = (r - 2) / 2;
                }
            }
            *run = 0;
        };

        for b in bwt_bytes {
            let pos = mtf_list.iter().position(|&x| x == b).unwrap();
            if pos == 0 {
                run_zeros += 1;
            } else {
                flush_zeros(&mut run_zeros, &mut symbols);
                mtf_list.remove(pos);
                mtf_list.insert(0, b);
                symbols.push((pos + 1) as u16);
            }
        }
        flush_zeros(&mut run_zeros, &mut symbols);
        symbols.push((alpha_size - 1) as u16); // EOB

        // Block header
        bw.write_bits(0x314159, 24);
        bw.write_bits(0x265359, 24);
        bw.write_bits(crc, 32);
        bw.write_bits(0, 1); // not randomised
        bw.write_bits(orig_ptr, 24);

        // Symbol bitmap
        let mut used_groups = 0u16;
        for g in 0..16 {
            if (0..16).any(|i| in_use[g * 16 + i]) {
                used_groups |= 1 << (15 - g);
            }
        }
        bw.write_bits(used_groups as u32, 16);
        for g in 0..16 {
            if (used_groups & (1 << (15 - g))) != 0 {
                let mut sub = 0u16;
                for i in 0..16 {
                    if in_use[g * 16 + i] {
                        sub |= 1 << (15 - i);
                    }
                }
                bw.write_bits(sub as u32, 16);
            }
        }

        // 2 identical Huffman tables with complete Kraft tree
        let num_trees = 2u32;
        bw.write_bits(num_trees, 3);
        let num_selectors = symbols.len().div_ceil(50) as u32;
        bw.write_bits(num_selectors, 15);
        for _ in 0..num_selectors {
            bw.write_bits(0, 1); // selector MTF = 0
        }

        // Assign lengths so sum(2^-len) == 1
        let mut bits = 1u8;
        while (1usize << bits) < alpha_size {
            bits += 1;
        }
        let extra = (1usize << bits) - alpha_size;
        let mut lengths = vec![bits; alpha_size];
        for len in lengths.iter_mut().take(extra) {
            *len = bits - 1;
        }

        // Canonical codes
        let mut codes = vec![0u32; alpha_size];
        let mut code = 0u32;
        for len in 1..=20u8 {
            for (sym, &l) in lengths.iter().enumerate() {
                if l == len {
                    codes[sym] = code;
                    code += 1;
                }
            }
            code <<= 1;
        }

        // Write 2 identical Huffman tables
        for _ in 0..num_trees {
            let mut cur_len = lengths[0];
            bw.write_bits(cur_len as u32, 5);
            for &target_len in &lengths {
                while cur_len < target_len {
                    bw.write_bits(2, 2); // 10 = +1
                    cur_len += 1;
                }
                while cur_len > target_len {
                    bw.write_bits(3, 2); // 11 = -1
                    cur_len -= 1;
                }
                bw.write_bits(0, 1); // 0 = done
            }
        }

        // Write encoded symbols
        for &sym in &symbols {
            bw.write_bits(codes[sym as usize], lengths[sym as usize]);
        }

        // End of stream
        bw.write_bits(0x177245, 24);
        bw.write_bits(0x385090, 24);
        bw.write_bits(crc, 32);
        bw.finish()
    }
}

fn make_tar_bytes(entries: &[(&str, &[u8])], include_dir_and_symlink: bool) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    if include_dir_and_symlink {
        let mut dir_hdr = tar::Header::new_gnu();
        dir_hdr.set_entry_type(tar::EntryType::Directory);
        dir_hdr.set_size(0);
        dir_hdr.set_mode(0o755);
        dir_hdr.set_cksum();
        builder
            .append_data(&mut dir_hdr, "nested/", std::io::empty())
            .unwrap();

        let mut sym_hdr = tar::Header::new_gnu();
        sym_hdr.set_entry_type(tar::EntryType::Symlink);
        sym_hdr.set_size(0);
        sym_hdr.set_mode(0o777);
        sym_hdr.set_link_name("../outside.hl7").unwrap();
        sym_hdr.set_cksum();
        builder
            .append_data(&mut sym_hdr, "nested/evil_link.hl7", std::io::empty())
            .unwrap();
    }
    for (name, data) in entries {
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(data.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_cksum();
        builder.append_data(&mut hdr, name, *data).unwrap();
    }
    builder.into_inner().unwrap()
}

fn write_gz(path: &Path, data: &[u8]) {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    std::fs::write(path, enc.finish().unwrap()).unwrap();
}

fn write_bz2(path: &Path, data: &[u8]) {
    std::fs::write(path, test_bz2::compress(data)).unwrap();
}

fn write_xz(path: &Path, data: &[u8]) {
    let mut out = Vec::new();
    let mut reader = std::io::BufReader::new(data);
    lzma_rs::xz_compress(&mut reader, &mut out).unwrap();
    std::fs::write(path, out).unwrap();
}

fn write_zst(path: &Path, data: &[u8]) {
    let out = compress_to_vec(data, CompressionLevel::Fastest);
    std::fs::write(path, out).unwrap();
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default();
    for (name, data) in entries {
        writer.start_file(*name, opts).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap();
}

fn write_7z(path: &Path, entries: &[(&str, &[u8])]) {
    let mut writer = ArchiveWriter::create(path).unwrap();
    let mut dir_entry = ArchiveEntry::new_directory("nested");
    dir_entry.has_creation_date = false;
    writer.push_archive_entry::<&[u8]>(dir_entry, None).unwrap();

    for (name, data) in entries {
        let entry = ArchiveEntry::new_file(name);
        writer.push_archive_entry(entry, Some(*data)).unwrap();
    }
    writer.finish().unwrap();
}

#[test]
fn format_detection_extension_and_magic() {
    assert_eq!(
        detect_format_by_extension(Path::new("a.tar.gz")),
        Some(DetectedFormat::Tar(CompressionCodec::Gz))
    );
    assert_eq!(
        detect_format_by_extension(Path::new("a.tgz")),
        Some(DetectedFormat::Tar(CompressionCodec::Gz))
    );
    assert_eq!(
        detect_format_by_extension(Path::new("a.tar.bz2")),
        Some(DetectedFormat::Tar(CompressionCodec::Bz2))
    );
    assert_eq!(
        detect_format_by_extension(Path::new("a.tbz2")),
        Some(DetectedFormat::Tar(CompressionCodec::Bz2))
    );
    assert_eq!(
        detect_format_by_extension(Path::new("a.tar.xz")),
        Some(DetectedFormat::Tar(CompressionCodec::Xz))
    );
    assert_eq!(
        detect_format_by_extension(Path::new("a.txz")),
        Some(DetectedFormat::Tar(CompressionCodec::Xz))
    );
    assert_eq!(
        detect_format_by_extension(Path::new("a.tar.zst")),
        Some(DetectedFormat::Tar(CompressionCodec::Zst))
    );
    assert_eq!(
        detect_format_by_extension(Path::new("a.tzst")),
        Some(DetectedFormat::Tar(CompressionCodec::Zst))
    );
    assert_eq!(
        detect_format_by_extension(Path::new("a.7z")),
        Some(DetectedFormat::SevenZ)
    );
    assert_eq!(
        detect_format_by_extension(Path::new("a.Z")),
        Some(DetectedFormat::UnsupportedCompressZ)
    );
    assert!(is_multi_entry_archive(Path::new("a.tar.zst")));
    assert!(is_multi_entry_archive(Path::new("a.7z")));
    assert!(!is_multi_entry_archive(Path::new("a.zst")));
}

#[test]
fn load_single_stream_formats_and_magic_fallback() {
    let dir = TempDir::new().unwrap();
    let cfg = ScannerConfig::default();
    let cancel = AtomicBool::new(false);

    type StreamWriterFn = fn(&Path, &[u8]);
    let cases: Vec<(&str, StreamWriterFn)> = vec![
        ("msg.hl7.gz", write_gz),
        ("msg.hl7.bz2", write_bz2),
        ("msg.hl7.xz", write_xz),
        ("msg.hl7.zst", write_zst),
        // Magic-byte fallback with .dat extension
        ("magic_gz.dat", write_gz),
        ("magic_bz2.dat", write_bz2),
        ("magic_xz.dat", write_xz),
        ("magic_zst.dat", write_zst),
    ];

    for (name, writer_fn) in cases {
        let p = dir.path().join(name);
        writer_fn(&p, MSG1);
        let out = load_file(&p, cfg, &cancel).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(out.records.len(), 1, "failed on {name}");
        assert_eq!(out.records[0].summary().control_id, "MSG001");
    }

    // Explicit .Z rejection (extension + magic)
    let z_ext = dir.path().join("legacy.Z");
    std::fs::write(&z_ext, b"anything").unwrap();
    assert!(matches!(
        load_file(&z_ext, cfg, &cancel),
        Err(IoError::UnsupportedCompressFormat { .. })
    ));

    let z_magic = dir.path().join("legacy.dat");
    std::fs::write(&z_magic, [0x1F, 0x9D, 0x90, 0x00]).unwrap();
    assert!(matches!(
        detect_format_with_magic(&z_magic),
        Ok(DetectedFormat::UnsupportedCompressZ)
    ));
    assert!(matches!(
        load_file(&z_magic, cfg, &cancel),
        Err(IoError::UnsupportedCompressFormat { .. })
    ));
}

#[test]
fn load_and_list_multi_entry_archives() {
    let dir = TempDir::new().unwrap();
    let cfg = ScannerConfig::default();
    let cancel = AtomicBool::new(false);

    let tar_bytes = make_tar_bytes(&[("nested/a.hl7", MSG1), ("nested/b.hl7", MSG2)], true);

    let tar_path = dir.path().join("bundle.tar");
    std::fs::write(&tar_path, &tar_bytes).unwrap();

    let tgz_path = dir.path().join("bundle.tar.gz");
    write_gz(&tgz_path, &tar_bytes);

    let tbz2_path = dir.path().join("bundle.tbz2");
    write_bz2(&tbz2_path, &tar_bytes);

    let txz_path = dir.path().join("bundle.tar.xz");
    write_xz(&txz_path, &tar_bytes);

    let tzst_path = dir.path().join("bundle.tzst");
    write_zst(&tzst_path, &tar_bytes);

    let sz_path = dir.path().join("bundle.7z");
    write_7z(&sz_path, &[("nested/a.hl7", MSG1), ("nested/b.hl7", MSG2)]);

    let zip_path = dir.path().join("bundle.zip");
    write_zip(&zip_path, &[("nested/a.hl7", MSG1), ("nested/b.hl7", MSG2)]);

    for arch in [
        &tar_path, &tgz_path, &tbz2_path, &txz_path, &tzst_path, &sz_path, &zip_path,
    ] {
        let entries =
            list_archive_entries(arch).unwrap_or_else(|e| panic!("{}: {e}", arch.display()));
        assert_eq!(
            entries,
            vec!["nested/a.hl7".to_string(), "nested/b.hl7".to_string()],
            "entries mismatch for {}",
            arch.display()
        );

        // Default load_file loads first regular entry only
        let first = load_file(arch, cfg, &cancel).unwrap();
        assert_eq!(first.records.len(), 1);
        assert_eq!(first.records[0].summary().control_id, "MSG001");

        // Selective load of second entry
        let second =
            load_archive_entries(arch, Some(&["nested/b.hl7".to_string()]), cfg, &cancel).unwrap();
        assert_eq!(second.records.len(), 1);
        assert_eq!(second.records[0].summary().control_id, "MSG002");

        // Multi-entry load with message limit
        let limited = load_archive_entries_with_limit(
            arch,
            Some(&["nested/a.hl7".to_string(), "nested/b.hl7".to_string()]),
            cfg,
            &cancel,
            Some(1),
        )
        .unwrap();
        assert_eq!(limited.records.len(), 1);
    }
}

#[test]
fn scan_directory_streams_all_archive_formats() {
    let dir = TempDir::new().unwrap();
    write_bz2(&dir.path().join("one.hl7.bz2"), MSG1);
    write_xz(&dir.path().join("two.hl7.xz"), MSG1);
    write_zst(&dir.path().join("three.hl7.zst"), MSG1);

    let tar_bytes = make_tar_bytes(&[("inner/a.hl7", MSG1), ("inner/b.hl7", MSG2)], true);
    write_gz(&dir.path().join("pack.tar.gz"), &tar_bytes);
    write_7z(
        &dir.path().join("pack.7z"),
        &[("inner/x.hl7", MSG1), ("inner/y.hl7", MSG2)],
    );

    let cfg = DirectoryScanConfig {
        root_dir: dir.path().to_path_buf(),
        scan_archives: true,
        ..DirectoryScanConfig::default()
    };
    let cancel = AtomicBool::new(false);
    let report = scan_directory(&cfg, &cancel, |_| {}).unwrap();

    let paths: Vec<String> = report
        .files
        .iter()
        .filter(|f| f.status == FileScanStatus::Ok)
        .map(|f| f.display_path.clone())
        .collect();

    assert!(paths.contains(&"one.hl7.bz2".to_string()));
    assert!(paths.contains(&"two.hl7.xz".to_string()));
    assert!(paths.contains(&"three.hl7.zst".to_string()));
    assert!(paths.contains(&"pack.tar.gz!inner/a.hl7".to_string()));
    assert!(paths.contains(&"pack.tar.gz!inner/b.hl7".to_string()));
    assert!(paths.contains(&"pack.7z!inner/x.hl7".to_string()));
    assert!(paths.contains(&"pack.7z!inner/y.hl7".to_string()));
    // Symlink in tar must be ignored
    assert!(!paths.iter().any(|p| p.contains("evil_link")));
    assert_eq!(report.grand_total.msh_count, 7);
}

#[test]
fn corrupt_and_truncated_archives_return_errors() {
    let dir = TempDir::new().unwrap();
    let cfg = ScannerConfig::default();
    let cancel = AtomicBool::new(false);

    for (name, bytes) in [
        ("bad.bz2", b"BZh9corrupt".as_slice()),
        ("bad.xz", b"\xFD7zXZ\x00corrupt".as_slice()),
        ("bad.zst", b"\x28\xB5\x2F\xFDcorrupt".as_slice()),
        ("bad.tar", b"not a valid tar header".as_slice()),
        ("bad.tar.gz", b"\x1F\x8Bcorrupt".as_slice()),
        ("bad.7z", b"7z\xBC\xAF\x27\x1Ccorrupt".as_slice()),
    ] {
        let p = dir.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        assert!(
            load_file(&p, cfg, &cancel).is_err(),
            "expected error for corrupt {name}"
        );
    }
}
