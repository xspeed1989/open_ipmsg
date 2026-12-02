use crate::locale::tr;
use crate::state::Config;
use async_channel::Sender;
use global_hotkey::{hotkey::HotKey, GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
#[derive(Clone)]
pub enum Action {
    Open(Option<String>),
    Quit,
    Shot,
    Transfer(serde_json::Value),
    Key(u32),
    Incoming(String),
    Absence(String, String),
}
#[cfg(target_os = "linux")]
enum TrayUpdate {
    Hidden,
    Unread(u64),
}

pub struct Desktop {
    actions: Sender<Action>,
    _keys: Option<GlobalHotKeyManager>,
    bindings: Vec<(u32, Action)>,
    pub has_tray: bool,
    unread: u64,
    #[cfg(target_os = "linux")]
    tray: Option<tokio::sync::mpsc::UnboundedSender<TrayUpdate>>,
    #[cfg(not(target_os = "linux"))]
    tray: Option<tray_icon::TrayIcon>,
}
impl Desktop {
    pub fn new(cfg: &Config, tx: Sender<Action>, _rt: &tokio::runtime::Handle) -> Self {
        let mut bindings = vec![];
        #[cfg(target_os = "linux")]
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland");
        #[cfg(not(target_os = "linux"))]
        let wayland = false;
        #[cfg(target_os = "linux")]
        if wayland {
            use crate::shortcut::{portal, Action as Binding};
            let items = [
                (cfg.shot_hotkey.clone(), Binding::Screenshot),
                (cfg.open_hotkey.clone(), Binding::ShowWindow),
            ];
            let lang = cfg.lang.clone();
            let sender = tx.clone();
            std::thread::spawn(move || {
                portal::bind_and_listen(
                    &|a| {
                        let _ = sender.try_send(match a {
                            Binding::Screenshot => Action::Shot,
                            Binding::ShowWindow => Action::Open(None),
                        });
                    },
                    &lang,
                    &items,
                )
            });
        }
        let keys = if wayland {
            None
        } else {
            GlobalHotKeyManager::new().ok()
        };
        if let Some(m) = &keys {
            for (combo, action) in [
                (&cfg.shot_hotkey, Action::Shot),
                (&cfg.open_hotkey, Action::Open(None)),
            ] {
                if combo.is_empty() {
                    continue;
                }
                match combo.parse::<HotKey>() {
                    Ok(k) => match m.register(k) {
                        Ok(()) => bindings.push((k.id(), action)),
                        Err(e) => eprintln!("快捷键 {combo}: {e}"),
                    },
                    Err(e) => eprintln!("快捷键 {combo}: {e}"),
                }
            }
        }
        let send = tx.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
            if e.state == HotKeyState::Pressed {
                let _ = send.try_send(Action::Key(e.id));
            }
        }));
        #[cfg(target_os = "linux")]
        let tray = tray(tx.clone(), _rt);
        #[cfg(not(target_os = "linux"))]
        let tray = tray(tx.clone());
        let has_tray = tray.is_some();
        Self {
            actions: tx,
            _keys: keys,
            bindings,
            has_tray,
            unread: 0,
            tray,
        }
    }
    pub fn notify_message(&self, key: String, _rt: &tokio::runtime::Handle) {
        use notify_rust::{Notification, NotificationResponse};

        let mut notice = Notification::new();
        notice
            .summary("Open IPMsg")
            .body(&format!("{key}: {}", tr("有新消息")));
        #[cfg(target_os = "linux")]
        notice.icon("open-ipmsg").action("default", tr("打开"));
        notice.action("open", tr("打开"));

        let actions = self.actions.clone();
        let clicked = move |response: &NotificationResponse| {
            if response.is_default_action()
                || matches!(response, NotificationResponse::Action(id) if id == "open")
            {
                let _ = actions.try_send(Action::Open(Some(key)));
            }
        };
        #[cfg(target_os = "linux")]
        _rt.spawn(async move {
            match notice.show_async().await {
                Ok(handle) => handle.wait_for_action_async(clicked).await,
                Err(e) => crate::oim_log!("显示系统通知失败: {e}"),
            }
        });
        #[cfg(not(target_os = "linux"))]
        std::thread::spawn(move || {
            if let Err(e) = notice.show().and_then(|h| h.wait_for_response(clicked)) {
                crate::oim_log!("系统通知失败: {e}");
            }
        });
    }
    pub fn close_handler(&self) -> impl Fn(&mut gpui::Window) + Clone + 'static {
        let tray = self.tray.clone();
        move |w| {
            if let Some(_tray) = &tray {
                w.hide_window();
                #[cfg(target_os = "linux")]
                let _ = _tray.send(TrayUpdate::Hidden);
            } else {
                w.remove_window();
            }
        }
    }
    pub fn update_unread(&mut self, unread: u64, w: &mut gpui::Window) {
        if self.unread == unread {
            return;
        }
        self.unread = unread;
        let title = if unread == 0 {
            "Open IPMsg".to_string()
        } else {
            format!("Open IPMsg ({unread})")
        };
        w.set_window_title(&title);
        if let Some(tray) = &self.tray {
            #[cfg(target_os = "linux")]
            let _ = tray.send(TrayUpdate::Unread(unread));
            #[cfg(not(target_os = "linux"))]
            let _ = tray.set_tooltip(Some(title));
        }
    }
    pub fn key(&self, id: u32) -> Option<Action> {
        self.bindings
            .iter()
            .find(|(k, _)| *k == id)
            .map(|(_, a)| a.clone())
    }
}
#[cfg(target_os = "linux")]
struct Tray {
    actions: Sender<Action>,
    logo: ksni::Icon,
    unread: u64,
    blank: bool,
}
#[cfg(target_os = "linux")]
impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "open-ipmsg".into()
    }
    fn title(&self) -> String {
        if self.unread == 0 {
            "Open IPMsg".into()
        } else {
            format!("Open IPMsg ({})", self.unread)
        }
    }
    fn category(&self) -> ksni::Category {
        ksni::Category::Communications
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let mut icon = self.logo.clone();
        if self.blank {
            icon.data.fill(0);
        }
        vec![icon]
    }
    fn activate(&mut self, _: i32, _: i32) {
        let _ = self.actions.try_send(Action::Open(None));
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        [("打开", Action::Open(None)), ("退出", Action::Quit)]
            .into_iter()
            .map(|(label, a)| {
                ksni::menu::StandardItem {
                    label: tr(label).into(),
                    activate: Box::new(move |s: &mut Self| {
                        let _ = s.actions.try_send(a.clone());
                    }),
                    ..Default::default()
                }
                .into()
            })
            .collect()
    }
}
#[cfg(target_os = "linux")]
fn tray(
    actions: Sender<Action>,
    rt: &tokio::runtime::Handle,
) -> Option<tokio::sync::mpsc::UnboundedSender<TrayUpdate>> {
    use ksni::TrayMethods;
    let mut pixels = image::load_from_memory(include_bytes!("../icons/tray.png"))
        .expect("内置托盘图标损坏")
        .into_rgba8();
    let (w, h) = pixels.dimensions();
    // SNI uses network-order ARGB, not the RGBA returned by the PNG decoder.
    for p in pixels.pixels_mut() {
        p.0.rotate_right(1);
    }
    let tray = Tray {
        actions,
        logo: ksni::Icon {
            width: w as i32,
            height: h as i32,
            data: pixels.into_raw(),
        },
        unread: 0,
        blank: false,
    };
    let handle = rt
        .block_on(tray.spawn())
        .map_err(|e| eprintln!("托盘不可用：{e}"))
        .ok()?;
    let (tx, mut updates) = tokio::sync::mpsc::unbounded_channel();
    rt.spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_millis(600));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (mut unread, mut blank, mut hint_frames) = (0, false, 0u8);
        loop {
            tokio::select! {
                change = updates.recv() => match change {
                    Some(TrayUpdate::Unread(n)) => {
                        if unread == 0 || n == 0 {
                            blank = n > 0;
                            hint_frames = 0;
                            timer.reset();
                        }
                        unread = n;
                    }
                    Some(TrayUpdate::Hidden) if unread == 0 => {
                        blank = true;
                        hint_frames = 3; // blank → logo → blank → logo, then sleep
                        timer.reset();
                    }
                    Some(TrayUpdate::Hidden) => continue,
                    None => break,
                },
                _ = timer.tick(), if unread > 0 || hint_frames > 0 => {
                    blank = !blank;
                    hint_frames = hint_frames.saturating_sub(1);
                }
            }
            if handle
                .update(|t| {
                    t.unread = unread;
                    t.blank = blank;
                })
                .await
                .is_none()
            {
                break;
            }
        }
    });
    Some(tx)
}
#[cfg(not(target_os = "linux"))]
fn tray(tx: Sender<Action>) -> Option<tray_icon::TrayIcon> {
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem},
        Icon, TrayIconBuilder, TrayIconEvent,
    };
    let pixels = image::load_from_memory(include_bytes!("../icons/tray.png"))
        .ok()?
        .into_rgba8();
    let (w, h) = pixels.dimensions();
    let icon = Icon::from_rgba(pixels.into_raw(), w, h).ok()?;
    let open = MenuItem::with_id("open", tr("打开"), true, None);
    let quit = MenuItem::with_id("quit", tr("退出"), true, None);
    let menu = Menu::new();
    menu.append_items(&[&open, &quit]).ok()?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_icon(icon)
        .with_tooltip("Open IPMsg")
        .build()
        .ok()?;
    let send = tx.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        let _ = send.try_send(if e.id == "quit" {
            Action::Quit
        } else {
            Action::Open(None)
        });
    }));
    TrayIconEvent::set_event_handler(Some(move |e| {
        if matches!(
            e,
            TrayIconEvent::Click {
                button: tray_icon::MouseButton::Left,
                button_state: tray_icon::MouseButtonState::Up,
                ..
            }
        ) {
            let _ = tx.try_send(Action::Open(None));
        }
    }));
    Some(tray)
}
