use crate::{
    autostart, ipmsg_import,
    net::{self, NetCtx},
    state::Config,
};
use crate::{
    locale::tr,
    skin::{menu_action, Skin},
};
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    v_flex, Theme, ThemeMode,
};
use gpui_component::{menu::DropdownMenu, Sizable};
use std::sync::Arc;
use tokio::runtime::Handle;

pub fn apply_theme(mode: &str, w: &mut Window, cx: &mut App) {
    match mode {
        "dark" => Theme::change(ThemeMode::Dark, Some(w), cx),
        "light" => Theme::change(ThemeMode::Light, Some(w), cx),
        _ => Theme::sync_system_appearance(Some(w), cx),
    }
    crate::skin::Skin::apply(cx);
}
impl EventEmitter<DismissEvent> for Settings {}
pub struct Settings {
    net: Arc<NetCtx>,
    rt: Handle,
    cfg: Config,
    fields: Vec<(&'static str, Entity<InputState>)>,
    status: String,
    first_run: bool,
    ips: String,
    fingerprint: String,
    focus: FocusHandle,
    scroll: ScrollHandle,
    host: String,
}
impl Settings {
    pub fn new(net: Arc<NetCtx>, rt: Handle, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let cfg = net.st.config();
        let fields: Vec<_> = [
            ("昵称", &cfg.nickname),
            ("分组", &cfg.group),
            ("接收目录", &cfg.download_dir),
            ("离开留言", &cfg.absence_text),
            ("开封密码", &cfg.password),
            ("中继地址", &cfg.agent_addr),
            ("成员主地址", &cfg.master_addr),
            ("截图快捷键", &cfg.shot_hotkey),
            ("显示窗口快捷键", &cfg.open_hotkey),
            ("关闭窗口快捷键", &cfg.close_hotkey),
        ]
        .into_iter()
        .map(|(label, val)| {
            (
                label,
                cx.new(|cx| {
                    InputState::new(w, cx)
                        .masked(label == "开封密码")
                        .placeholder(tr(match label {
                            "昵称" => "在局域网内显示的名字",
                            "分组" => "如：研发部（可留空）",
                            "中继地址" => "ip:2425（留空关闭）",
                            "截图快捷键" | "关闭窗口快捷键" | "显示窗口快捷键" => {
                                "点击后按下组合键"
                            }
                            _ => "",
                        }))
                        .default_value(val.clone())
                }),
            )
        })
        .collect();
        let focus = cx.focus_handle();
        if cfg.nickname.trim().is_empty() {
            cx.focus_view(&fields[0].1, w);
        } else {
            w.focus(&focus);
        }
        let ips = local_ip_address::list_afinet_netifas()
            .unwrap_or_default()
            .into_iter()
            .map(|(_, ip)| ip)
            .filter(|ip| ip.is_ipv4() && !ip.is_loopback())
            .map(|ip| ip.to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        Self {
            focus,
            scroll: ScrollHandle::new(),
            first_run: cfg.nickname.trim().is_empty(),
            fingerprint: net.st.trust.fingerprint(),
            host: hostname::get()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            ips,
            net,
            rt,
            cfg,
            fields,
            status: String::new(),
        }
    }
    fn save(&mut self, w: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        let cfg = &mut self.cfg;
        for (i, dest) in [
            &mut cfg.nickname,
            &mut cfg.group,
            &mut cfg.download_dir,
            &mut cfg.absence_text,
            &mut cfg.password,
            &mut cfg.agent_addr,
            &mut cfg.master_addr,
            &mut cfg.shot_hotkey,
            &mut cfg.open_hotkey,
            &mut cfg.close_hotkey,
        ]
        .into_iter()
        .enumerate()
        {
            *dest = self.fields[i].1.read(cx).value().to_string();
        }
        if cfg.nickname.trim().is_empty() {
            return Err(tr("昵称不能为空").into());
        }
        if cfg.password_use && cfg.password.is_empty() {
            return Err(tr("启用密码锁时必须设置口令").into());
        }
        let mut bindings = std::collections::HashSet::new();
        for v in [&cfg.open_hotkey, &cfg.shot_hotkey, &cfg.close_hotkey]
            .into_iter()
            .filter(|k| !k.is_empty())
        {
            let k = v
                .parse::<global_hotkey::hotkey::HotKey>()
                .map_err(|_| tr("快捷键不可用"))?;
            if k.mods.is_empty() {
                return Err(tr("快捷键不可用").into());
            }
            if !bindings.insert(k.id()) {
                return Err(tr("快捷键不能重复").into());
            }
        }
        let st = &self.net.st;
        let prev = st.config();
        let exe = autostart::current_exe()?;
        if cfg.autostart != prev.autostart {
            autostart::apply_choice(cfg.autostart, &exe)?;
        }
        st.set_config(cfg.clone());
        if let Err(e) = st.persist_config() {
            st.set_config(prev.clone());
            if cfg.autostart != prev.autostart {
                autostart::apply_choice(prev.autostart, &exe)?;
            }
            return Err(e.to_string());
        }
        crate::locale::set(&cfg.lang);
        apply_theme(&cfg.theme, w, cx);
        let n = self.net.clone();
        let absent =
            prev.absence_enabled != cfg.absence_enabled || prev.absence_text != cfg.absence_text;
        self.rt.spawn(async move {
            net::announce(&n).await;
            if absent {
                net::announce_absence(&n).await;
            }
        });
        Ok(())
    }
    fn import(&self, w: &mut Window, cx: &mut Context<Self>) {
        let st = self.net.st.clone();
        let rt = self.rt.clone();
        cx.spawn_in(w, async move |weak, cx| {
            let Some(files) = rfd::AsyncFileDialog::new()
                .add_filter("IPMsg SQLite", &["db"])
                .pick_files()
                .await
            else {
                return;
            };
            let r = rt
                .spawn_blocking(move || {
                    let (mut imported, mut skipped) = (0, 0);
                    for file in files {
                        let r = ipmsg_import::import_ipmsg_db(&st, file.path())?;
                        imported += r.imported;
                        skipped += r.skipped;
                    }
                    st.emit(crate::wire::evt::USERS_UPDATED, serde_json::Value::Null);
                    Ok::<_, String>(format!(
                        "{} {} · {} {}",
                        tr("已导入"),
                        imported,
                        tr("跳过"),
                        skipped
                    ))
                })
                .await;
            let _ = weak.update(cx, |s, cx| {
                s.status = r
                    .unwrap_or_else(|e| Err(e.to_string()))
                    .unwrap_or_else(|e| e);
                cx.notify();
            });
        })
        .detach();
    }
}
impl Settings {
    pub fn dismiss(&self, cx: &mut Context<Self>) {
        if !self.first_run {
            cx.emit(DismissEvent);
        }
    }
    // 录制框由 Chat 的捕获阶段转交，避免 Ctrl+W/Esc 先把窗口或设置关掉。
    pub fn record(&mut self, e: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) -> bool {
        if e.keystroke.key == "tab" {
            return false;
        }
        let Some((_, input)) = self.fields[7..]
            .iter()
            .find(|(_, i)| i.focus_handle(cx).is_focused(w))
        else {
            return false;
        };
        let ks = &e.keystroke;
        let m = ks.modifiers;
        if ks.key == "escape" {
            input.update(cx, |i, cx| i.set_value("", w, cx));
        } else if m.control || m.alt || m.platform || m.shift {
            let mut keys = Vec::new();
            for (active, name) in [
                (m.control, "Ctrl"),
                (m.alt, "Alt"),
                (m.shift, "Shift"),
                (m.platform, "Super"),
            ] {
                if active {
                    keys.push(name.to_owned());
                }
            }
            keys.push(match ks.key.as_str() {
                "up" => "ArrowUp".into(),
                "down" => "ArrowDown".into(),
                "left" => "ArrowLeft".into(),
                "right" => "ArrowRight".into(),
                k => k.to_ascii_uppercase(),
            });
            let value = keys.join("+");
            if value.parse::<global_hotkey::hotkey::HotKey>().is_ok() {
                input.update(cx, |i, cx| i.set_value(value, w, cx));
            }
        }
        true
    }
    fn row(title: &'static str) -> Div {
        h_flex().flex_none().text_size(px(13.)).child(
            div()
                .w(px(88.))
                .pr(px(10.))
                .flex_none()
                .relative()
                .top(px(1.))
                .child(tr(title)),
        )
    }
    fn section(title: &'static str, sk: Skin) -> Div {
        v_flex()
            .flex_none()
            .bg(sk.alt)
            .rounded(px(6.))
            .px(px(12.))
            .py(px(10.))
            .gap(px(0.))
            .child(
                div()
                    .mb(px(6.))
                    .text_color(sk.sub)
                    .text_size(px(12.))
                    .child(tr(title)),
            )
    }
    fn hint(text: &'static str, sk: Skin) -> Div {
        div()
            .text_size(px(11.5))
            .line_height(px(16.))
            .text_color(sk.weak)
            .child(tr(text))
    }
    fn choice(
        &self,
        label: &'static str,
        current: &str,
        items: &'static [(&'static str, &'static str)],
        set: fn(&mut Config, String),
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let value = items
            .iter()
            .find(|(k, _)| *k == current)
            .unwrap_or(&items[0]);
        let selected = value.0;
        let view = cx.weak_entity();
        let sk = Skin::get(cx);
        v_flex()
            .relative()
            .w_full()
            .child(
                Button::new(label)
                    .ghost()
                    .justify_start()
                    .w_full()
                    .h(px(30.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(sk.border)
                    .bg(sk.card)
                    .child(
                        div()
                            .text_size(px(13.))
                            .relative()
                            .top(px(1.))
                            .child(tr(value.1)),
                    )
                    .dropdown_menu(move |mut menu, _, _| {
                        for &(id, name) in items {
                            menu = menu.item(
                                menu_action(name, view.clone(), move |s, _, cx| {
                                    set(&mut s.cfg, id.into());
                                    cx.notify();
                                })
                                .checked(id == selected),
                            );
                        }
                        menu
                    }),
            )
            .child(
                div()
                    .absolute()
                    .right(px(10.))
                    .top(px(10.))
                    .h(px(10.))
                    .child(crate::skin::glyph("select-down", 10.).text_color(sk.sub)),
            )
    }
    fn switch(
        &self,
        label: &'static str,
        value: bool,
        set: fn(&mut Config, bool),
        cx: &Context<Self>,
    ) -> Button {
        let sk = Skin::get(cx);
        Button::new(label)
            .ghost()
            .p_0()
            .w(px(38.))
            .h(px(21.))
            .rounded_full()
            .tooltip(tr(label))
            .child(
                div()
                    .relative()
                    .w(px(38.))
                    .h(px(21.))
                    .rounded_full()
                    .bg(if value { sk.green } else { sk.border })
                    .child(
                        div()
                            .absolute()
                            .top(px(2.))
                            .left(px(if value { 19. } else { 2. }))
                            .size(px(17.))
                            .bg(white())
                            .rounded_full()
                            .shadow(sk.shadow(1., 2.)),
                    ),
            )
            .on_click(cx.listener(move |s, _, _, cx| {
                set(&mut s.cfg, !value);
                cx.notify();
            }))
    }
    fn pick_dir(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(w, async move |weak, cx| {
            if let Some(p) = rfd::AsyncFileDialog::new().pick_folder().await {
                weak.update_in(cx, |s, w, cx| {
                    s.fields[2].1.update(cx, |i, cx| {
                        i.set_value(p.path().to_string_lossy().into_owned(), w, cx)
                    })
                })
                .ok();
            }
        })
        .detach();
    }
    fn request_list(&self, w: &mut Window, cx: &mut Context<Self>) {
        let n = self.net.clone();
        let t = self
            .rt
            .spawn(async move { net::request_hostlist(&n).await });
        cx.spawn_in(w, async move |weak, cx| {
            if let Err(e) = t.await.map_err(|e| e.to_string()).and_then(|v| v) {
                weak.update(cx, |s, cx| {
                    s.status = e;
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }
}
impl Render for Settings {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sk = Skin::get(cx);
        let field = |ix: usize| {
            Styled::h(Input::new(&self.fields[ix].1).small(), px(30.))
                .px(px(8.))
                .rounded(px(4.))
                .text_size(px(13.))
        };
        let mut page = v_flex()
            .id("settings-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .h_full()
            .pt(px(16.))
            .px(px(20.))
            .pb(px(6.))
            .gap(px(12.));
        page = page
            .child(Self::row("昵称").child(div().flex_1().child(field(0))))
            .child(Self::row("群组").child(div().flex_1().child(field(1))))
            .child(
                Self::row("接收目录").child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(8.))
                        .child(div().min_w_0().flex_1().child(field(2)))
                        .child(
                            sk.button("choose-dir", tr("选择…"), false)
                                .on_click(cx.listener(|s, _, w, cx| s.pick_dir(w, cx))),
                        ),
                ),
            )
            .child(Self::row("语言").child(div().flex_1().child(self.choice(
                "language",
                if self.cfg.lang.is_empty() {
                    if tr("我") == "Me" {
                        "en"
                    } else {
                        "zh-CN"
                    }
                } else {
                    &self.cfg.lang
                },
                &[("zh-CN", "简体中文"), ("en", "English")],
                |c, v| c.lang = v,
                cx,
            ))))
            .child(
                Self::row("外观主题").child(div().flex_1().child(self.choice(
                    "theme",
                    &self.cfg.theme,
                    &[("system", "跟随系统"), ("light", "浅色"), ("dark", "深色")],
                    |c, v| c.theme = v,
                    cx,
                ))),
            )
            .child(
                Self::row("发送编码").child(div().flex_1().child(self.choice(
                    "encoding",
                    &self.cfg.encoding,
                    &[
                        ("utf8", "UTF-8（推荐，客户端间互通）"),
                        ("gbk", "GBK（兼容老版中文飞鸽）"),
                    ],
                    |c, v| c.encoding = v,
                    cx,
                ))),
            );
        for (label, on, set, hint) in [
            (
                "开机启动",
                self.cfg.autostart,
                (|c: &mut Config, v| c.autostart = v) as fn(&mut Config, bool),
                "登录系统后自动运行本程序并常驻托盘（下次登录生效）。Windows 写当前用户的注册表启动项，macOS 写 ~/Library/LaunchAgents，Linux 写 ~/.config/autostart。Wayland 会话下全局热键需桌面支持并确认授权；也可在系统设置里绑定自定义快捷键。",
            ),
            (
                "消息加密",
                self.cfg.encrypt,
                |c, v| c.encrypt = v,
                "关闭后与所有联系人使用明文通讯",
            ),
        ] {
            let mut col = v_flex()
                .min_w_0()
                .flex_1()
                .gap(px(4.))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .child(self.switch(label, on, set, cx))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(sk.sub)
                                .child(tr(if on { "已开启" } else { "已关闭" })),
                        ),
                )
                .child(Self::hint(hint, sk));
            if label == "消息加密" {
                let fp = self.fingerprint.clone();
                col = col.child(
                    h_flex()
                        .id("fingerprint").mt(px(4.))
                        .gap(px(6.))
                        .cursor_pointer()
                        .text_size(px(11.5))
                        .child(div().text_color(sk.sub).child(tr("本机密钥指纹")))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .bg(sk.alt)
                                .font_family(gpui_component::Theme::global(cx).mono_font_family.clone()).px(px(6.))
                                .py(px(2.))
                                .border_1()
                                .border_color(sk.line)
                                .rounded(px(4.))
                                .child(fp.clone()),
                        )
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(fp.clone()))
                        }),
                );
            }
            page = page.child(Self::row(label).items_start().child(col));
        }
        let ext = Self::section("IPMsg 协议扩展", sk);
        let adv = |first: bool| {
            v_flex()
                .py(px(8.))
                .gap(px(5.))
                .text_size(px(13.))
                .when(!first, |d| d.border_t_1().border_color(sk.line))
        };
        macro_rules! toggle {
            ($field:ident,$label:literal) => {
                h_flex()
                    .min_h(px(30.))
                    .gap(px(8.))
                    .child(self.switch($label, self.cfg.$field, |c, v| c.$field = v, cx))
                    .child(tr($label))
            };
        }
        let ext=ext
          .child(adv(true).child(toggle!(absence_enabled,"不在模式")).when(self.cfg.absence_enabled,|d|d.child(field(3))).child(Self::hint("开启后广播「离开」状态；收到的消息自动回复此文本，对方可主动索取离开信息。",sk)))
          .child(adv(false).child(toggle!(password_use,"密码功能")).when(self.cfg.password_use,|d|d.child(field(4))).child(Self::hint("勾选密码锁发送时，对方必须先输入与本机一致的密码才能查看；双方需提前约定同一口令。",sk)))
          .child(adv(false).child(toggle!(auto_open_secret,"自动打开封书")).child(Self::hint("收到的封书直接显示正文，不用再点「开封」；关闭后按信封占位显示，点开才能看。密码锁不受影响，仍需输入本机密码。",sk)))
          .child(adv(false).child(tr("NAT 中继代理地址（AGENT 协议）")).child(field(5)).child(Self::hint("格式 ip:port（如 10.0.0.5:2425）。配置后发送的消息经代理转发，用于跨 NAT 互达；代理由任意启用了协议的实例承担。",sk)))
          .child(adv(false).child(tr("成员主模式")).child(self.choice("directory",&self.cfg.dir_mode,&[("off","关闭"),("user","成员（使用成员主列表）"),("master","成员主（汇总全网列表）")],|c,v|c.dir_mode=v,cx)).when(self.cfg.dir_mode=="user",|d|d.child(field(6))).child(Self::hint("成员主目录服务：主节点汇总各段成员，成员定期 POLL 获取全网列表。",sk)))
          .child(adv(false).child(toggle!(allow_send_list,"允许对方索取我的主机列表")))
          .child(adv(false).child(toggle!(ipdict_enabled,"声明 IPDict 能力（v5 新格式）")))
          .child(adv(false).child(toggle!(v6_mcast,"IPv6 组播成员发现（ff15::979 / ff02::1）")).child(Self::hint("关闭后纯 IPv4。与官方 Windows 客户端混合组网遇到互通异常时可关闭排查（防止对端名单里出现 v4/v6 双条目）。",sk)))
          .child(sk.button("request-hostlist",tr("索取成员列表"),false).on_click(cx.listener(|s,_,w,cx|s.request_list(w,cx))));
        let hint = |s| Self::hint(s, sk).mt(px(8.)).line_height(px(18.4));
        let label = |s| {
            div()
                .min_w(px(64.))
                .flex_none()
                .pr(px(10.))
                .text_size(px(13.))
                .child(tr(s))
        };
        let recorder = |ix: usize, s| {
            let handle = self.fields[ix].1.focus_handle(cx);
            let value = self.fields[ix].1.read(cx).value();
            h_flex().child(label(s)).child(
                div()
                    .id(("record", ix))
                    .track_focus(&handle)
                    .w(px(160.))
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.))
                    .rounded(px(4.))
                    .border_1()
                    .bg(sk.alt)
                    .border_color(if handle.is_focused(w) {
                        sk.green
                    } else {
                        sk.border
                    })
                    .cursor_pointer()
                    .when(value.is_empty(), |d| d.text_color(sk.weak))
                    .child(if value.is_empty() {
                        tr("点击后按下组合键").to_owned()
                    } else {
                        value.to_string()
                    })
                    .on_click(move |_, w, _| w.focus(&handle)),
            )
        };
        let mut info = Self::section("本机信息", sk).mt(px(12.));
        for (name, val) in [
            ("主机名", self.host.as_str()),
            ("IP 地址", self.ips.as_str()),
            ("协议端口", "UDP/TCP 2425"),
        ] {
            info = info.child(
                h_flex()
                    .text_size(px(12.5))
                    .line_height(px(22.))
                    .child(div().w(px(64.)).text_color(sk.sub).child(tr(name)))
                    .child(
                        div()
                            .font_weight(FontWeight::BOLD)
                            .child(if val.is_empty() { "-" } else { val }.to_owned()),
                    ),
            );
        }
        let mut sections = v_flex().gap(px(4.)).flex_none().child(ext)
            .child(
                Self::section("截图", sk)
                    .child(recorder(7, "截图快捷键"))
                    .child(h_flex().min_h(px(22.)).child(label("确认后复制到剪贴板")).child(gpui_component::checkbox::Checkbox::new("shot-copy").small().checked(self.cfg.shot_copy_clipboard).on_click(cx.listener(|s,v,_,cx|{s.cfg.shot_copy_clipboard=*v;cx.notify();}))))
                    .child(hint(if cfg!(target_os="linux") && std::env::var_os("WAYLAND_DISPLAY").is_some() {"当前是 Wayland 会话：首次启动应用时会弹出系统绑定确认，改完快捷键需重启应用才生效；若桌面环境不支持，可在系统设置里把命令 open-ipmsg --screenshot 绑成自定义快捷键"}else{"默认 Alt+A；点进输入框后直接按组合键即可修改，Esc 清空表示不注册；改完快捷键需重启应用才生效"})),
            )
            .child(
                Self::section("窗口快捷键", sk)
                    .child(recorder(9, "关闭窗口快捷键"))
                    .child(hint("默认 Ctrl+W；点进输入框后按组合键录制，Esc 清空表示禁用。这是应用内快捷键（不是全局热键）：窗口在前台时按下即隐藏到托盘（不退出）。修改后（含清空禁用）需重启应用才生效"))
                    .child(recorder(8, "打开窗口快捷键"))
                    .child(hint("默认 Ctrl+Alt+Z；点进输入框后按组合键录制，Esc 清空表示禁用。系统任意位置按下都会显示并置前主窗口；改完需重启应用才生效")),
            )
            .child(
                Self::section("聊天记录", sk).items_start().child(
                    sk.button("import-db",tr("导入官方 IP Messenger 聊天记录…"),false)
                        .on_click(cx.listener(|s, _, w, cx| s.import(w, cx))),
                ).child(hint("选择官方 IPMsg（v4.5+）的日志数据库 ipmsg.db，可多选；按对方 IP 归入对应会话，附件仅记录文件名。可重复执行，不会产生重复记录。")),
            )
            ;
        sections = sections.child(info).child(
            Self::hint("修改昵称/群组后会自动重新向局域网广播上线。", sk)
                .mt(px(6.))
                .mb(px(8.)),
        );
        page = page.child(sections);
        sk.modal(440., w.viewport_size().height - px(48.))
            .track_focus(&self.focus)
            .occlude()
            .child(sk.heading(tr("设置")).when(!self.first_run, |d| {
                d.child(
                    Button::new("close-settings")
                        .ghost()
                        .p_0()
                        .size(px(24.))
                        .text_color(sk.sub)
                        .child(crate::skin::glyph("window-close", 8.))
                        .tooltip(tr("取消"))
                        .on_click(cx.listener(|s, _, _, cx| s.dismiss(cx))),
                )
            }))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(page)
                    .child(crate::skin::thumb(&self.scroll)),
            )
            .when(!self.status.is_empty(), |d| {
                d.child(
                    div()
                        .px(px(16.))
                        .py(px(4.))
                        .text_size(px(12.))
                        .text_color(sk.red)
                        .child(self.status.clone()),
                )
            })
            .child(
                h_flex()
                    .flex_none()
                    .justify_end()
                    .px(px(20.))
                    .pt(px(12.))
                    .pb(px(16.))
                    .gap(px(10.))
                    .when(!self.first_run, |d| {
                        d.child(
                            sk.button("cancel", tr("取消"), false)
                                .on_click(cx.listener(|s, _, _, cx| s.dismiss(cx))),
                        )
                    })
                    .child(sk.button("save", tr("保存"), true).on_click(cx.listener(
                        |s, _, w, cx| match s.save(w, cx) {
                            Ok(()) => cx.emit(DismissEvent),
                            Err(e) => {
                                s.status = e;
                                cx.notify();
                            }
                        },
                    ))),
            )
    }
}
