//! cargo run --release
//! cargo build --release
//!
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::{io::Write, path::PathBuf};

/// panic 日志文件位置：与应用数据同目录，release 下没有控制台时也能查。
fn panic_log_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("bes-rust").join("panic.log")
}

/// 安装 panic 钩子：把消息、位置和回溯追加写入日志文件，再交给默认钩子。
fn install_panic_log() {
    let path = panic_log_path();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        append_panic_log(&path, &format!("{info}\n{backtrace}"));
        previous(info);
    }));
}

/// 向日志文件追加一段文本，失败时静默忽略（崩溃路径上无法再报告错误）。
fn append_panic_log(path: &std::path::Path, text: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{text}");
    }
}

fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("BES 二进制数据分析器")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 560.0])
            .with_maximized(true)
            .with_drag_and_drop(true)
            // 与可执行文件内嵌的图标同源，任务栏与资源管理器显示一致
            .with_icon(bes_rust::utils::egui_helper::load_app_icon()),
        // 窗口首次出现时居中，避免停在屏幕左上角
        centered: true,
        ..Default::default()
    }
}

fn main() -> eframe::Result {
    install_panic_log();
    eframe::run_native(
        "bes-rust",
        native_options(),
        Box::new(|context| Ok(Box::new(bes_rust::BesApp::new(context)))),
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{append_panic_log, native_options, panic_log_path};

    #[test]
    fn panic_log_lives_in_the_app_data_directory() {
        assert!(panic_log_path().ends_with(Path::new("bes-rust").join("panic.log")));
    }

    #[test]
    fn panic_log_appends_instead_of_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("panic.log");
        append_panic_log(&path, "第一次崩溃");
        append_panic_log(&path, "第二次崩溃");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("第一次崩溃"), "{content}");
        assert!(content.contains("第二次崩溃"), "{content}");
    }

    #[test]
    fn native_window_enables_file_drag_and_drop() {
        assert_eq!(native_options().viewport.drag_and_drop, Some(true));
    }

    #[test]
    fn native_window_starts_centered() {
        assert!(native_options().centered);
    }

    #[test]
    fn native_window_starts_maximized() {
        assert_eq!(native_options().viewport.maximized, Some(true));
    }

    #[test]
    fn native_window_uses_the_embedded_app_icon() {
        let icon = native_options()
            .viewport
            .icon
            .expect("窗口必须设置应用图标，否则任务栏会退回默认图标");
        assert_eq!((icon.width, icon.height), (256, 256));
    }
}
