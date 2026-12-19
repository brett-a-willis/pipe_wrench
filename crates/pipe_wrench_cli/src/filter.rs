//! Implementation of the `pipe_wrench_cli filter` subcommand (`D-26`).
//!
//! Filters HL7 v2 records across input files or directories (including `.gz`, `.bz2`, `.xz`, `.zst`, `.zip`, `.tar*`, and `.7z`)
//! using plain-text, regex, or canonical field-path comparison predicates (`=`, `!=`, `~=`,
//! `>`, `>=`, `<`, `<=`), writing matching records atomically to `--out` (or `stdout`) or
//! emitting `--count`. Exit codes: `0` (matched), `1` (error), `2` (0 matches).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use clap::Parser;
use hl7_core::{
    format_memory_bytes, load_file, normalize_extension_glob, save_records_atomic,
    write_bytes_atomic, FilterMatchOptions, MemoryBudget, Record, RecordFilter, RecoveryMode,
    SaveOptions, SaveTerminator, ScannerConfig,
};
use walkdir::WalkDir;

use crate::convert::CliTerminator;

/// Arguments for `pipe_wrench_cli filter` (`D-26`).
#[derive(Debug, Clone, Parser)]
pub struct FilterArgs {
    /// One or more input files or directories (`.hl7`, `.txt`, `.dat`, `.gz`, `.bz2`, `.xz`, `.zst`, `.zip`, `.tar*`, `.7z`).
    #[arg(required = true)]
    pub inputs: Vec<PathBuf>,

    /// Plain-text, regex, or field-path filter expression supporting `(*)` wildcard repetitions
    /// and `=`, `!=`, `~=`, `=~`, `contains`, `exists`, `>`, `>=`, `<`, `<=`
    /// (e.g. `PID-3(*).1=123`, `PID-5.1~=DOE`, `PID-5.1=~^SM.*`, `ROL-4 exists`, `OBX-5>=200`).
    #[arg(long, alias = "query", short = 'q')]
    pub filter: Option<String>,

    /// Strict field-path predicate supporting `(*)` wildcard repetitions and `=`, `!=`, `~=`, `=~`,
    /// `contains`, `exists`, `>`, `>=`, `<`, `<=` (e.g. `PID-3(*).1=123`, `ROL-4 exists`).
    #[arg(long)]
    pub filter_field: Vec<String>,

    /// Case-insensitive matching (default: true; pass `--ignore-case=false` for case-sensitive).
    #[arg(long, short = 'i', default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
    pub ignore_case: bool,

    /// Interpret filter pattern(s) as regular expressions.
    #[arg(long, default_value_t = false)]
    pub regex: bool,

    /// Invert match to select non-matching records (`-v` / `--invert-match`).
    #[arg(long, short = 'v', default_value_t = false)]
    pub invert_match: bool,

    /// Recurse into input directories (default: true).
    #[arg(long, default_value_t = true, conflicts_with = "no_recursive")]
    pub recursive: bool,

    /// Disable directory recursion.
    #[arg(long, default_value_t = false)]
    pub no_recursive: bool,

    /// Comma-separated extension patterns when traversing directories (default: `txt,dat,hl7,gz,bz2,xz,zst,zip,tar,tgz,tbz2,txz,tzst,7z`).
    #[arg(
        long,
        default_value = "txt,dat,hl7,gz,bz2,xz,zst,zip,tar,tgz,tbz2,txz,tzst,7z"
    )]
    pub ext: String,

    /// Segment terminator normalization (`preserve`, `cr`, `crlf`, or `lf`).
    #[arg(long, value_enum, default_value_t = CliTerminator::Preserve)]
    pub term: CliTerminator,

    /// Print only the count of matching records instead of the record payloads.
    #[arg(long, short = 'c', default_value_t = false)]
    pub count: bool,

    /// Write matching records atomically to `<OUT>` instead of `stdout`.
    #[arg(long)]
    pub out: Option<PathBuf>,
}

/// Check whether `raw_bytes` exceeds the safe CLI [`MemoryBudget`].
pub(crate) fn check_cli_memory_budget(raw_bytes: u64, budget: &MemoryBudget) -> Result<(), String> {
    if budget.exceeds_budget(raw_bytes) {
        return Err(format!(
            "Input data (~{} estimated in-memory) exceeds safe CLI memory budget ({}); narrow the input set or use --filter.",
            format_memory_bytes(budget.estimated_heap_bytes(raw_bytes)),
            format_memory_bytes(budget.safe_load_budget_bytes),
        ));
    }
    Ok(())
}

/// Reject `--out` when it resolves to the same path as any input path.
pub(crate) fn ensure_out_not_input(out_path: &Path, input_paths: &[PathBuf]) -> Result<(), String> {
    let norm_out = normalize_for_compare(out_path);
    for input in input_paths {
        if normalize_for_compare(input) == norm_out {
            return Err(format!(
                "Refusing to overwrite input path '{}' with --out.",
                out_path.display()
            ));
        }
    }
    Ok(())
}

fn normalize_for_compare(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let parent_dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = std::fs::canonicalize(parent_dir) {
            return canon_parent.join(name);
        }
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    #[cfg(windows)]
    {
        PathBuf::from(normalized.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        normalized
    }
}

/// Result of discovering input files across files and directories.
pub struct CollectedInputFiles {
    /// Sorted list of discovered input files.
    pub files: Vec<PathBuf>,
    /// `true` if any directory or entry could not be read during traversal.
    pub had_unreadable_entries: bool,
}

/// Discover input files from a mix of file and directory paths (`D-26`).
pub fn collect_input_files(
    inputs: &[PathBuf],
    recursive: bool,
    ext_spec: &str,
) -> Result<CollectedInputFiles, String> {
    let mut allowed_exts: Vec<String> = Vec::new();
    let mut allow_all = false;
    for raw in ext_spec.split(',') {
        let norm = normalize_extension_glob(raw);
        if norm == "*.*" || norm == "*" {
            allow_all = true;
        } else if let Some(stripped) = norm.strip_prefix("*.") {
            allowed_exts.push(stripped.to_ascii_lowercase());
        } else {
            allowed_exts.push(norm.to_ascii_lowercase());
        }
    }

    let mut files = Vec::new();
    let mut had_unreadable_entries = false;
    for input in inputs {
        if !input.exists() {
            return Err(format!("Input path '{}' does not exist.", input.display()));
        }
        if input.is_file() {
            files.push(input.clone());
        } else if input.is_dir() {
            let max_depth = if recursive { usize::MAX } else { 1 };
            let mut dir_files = Vec::new();
            for entry_res in WalkDir::new(input)
                .max_depth(max_depth)
                .follow_links(false)
                .into_iter()
            {
                match entry_res {
                    Ok(entry) => {
                        if entry.file_type().is_file()
                            && matches_ext(entry.path(), allow_all, &allowed_exts)
                        {
                            dir_files.push(entry.into_path());
                        }
                    }
                    Err(err) => {
                        had_unreadable_entries = true;
                        let _ = std::io::Write::write_fmt(
                            &mut std::io::stderr(),
                            format_args!("Warning: unreadable path during traversal: {err}\n"),
                        );
                    }
                }
            }
            dir_files.sort();
            files.extend(dir_files);
        }
    }
    Ok(CollectedInputFiles {
        files,
        had_unreadable_entries,
    })
}

fn matches_ext(path: &Path, allow_all: bool, allowed_exts: &[String]) -> bool {
    if allow_all || allowed_exts.is_empty() {
        return true;
    }
    let file_name_lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let ext_lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    allowed_exts.iter().any(|a| {
        ext_lower.as_deref() == Some(a.as_str())
            || (a.contains('.') && file_name_lower.ends_with(&format!(".{a}")))
    })
}

/// Execute `pipe_wrench_cli filter`, returning `(output_bytes, exit_code)` where exit code is
/// `0` when at least one record matched, `2` when 0 records matched, or `Err` on fatal error (`1`).
pub fn execute_filter_command(args: &FilterArgs) -> Result<(Vec<u8>, i32), String> {
    let opts = FilterMatchOptions {
        case_sensitive: !args.ignore_case,
        use_regex: args.regex,
        invert_match: args.invert_match,
    };
    let predicate = RecordFilter::from_cli_specs_with_options(
        args.filter.as_deref(),
        &args.filter_field,
        opts,
    )?;

    let recursive = !args.no_recursive && args.recursive;
    let collected = collect_input_files(&args.inputs, recursive, &args.ext)?;
    let files = collected.files;
    if let Some(ref out_path) = args.out {
        ensure_out_not_input(out_path, &files)?;
    }

    let cancel = AtomicBool::new(false);
    let scanner_cfg = ScannerConfig {
        recovery_mode: RecoveryMode::RecoverNonHl7,
        ..ScannerConfig::default()
    };

    let budget = MemoryBudget::from_system();
    let mut retained_bytes: u64 = 0;
    let mut matched_records: Vec<Record> = Vec::new();
    for path in &files {
        let out = load_file(path, scanner_cfg, &cancel).map_err(|e| e.to_string())?;
        for rec in out.records {
            let keep = match &predicate {
                Some(f) => f.matches_record(&rec),
                None => true,
            };
            if keep {
                retained_bytes = retained_bytes.saturating_add(rec.bytes().len() as u64);
                check_cli_memory_budget(retained_bytes, &budget)?;
                matched_records.push(rec);
            }
        }
    }

    let match_count = matched_records.len();
    let exit_code = if collected.had_unreadable_entries || match_count == 0 {
        2
    } else {
        0
    };

    if args.count {
        let text = format!("{match_count}\n").into_bytes();
        if let Some(ref out_path) = args.out {
            write_bytes_atomic(out_path, &text)
                .map_err(|e| format!("Failed writing '{}': {e}", out_path.display()))?;
        }
        return Ok((text, exit_code));
    }

    let term_mode: SaveTerminator = args.term.into();
    if let Some(ref out_path) = args.out {
        save_records_atomic(
            out_path,
            &matched_records,
            SaveOptions {
                term_mode,
                disk_envelope: None,
            },
        )
        .map_err(|e| e.to_string())?;
    }

    let mut out_bytes = Vec::new();
    for rec in &matched_records {
        rec.write_to(&mut out_bytes, term_mode, None)
            .map_err(|e| e.to_string())?;
    }

    Ok((out_bytes, exit_code))
}
