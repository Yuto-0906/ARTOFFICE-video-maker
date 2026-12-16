#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_state;
mod platform;

use std::path::PathBuf;

use slint::ComponentHandle;

slint::include_modules!();

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let verify_runtime = args.get(1).is_some_and(|arg| arg == "--verify-runtime");
    if let Err(err) = run(&args) {
        let message = format!("{err:#}");
        eprintln!("{message}");
        if !verify_runtime {
            let _ = rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("ARTOFFICE広報動画作成ソフト")
                .set_description(&message)
                .show();
        }
        std::process::exit(1);
    }
}

fn select_render_backend(force_software: bool) -> anyhow::Result<()> {
    let selector = slint::BackendSelector::new();
    let configured = if force_software {
        selector
            .backend_name("winit".into())
            .renderer_name("software".into())
    } else if std::env::var_os("SLINT_BACKEND").is_some() {
        selector
    } else {
        selector.backend_name("winit".into())
    };
    configured
        .select()
        .map_err(|err| anyhow::anyhow!("描画バックエンドの初期化に失敗しました: {err}"))
}

fn run(args: &[String]) -> anyhow::Result<()> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            aov_core::tools::initialize_resource_directory(parent.to_path_buf());
        }
    }

    // --verify-runtime <dir>: パッケージ済みバイナリ／tools群の動作検証モード
    if args.get(1).is_some_and(|arg| arg == "--verify-runtime") {
        let dir = args.get(2).map(PathBuf::from).ok_or_else(|| {
            anyhow::anyhow!("--verify-runtime には検証用ディレクトリが必要です。")
        })?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        rt.block_on(aov_core::render::verify_packaged_runtime(&dir))?;
        return Ok(());
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let force_software = args.iter().skip(1).any(|arg| arg == "--software")
        || std::env::var("AOV_SOFTWARE_RENDER")
            .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "TRUE" | "yes" | "YES"));
    select_render_backend(force_software)?;

    platform::register_bundled_font();

    let app = MainWindow::new().map_err(|err| {
        anyhow::anyhow!("ARTOFFICE広報動画作成ソフトを起動できませんでした: {err}")
    })?;

    let initial_project = args.iter().skip(1).find_map(|raw| {
        let p = PathBuf::from(raw);
        if p.is_file()
            && p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("aovproj"))
        {
            Some(p)
        } else {
            None
        }
    });

    let _controller = app_state::init_controller(&app, rt.handle().clone(), initial_project);

    app.run()
        .map_err(|err| anyhow::anyhow!("アプリケーション実行中にエラーが発生しました: {err}"))?;

    Ok(())
}
