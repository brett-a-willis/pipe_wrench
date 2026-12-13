//! Procedural `|` (HL7 pipe) + pipe-wrench-style application icon (`Phase 18`).

include!("icon_render.rs");

/// Generate an anti-aliased `egui::IconData` (`size × size` RGBA) for the desktop window title bar
/// and taskbar switcher (`Phase 18`).
pub fn generate_app_icon(size: u32) -> egui::IconData {
    egui::IconData {
        rgba: render_icon_rgba(size),
        width: size,
        height: size,
    }
}

/// Encode the procedural `pipe_wrench` application icon as an 8-bit RGBA PNG (`size × size`).
pub fn encode_png(size: u32) -> anyhow::Result<Vec<u8>> {
    let rgba = render_icon_rgba(size);
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buf, size, size);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgba)?;
    }
    Ok(buf)
}

#[cfg(any(target_os = "linux", test))]
const MANAGED_DESKTOP_HEADER: &str = "# Managed by pipe_wrench\n";

#[cfg(any(target_os = "linux", test))]
fn escape_desktop_exec_arg(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    let needs_quoting = raw.is_empty()
        || raw.chars().any(|c| {
            matches!(
                c,
                ' ' | '\t'
                    | '\n'
                    | '"'
                    | '\''
                    | '\\'
                    | '>'
                    | '<'
                    | '~'
                    | '|'
                    | '&'
                    | ';'
                    | '$'
                    | '*'
                    | '?'
                    | '#'
                    | '('
                    | ')'
                    | '`'
            )
        });
    if !needs_quoting {
        return raw.into_owned();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

#[cfg(any(target_os = "linux", test))]
fn ensure_linux_desktop_entry_in(
    data_dir: &std::path::Path,
    exe_path: &std::path::Path,
    app_id: &str,
) -> anyhow::Result<()> {
    let icon_path = data_dir
        .join("icons")
        .join("hicolor")
        .join("256x256")
        .join("apps")
        .join(format!("{app_id}.png"));
    if !icon_path.exists() {
        if let Some(parent) = icon_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&icon_path, encode_png(256)?)?;
    }

    let desktop_path = data_dir
        .join("applications")
        .join(format!("{app_id}.desktop"));
    let exec_cmd = escape_desktop_exec_arg(exe_path);
    let icon_str = icon_path.to_string_lossy();
    let content = format!(
        "{MANAGED_DESKTOP_HEADER}[Desktop Entry]\nType=Application\nName={app_id}\nComment=HL7 v2 desktop workbench\nExec={exec_cmd} %F\nIcon={icon_str}\nTerminal=false\nCategories=Development;Utility;\nStartupWMClass={app_id}\n"
    );

    if desktop_path.exists() {
        let existing = std::fs::read_to_string(&desktop_path)?;
        if !existing.starts_with(MANAGED_DESKTOP_HEADER) || existing == content {
            return Ok(());
        }
    } else if let Some(parent) = desktop_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    std::fs::write(&desktop_path, content)?;
    Ok(())
}

/// Best-effort user-local XDG icon + `.desktop` registration on Linux so Wayland compositors
/// (which ignore client-side `set_window_icon` and look up icons by `app_id`) display the
/// `pipe_wrench` icon in the titlebar, taskbar, and app switcher.
#[cfg(target_os = "linux")]
pub fn ensure_linux_desktop_entry(app_id: &str) {
    let Some(base_dirs) = directories::BaseDirs::new() else {
        return;
    };
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    if let Err(err) = ensure_linux_desktop_entry_in(base_dirs.data_local_dir(), &exe_path, app_id) {
        tracing::warn!("Failed to register Linux desktop icon/entry: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_png_produces_valid_png_signature() {
        let bytes = encode_png(64).expect("encode_png should succeed");
        assert!(bytes.len() > 8);
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn ensure_linux_desktop_entry_writes_icon_and_updates_managed_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe1 = std::path::Path::new("/opt/pipe wrench/pipe_wrench");
        ensure_linux_desktop_entry_in(dir.path(), exe1, "pipe_wrench").expect("initial write");

        let icon_path = dir
            .path()
            .join("icons")
            .join("hicolor")
            .join("256x256")
            .join("apps")
            .join("pipe_wrench.png");
        let desktop_path = dir.path().join("applications").join("pipe_wrench.desktop");
        assert!(icon_path.exists());
        let icon_bytes = std::fs::read(&icon_path).expect("read icon");
        assert_eq!(&icon_bytes[..8], b"\x89PNG\r\n\x1a\n");

        let desktop = std::fs::read_to_string(&desktop_path).expect("read desktop");
        assert!(desktop.contains("Exec=\"/opt/pipe wrench/pipe_wrench\" %F"));
        assert!(desktop.contains("StartupWMClass=pipe_wrench"));
        assert!(desktop.contains(&format!("Icon={}", icon_path.to_string_lossy())));

        // Moving the binary updates a managed entry.
        let exe2 = std::path::Path::new("/home/user/.local/bin/pipe_wrench");
        ensure_linux_desktop_entry_in(dir.path(), exe2, "pipe_wrench").expect("update managed");
        let updated = std::fs::read_to_string(&desktop_path).expect("read updated");
        assert!(updated.contains("Exec=/home/user/.local/bin/pipe_wrench %F"));

        // User-customized entry without managed header is preserved.
        let custom = "[Desktop Entry]\nName=Custom\n";
        std::fs::write(&desktop_path, custom).expect("write custom");
        ensure_linux_desktop_entry_in(dir.path(), exe1, "pipe_wrench").expect("preserve custom");
        assert_eq!(
            std::fs::read_to_string(&desktop_path).expect("read custom"),
            custom
        );
    }
}
