use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use aov_core::{
    media::{probe_paths, video_files},
    models::{
        ClipV1, CropRectNormalized, FrameRate, ProbeResult, ProjectV1, RenderFinished,
        RenderProgress, RenderRequest, Resolution, ThumbnailFormat, ThumbnailV1,
    },
    project,
    render::{self, RenderState},
    thumbnail,
    timeline::{
        self, band_count, basename, centered_crop_for_aspect, chapter_rows, chapter_warnings,
        clip_duration_seconds, clip_groups, duplicate_orders, estimate_output_bytes, format_bytes,
        format_chapter_time, format_clock, frame_to_seconds, guess_order_and_band_name,
        is_blocking_import_error, is_thumbnail_image_path, is_video_path, move_clip_group,
        parent_directory, parent_folder_name, parse_clock, project_duration_seconds,
        project_issues, renumber_clip_orders, ruler_step, seconds_to_frame, sort_clips_by_order,
        History, Step,
    },
    tools,
};
use aov_player::{PlayerFrame, VideoPlayer};
use slint::{CloseRequestResponse, ComponentHandle, Image, ModelRc, Timer, TimerMode, VecModel};
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::{platform, ClipRowData, IssueItem, MainWindow, TimelineTick, ToastItem, TrimListItem};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

const FRAME_RATES: [(FrameRate, &str); 9] = [
    (FrameRate::Source, "元の動画と同じ"),
    (FrameRate::F23976, "23.976fps"),
    (FrameRate::F24, "24fps"),
    (FrameRate::F25, "25fps"),
    (FrameRate::F2997, "29.97fps"),
    (FrameRate::F30, "30fps"),
    (FrameRate::F50, "50fps"),
    (FrameRate::F5994, "59.94fps"),
    (FrameRate::F60, "60fps"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveState {
    Idle,
    Saving,
    Error,
}

#[derive(Clone)]
enum PendingConfirm {
    DiscardUnsaved(PendingAction),
    OverwriteExport(RenderRequest),
}

#[derive(Clone)]
enum PendingAction {
    NewProject,
    OpenDialog,
    OpenPath(PathBuf),
}

type ToastAction = Rc<dyn Fn(&Rc<RefCell<AppState>>)>;

struct ToastEntry {
    id: i32,
    text: String,
    action_label: String,
    action: Option<ToastAction>,
    _timer: Timer,
}

fn blank_project() -> ProjectV1 {
    ProjectV1 {
        schema_version: 1,
        app_version: APP_VERSION.to_string(),
        event_name: String::new(),
        clips: Vec::new(),
        output_resolution: Resolution::Source,
        output_frame_rate: FrameRate::F5994,
        transition_ms: 500,
        thumbnail: None,
        output_directory: None,
    }
}

fn fps_to_index(fps: FrameRate) -> i32 {
    FRAME_RATES
        .iter()
        .position(|(candidate, _)| *candidate == fps)
        .unwrap_or(7) as i32
}

fn index_to_fps(index: i32) -> FrameRate {
    FRAME_RATES
        .get(index.max(0) as usize)
        .map(|(rate, _)| *rate)
        .unwrap_or(FrameRate::F5994)
}

fn resolution_key(res: Resolution) -> &'static str {
    match res {
        Resolution::Source => "source",
        Resolution::P1080 => "1080p",
        Resolution::P1440 => "1440p",
    }
}

fn parse_resolution(key: &str) -> Resolution {
    match key {
        "1080p" => Resolution::P1080,
        "1440p" => Resolution::P1440,
        _ => Resolution::Source,
    }
}

fn step_to_index(step: Step) -> i32 {
    match step {
        Step::Import => 0,
        Step::Trim => 1,
        Step::Thumbnail => 2,
        Step::Export => 3,
    }
}

fn index_to_step(index: i32) -> Step {
    match index {
        1 => Step::Trim,
        2 => Step::Thumbnail,
        3 => Step::Export,
        _ => Step::Import,
    }
}

fn build_timeline_ticks(duration_seconds: f64) -> Vec<TimelineTick> {
    if !duration_seconds.is_finite() || duration_seconds <= 0.0 {
        return Vec::new();
    }
    let step = ruler_step(duration_seconds, 10) as f64;
    let mut ticks = Vec::new();
    let mut t = 0.0;
    while t <= duration_seconds + 0.001 {
        let ratio = (t / duration_seconds).clamp(0.0, 1.0) as f32;
        ticks.push(TimelineTick {
            ratio,
            label: format_chapter_time(t).into(),
            is_first: ticks.is_empty(),
        });
        t += step;
    }
    ticks
}

pub struct AppState {
    weak_app: slint::Weak<MainWindow>,
    rt: Handle,
    started_at: Instant,
    render_state: RenderState,

    project: ProjectV1,
    history: History<ProjectV1>,
    project_path: Option<PathBuf>,
    dirty: bool,
    save_state: SaveState,
    autosave_timer: Timer,

    step: Step,
    selected_clip_id: Option<String>,
    output_directory: String,

    busy_text: Option<String>,
    tool_missing: bool,
    error_banner: Option<String>,

    render_job_id: Option<String>,
    render_paused: bool,
    render_progress: Option<RenderProgress>,
    render_done_path: Option<String>,

    thumb_image_cache: Option<(String, Image)>,
    last_player_source_path: Option<String>,
    last_player_frame_ptr: Option<usize>,

    next_toast_id: i32,
    toasts: Vec<ToastEntry>,
    pending_confirm: Option<PendingConfirm>,
    pending_drag_bubble: String,
    player: Arc<VideoPlayer>,
    force_closing: bool,
}

pub fn init_controller(
    app: &MainWindow,
    rt: Handle,
    initial_project: Option<PathBuf>,
) -> Rc<RefCell<AppState>> {
    let weak_app = app.as_weak();
    let sync_queued = Arc::new(AtomicBool::new(false));
    let sync_flag_for_cb = Arc::clone(&sync_queued);

    // `VideoPlayer::on_update` は別スレッド（Tokioタスク）から呼ばれるため Send + Sync。
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let player = Arc::new(VideoPlayer::new(
        rt.clone(),
        Arc::new(move || {
            if !sync_flag_for_cb.swap(true, Ordering::SeqCst) {
                let _ = tx.send(());
            }
        }),
    ));

    let weak_for_bridge = weak_app.clone();
    let sync_for_bridge = Arc::clone(&sync_queued);

    let tool_stat = tools::status();
    let tool_missing = tool_stat.ffmpeg_path.is_none() || tool_stat.ffprobe_path.is_none();

    let state = Rc::new(RefCell::new(AppState {
        weak_app: weak_app.clone(),
        rt: rt.clone(),
        started_at: Instant::now(),
        render_state: RenderState::default(),
        project: blank_project(),
        history: History::new(),
        project_path: None,
        dirty: false,
        save_state: SaveState::Idle,
        autosave_timer: Timer::default(),
        step: Step::Import,
        selected_clip_id: None,
        output_directory: String::new(),
        busy_text: None,
        tool_missing,
        error_banner: None,
        render_job_id: None,
        render_paused: false,
        render_progress: None,
        render_done_path: None,
        thumb_image_cache: None,
        last_player_source_path: None,
        last_player_frame_ptr: None,
        next_toast_id: 1,
        toasts: Vec::new(),
        pending_confirm: None,
        pending_drag_bubble: String::new(),
        player,
        force_closing: false,
    }));

    set_thread_local_controller(&state);
    rt.spawn(async move {
        while rx.recv().await.is_some() {
            sync_for_bridge.store(false, Ordering::SeqCst);
            let _ = weak_for_bridge.upgrade_in_event_loop(|_win| {
                with_thread_local_controller(|ctrl| {
                    ctrl.borrow_mut().sync_player_snapshot();
                });
            });
        }
    });

    wire_callbacks(app, &state);
    install_dnd(app, &state);
    state.borrow_mut().refresh_ui();

    if let Some(path) = initial_project {
        AppState::open_project_file(&state, path);
    }

    state
}

thread_local! {
    static UI_CONTROLLER: RefCell<Option<std::rc::Weak<RefCell<AppState>>>> = const { RefCell::new(None) };
}

fn set_thread_local_controller(ctrl: &Rc<RefCell<AppState>>) {
    UI_CONTROLLER.with(|cell| {
        *cell.borrow_mut() = Some(Rc::downgrade(ctrl));
    });
}

pub fn with_thread_local_controller<F: FnOnce(&Rc<RefCell<AppState>>)>(f: F) {
    UI_CONTROLLER.with(|cell| {
        if let Some(ctrl) = cell.borrow().as_ref().and_then(|w| w.upgrade()) {
            f(&ctrl);
        }
    });
}

fn wire_callbacks(app: &MainWindow, ctrl: &Rc<RefCell<AppState>>) {
    app.set_save_as_label(if platform::is_macos() {
        "別名で保存".into()
    } else {
        "名前を付けて保存".into()
    });

    // グローバル操作
    {
        let c = Rc::clone(ctrl);
        app.on_switch_step(move |idx| {
            let mut s = c.borrow_mut();
            let target = index_to_step(idx);
            if target != Step::Import && s.project.clips.is_empty() {
                return;
            }
            s.set_step(target);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_undo(move || {
            c.borrow_mut().undo();
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_redo(move || {
            c.borrow_mut().redo();
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_new_project(move || {
            let mut s = c.borrow_mut();
            if s.busy_text.is_some() || s.render_job_id.is_some() {
                return;
            }
            s.guard_unsaved(PendingAction::NewProject);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_open_project(move || {
            let mut s = c.borrow_mut();
            if s.busy_text.is_some() || s.render_job_id.is_some() {
                return;
            }
            s.guard_unsaved(PendingAction::OpenDialog);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_save_project(move || {
            AppState::trigger_save(&c, false);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_save_project_as(move || {
            AppState::trigger_save(&c, true);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_dismiss_error(move || {
            let mut s = c.borrow_mut();
            s.error_banner = None;
            s.refresh_ui();
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_toast_action(move |id| {
            let action = {
                let mut s = c.borrow_mut();
                let pos = s.toasts.iter().position(|t| t.id == id);
                let act = pos.and_then(|i| {
                    let entry = s.toasts.remove(i);
                    entry.action
                });
                s.sync_toasts();
                act
            };
            if let Some(act) = action {
                act(&c);
            }
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_toast_dismiss(move |id| {
            let mut s = c.borrow_mut();
            s.toasts.retain(|t| t.id != id);
            s.sync_toasts();
        });
    }

    // 確認モーダル
    {
        let c = Rc::clone(ctrl);
        app.on_confirm_cancel(move || {
            let mut s = c.borrow_mut();
            s.pending_confirm = None;
            s.refresh_confirm_modal();
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_confirm_accept(move || {
            let confirm = {
                let mut s = c.borrow_mut();
                let item = s.pending_confirm.take();
                s.refresh_confirm_modal();
                item
            };
            if let Some(item) = confirm {
                match item {
                    PendingConfirm::DiscardUnsaved(action) => AppState::run_action(&c, action),
                    PendingConfirm::OverwriteExport(req) => AppState::launch_render(&c, req, true),
                }
            }
        });
    }

    // 終了モーダル & Window Close Hook
    {
        let c = Rc::clone(ctrl);
        app.on_close_modal_cancel(move || {
            let s = c.borrow();
            if let Some(win) = s.weak_app.upgrade() {
                win.set_close_modal_open(false);
            }
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_close_modal_discard(move || {
            AppState::finish_and_quit(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_close_modal_save_and_quit(move || {
            AppState::save_and_quit(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.window().on_close_requested(move || {
            let s = c.borrow();
            if s.force_closing {
                return CloseRequestResponse::HideWindow;
            }
            let needs_prompt = s.render_job_id.is_some()
                || (s.dirty && (s.project_path.is_some() || !s.project.clips.is_empty()));
            if needs_prompt {
                if let Some(win) = s.weak_app.upgrade() {
                    win.set_close_modal_rendering(s.render_job_id.is_some());
                    win.set_close_modal_open(true);
                }
                CloseRequestResponse::KeepWindowShown
            } else {
                s.player.stop();
                render::cleanup_cache();
                thumbnail::cleanup_cache();
                aov_core::preview::cleanup_cache();
                CloseRequestResponse::HideWindow
            }
        });
    }

    // 1. 動画ステップ
    {
        let c = Rc::clone(ctrl);
        app.on_import_event_name_edited(move |val| {
            c.borrow_mut().update_event_name(val.into(), false);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_event_name_committed(move |val| {
            c.borrow_mut().update_event_name(val.into(), true);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_choose_files(move || {
            AppState::choose_video_files(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_choose_folder(move || {
            AppState::choose_video_folder(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_relink_missing(move || {
            AppState::relink_missing_sources(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_move_group(move |from_group, to_group| {
            c.borrow_mut().move_group_by_index(from_group, to_group);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_move_group_delta(move |group_idx, delta| {
            c.borrow_mut()
                .move_group_by_index(group_idx, group_idx + delta);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_toggle_join(move |id| {
            c.borrow_mut().toggle_join_with_previous(&id);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_band_name_edited(move |id, val| {
            c.borrow_mut().update_band_name(&id, val.into());
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_band_name_committed(move |id, val| {
            c.borrow_mut().update_band_name(&id, val.into());
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_go_trim_clip(move |id| {
            let mut s = c.borrow_mut();
            s.selected_clip_id = Some(id.into());
            s.set_step(Step::Trim);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_import_remove_clip(move |id| {
            c.borrow_mut().remove_clip_with_undo(&id);
        });
    }

    // 2. カットステップ
    {
        let c = Rc::clone(ctrl);
        app.on_trim_select_clip(move |id| {
            let mut s = c.borrow_mut();
            s.selected_clip_id = Some(id.into());
            s.sync_player_source(true);
            s.refresh_ui();
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_select_relative(move |delta| {
            c.borrow_mut().select_relative_clip(delta);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_toggle_play(move || {
            c.borrow_mut().player.toggle();
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_seek_to(move |sec| {
            let mut s = c.borrow_mut();
            s.pending_drag_bubble.clear();
            s.seek_selected(sec as f64);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_scrub_start(move || {
            c.borrow().player.pause();
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_scrub_to(move |sec| {
            let mut s = c.borrow_mut();
            s.pending_drag_bubble = format_clock(sec as f64);
            s.player.scrub(sec as f64);
            s.refresh_trim_transport_only();
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_step_frame(move |frames| {
            c.borrow_mut().step_selected_frames(frames as f64);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_to(move |edge, sec| {
            c.borrow_mut().set_selected_mark(&edge, sec as f64, true);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_set_mark_now(move |edge| {
            let mut s = c.borrow_mut();
            let now = s.player.snapshot().current_seconds;
            s.set_selected_mark(&edge, now, false);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_commit_time(move |edge, raw| {
            c.borrow_mut().commit_time_field(&edge, &raw);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_cancel_time_edit(move |edge| {
            c.borrow_mut().cancel_time_field(&edge);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_volume_changed(move |vol, muted| {
            c.borrow().player.set_volume(vol, muted);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_toggle_fullscreen(move || {
            c.borrow_mut().toggle_fullscreen();
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_trim_shortcut(move |cmd| {
            c.borrow_mut().handle_trim_shortcut(&cmd);
        });
    }

    // 3. サムネイルステップ
    {
        let c = Rc::clone(ctrl);
        app.on_thumb_pick_image(move || {
            AppState::choose_thumbnail(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_thumb_remove_image(move || {
            let mut s = c.borrow_mut();
            s.update_project(None, |proj| proj.thumbnail = None);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_thumb_format_changed(move |fmt| {
            let parsed = if fmt == "png" {
                ThumbnailFormat::Png
            } else {
                ThumbnailFormat::Jpg
            };
            c.borrow_mut().update_project(None, |proj| {
                if let Some(t) = proj.thumbnail.as_mut() {
                    t.output_format = parsed;
                }
            });
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_thumb_zoom_changed(move |z| {
            let s = c.borrow();
            if let Some(win) = s.weak_app.upgrade() {
                win.set_thumb_zoom(z);
            }
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_thumb_crop_committed(move |nx, ny, nw, nh, z| {
            c.borrow_mut().update_project(Some("thumb"), |proj| {
                if let Some(t) = proj.thumbnail.as_mut() {
                    t.crop = CropRectNormalized {
                        x: nx as f64,
                        y: ny as f64,
                        width: nw as f64,
                        height: nh as f64,
                    };
                    t.zoom = z as f64;
                }
            });
        });
    }

    // 4. 書き出しステップ
    {
        let c = Rc::clone(ctrl);
        app.on_export_file_name_edited(move |val| {
            c.borrow_mut().update_event_name(val.into(), false);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_export_file_name_committed(move |val| {
            c.borrow_mut().update_event_name(val.into(), true);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_export_choose_output_dir(move || {
            AppState::choose_output_dir(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_export_resolution_changed(move |res| {
            let parsed = parse_resolution(&res);
            c.borrow_mut()
                .update_project(None, |proj| proj.output_resolution = parsed);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_export_fps_selected(move |idx| {
            let fps = index_to_fps(idx);
            c.borrow_mut()
                .update_project(None, |proj| proj.output_frame_rate = fps);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_export_start(move || {
            AppState::request_export(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_export_toggle_pause(move || {
            AppState::toggle_pause_export(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_export_cancel(move || {
            AppState::cancel_export(&c);
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_export_reveal_output(move || {
            let mut s = c.borrow_mut();
            if let Some(path) = s.render_done_path.clone() {
                if let Err(err) = platform::reveal_in_file_manager(&path) {
                    s.error_banner = Some(format!("{err:#}"));
                    s.refresh_ui();
                }
            }
        });
    }
    {
        let c = Rc::clone(ctrl);
        app.on_export_copy_chapters(move || {
            let mut s = c.borrow_mut();
            let text = chapter_rows(&s.project.clips)
                .into_iter()
                .map(|r| format!("{} {}", format_chapter_time(r.seconds as f64), r.text))
                .collect::<Vec<_>>()
                .join("\n");
            match platform::copy_to_clipboard(&text) {
                Ok(()) => s.show_toast("チャプターをコピーしました", None, None),
                Err(err) => {
                    s.error_banner = Some(format!("{err:#}"));
                    s.refresh_ui();
                }
            }
        });
    }
}

fn install_dnd(app: &MainWindow, ctrl: &Rc<RefCell<AppState>>) {
    let weak_for_hover = app.as_weak();
    let c_drop = Rc::clone(ctrl);
    platform::install_file_drop_hook(
        app,
        move |hovering| {
            if let Some(win) = weak_for_hover.upgrade() {
                win.set_drag_dropping(hovering);
            }
        },
        move |paths| {
            AppState::handle_dropped_paths(&c_drop, paths);
        },
    );
}

impl AppState {
    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn selected_clip(&self) -> Option<&ClipV1> {
        let id = self.selected_clip_id.as_deref()?;
        self.project.clips.iter().find(|c| c.id == id)
    }

    fn set_step(&mut self, next: Step) {
        if self.step == Step::Trim && next != Step::Trim {
            self.player.pause();
            if let Some(win) = self.weak_app.upgrade() {
                if win.get_trim_fullscreen() {
                    win.set_trim_fullscreen(false);
                    win.window().set_fullscreen(false);
                }
            }
        }
        self.step = next;
        if next == Step::Trim {
            self.ensure_selected_clip();
            self.sync_player_source(true);
        }
        self.refresh_ui();
    }

    fn ensure_selected_clip(&mut self) {
        let valid = self
            .selected_clip_id
            .as_deref()
            .is_some_and(|id| self.project.clips.iter().any(|c| c.id == id));
        if !valid {
            self.selected_clip_id = self.project.clips.first().map(|c| c.id.clone());
        }
    }

    fn update_project<F>(&mut self, merge_key: Option<&str>, mutate: F)
    where
        F: FnOnce(&mut ProjectV1),
    {
        let prev = self.project.clone();
        mutate(&mut self.project);
        if self.project != prev {
            let now = self.now_ms();
            self.history.record(prev, merge_key, now);
            self.mark_dirty();
        }
        self.ensure_selected_clip();
        self.refresh_ui();
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        if self.project_path.is_some() {
            self.schedule_autosave();
        }
    }

    fn schedule_autosave(&mut self) {
        let Some(path) = self.project_path.clone() else {
            return;
        };
        self.autosave_timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(1500),
            move || {
                with_thread_local_controller(|ctrl| {
                    let s = ctrl.borrow();
                    if s.project_path.as_ref() == Some(&path) && s.dirty {
                        drop(s);
                        AppState::trigger_save(ctrl, false);
                    }
                });
            },
        );
    }

    fn undo(&mut self) {
        let current = self.project.clone();
        if let Some(prev) = self.history.undo(current) {
            self.project = prev;
            self.mark_dirty();
            self.ensure_selected_clip();
            self.sync_player_source(true);
            self.refresh_ui();
        }
    }

    fn redo(&mut self) {
        let current = self.project.clone();
        if let Some(next) = self.history.redo(current) {
            self.project = next;
            self.mark_dirty();
            self.ensure_selected_clip();
            self.sync_player_source(true);
            self.refresh_ui();
        }
    }

    fn guard_unsaved(&mut self, action: PendingAction) {
        let has_meaningful_unsaved =
            self.dirty && (self.project_path.is_some() || !self.project.clips.is_empty());
        if has_meaningful_unsaved {
            self.pending_confirm = Some(PendingConfirm::DiscardUnsaved(action));
            self.refresh_confirm_modal();
        } else {
            // 直ちに実行する際は borrow を解放した上で実行
            let weak = self.weak_app.clone();
            let _ = weak.upgrade_in_event_loop(move |_| {
                with_thread_local_controller(|ctrl| AppState::run_action(ctrl, action));
            });
        }
    }

    fn run_action(ctrl: &Rc<RefCell<AppState>>, action: PendingAction) {
        match action {
            PendingAction::NewProject => {
                let mut s = ctrl.borrow_mut();
                s.autosave_timer.stop();
                s.player.stop();
                s.project = blank_project();
                s.history.clear();
                s.project_path = None;
                s.dirty = false;
                s.save_state = SaveState::Idle;
                s.output_directory.clear();
                s.selected_clip_id = None;
                s.render_done_path = None;
                s.render_progress = None;
                s.thumb_image_cache = None;
                s.last_player_source_path = None;
                s.step = Step::Import;
                s.refresh_ui();
            }
            PendingAction::OpenDialog => {
                let weak = ctrl.borrow().weak_app.clone();
                let _ = slint::spawn_local(async move {
                    if let Some(path) = platform::pick_open_project(weak).await {
                        with_thread_local_controller(|ctrl| {
                            AppState::open_project_file(ctrl, path);
                        });
                    }
                });
            }
            PendingAction::OpenPath(path) => {
                AppState::open_project_file(ctrl, path);
            }
        }
    }

    pub fn open_project_file(ctrl: &Rc<RefCell<AppState>>, path: PathBuf) {
        let path_str = path.to_string_lossy().into_owned();
        {
            let mut s = ctrl.borrow_mut();
            s.busy_text = Some("プロジェクトを開いています…".to_string());
            s.refresh_ui();
        }
        let rt = ctrl.borrow().rt.clone();
        let _ = slint::spawn_local(async move {
            let loaded = rt
                .spawn_blocking(move || project::read(&path_str))
                .await
                .map_err(|e| anyhow::anyhow!(e))
                .and_then(|r| r);

            let mut loaded = match loaded {
                Ok(p) => p,
                Err(err) => {
                    with_thread_local_controller(|ctrl| {
                        let mut s = ctrl.borrow_mut();
                        s.busy_text = None;
                        s.error_banner = Some(format!("{err:#}"));
                        s.refresh_ui();
                    });
                    return;
                }
            };

            // サムネイルがあればプレビュー再準備を試みる
            if let Some(thumb) = loaded.thumbnail.as_mut() {
                if !Path::new(&thumb.preview_path).is_file()
                    && Path::new(&thumb.source_path).is_file()
                {
                    let thumb_src = thumb.source_path.clone();
                    if let Ok(Ok(prep)) = rt
                        .spawn(async move { thumbnail::prepare(&thumb_src).await })
                        .await
                    {
                        thumb.preview_path = prep.preview_path;
                        thumb.source_width = prep.source_width;
                        thumb.source_height = prep.source_height;
                        thumb.exif_orientation = prep.exif_orientation;
                    }
                }
            }

            // クリップ欠損チェック
            for clip in &mut loaded.clips {
                if !Path::new(&clip.source_path).is_file() {
                    clip.import_error = Some("動画ファイルが見つかりません".to_string());
                } else if clip
                    .import_error
                    .as_deref()
                    .is_some_and(|e| e == "動画ファイルが見つかりません")
                {
                    clip.import_error = None;
                }
            }

            with_thread_local_controller(|ctrl| {
                let mut s = ctrl.borrow_mut();
                s.autosave_timer.stop();
                s.player.stop();
                s.busy_text = None;
                s.project = loaded;
                s.history.clear();
                let out_dir = s
                    .project
                    .output_directory
                    .clone()
                    .unwrap_or_else(|| parent_directory(&path.to_string_lossy()).to_string());
                s.output_directory = out_dir;
                s.project_path = Some(path);
                s.dirty = false;
                s.save_state = SaveState::Idle;
                s.render_done_path = None;
                s.thumb_image_cache = None;
                s.last_player_source_path = None;
                s.selected_clip_id = s.project.clips.first().map(|c| c.id.clone());
                s.step = Step::Import;
                let sync_crop = s
                    .project
                    .thumbnail
                    .as_ref()
                    .map(|t| (t.crop, t.zoom as f32));
                s.refresh_ui();
                if let Some((crop, zoom)) = sync_crop {
                    if let Some(win) = s.weak_app.upgrade() {
                        win.invoke_sync_thumb_crop(
                            crop.x as f32,
                            crop.y as f32,
                            crop.width as f32,
                            crop.height as f32,
                            zoom,
                        );
                    }
                }
            });
        });
    }

    fn trigger_save(ctrl: &Rc<RefCell<AppState>>, save_as: bool) {
        let (existing_path, event_name, out_dir, weak, project_snapshot, rt) = {
            let mut s = ctrl.borrow_mut();
            s.project.app_version = APP_VERSION.to_string();
            s.project.output_directory = if s.output_directory.trim().is_empty() {
                None
            } else {
                Some(s.output_directory.clone())
            };
            (
                s.project_path.clone(),
                s.project.event_name.clone(),
                s.output_directory.clone(),
                s.weak_app.clone(),
                s.project.clone(),
                s.rt.clone(),
            )
        };

        let _ = slint::spawn_local(async move {
            let target_path = if !save_as && existing_path.is_some() {
                existing_path
            } else {
                let default_name = format!(
                    "{}.aovproj",
                    timeline::safe_event_name(if event_name.trim().is_empty() {
                        "新しいプロジェクト"
                    } else {
                        &event_name
                    })
                );
                let default_dir = (!out_dir.is_empty()).then(|| PathBuf::from(&out_dir));
                platform::pick_save_project(weak, default_dir.as_deref(), &default_name).await
            };
            let Some(path) = target_path else {
                return;
            };
            with_thread_local_controller(|ctrl| {
                let mut s = ctrl.borrow_mut();
                s.save_state = SaveState::Saving;
                s.refresh_ui();
            });
            let p_str = path.to_string_lossy().into_owned();
            let res = rt
                .spawn_blocking(move || project::write(&p_str, &project_snapshot))
                .await
                .map_err(|e| anyhow::anyhow!(e))
                .and_then(|r| r);

            with_thread_local_controller(|ctrl| {
                let mut s = ctrl.borrow_mut();
                match res {
                    Ok(()) => {
                        s.project_path = Some(path);
                        s.dirty = false;
                        s.save_state = SaveState::Idle;
                    }
                    Err(err) => {
                        s.save_state = SaveState::Error;
                        s.error_banner = Some(format!("{err:#}"));
                    }
                }
                s.refresh_ui();
            });
        });
    }

    fn save_and_quit(ctrl: &Rc<RefCell<AppState>>) {
        let (existing_path, event_name, out_dir, weak, project_snapshot) = {
            let mut s = ctrl.borrow_mut();
            s.project.app_version = APP_VERSION.to_string();
            s.project.output_directory = if s.output_directory.trim().is_empty() {
                None
            } else {
                Some(s.output_directory.clone())
            };
            (
                s.project_path.clone(),
                s.project.event_name.clone(),
                s.output_directory.clone(),
                s.weak_app.clone(),
                s.project.clone(),
            )
        };
        let _ = slint::spawn_local(async move {
            let target_path = if let Some(p) = existing_path {
                Some(p)
            } else {
                let default_name = format!("{}.aovproj", timeline::safe_event_name(&event_name));
                let default_dir = (!out_dir.is_empty()).then(|| PathBuf::from(&out_dir));
                platform::pick_save_project(weak, default_dir.as_deref(), &default_name).await
            };
            let Some(path) = target_path else {
                return;
            };
            let p_str = path.to_string_lossy().into_owned();
            let res = project::write(&p_str, &project_snapshot);
            with_thread_local_controller(|ctrl| match res {
                Ok(()) => AppState::finish_and_quit(ctrl),
                Err(err) => {
                    let mut s = ctrl.borrow_mut();
                    s.error_banner = Some(format!("{err:#}"));
                    if let Some(win) = s.weak_app.upgrade() {
                        win.set_close_modal_open(false);
                    }
                    s.refresh_ui();
                }
            });
        });
    }

    fn finish_and_quit(ctrl: &Rc<RefCell<AppState>>) {
        let (job_id, rt, render_state) = {
            let mut s = ctrl.borrow_mut();
            s.force_closing = true;
            s.autosave_timer.stop();
            s.player.stop();
            render::cleanup_cache();
            thumbnail::cleanup_cache();
            aov_core::preview::cleanup_cache();
            (
                s.render_job_id.clone(),
                s.rt.clone(),
                s.render_state.clone(),
            )
        };
        if let Some(id) = job_id {
            let _ = rt.block_on(render_state.cancel(&id));
        }
        let _ = slint::quit_event_loop();
    }

    fn choose_video_files(ctrl: &Rc<RefCell<AppState>>) {
        let weak = ctrl.borrow().weak_app.clone();
        let _ = slint::spawn_local(async move {
            if let Some(paths) = platform::pick_video_files(weak).await {
                let raw: Vec<String> = paths
                    .into_iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                with_thread_local_controller(|ctrl| AppState::import_video_paths(ctrl, raw, None));
            }
        });
    }

    fn choose_video_folder(ctrl: &Rc<RefCell<AppState>>) {
        let weak = ctrl.borrow().weak_app.clone();
        let _ = slint::spawn_local(async move {
            if let Some(folder) = platform::pick_video_folder(weak).await {
                let folder_str = folder.to_string_lossy().into_owned();
                match video_files(&folder_str) {
                    Ok(files) if files.is_empty() => {
                        with_thread_local_controller(|ctrl| {
                            ctrl.borrow_mut().show_toast(
                                "フォルダー内に動画が見つかりませんでした",
                                None,
                                None,
                            );
                        });
                    }
                    Ok(files) => {
                        let suggested_event = folder
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(str::to_string);
                        with_thread_local_controller(|ctrl| {
                            AppState::import_video_paths(ctrl, files, suggested_event);
                        });
                    }
                    Err(err) => {
                        with_thread_local_controller(|ctrl| {
                            let mut s = ctrl.borrow_mut();
                            s.error_banner = Some(format!("{err:#}"));
                            s.refresh_ui();
                        });
                    }
                }
            }
        });
    }

    fn handle_dropped_paths(ctrl: &Rc<RefCell<AppState>>, paths: Vec<PathBuf>) {
        let (step, busy, rendering) = {
            let s = ctrl.borrow();
            (s.step, s.busy_text.is_some(), s.render_job_id.is_some())
        };
        if busy || rendering {
            return;
        }
        if paths.len() == 1
            && paths[0]
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("aovproj"))
        {
            let p = paths[0].clone();
            ctrl.borrow_mut().guard_unsaved(PendingAction::OpenPath(p));
            return;
        }
        if step == Step::Thumbnail {
            if let Some(img) = paths
                .iter()
                .find(|p| p.is_file() && is_thumbnail_image_path(&p.to_string_lossy()))
            {
                AppState::load_thumbnail_path(ctrl, img.clone());
                return;
            }
        }

        let mut videos = Vec::new();
        let mut suggested_event: Option<String> = None;
        for p in paths {
            if p.is_dir() {
                if suggested_event.is_none() {
                    suggested_event = p.file_name().and_then(|n| n.to_str()).map(str::to_string);
                }
                if let Ok(found) = video_files(&p.to_string_lossy()) {
                    videos.extend(found);
                }
            } else if p.is_file() {
                let s = p.to_string_lossy().into_owned();
                if is_video_path(&s) {
                    videos.push(s);
                } else if is_thumbnail_image_path(&s) && step == Step::Import {
                    // 画像のみ落とされた場合でも動画が無ければ無視またはガイド
                }
            }
        }
        if !videos.is_empty() {
            AppState::import_video_paths(ctrl, videos, suggested_event);
        }
    }

    fn import_video_paths(
        ctrl: &Rc<RefCell<AppState>>,
        paths: Vec<String>,
        suggested_event: Option<String>,
    ) {
        let existing_paths: std::collections::HashSet<String> = {
            let s = ctrl.borrow();
            s.project
                .clips
                .iter()
                .map(|c| c.source_path.clone())
                .collect()
        };
        let to_probe: Vec<String> = paths
            .into_iter()
            .filter(|p| !existing_paths.contains(p))
            .collect();
        if to_probe.is_empty() {
            return;
        }

        {
            let mut s = ctrl.borrow_mut();
            s.busy_text = Some("動画を読み込んでいます…".to_string());
            s.refresh_ui();
        }
        let rt = ctrl.borrow().rt.clone();
        let _ = slint::spawn_local(async move {
            let results: Vec<ProbeResult> =
                rt.spawn(probe_paths(to_probe)).await.unwrap_or_default();
            with_thread_local_controller(|ctrl| {
                let mut s = ctrl.borrow_mut();
                s.busy_text = None;
                let mut max_order = s.project.clips.iter().map(|c| c.order).max().unwrap_or(0);
                let mut added_count = 0usize;
                let mut errors = Vec::new();
                let first_added_dir = results
                    .iter()
                    .find(|r| r.media.is_some())
                    .map(|r| parent_directory(&r.path).to_string());

                let mut next_clips = Vec::new();
                for res in results {
                    let Some(media) = res.media else {
                        errors.push(format!(
                            "{}: {}",
                            res.file_name,
                            res.error
                                .unwrap_or_else(|| "読み込めませんでした".to_string())
                        ));
                        continue;
                    };
                    let guessed = guess_order_and_band_name(&res.file_name);
                    let order = guessed.order.unwrap_or_else(|| {
                        max_order += 1;
                        max_order
                    });
                    if order > max_order {
                        max_order = order;
                    }
                    let import_error = if guessed.order.is_none() {
                        Some("ファイル名から出演順を判定できませんでした（先頭に番号を付けていないファイル）".to_string())
                    } else {
                        None
                    };
                    next_clips.push(ClipV1 {
                        id: Uuid::new_v4().to_string(),
                        source_path: res.path,
                        source_file_name: res.file_name,
                        fingerprint: res.fingerprint,
                        order,
                        band_name: guessed.band_name,
                        in_frame: 0,
                        out_frame_exclusive: media.frame_count.max(1),
                        media,
                        join_with_previous: false,
                        import_error,
                    });
                    added_count += 1;
                }

                if !next_clips.is_empty() {
                    let first_parent = next_clips
                        .first()
                        .map(|c| parent_folder_name(&c.source_path))
                        .unwrap_or_default();
                    let event_hint = suggested_event.unwrap_or(first_parent);
                    s.update_project(None, |proj| {
                        let was_empty = proj.clips.is_empty();
                        proj.clips.extend(next_clips);
                        proj.clips = sort_clips_by_order(&proj.clips);
                        if was_empty && proj.event_name.trim().is_empty() && !event_hint.is_empty()
                        {
                            proj.event_name = event_hint;
                        }
                    });
                    if s.output_directory.trim().is_empty() {
                        if let Some(dir) = first_added_dir {
                            s.output_directory = dir;
                        }
                    }
                    s.show_toast(&format!("{added_count}本の動画を追加しました"), None, None);
                }

                if !errors.is_empty() {
                    s.error_banner = Some(errors.join("\n"));
                }
                s.refresh_ui();
            });
        });
    }

    fn relink_missing_sources(ctrl: &Rc<RefCell<AppState>>) {
        let (weak, rt, missing) = {
            let s = ctrl.borrow();
            let list: Vec<(String, String)> = s
                .project
                .clips
                .iter()
                .filter(|c| is_blocking_import_error(c.import_error.as_deref()))
                .map(|c| (c.id.clone(), c.source_file_name.to_ascii_lowercase()))
                .collect();
            (s.weak_app.clone(), s.rt.clone(), list)
        };
        let _ = slint::spawn_local(async move {
            let Some(folder) = platform::pick_relink_folder(weak).await else {
                return;
            };
            let folder_str = folder.to_string_lossy().into_owned();
            let Ok(files) = video_files(&folder_str) else {
                return;
            };
            let mut by_name: HashMap<String, String> = HashMap::new();
            for f in files {
                by_name.insert(basename(&f).to_ascii_lowercase(), f);
            }

            let candidates: Vec<(String, String)> = missing
                .into_iter()
                .filter_map(|(id, name)| by_name.get(&name).map(|found| (id, found.clone())))
                .collect();
            if candidates.is_empty() {
                with_thread_local_controller(|ctrl| {
                    ctrl.borrow_mut().show_toast(
                        "一致する動画ファイルが見つかりませんでした",
                        None,
                        None,
                    );
                });
                return;
            }
            let paths: Vec<String> = candidates.iter().map(|(_, p)| p.clone()).collect();
            let probed = rt.spawn(probe_paths(paths)).await.unwrap_or_default();
            with_thread_local_controller(|ctrl| {
                let mut s = ctrl.borrow_mut();
                let mut linked = 0usize;
                s.update_project(None, |proj| {
                    for ((clip_id, _), res) in candidates.into_iter().zip(probed) {
                        if let Some(media) = res.media {
                            if let Some(c) = proj.clips.iter_mut().find(|c| c.id == clip_id) {
                                c.source_path = res.path;
                                c.fingerprint = res.fingerprint;
                                c.media = media;
                                c.out_frame_exclusive =
                                    c.out_frame_exclusive.min(c.media.frame_count.max(1));
                                c.import_error = None;
                                linked += 1;
                            }
                        }
                    }
                });
                s.show_toast(&format!("{linked}本の動画を再設定しました"), None, None);
            });
        });
    }

    fn update_event_name(&mut self, value: String, committed: bool) {
        let key = if committed { None } else { Some("event") };
        self.update_project(key, |proj| proj.event_name = value);
    }

    fn update_band_name(&mut self, clip_id: &str, value: String) {
        let key = format!("band:{clip_id}");
        self.update_project(Some(&key), |proj| {
            if let Some(c) = proj.clips.iter_mut().find(|c| c.id == clip_id) {
                c.band_name = value;
            }
        });
    }

    fn toggle_join_with_previous(&mut self, clip_id: &str) {
        self.update_project(None, |proj| {
            if let Some(c) = proj.clips.iter_mut().find(|c| c.id == clip_id) {
                c.join_with_previous = !c.join_with_previous;
            }
            if let Some(first) = proj.clips.first_mut() {
                first.join_with_previous = false;
            }
            proj.clips = renumber_clip_orders(&proj.clips);
        });
    }

    fn move_group_by_index(&mut self, from_group: i32, to_group: i32) {
        if from_group < 0 || to_group < 0 || from_group == to_group {
            return;
        }
        let groups = clip_groups(&self.project.clips);
        let Some(src) = groups.get(from_group as usize).and_then(|g| g.first()) else {
            return;
        };
        let Some(dst) = groups.get(to_group as usize).and_then(|g| g.first()) else {
            return;
        };
        let src_id = src.id.clone();
        let dst_id = dst.id.clone();
        self.update_project(None, |proj| {
            proj.clips = renumber_clip_orders(&move_clip_group(&proj.clips, &src_id, &dst_id));
        });
    }

    fn remove_clip_with_undo(&mut self, clip_id: &str) {
        let removed_name = self
            .project
            .clips
            .iter()
            .find(|c| c.id == clip_id)
            .map(|c| c.band_name.clone())
            .unwrap_or_default();
        self.update_project(None, |proj| {
            proj.clips.retain(|c| c.id != clip_id);
            if let Some(first) = proj.clips.first_mut() {
                first.join_with_previous = false;
            }
            proj.clips = renumber_clip_orders(&proj.clips);
        });
        let action: ToastAction = Rc::new(|ctrl| {
            ctrl.borrow_mut().undo();
        });
        let msg = if removed_name.is_empty() {
            "動画を一覧から外しました".to_string()
        } else {
            format!("「{removed_name}」を一覧から外しました")
        };
        self.show_toast(&msg, Some("元に戻す"), Some(action));
    }

    fn select_relative_clip(&mut self, delta: i32) {
        if self.project.clips.is_empty() {
            return;
        }
        let current_idx = self
            .selected_clip_id
            .as_deref()
            .and_then(|id| self.project.clips.iter().position(|c| c.id == id))
            .unwrap_or(0) as i32;
        let next_idx =
            (current_idx + delta).clamp(0, (self.project.clips.len() - 1) as i32) as usize;
        self.selected_clip_id = Some(self.project.clips[next_idx].id.clone());
        self.sync_player_source(true);
        self.refresh_ui();
    }

    fn sync_player_source(&mut self, force_reload: bool) {
        let Some(clip) = self.selected_clip().cloned() else {
            self.player.stop();
            self.last_player_source_path = None;
            return;
        };
        let in_sec = frame_to_seconds(clip.in_frame, clip.media.fps);
        let out_sec = frame_to_seconds(clip.out_frame_exclusive, clip.media.fps);
        let same = !force_reload
            && self.last_player_source_path.as_deref() == Some(clip.source_path.as_str());
        if same {
            self.player.set_bounds(in_sec, out_sec);
            return;
        }
        self.last_player_source_path = Some(clip.source_path.clone());
        self.last_player_frame_ptr = None;
        self.player
            .load_source(&clip.source_path, clip.media, in_sec, in_sec, out_sec);
    }

    fn sync_player_snapshot(&mut self) {
        if self.step != Step::Trim {
            return;
        }
        self.refresh_trim_transport_only();
    }

    fn seek_selected(&mut self, seconds: f64) {
        self.player.seek(seconds);
        self.refresh_trim_transport_only();
    }

    fn step_selected_frames(&mut self, frames: f64) {
        let Some(clip) = self.selected_clip() else {
            return;
        };
        let fps = clip.media.fps.value();
        if fps <= 0.0 {
            return;
        }
        self.player.pause();
        let cur = self.player.snapshot().current_seconds;
        self.seek_selected(cur + frames / fps);
    }

    fn set_selected_mark(&mut self, edge: &str, seconds: f64, merge_drag: bool) {
        let Some(clip) = self.selected_clip().cloned() else {
            return;
        };
        let target_frame = seconds_to_frame(seconds, clip.media.fps);
        let (next_in, next_out) = if edge == "in" {
            let v = target_frame.min(clip.out_frame_exclusive.saturating_sub(1));
            (v, clip.out_frame_exclusive)
        } else {
            let v = target_frame.clamp(
                clip.in_frame + 1,
                clip.media.frame_count.max(clip.in_frame + 1),
            );
            (clip.in_frame, v)
        };
        let bubble = format_clock(frame_to_seconds(
            if edge == "in" { next_in } else { next_out },
            clip.media.fps,
        ));
        self.pending_drag_bubble = bubble;
        let key = merge_drag.then(|| format!("trim:{}:{edge}", clip.id));
        self.update_project(key.as_deref(), |proj| {
            if let Some(c) = proj.clips.iter_mut().find(|c| c.id == clip.id) {
                c.in_frame = next_in;
                c.out_frame_exclusive = next_out;
            }
        });
        let new_in_sec = frame_to_seconds(next_in, clip.media.fps);
        let new_out_sec = frame_to_seconds(next_out, clip.media.fps);
        self.player.set_bounds(new_in_sec, new_out_sec);
    }

    fn commit_time_field(&mut self, edge: &str, raw: &str) {
        let Some(parsed) = parse_clock(raw) else {
            if let Some(win) = self.weak_app.upgrade() {
                if edge == "in" {
                    win.set_trim_in_invalid(true);
                } else {
                    win.set_trim_out_invalid(true);
                }
            }
            return;
        };
        if let Some(win) = self.weak_app.upgrade() {
            if edge == "in" {
                win.set_trim_in_invalid(false);
            } else {
                win.set_trim_out_invalid(false);
            }
        }
        self.pending_drag_bubble.clear();
        self.set_selected_mark(edge, parsed, false);
    }

    fn cancel_time_field(&mut self, edge: &str) {
        if let Some(win) = self.weak_app.upgrade() {
            if edge == "in" {
                win.set_trim_in_invalid(false);
                win.set_trim_in_text(win.get_trim_in_external_text());
            } else {
                win.set_trim_out_invalid(false);
                win.set_trim_out_text(win.get_trim_out_external_text());
            }
        }
    }

    fn toggle_fullscreen(&mut self) {
        if let Some(win) = self.weak_app.upgrade() {
            let next = !win.get_trim_fullscreen();
            win.set_trim_fullscreen(next);
            win.window().set_fullscreen(next);
        }
    }

    fn handle_trim_shortcut(&mut self, cmd: &str) {
        let Some(clip) = self.selected_clip().cloned() else {
            return;
        };
        let cur = self.player.snapshot().current_seconds;
        let in_sec = frame_to_seconds(clip.in_frame, clip.media.fps);
        let out_sec = frame_to_seconds(clip.out_frame_exclusive, clip.media.fps);
        match cmd {
            "escape" => {
                if let Some(win) = self.weak_app.upgrade() {
                    if win.get_trim_fullscreen() {
                        win.set_trim_fullscreen(false);
                        win.window().set_fullscreen(false);
                    }
                }
            }
            "space" => self.player.toggle(),
            "left" => self.step_selected_frames(-1.0),
            "right" => self.step_selected_frames(1.0),
            "shift-left" => self.seek_selected(cur - 1.0),
            "shift-right" => self.seek_selected(cur + 1.0),
            "mark-in" => self.set_selected_mark("in", cur, false),
            "mark-out" => self.set_selected_mark("out", cur, false),
            "home" => self.seek_selected(in_sec),
            "end" => self.seek_selected((out_sec - 3.0).max(in_sec)),
            "prev-clip" => self.select_relative_clip(-1),
            "next-clip" => self.select_relative_clip(1),
            "fullscreen" => self.toggle_fullscreen(),
            _ => {}
        }
    }

    fn choose_thumbnail(ctrl: &Rc<RefCell<AppState>>) {
        let weak = ctrl.borrow().weak_app.clone();
        let _ = slint::spawn_local(async move {
            if let Some(path) = platform::pick_thumbnail_image(weak).await {
                with_thread_local_controller(|ctrl| AppState::load_thumbnail_path(ctrl, path));
            }
        });
    }

    fn load_thumbnail_path(ctrl: &Rc<RefCell<AppState>>, path: PathBuf) {
        {
            let mut s = ctrl.borrow_mut();
            s.busy_text = Some("写真を読み込んでいます…".to_string());
            s.refresh_ui();
        }
        let rt = ctrl.borrow().rt.clone();
        let path_str = path.to_string_lossy().into_owned();
        let _ = slint::spawn_local(async move {
            let prep = rt
                .spawn(async move { thumbnail::prepare(&path_str).await })
                .await;
            match prep {
                Ok(Ok(prepared)) => {
                    let preview_path = PathBuf::from(&prepared.preview_path);
                    let decoded = rt
                        .spawn_blocking(move || platform::decode_image_rgba(&preview_path))
                        .await;
                    with_thread_local_controller(|ctrl| {
                        let mut s = ctrl.borrow_mut();
                        s.busy_text = None;
                        if let Ok(Ok((rgba, w, h))) = decoded {
                            let img = platform::rgba_to_slint_image(w, h, &rgba);
                            s.thumb_image_cache = Some((prepared.preview_path.clone(), img));
                        }
                        let crop = centered_crop_for_aspect(
                            prepared.source_width,
                            prepared.source_height,
                            16.0 / 9.0,
                        );
                        let fmt = s
                            .project
                            .thumbnail
                            .as_ref()
                            .map(|t| t.output_format)
                            .unwrap_or(ThumbnailFormat::Jpg);
                        let next_thumb = ThumbnailV1 {
                            source_path: prepared.source_path,
                            preview_path: prepared.preview_path,
                            source_width: prepared.source_width,
                            source_height: prepared.source_height,
                            exif_orientation: prepared.exif_orientation,
                            crop,
                            zoom: 1.0,
                            output_format: fmt,
                        };
                        s.update_project(None, |proj| proj.thumbnail = Some(next_thumb));
                        if let Some(win) = s.weak_app.upgrade() {
                            win.invoke_sync_thumb_crop(
                                crop.x as f32,
                                crop.y as f32,
                                crop.width as f32,
                                crop.height as f32,
                                1.0,
                            );
                        }
                    });
                }
                Ok(Err(err)) => {
                    with_thread_local_controller(|ctrl| {
                        let mut s = ctrl.borrow_mut();
                        s.busy_text = None;
                        s.error_banner = Some(format!("{err:#}"));
                        s.refresh_ui();
                    });
                }
                Err(err) => {
                    with_thread_local_controller(|ctrl| {
                        let mut s = ctrl.borrow_mut();
                        s.busy_text = None;
                        s.error_banner = Some(format!("{err}"));
                        s.refresh_ui();
                    });
                }
            }
        });
    }

    fn choose_output_dir(ctrl: &Rc<RefCell<AppState>>) {
        let (weak, cur) = {
            let s = ctrl.borrow();
            (
                s.weak_app.clone(),
                (!s.output_directory.is_empty()).then(|| PathBuf::from(&s.output_directory)),
            )
        };
        let _ = slint::spawn_local(async move {
            if let Some(dir) = platform::pick_output_folder(weak, cur.as_deref()).await {
                with_thread_local_controller(|ctrl| {
                    let mut s = ctrl.borrow_mut();
                    s.output_directory = dir.to_string_lossy().into_owned();
                    s.mark_dirty();
                    s.refresh_ui();
                });
            }
        });
    }

    fn request_export(ctrl: &Rc<RefCell<AppState>>) {
        let req = {
            let s = ctrl.borrow();
            if s.render_job_id.is_some() {
                return;
            }
            if !project_issues(&s.project, &s.output_directory).is_empty() {
                return;
            }
            RenderRequest {
                event_name: s.project.event_name.clone(),
                output_directory: s.output_directory.clone(),
                resolution: s.project.output_resolution,
                frame_rate: s.project.output_frame_rate,
                clips: s.project.clips.clone(),
                thumbnail: s.project.thumbnail.clone(),
                overwrite: false,
            }
        };

        match render::output_paths_for(&req) {
            Ok(paths) if !paths.existing.is_empty() => {
                let mut s = ctrl.borrow_mut();
                let mut overwrite_req = req;
                overwrite_req.overwrite = true;
                s.pending_confirm = Some(PendingConfirm::OverwriteExport(overwrite_req));
                s.refresh_confirm_modal();
            }
            Ok(_) => AppState::launch_render(ctrl, req, false),
            Err(err) => {
                let mut s = ctrl.borrow_mut();
                s.error_banner = Some(format!("{err:#}"));
                s.refresh_ui();
            }
        }
    }

    fn launch_render(ctrl: &Rc<RefCell<AppState>>, mut req: RenderRequest, overwrite: bool) {
        req.overwrite = overwrite;
        let (rt, render_state) = {
            let mut s = ctrl.borrow_mut();
            s.player.pause();
            s.render_done_path = None;
            s.render_paused = false;
            s.render_progress = Some(RenderProgress {
                job_id: String::new(),
                phase: "preparing".to_string(),
                progress: 0.0,
                elapsed_seconds: 0.0,
                eta_seconds: None,
                encoder: None,
                message: "書き出しの準備をしています…".to_string(),
            });
            s.refresh_ui();
            (s.rt.clone(), s.render_state.clone())
        };

        let on_progress: render::ProgressCallback = Arc::new(|prog| {
            let _ = slint::invoke_from_event_loop(move || {
                with_thread_local_controller(|ctrl| {
                    let mut s = ctrl.borrow_mut();
                    s.render_paused = prog.phase == "paused";
                    s.render_progress = Some(prog);
                    s.refresh_export_progress_only();
                });
            });
        });

        let on_finished: render::FinishedCallback = Arc::new(|fin: RenderFinished| {
            let _ = slint::invoke_from_event_loop(move || {
                with_thread_local_controller(|ctrl| {
                    let mut s = ctrl.borrow_mut();
                    s.render_job_id = None;
                    s.render_paused = false;
                    s.render_progress = None;
                    match fin.status.as_str() {
                        "completed" => {
                            if let Some(paths) = fin.output_paths {
                                s.render_done_path = Some(paths.video);
                            }
                            s.show_toast("書き出しました", None, None);
                        }
                        "cancelled" => {
                            s.show_toast("書き出しを中止しました", None, None);
                        }
                        _ => {
                            s.error_banner = Some(
                                fin.error
                                    .unwrap_or_else(|| "書き出しに失敗しました。".to_string()),
                            );
                        }
                    }
                    s.refresh_ui();
                });
            });
        });

        let _ = slint::spawn_local(async move {
            let started = rt
                .spawn(render::start(render_state, req, on_progress, on_finished))
                .await;
            with_thread_local_controller(|ctrl| {
                let mut s = ctrl.borrow_mut();
                match started {
                    Ok(Ok(info)) => {
                        s.render_job_id = Some(info.job_id);
                    }
                    Ok(Err(err)) => {
                        s.render_progress = None;
                        s.error_banner = Some(format!("{err:#}"));
                    }
                    Err(err) => {
                        s.render_progress = None;
                        s.error_banner = Some(format!("{err}"));
                    }
                }
                s.refresh_ui();
            });
        });
    }

    fn toggle_pause_export(ctrl: &Rc<RefCell<AppState>>) {
        let (job_id, paused, rt, state) = {
            let s = ctrl.borrow();
            let Some(id) = s.render_job_id.clone() else {
                return;
            };
            (id, s.render_paused, s.rt.clone(), s.render_state.clone())
        };
        let _ = slint::spawn_local(async move {
            if paused {
                let _ = rt.spawn(async move { state.resume(&job_id).await }).await;
            } else {
                let _ = rt.spawn(async move { state.pause(&job_id).await }).await;
            }
        });
    }

    fn cancel_export(ctrl: &Rc<RefCell<AppState>>) {
        let (job_id, rt, state) = {
            let s = ctrl.borrow();
            let Some(id) = s.render_job_id.clone() else {
                return;
            };
            (id, s.rt.clone(), s.render_state.clone())
        };
        let _ = slint::spawn_local(async move {
            let _ = rt.spawn(async move { state.cancel(&job_id).await }).await;
        });
    }

    fn show_toast(&mut self, text: &str, action_label: Option<&str>, action: Option<ToastAction>) {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        let ttl_ms = if action.is_some() { 7000 } else { 3500 };
        let timer = Timer::default();
        timer.start(
            TimerMode::SingleShot,
            Duration::from_millis(ttl_ms),
            move || {
                with_thread_local_controller(|ctrl| {
                    let mut s = ctrl.borrow_mut();
                    s.toasts.retain(|t| t.id != id);
                    s.sync_toasts();
                });
            },
        );
        self.toasts.push(ToastEntry {
            id,
            text: text.to_string(),
            action_label: action_label.unwrap_or_default().to_string(),
            action,
            _timer: timer,
        });
        self.sync_toasts();
    }

    fn sync_toasts(&self) {
        let Some(win) = self.weak_app.upgrade() else {
            return;
        };
        let model: Vec<ToastItem> = self
            .toasts
            .iter()
            .map(|t| ToastItem {
                id: t.id,
                text: t.text.clone().into(),
                action_label: t.action_label.clone().into(),
            })
            .collect();
        win.set_toasts(ModelRc::new(VecModel::from(model)));
    }

    fn refresh_confirm_modal(&self) {
        let Some(win) = self.weak_app.upgrade() else {
            return;
        };
        match &self.pending_confirm {
            None => {
                win.set_confirm_modal_open(false);
            }
            Some(PendingConfirm::DiscardUnsaved(_)) => {
                win.set_confirm_modal_open(true);
                win.set_confirm_title("保存していない変更があります".into());
                win.set_confirm_message("このまま続けると，今の編集内容は失われます。".into());
                win.set_confirm_ok_label("保存せずに続ける".into());
                win.set_confirm_danger(true);
            }
            Some(PendingConfirm::OverwriteExport(req)) => {
                let files = render::output_paths_for(req)
                    .map(|p| {
                        p.existing
                            .iter()
                            .map(|f| basename(f))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                win.set_confirm_modal_open(true);
                win.set_confirm_title("同じ名前のファイルがあります".into());
                win.set_confirm_message(format!("{files}\n\n上書きしますか？").into());
                win.set_confirm_ok_label("上書きして書き出す".into());
                win.set_confirm_danger(false);
            }
        }
    }

    fn refresh_trim_transport_only(&mut self) {
        let Some(win) = self.weak_app.upgrade() else {
            return;
        };
        let snap = self.player.snapshot();
        if let Some(frame) = snap.frame {
            self.apply_frame_if_changed(&win, frame);
        }
        win.set_trim_playing(snap.playing);
        win.set_trim_stage_loading(snap.loading);
        win.set_trim_stage_error(snap.error.unwrap_or_default().into());
        win.set_trim_current_seconds(snap.current_seconds as f32);
        win.set_trim_current_time_text(format_clock(snap.current_seconds).into());
        win.set_trim_drag_bubble_text(self.pending_drag_bubble.clone().into());

        // タイトルプレビュー（開始位置から0..5秒フェード）
        let title_opacity = if let Some(clip) = self.selected_clip() {
            let in_sec = frame_to_seconds(clip.in_frame, clip.media.fps);
            let rel = snap.current_seconds - in_sec;
            if !clip.join_with_previous && (0.0..=5.0).contains(&rel) {
                if rel < 0.5 {
                    (rel / 0.5) as f32
                } else if rel > 4.5 {
                    ((5.0 - rel) / 0.5).max(0.0) as f32
                } else {
                    1.0
                }
            } else {
                0.0
            }
        } else {
            0.0
        };
        win.set_trim_title_overlay_opacity(title_opacity);
    }

    fn apply_frame_if_changed(&mut self, win: &MainWindow, frame: Arc<PlayerFrame>) {
        let ptr = Arc::as_ptr(&frame) as usize;
        if self.last_player_frame_ptr == Some(ptr) {
            return;
        }
        self.last_player_frame_ptr = Some(ptr);
        let img = platform::rgba_to_slint_image(frame.width, frame.height, &frame.rgba);
        win.set_trim_frame_image(img);
        win.set_trim_has_frame(true);
    }

    fn refresh_export_progress_only(&self) {
        let Some(win) = self.weak_app.upgrade() else {
            return;
        };
        win.set_export_rendering(self.render_job_id.is_some() || self.render_progress.is_some());
        win.set_export_paused(self.render_paused);
        if let Some(p) = &self.render_progress {
            win.set_export_pause_disabled(p.phase == "finalizing");
            win.set_export_progress(p.progress as f32);
            win.set_export_progress_message(p.message.clone().into());
            let eta = match p.eta_seconds {
                Some(sec) => format!("約{}", format_chapter_time(sec)),
                None => "計算中".to_string(),
            };
            win.set_export_progress_detail(
                format!(
                    "経過 {}・残り {eta}",
                    format_chapter_time(p.elapsed_seconds)
                )
                .into(),
            );
        }
    }

    fn refresh_ui(&mut self) {
        let Some(win) = self.weak_app.upgrade() else {
            return;
        };

        // ヘッダー
        let proj_title = self
            .project_path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("新しいプロジェクト");
        win.set_project_title(proj_title.into());
        win.set_window_title(format!("{proj_title} — ARTOFFICE広報動画作成ソフト").into());

        let (save_label, save_kind) = match self.save_state {
            SaveState::Saving => ("保存中…", 1),
            SaveState::Error => ("保存できませんでした", 2),
            SaveState::Idle => {
                if self.dirty {
                    if self.project_path.is_some() {
                        ("保存待ち", 1)
                    } else {
                        ("未保存", 1)
                    }
                } else if self.project_path.is_some() {
                    ("保存済み", 0)
                } else {
                    ("", 0)
                }
            }
        };
        win.set_save_status_label(save_label.into());
        win.set_save_status_kind(save_kind);

        win.set_active_step(step_to_index(self.step));
        win.set_can_undo(self.history.can_undo());
        win.set_can_redo(self.history.can_redo());
        win.set_app_busy(self.busy_text.is_some());
        win.set_busy_text(self.busy_text.clone().unwrap_or_default().into());
        win.set_tool_missing(self.tool_missing);
        win.set_error_banner(self.error_banner.clone().unwrap_or_default().into());

        // 1. 動画
        win.set_event_name(self.project.event_name.clone().into());
        let groups = clip_groups(&self.project.clips);
        let dups = duplicate_orders(&self.project.clips);
        let mut pos_map: HashMap<String, (usize, usize)> = HashMap::new();
        for (gi, g) in groups.iter().enumerate() {
            for (pi, c) in g.iter().enumerate() {
                pos_map.insert(c.id.clone(), (gi, pi));
            }
        }
        let has_missing = self
            .project
            .clips
            .iter()
            .any(|c| is_blocking_import_error(c.import_error.as_deref()));
        let rows: Vec<ClipRowData> = self
            .project
            .clips
            .iter()
            .enumerate()
            .map(|(idx, clip)| {
                let (gi, pi) = pos_map.get(&clip.id).copied().unwrap_or((idx, 0));
                let joined = pi > 0;
                let dup = !joined && dups.contains(&clip.order);
                let trimmed =
                    clip.in_frame > 0 || clip.out_frame_exclusive < clip.media.frame_count;
                let kept_sec = clip_duration_seconds(clip);
                let blocking = is_blocking_import_error(clip.import_error.as_deref());
                let problem = if blocking {
                    clip.import_error.clone().unwrap_or_default()
                } else if !clip.media.has_audio {
                    "音声が入っていません".to_string()
                } else {
                    String::new()
                };
                let fps_val = clip.media.fps.value();
                ClipRowData {
                    id: clip.id.clone().into(),
                    index_label: format!("{}", gi + 1).into(),
                    group_index: gi as i32,
                    part_index: pi as i32,
                    joined,
                    can_join: idx > 0,
                    band_name: if joined {
                        groups[gi][0].band_name.clone().into()
                    } else {
                        clip.band_name.clone().into()
                    },
                    source_file_name: clip.source_file_name.clone().into(),
                    source_path: clip.source_path.clone().into(),
                    duration_text: format_chapter_time(clip.media.duration_seconds).into(),
                    dimensions_text: format!("{}×{}", clip.media.width, clip.media.height).into(),
                    fps_text: format!(
                        "{}fps",
                        format!("{fps_val:.2}")
                            .trim_end_matches('0')
                            .trim_end_matches('.')
                    )
                    .into(),
                    trimmed,
                    kept_text: format_chapter_time(kept_sec).into(),
                    problem: problem.into(),
                    duplicate_order: dup,
                    can_move_up: gi > 0,
                    can_move_down: gi + 1 < groups.len(),
                }
            })
            .collect();
        win.set_clips(ModelRc::new(VecModel::from(rows)));
        win.set_band_count(band_count(&self.project.clips) as i32);
        win.set_import_has_missing(has_missing);

        // 2. カット
        let sel_id = self.selected_clip_id.as_deref().unwrap_or("");
        let trim_items: Vec<TrimListItem> = self
            .project
            .clips
            .iter()
            .enumerate()
            .map(|(i, clip)| {
                let (gi, pi) = pos_map.get(&clip.id).copied().unwrap_or((i, 0));
                let trimmed =
                    clip.in_frame > 0 || clip.out_frame_exclusive < clip.media.frame_count;
                let no_label = if pi == 0 {
                    format!("{}", gi + 1)
                } else {
                    format!("{}.{}", gi + 1, pi + 1)
                };
                let name = if clip.band_name.is_empty() {
                    groups[gi][0].band_name.clone()
                } else {
                    clip.band_name.clone()
                };
                TrimListItem {
                    id: clip.id.clone().into(),
                    no_label: no_label.into(),
                    band_name: name.into(),
                    duration_text: format_chapter_time(clip_duration_seconds(clip)).into(),
                    trimmed,
                    selected: clip.id == sel_id,
                }
            })
            .collect();
        win.set_trim_items(ModelRc::new(VecModel::from(trim_items)));

        if let Some(clip) = self.selected_clip().cloned() {
            let sel_idx = self
                .project
                .clips
                .iter()
                .position(|c| c.id == clip.id)
                .unwrap_or(0);
            let in_sec = frame_to_seconds(clip.in_frame, clip.media.fps);
            let out_sec = frame_to_seconds(clip.out_frame_exclusive, clip.media.fps);
            win.set_trim_has_selected(true);
            win.set_trim_selected_clip_id(clip.id.clone().into());
            win.set_trim_selected_band_name(clip.band_name.clone().into());
            win.set_trim_selected_joined(clip.join_with_previous);
            win.set_trim_selected_index(sel_idx as i32);
            win.set_trim_duration_seconds(clip.media.duration_seconds as f32);
            win.set_trim_in_seconds(in_sec as f32);
            win.set_trim_out_seconds(out_sec as f32);
            win.set_trim_duration_text(format_chapter_time(clip.media.duration_seconds).into());
            win.set_trim_kept_text(format_chapter_time(clip_duration_seconds(&clip)).into());
            let in_str = format_clock(in_sec);
            let out_str = format_clock(out_sec);
            win.set_trim_in_external_text(in_str.clone().into());
            win.set_trim_in_text(in_str.into());
            win.set_trim_out_external_text(out_str.clone().into());
            win.set_trim_out_text(out_str.into());
            let ticks = build_timeline_ticks(clip.media.duration_seconds);
            win.set_trim_ticks(ModelRc::new(VecModel::from(ticks)));
        } else {
            win.set_trim_has_selected(false);
            win.set_trim_has_frame(false);
            win.set_trim_selected_clip_id("".into());
            win.set_trim_selected_band_name("".into());
        }
        self.refresh_trim_transport_only();

        // 3. サムネイル
        if let Some(thumb) = &self.project.thumbnail {
            win.set_thumb_has_image(true);
            win.set_thumb_image_width(thumb.source_width as f32);
            win.set_thumb_image_height(thumb.source_height as f32);
            win.set_thumb_zoom(thumb.zoom as f32);
            win.set_thumb_format(thumb.output_format.extension().into());
            win.set_thumb_file_name(basename(&thumb.source_path).into());
            if let Some((cached_path, img)) = &self.thumb_image_cache {
                if cached_path == &thumb.preview_path {
                    win.set_thumb_source_image(img.clone());
                }
            } else if Path::new(&thumb.preview_path).is_file() {
                if let Ok((img, _, _)) = platform::load_slint_image(Path::new(&thumb.preview_path))
                {
                    win.set_thumb_source_image(img.clone());
                    self.thumb_image_cache = Some((thumb.preview_path.clone(), img));
                }
            }
        } else {
            win.set_thumb_has_image(false);
        }

        // 4. 書き出し
        let first_media = self.project.clips.first().map(|c| &c.media);
        let issues = project_issues(&self.project, &self.output_directory);
        let import_issue_count = if self.project.clips.is_empty() {
            0
        } else {
            issues.iter().filter(|i| i.step == Step::Import).count()
        };
        win.set_import_issue_count(import_issue_count as i32);

        win.set_export_file_name(self.project.event_name.clone().into());
        win.set_export_output_dir(self.output_directory.clone().into());
        win.set_export_resolution(resolution_key(self.project.output_resolution).into());
        win.set_export_source_res_detail(
            first_media
                .map(|m| format!("{}×{}", m.width, m.height))
                .unwrap_or_default()
                .into(),
        );

        let first_fps_str = first_media.map(|m| {
            let v = m.fps.value();
            format!("{:.3}", v)
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        });
        let fps_opts: Vec<slint::SharedString> = FRAME_RATES
            .iter()
            .enumerate()
            .map(|(i, (_, label))| {
                if i == 0 {
                    if let Some(fps) = &first_fps_str {
                        format!("{label}（{fps}fps）").into()
                    } else {
                        (*label).into()
                    }
                } else {
                    (*label).into()
                }
            })
            .collect();
        win.set_export_fps_options(ModelRc::new(VecModel::from(fps_opts)));
        win.set_export_fps_index(fps_to_index(self.project.output_frame_rate));

        let total_dur = project_duration_seconds(&self.project.clips);
        win.set_export_summary_duration(format_chapter_time(total_dur).into());
        win.set_export_summary_bands(format!("{}組", band_count(&self.project.clips)).into());
        let est_bytes = estimate_output_bytes(
            total_dur,
            self.project.output_resolution,
            first_media.map(|m| (m.width, m.height)),
        );
        win.set_export_summary_size(format!("約{}", format_bytes(est_bytes)).into());

        let issue_models: Vec<IssueItem> = issues
            .iter()
            .map(|i| IssueItem {
                text: i.text.clone().into(),
                is_import_step: i.step == Step::Import,
            })
            .collect();
        win.set_export_can_export(issues.is_empty());
        win.set_export_issues(ModelRc::new(VecModel::from(issue_models)));

        self.refresh_export_progress_only();

        if let Some(done_path) = &self.render_done_path {
            win.set_export_done(true);
            win.set_export_done_path(done_path.clone().into());
        } else {
            win.set_export_done(false);
            win.set_export_done_path("".into());
        }

        let chapters = chapter_rows(&self.project.clips)
            .into_iter()
            .map(|r| format!("{} {}", format_chapter_time(r.seconds as f64), r.text))
            .collect::<Vec<_>>()
            .join("\n");
        win.set_export_has_chapters(!chapters.is_empty());
        win.set_export_chapters_text(chapters.into());

        let warnings: Vec<slint::SharedString> = chapter_warnings(&self.project.clips)
            .into_iter()
            .map(Into::into)
            .collect();
        win.set_export_chapter_warnings(ModelRc::new(VecModel::from(warnings)));

        self.refresh_confirm_modal();
    }
}
