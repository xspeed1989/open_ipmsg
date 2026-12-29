use crate::locale::tr;
use crate::state::Config;
use async_channel::Sender;
use global_hotkey::{hotkey::HotKey, GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
#[derive(Clone)]
pub enum Action {
    Open(Option<String>),
    RefreshUsers,
    TrayHint,
    Quit,
    Shot,
    Transfer(serde_json::Value),
    Key(u32),
    Incoming(String),
    Absence(String, String),
}
const TRAY_MENU: [(&str, &str, Action); 4] = [
    ("open", "显示主窗口", Action::Open(None)),
    ("refresh", "刷新在线用户", Action::RefreshUsers),
    ("tray-hint", "显示托盘提示", Action::TrayHint),
    ("quit", "退出", Action::Quit),
];

#[cfg(target_os = "linux")]
enum TrayUpdate {
    Hidden,
    Unread(u64),
}

pub struct Desktop {
    actions: Sender<Action>,
    /// 隐藏前记下的窗口尺寸：Wayland 合成器在窗口重新映射后经常把尺寸丢掉
    /// （或者重新平铺），于是每次从托盘打开都回到默认大小。恢复时补回去。
    restore: std::sync::Arc<std::sync::Mutex<Option<(bool, gpui::Size<gpui::Pixels>)>>>,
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
            restore: Default::default(),
            _keys: keys,
            bindings,
            has_tray,
            unread: 0,
            tray,
        }
    }
    pub fn notify_message(&self, key: String, rt: &tokio::runtime::Handle) {
        let body = format!("{key}: {}", tr("有新消息"));
        self.notify(&body, Some(key), rt);
    }
    pub fn notify_tray_hint(&self, rt: &tokio::runtime::Handle) {
        self.notify(tr("单击托盘图标可打开主窗口，右键菜单可退出。"), None, rt);
    }
    fn notify(&self, body: &str, key: Option<String>, _rt: &tokio::runtime::Handle) {
        use notify_rust::{Notification, NotificationResponse};

        let mut notice = Notification::new();
        notice.summary("Open IPMsg").body(body);
        #[cfg(target_os = "linux")]
        notice.icon("open-ipmsg").action("default", tr("打开"));
        notice.action("open", tr("打开"));

        let actions = self.actions.clone();
        let clicked = move |response: &NotificationResponse| {
            if response.is_default_action()
                || matches!(response, NotificationResponse::Action(id) if id == "open")
            {
                let _ = actions.try_send(Action::Open(key));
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
    pub fn minimize_handler(&self) -> impl Fn(&mut gpui::Window) + Clone + 'static {
        #[cfg(target_os = "linux")]
        let hide_to_tray = self.tray.is_some() && gpui::guess_compositor() == "Wayland";
        let restore = self.restore.clone();
        move |w| {
            // Wayland compositors can ignore set_minimized. Only hide if the tray can restore us.
            #[cfg(target_os = "linux")]
            if hide_to_tray {
                Self::remember(&restore, w);
                w.hide_window();
                return;
            }
            w.minimize_window();
        }
    }
    /// 从托盘恢复时把窗口尺寸改回隐藏前的大小；尺寸相同就不动（避免无谓的重排）。
    pub fn restore_size(&self, w: &mut gpui::Window) {
        let saved = match self.restore.lock() {
            Ok(mut slot) => slot.take(),
            Err(_) => None,
        };
        if let Some((maximized, size)) = saved {
            // 最大化的窗口在部分合成器上重新映射后会掉回普通窗口，补一次 zoom。
            if maximized && !w.is_maximized() {
                crate::oim_log!("[window] 从托盘恢复最大化");
                w.zoom_window();
                return;
            }
            let now = w.bounds().size;
            if now != size {
                crate::oim_log!(
                    "[window] 从托盘恢复尺寸 {:.0}x{:.0} -> {:.0}x{:.0}",
                    f32::from(now.width), f32::from(now.height), f32::from(size.width), f32::from(size.height)
                );
                w.resize(size);
            } else {
                crate::oim_log!(
                    "[window] 从托盘恢复，尺寸未变 {:.0}x{:.0}",
                    f32::from(now.width), f32::from(now.height)
                );
            }
        }
    }
    fn remember(
        restore: &std::sync::Arc<std::sync::Mutex<Option<(bool, gpui::Size<gpui::Pixels>)>>>,
        w: &gpui::Window,
    ) {
        if let Ok(mut slot) = restore.lock() {
            *slot = Some((w.is_maximized(), w.bounds().size));
        }
    }
    pub fn close_handler(&self) -> impl Fn(&mut gpui::Window) + Clone + 'static {
        let tray = self.tray.clone();
        let restore = self.restore.clone();
        move |w| {
            if let Some(_tray) = &tray {
                Self::remember(&restore, w);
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
        let mut menu = Vec::new();
        for (id, label, action) in TRAY_MENU {
            if id == "quit" {
                menu.push(ksni::MenuItem::Separator);
            }
            menu.push(
                ksni::menu::StandardItem {
                    label: tr(label).into(),
                    activate: Box::new(move |s: &mut Self| {
                        let _ = s.actions.try_send(action.clone());
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        menu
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
                    // 隐藏到托盘不再闪图标：原来这里会 blank→logo→blank 闪三下当「提示」，
                    // 用户明确说这是干扰（关窗时托盘图标闪几下）。未读提醒（Unread）的
                    // 闪烁保留，那是另一个含义。
                    Some(TrayUpdate::Hidden) => {
                        hint_frames = 0;
                        continue;
                    }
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
#[cfg(all(test, target_os = "linux"))]
#[test]
fn tray_menu_restores_legacy_entries() {
    use ksni::{MenuItem, Tray as _};

    let (actions, received) = async_channel::unbounded();
    let mut tray = Tray {
        actions,
        logo: ksni::Icon {
            width: 1,
            height: 1,
            data: vec![0; 4],
        },
        unread: 0,
        blank: false,
    };
    let labels: Vec<_> = tray
        .menu()
        .into_iter()
        .map(|item| match item {
            MenuItem::Standard(item) => {
                (item.activate)(&mut tray);
                item.label
            }
            MenuItem::Separator => String::new(),
            _ => panic!("unexpected tray menu item"),
        })
        .collect();
    assert_eq!(
        labels,
        [
            tr("显示主窗口"),
            tr("刷新在线用户"),
            tr("显示托盘提示"),
            "",
            tr("退出")
        ]
    );
    assert!(matches!(received.try_recv(), Ok(Action::Open(None))));
    assert!(matches!(received.try_recv(), Ok(Action::RefreshUsers)));
    assert!(matches!(received.try_recv(), Ok(Action::TrayHint)));
    assert!(matches!(received.try_recv(), Ok(Action::Quit)));
    assert!(received.is_empty());
}

#[cfg(not(target_os = "linux"))]
fn tray(tx: Sender<Action>) -> Option<tray_icon::TrayIcon> {
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
        Icon, TrayIconBuilder, TrayIconEvent,
    };
    let pixels = image::load_from_memory(include_bytes!("../icons/tray.png"))
        .ok()?
        .into_rgba8();
    let (w, h) = pixels.dimensions();
    let icon = Icon::from_rgba(pixels.into_raw(), w, h).ok()?;
    let menu = Menu::new();
    for (id, label, _) in TRAY_MENU {
        if id == "quit" {
            menu.append(&PredefinedMenuItem::separator()).ok()?;
        }
        menu.append(&MenuItem::with_id(id, tr(label), true, None))
            .ok()?;
    }
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_icon(icon)
        .with_tooltip("Open IPMsg")
        .build()
        .ok()?;
    let send = tx.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        if let Some((_, _, action)) = TRAY_MENU.into_iter().find(|(id, _, _)| e.id == *id) {
            let _ = send.try_send(action);
        }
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
