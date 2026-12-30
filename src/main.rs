#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod backup;
mod e2ee;
mod emoji;
mod images;
mod lightspeed;
mod media;
mod messenger;
mod session;
mod store;
mod sync;

use std::{borrow::Cow, sync::Arc, time::Duration};

use gpui_kit::{
    component::{Theme, TitleBar, input::CursorBlink},
    *,
};

assets::icon_assets!(
    ExtraIcons,
    [
        Check,
        CheckCheck,
        FaceSlightlySmilingPlus,
        File,
        Image,
        LogOut,
        Mic,
        Moon,
        Paperclip,
        Plus,
        SendHorizontal,
        Square,
        Sun,
        Trash,
        Video,
        Volume,
        X,
    ]
);

struct Icons;

impl AssetSource for Icons {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = emoji::load(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        match ExtraIcons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        assets::Assets.list(path)
    }
}

fn main() -> anyhow::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("--login") => return session::run_window(false),
        Some("--unlock") => return session::run_window(true),
        _ => {}
    }

    rustls::crypto::aws_lc_rs::default_provider().install_default().ok();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .into();

    application().with_assets(Icons).run(|cx| {
        init(cx);
        Theme::update(cx, |theme| {
            theme.cursor_blink = CursorBlink::default().with_idle_timeout(Duration::from_secs(5));
        });
        cx.set_http_client(Arc::new(images::ImageClient(agent.clone())));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1100.), px(740.)), cx)),
            window_min_size: Some(size(px(720.), px(480.))),
            ..TitleBar::window_options()
        };
        open_window(options, cx, |window, cx| {
            window.set_window_title("RustMess");
            cx.new(|cx| app::RustMess::new(agent, window, cx))
        })
        .detach_and_log_err(cx);
    });
    Ok(())
}
