#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_export]
macro_rules! oim_log { ($($arg:tt)*) => { if $crate::state::log_enabled() { eprintln!($($arg)*); } }; }
mod annotation;
mod chat;
mod crypto;
mod desktop;
mod dirwire;
mod ipdict;
mod ipmsg_import;
mod locale;
mod media;
mod net;
mod protocol;
mod selftest;
#[cfg(target_os = "linux")]
mod shortcut;
mod shot;
mod skin;
mod state;
mod stickers;
mod viewer;
mod wire;
#[cfg(target_os = "linux")]
fn ui_str(lang: &str, zh: &str, en: &str) -> String {
    if lang == "en" { en } else { zh }.into()
}
mod capture;
mod emoji;
mod settings;
type SharedState = std::sync::Arc<state::AppState>;
type SharedCtx = std::sync::Arc<net::NetCtx>;
#[cfg(target_os = "linux")]
fn file_uri_to_path(uri: &str) -> Option<String> {
    url::Url::parse(uri.trim())
        .ok()?
        .to_file_path()
        .ok()?
        .into_os_string()
        .into_string()
        .ok()
}
mod autostart;

use gpui::{AppContext, Application, WindowOptions};
use gpui_component::Root;
use std::sync::Arc;

/// 从配置还原上次的窗口位置与尺寸。
///
/// 只在四项都齐全时才用：配置被手工改坏或来自旧版本时，宁可回到居中默认尺寸，
/// 也不要让窗口跑到屏幕外（负坐标 / 0 尺寸都会让用户找不到窗口）。
fn saved_window_bounds(cfg: &state::Config) -> Option<gpui::WindowBounds> {
    let v = &cfg.win_bounds;
    if v.len() != 4 {
        return None;
    }
    if v.iter().any(|x| !x.is_finite()) || v[2] < 320.0 || v[3] < 240.0 {
        return None;
    }
    let bounds = gpui::Bounds {
        origin: gpui::point(gpui::px(v[0]), gpui::px(v[1])),
        size: gpui::size(gpui::px(v[2]), gpui::px(v[3])),
    };
    Some(if cfg.win_maximized {
        gpui::WindowBounds::Maximized(bounds)
    } else {
        gpui::WindowBounds::Windowed(bounds)
    })
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    state::set_log_enabled(std::env::args().any(|s| s == "--log"));
    if std::env::args().any(|s| s == "--selftest") {
        state::set_log_enabled(true);
        std::process::exit(if selftest::run() { 0 } else { 1 });
    }
    let dir = dirs::data_dir()
        .ok_or("找不到应用数据目录")?
        .join("io.github.open-ipmsg.app");
    std::fs::create_dir_all(&dir)?;
    let instance = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("native.lock"))?;
    let shot = std::env::args().any(|s| s == "--screenshot");
    match instance.try_lock() {
        Ok(()) => (),
        Err(std::fs::TryLockError::WouldBlock) => {
            if state::log_enabled() {
                std::fs::File::create(dir.join("request-log"))?;
            }
            std::fs::File::create(dir.join(if shot { "request-shot" } else { "request-open" }))?;
            return Ok(());
        }
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    let mailbox = dir.clone();
    let st = Arc::new(state::AppState::new(dir));
    st.load_config();
    if let Err(e) =
        autostart::current_exe().and_then(|p| autostart::apply_choice(st.config().autostart, &p))
    {
        oim_log!("autostart: {e}");
    }
    st.history.migrate_legacy_history_keys();
    st.history.compact_histories();
    st.trust.load_peer_keys();
    st.outbox.load_pending();
    let (tx, rx) = async_channel::bounded(1);
    let (actions, events) = async_channel::unbounded();
    let sender = actions.clone();
    st.set_event(Box::new(move |name, v| {
        if name == wire::evt::FILE_PROGRESS {
            let _ = sender.try_send(desktop::Action::Transfer(v.clone()));
            if v["done"] != true && v["error"].is_null() {
                return;
            }
        }
        let _ = tx.try_send(());
        if let Some(key) = v["key"].as_str() {
            match name {
                wire::evt::MSG_IN if v["resend"] != true => {
                    let _ = sender.try_send(desktop::Action::Incoming(key.to_string()));
                }
                wire::evt::ABSENCE_INFO => {
                    let _ = sender.try_send(desktop::Action::Absence(
                        key.to_string(),
                        v["text"].as_str().unwrap_or("").into(),
                    ));
                }
                _ => (),
            }
        }
    }));
    let rt = tokio::runtime::Runtime::new()?;
    let requests = actions.clone();
    rt.spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if std::fs::remove_file(mailbox.join("request-log")).is_ok() {
                state::set_log_enabled(true);
            }
            for (file, a) in [
                ("request-shot", desktop::Action::Shot),
                ("request-open", desktop::Action::Open(None)),
            ] {
                if std::fs::remove_file(mailbox.join(file)).is_ok()
                    && requests.send(a).await.is_err()
                {
                    return;
                }
            }
        }
    });
    if shot {
        let _ = actions.try_send(desktop::Action::Shot);
    }
    let net = rt.block_on(net::start_network(st.clone(), protocol::DEFAULT_PORT))?;
    let handle = rt.handle().clone();
    Application::new().with_assets(skin::Assets).run(move |cx| {
        // 上次关闭时的窗口位置/尺寸（跨重启恢复；进程内的托盘 hide/show 由 Desktop 记）
        let cfg = net.st.config();
        gpui_component::init(cx);
        skin::install_emoji_font(cx);
        chat::bind_composer_keys(cx);
        skin::install_prompts(cx);
        locale::set(&net.st.config().lang);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.open_window(
            WindowOptions {
                app_id: Some("io.github.open-ipmsg.app".into()),
                window_bounds: Some(match saved_window_bounds(&cfg) {
                    Some(bounds) => {
                        if let gpui::WindowBounds::Windowed(b) = &bounds {
                            oim_log!(
                                "[window] 启动按上次的尺寸恢复 {:.0}x{:.0} @ {:.0},{:.0}",
                                f32::from(b.size.width), f32::from(b.size.height),
                                f32::from(b.origin.x), f32::from(b.origin.y)
                            );
                        }
                        bounds
                    }
                    None => gpui::WindowBounds::centered(
                        gpui::size(gpui::px(980.), gpui::px(660.)),
                        cx,
                    ),
                }),
                window_min_size: Some(gpui::size(gpui::px(780.), gpui::px(520.))),
                window_decorations: Some(gpui::WindowDecorations::Client),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("Open IPMsg".into()),
                    ..gpui_component::TitleBar::title_bar_options()
                }),
                ..Default::default()
            },
            |w, cx| {
                settings::apply_theme(&net.st.config().theme, w, cx);
                let chat = cx.new(|cx| chat::Chat::new(net, handle, rx, actions, events, w, cx));
                cx.new(|cx| Root::new(chat, w, cx))
            },
        )
        .expect("打开 GPUI 窗口失败");
        cx.activate(true);
    });
    net::announce_exit_blocking(&st, protocol::DEFAULT_PORT);
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("Open IPMsg: {e}");
        rfd::MessageDialog::new()
            .set_title("Open IPMsg")
            .set_description(e.to_string())
            .show();
        std::process::exit(1);
    }
}
