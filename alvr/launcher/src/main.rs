mod actions;
mod ui;

use gpui_kit::{
    AppContext, TitlebarOptions, WindowBounds, WindowOptions,
    component::{Theme, ThemeMode},
    px, size,
};
use std::{collections::BTreeMap, env, fs, sync::mpsc, thread};
use ui::Launcher;

pub struct ReleaseChannelsInfo {
    stable: Vec<ReleaseInfo>,
    nightly: Vec<ReleaseInfo>,
}

pub struct Progress {
    message: String,
    progress: f32,
}

pub enum WorkerMessage {
    ReleaseChannelsInfo(ReleaseChannelsInfo),
    ProgressUpdate(Progress),
    Done,
    Error(String),
}

#[derive(Clone)]
pub struct ReleaseInfo {
    version: String,
    assets: BTreeMap<String, String>,
}

pub enum UiMessage {
    InstallServer {
        release_info: ReleaseInfo,
        session_version: Option<String>,
    },
    InstallClient(ReleaseInfo),
    Quit,
}

pub struct InstallationInfo {
    version: String,
    is_apk_downloaded: bool,
    has_session_json: bool, // Only relevant on Windows
}

fn main() {
    let (worker_message_sender, worker_message_receiver) = mpsc::channel::<WorkerMessage>();
    let (ui_message_sender, ui_message_receiver) = mpsc::channel::<UiMessage>();

    let worker_handle =
        thread::spawn(|| actions::worker(ui_message_receiver, worker_message_sender));

    // Workaround for the steam deck
    if fs::read_to_string("/sys/devices/virtual/dmi/id/board_vendor")
        .map(|vendor| vendor.trim() == "Valve")
        .unwrap_or(false)
    {
        unsafe { env::set_var("WINIT_X11_SCALE_FACTOR", "1") };
    }

    let quit_sender = ui_message_sender.clone();
    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);

        let window_options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(720.), px(480.)), cx)),
            window_min_size: Some(size(px(560.), px(360.))),
            titlebar: Some(TitlebarOptions {
                title: Some("BALVR Launcher".into()),
                ..Default::default()
            }),
            app_id: Some("balvr.launcher".into()),
            ..Default::default()
        };
        let opened = gpui_kit::open_window(window_options, cx, move |_, cx| {
            cx.new(|cx| Launcher::new(worker_message_receiver, ui_message_sender, cx))
        });
        if opened.is_err() {
            quit_sender.send(UiMessage::Quit).ok();
        }
        opened.expect("failed to open the launcher window");

        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });

    worker_handle.join().unwrap();
}
