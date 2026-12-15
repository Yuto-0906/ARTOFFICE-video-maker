use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use rfd::AsyncFileDialog;
use slint::{
    fontique_012::fontique,
    winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor},
    ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
};

use crate::MainWindow;

pub fn is_macos() -> bool {
    cfg!(target_os = "macos")
}

/// 同梱されている Noto Sans JP Black を Slint のフォントコレクションへ登録する。
pub fn register_bundled_font() {
    let Some(path) = aov_core::tools::font() else {
        return;
    };
    let Ok(bytes) = fs::read(&path) else {
        return;
    };
    let blob = fontique::Blob::new(Arc::new(bytes));
    let mut collection = slint::fontique_012::shared_collection();
    let fonts = collection.register_fonts(blob, None);
    let families: Vec<_> = fonts.iter().map(|item| item.0).collect();
    if !families.is_empty() {
        for script in [*b"Hira", *b"Kana", *b"Hani"] {
            collection.append_fallbacks(
                fontique::FallbackKey::new(fontique::Script::from_bytes(script), None),
                families.iter().copied(),
            );
        }
    }
}

fn attach_parent(app: &MainWindow, dialog: AsyncFileDialog) -> AsyncFileDialog {
    let mut holder = Some(dialog);
    let _ = app.window().with_winit_window(|win| {
        if let Some(d) = holder.take() {
            holder = Some(d.set_parent(win));
        }
    });
    holder.expect("dialog holder should stay populated")
}

pub async fn pick_video_files(app: slint::Weak<MainWindow>) -> Option<Vec<PathBuf>> {
    let app = app.upgrade()?;
    let dialog = attach_parent(
        &app,
        AsyncFileDialog::new()
            .set_title("動画ファイルを選ぶ")
            .add_filter(
                "動画ファイル",
                &["mp4", "mkv", "mov", "webm", "mts", "m2ts", "avi", "wmv"],
            ),
    );
    dialog.pick_files().await.map(|handles| {
        handles
            .into_iter()
            .map(|h| h.path().to_path_buf())
            .collect()
    })
}

pub async fn pick_video_folder(app: slint::Weak<MainWindow>) -> Option<PathBuf> {
    let app = app.upgrade()?;
    let dialog = attach_parent(
        &app,
        AsyncFileDialog::new().set_title("動画が入っているフォルダーを選ぶ"),
    );
    dialog.pick_folder().await.map(|h| h.path().to_path_buf())
}

pub async fn pick_relink_folder(app: slint::Weak<MainWindow>) -> Option<PathBuf> {
    let app = app.upgrade()?;
    let dialog = attach_parent(
        &app,
        AsyncFileDialog::new().set_title("見つからない動画が入っているフォルダーを選ぶ"),
    );
    dialog.pick_folder().await.map(|h| h.path().to_path_buf())
}

pub async fn pick_thumbnail_image(app: slint::Weak<MainWindow>) -> Option<PathBuf> {
    let app = app.upgrade()?;
    let dialog = attach_parent(
        &app,
        AsyncFileDialog::new()
            .set_title("サムネイル画像を選ぶ")
            .add_filter(
                "画像ファイル",
                &[
                    "jpg", "jpeg", "png", "webp", "bmp", "tif", "tiff", "heic", "heif", "avif",
                ],
            ),
    );
    dialog.pick_file().await.map(|h| h.path().to_path_buf())
}

pub async fn pick_output_folder(
    app: slint::Weak<MainWindow>,
    default_dir: Option<&Path>,
) -> Option<PathBuf> {
    let app = app.upgrade()?;
    let mut dialog = AsyncFileDialog::new().set_title("書き出し先フォルダーを選ぶ");
    if let Some(dir) = default_dir.filter(|p| p.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    let dialog = attach_parent(&app, dialog);
    dialog.pick_folder().await.map(|h| h.path().to_path_buf())
}

pub async fn pick_open_project(app: slint::Weak<MainWindow>) -> Option<PathBuf> {
    let app = app.upgrade()?;
    let dialog = attach_parent(
        &app,
        AsyncFileDialog::new()
            .set_title("プロジェクトを開く")
            .add_filter("ARTOFFICE プロジェクト", &["aovproj"]),
    );
    dialog.pick_file().await.map(|h| h.path().to_path_buf())
}

pub async fn pick_save_project(
    app: slint::Weak<MainWindow>,
    default_dir: Option<&Path>,
    default_name: &str,
) -> Option<PathBuf> {
    let app = app.upgrade()?;
    let mut dialog = AsyncFileDialog::new()
        .set_title("プロジェクトを保存")
        .add_filter("ARTOFFICE プロジェクト", &["aovproj"])
        .set_file_name(default_name);
    if let Some(dir) = default_dir.filter(|p| p.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    let dialog = attach_parent(&app, dialog);
    dialog.save_file().await.map(|h| {
        let mut p = h.path().to_path_buf();
        if p.extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("aovproj"))
        {
            p.set_extension("aovproj");
        }
        p
    })
}

pub fn copy_to_clipboard(text: &str) -> Result<()> {
    let mut clipboard =
        arboard::Clipboard::new().context("クリップボードにアクセスできませんでした。")?;
    clipboard
        .set_text(text.to_string())
        .context("クリップボードにコピーできませんでした。")?;
    Ok(())
}

pub fn reveal_in_file_manager(path: &str) -> Result<()> {
    let target = Path::new(path);
    #[cfg(target_os = "windows")]
    {
        if target.exists() {
            Command::new("explorer.exe")
                .arg(format!("/select,{}", target.display()))
                .spawn()
                .context("エクスプローラーを起動できませんでした。")?;
        } else if let Some(parent) = target.parent() {
            Command::new("explorer.exe")
                .arg(parent)
                .spawn()
                .context("エクスプローラーを起動できませんでした。")?;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if target.exists() {
            Command::new("open")
                .arg("-R")
                .arg(target)
                .spawn()
                .context("Finderを開けませんでした。")?;
        } else if let Some(parent) = target.parent() {
            Command::new("open")
                .arg(parent)
                .spawn()
                .context("Finderを開けませんでした。")?;
        }
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let dir = if target.is_dir() {
            target
        } else {
            target.parent().unwrap_or(target)
        };
        Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .context("ファイルマネージャーを開けませんでした。")?;
    }
    Ok(())
}

pub fn decode_image_rgba(path: &Path) -> Result<(Vec<u8>, u32, u32)> {
    let dyn_img = image::ImageReader::open(path)
        .context("画像ファイルを開けませんでした。")?
        .with_guessed_format()
        .context("画像形式を判定できませんでした。")?
        .decode()
        .context("画像をデコードできませんでした。")?;
    let rgba = dyn_img.to_rgba8();
    let width = rgba.width();
    let height = rgba.height();
    Ok((rgba.into_raw(), width, height))
}

pub fn load_slint_image(path: &Path) -> Result<(Image, u32, u32)> {
    let (raw, width, height) = decode_image_rgba(path)?;
    Ok((rgba_to_slint_image(width, height, &raw), width, height))
}

pub fn rgba_to_slint_image(width: u32, height: u32, rgba: &[u8]) -> Image {
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, width, height);
    Image::from_rgba8(buf)
}

/// ウィンドウへのドラッグ＆ドロップを監視し、複数ファイルの連続 DroppedFile をまとめて通知する。
pub fn install_file_drop_hook<FHover, FDrop>(app: &MainWindow, on_hover: FHover, on_drop: FDrop)
where
    FHover: Fn(bool) + 'static,
    FDrop: Fn(Vec<PathBuf>) + 'static,
{
    let pending: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
    let flush_timer = Rc::new(Timer::default());
    let on_drop = Rc::new(on_drop);
    let on_hover = Rc::new(on_hover);

    let pending_for_hook = Rc::clone(&pending);
    let timer_for_hook = Rc::clone(&flush_timer);
    let drop_cb_for_hook = Rc::clone(&on_drop);
    let hover_cb_for_hook = Rc::clone(&on_hover);

    app.window().on_winit_window_event(move |_win, event| {
        match event {
            WindowEvent::HoveredFile(_) => {
                hover_cb_for_hook(true);
            }
            WindowEvent::HoveredFileCancelled => {
                hover_cb_for_hook(false);
            }
            WindowEvent::DroppedFile(path) => {
                hover_cb_for_hook(false);
                pending_for_hook.borrow_mut().push(path.clone());
                let pending_flush = Rc::clone(&pending_for_hook);
                let drop_cb = Rc::clone(&drop_cb_for_hook);
                timer_for_hook.start(
                    TimerMode::SingleShot,
                    Duration::from_millis(35),
                    move || {
                        let paths: Vec<PathBuf> = pending_flush.borrow_mut().drain(..).collect();
                        if !paths.is_empty() {
                            drop_cb(paths);
                        }
                    },
                );
            }
            _ => {}
        }
        EventResult::Propagate
    });
}
