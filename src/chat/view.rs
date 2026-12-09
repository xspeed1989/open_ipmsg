use super::*;
use crate::skin::{avatar, glyph, menu_action, tool, Skin};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    input::Input,
    menu::ContextMenuExt,
    tooltip::Tooltip,
    v_flex, ActiveTheme, Disableable, IconName, Sizable,
};
const BC_TIP: &str = "此处发出的每条消息都会广播给全网络所有客户端；其他人发来的广播也汇集在这里。";
const EMOJI: &str = "😊 😂 🤣 😍 😜 😎 🤔 😅 😭 😡 🥺 😴 🤯 🥳 😇 🙃 😱 🤡 😏 😬 🙄 😮 😯 😲 🥱 😪 🤤 😷 🤒 🤕 🤢 🥶 🥵 😵 🤠 🥸 👍 👎 👌 ✌️ 🤝 🙏 👏 💪 🫶 👋 🙌 🤟 🤘 👊 ✊ 🫰 🖐️ 💅 💯 🔥 🎉 🎁 ⚡ ☀️ 🌙 🌈 ⭐ ❤️ 🧡 💛 💚 💙 💜 🤍 💔 💖 💘 💝 🌹 🎂 🍎 🍜 ☕ 🍺 ⚽";
impl Contact {
    fn meta(&self) -> String {
        if self.key == BROADCAST {
            return tr(BC_TIP).into();
        }
        [&self.host, &self.ip, &self.group]
            .into_iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    }
    fn matches(&self, q: &str) -> bool {
        q.is_empty()
            || [&self.name, &self.group, &self.ip, &self.host, &self.key]
                .into_iter()
                .any(|v| v.to_lowercase().contains(q))
    }
}
fn zh_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    static COLLATOR: std::sync::LazyLock<icu_collator::CollatorBorrowed<'static>> =
        std::sync::LazyLock::new(|| {
            icu_collator::Collator::try_new(
                icu_locale_core::locale!("zh").into(),
                Default::default(),
            )
            .expect("compiled Chinese collation data")
        });
    COLLATOR.compare(a, b)
}
fn counted(title: &str, n: usize) -> String {
    if crate::locale::english() {
        format!("{title} ({n})")
    } else {
        format!("{title}（{n}）")
    }
}
fn group_head(label: String, sk: Skin) -> Div {
    div()
        .flex_none()
        .px(px(12.))
        .pt(px(8.))
        .pb(px(4.))
        .line_height(px(17.))
        .text_size(px(12.))
        .text_color(sk.sub)
        .child(label)
}
impl Chat {
    fn rail(&self, sk: Skin, cx: &Context<Self>) -> Div {
        let cfg = self.net.st.config();
        let name = if cfg.nickname.is_empty() {
            tr("我")
        } else {
            &cfg.nickname
        };
        v_flex()
            .w(px(60.))
            .h_full()
            .flex_none()
            .items_center()
            .pt(px(12.))
            .pb(px(14.))
            .bg(sk.rail)
            .border_r_1()
            .border_color(sk.line)
            .child(
                div()
                    .id("profile")
                    .cursor_pointer()
                    .tooltip(|w, cx| Tooltip::new(tr("设置")).build(w, cx))
                    .on_click(cx.listener(|s, _, w, cx| s.open_settings(w, cx)))
                    .child(avatar(name, &self.self_seed, 34.)),
            )
            .child(div().flex_1())
            .child(
                tool("gear", tr("设置"), sk)
                    .w(px(40.))
                    .h(px(40.))
                    .on_click(cx.listener(|s, _, w, cx| s.open_settings(w, cx))),
            )
    }
    fn sidebar(&self, sk: Skin, cx: &Context<Self>) -> Div {
        let q = self.filter.read(cx).value().trim().to_lowercase();
        let mut groups = std::collections::BTreeMap::<&str, Vec<&Contact>>::new();
        for c in &self.contacts {
            if c.matches(&q) {
                groups
                    .entry(if c.group.is_empty() {
                        tr("未分组")
                    } else {
                        &c.group
                    })
                    .or_default()
                    .push(c);
            }
        }
        let mut list = v_flex()
            .id("contacts")
            .min_h_0()
            .flex_1()
            .overflow_y_scroll();
        if !q.is_empty() && !groups.is_empty() {
            list = list.child(group_head(
                counted(tr("联系人"), groups.values().map(Vec::len).sum()),
                sk,
            ));
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by(|a, b| zh_cmp(a.0, b.0));
        for (group, mut users) in groups {
            users.sort_by(|a, b| {
                b.unread
                    .cmp(&a.unread)
                    .then(b.online.cmp(&a.online))
                    .then_with(|| zh_cmp(&a.name, &b.name))
            });
            if q.is_empty() {
                list = list.child(group_head(counted(group, users.len()), sk));
            }
            for c in users {
                let bc = c.key == BROADCAST;
                let active = c.key == self.key;
                let bg = if active { sk.active } else { sk.list };
                let k = c.key.clone();
                let drop_key = k.clone();
                let who = c.name.clone();
                let view = cx.weak_entity();
                // GPUI may measure no-wrap text at its intrinsic width before the flex pass.
                let meta_width = 151.
                    - if c.unread == 0 {
                        0.
                    } else if c.unread < 10 {
                        16.
                    } else {
                        24.
                    };
                let meta = cx
                    .text_system()
                    .line_wrapper(
                        font(gpui_component::Theme::global(cx).font_family.clone()),
                        px(12.),
                    )
                    .truncate_line(c.meta().into(), px(meta_width), "…", &mut Vec::new());
                let contact = h_flex()
                    .id(SharedString::from(k.clone()))
                    .flex_none()
                    .h(px(54.))
                    .px(px(12.))
                    .gap(px(10.))
                    .bg(bg)
                    .cursor_pointer()
                    .hover(move |d| d.bg(if active { sk.active } else { sk.hover }))
                    .child(
                        div().relative().child(avatar(&who, &k, 36.)).child(
                            div()
                                .absolute()
                                .bottom(px(-1.))
                                .right(px(-1.))
                                .size(px(if bc { 14. } else { 10. }))
                                .rounded_full()
                                .border_2()
                                .border_color(bg)
                                .bg(if bc || c.online { sk.green } else { sk.weak })
                                .when(bc, |d| {
                                    d.flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(8.))
                                        .child("📡")
                                }),
                        ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.5))
                                            .line_height(px(19.))
                                            .relative()
                                            .top(px(-1.))
                                            .text_color(if c.online || bc {
                                                sk.text
                                            } else {
                                                sk.sub
                                            })
                                            .child(who),
                                    )
                                    .when(c.away, |d| {
                                        d.child(
                                            div()
                                                .rounded(px(3.))
                                                .px(px(3.))
                                                .border_1()
                                                .border_color(sk.border)
                                                .text_size(px(10.))
                                                .text_color(sk.sub)
                                                .child(tr("离开")),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_size(px(12.))
                                    .line_height(px(17.))
                                    .text_color(sk.sub)
                                    .child(meta),
                            ),
                    )
                    .when(c.unread == 0, |d| d.child(div().w_0().flex_none()))
                    .when(c.unread > 0, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .px(px(4.))
                                .min_w(px(16.))
                                .h(px(16.))
                                .rounded_full()
                                .bg(sk.red)
                                .text_color(rgb(0xffffff))
                                .text_size(px(10.5))
                                .text_center()
                                .child(if c.unread > 99 {
                                    "99+".into()
                                } else {
                                    c.unread.to_string()
                                }),
                        )
                    })
                    .on_click(cx.listener(move |s, _, w, cx| s.select(k.clone(), w, cx)))
                    .when(!bc, |d| {
                        d.drag_over::<ExternalPaths>(move |d, _, _, _| {
                            d.bg(sk.active).border_2().border_color(sk.green)
                        })
                        .on_drop(cx.listener(
                            move |s, p: &ExternalPaths, w, cx| {
                                s.select(drop_key.clone(), w, cx);
                                s.add_paths(p.paths(), cx)
                            },
                        ))
                    });
                let key = c.key.clone();
                let item = if bc {
                    contact.into_any_element()
                } else {
                    contact
                        .context_menu(move |menu, _, _| {
                            let k = key.clone();
                            let a = k.clone();
                            menu.item(menu_action(
                                "离开留言",
                                view.clone(),
                                move |s, _, cx| {
                                    let n = s.net.clone();
                                    let k = a.clone();
                                    s.job(
                                        async move { net::request_absence_info(&n, &k).await },
                                        cx,
                                    )
                                },
                            ))
                            .item(menu_action(
                                "删除联系人",
                                view.clone(),
                                move |s, w, cx| s.clear(k.clone(), true, w, cx),
                            ))
                        })
                        .into_any_element()
                };
                list = list.child(
                    div()
                        .id(SharedString::from(format!("row-{}", c.key)))
                        .child(item),
                );
            }
        }
        if !q.is_empty() {
            list = list.child(group_head(counted(tr("聊天记录"), self.hits.len()), sk));
            for (i, h) in self.hits.iter().enumerate() {
                let k = string(h, "key");
                let desc = if h["hit"] == "file" {
                    h["files"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                } else {
                    string(h, "text")
                };
                let pkt = number(h, "pkt") as u32;
                let dir = h["dir"] == "out";
                let title = format!(
                    "{} · {}",
                    string(h, "nickname"),
                    super::message::local_time(h)
                        .map(|t| t.format("%m-%d %H:%M").to_string())
                        .unwrap_or_default()
                );
                list =
                    list.child(
                        v_flex()
                            .id(("hit", i))
                            .px(px(12.))
                            .py(px(7.))
                            .flex_none()
                            .cursor_pointer()
                            .hover(move |d| d.bg(sk.hover))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(sk.sub)
                                    .child(title),
                            )
                            .child(div().truncate().text_size(px(12.5)).child(desc))
                            .on_click(cx.listener(move |s, _, w, cx| {
                                s.select(k.clone(), w, cx);
                                let id = (dir, pkt);
                                if !s
                                    .messages
                                    .iter()
                                    .any(|m| (m["dir"] == "out", number(m, "pkt") as u32) == id)
                                {
                                    s.limit = usize::MAX;
                                    s.refresh(w, cx);
                                }
                                if let Some(i) = s.messages.iter().position(|m| {
                                    (m["dir"] == "out", number(m, "pkt") as u32) == id
                                }) {
                                    s.highlighted = Some(id);
                                    s.scroll_to_row(i + usize::from(s.has_older));
                                    cx.notify();
                                }
                            })),
                    );
            }
            if self.hits.is_empty() {
                list = list.child(group_head(tr("没有匹配记录").into(), sk));
            }
        }
        v_flex()
            .w(px(232.))
            .h_full()
            .flex_none()
            .border_r_1()
            .border_color(sk.line)
            .bg(sk.list)
            .child(
                div().px(px(10.)).pt(px(10.)).pb(px(6.)).child(
                    h_flex()
                        .rounded(px(4.))
                        .h(px(26.))
                        .px(px(8.))
                        .gap(px(5.))
                        .text_color(sk.sub)
                        .bg(sk.line)
                        .child(glyph("search", 14.))
                        .child(
                            div().min_w_0().flex_1().child(
                                Input::new(&self.filter)
                                    .appearance(false)
                                    .small()
                                    .p_0()
                                    .text_size(px(12.))
                                    .h(px(26.))
                                    .cleanable(true),
                            ),
                        ),
                ),
            )
            .child(list)
    }
    fn header(&self, sk: Skin, cx: &Context<Self>) -> Div {
        let c = self.contacts.iter().find(|c| c.key == self.key);
        let bc = self.key == BROADCAST;
        let online = bc || c.is_some_and(|c| c.online);
        let name = c
            .map(|c| c.name.clone())
            .unwrap_or_else(|| self.key.clone());
        h_flex()
            .h(px(52.))
            .flex_none()
            .px(px(14.))
            .border_b_1()
            .border_color(sk.line)
            .gap(px(2.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(px(15.))
                            .line_height(px(21.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(name),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .text_size(px(11.5))
                            .line_height(px(16.))
                            .child(
                                h_flex()
                                    .flex_none()
                                    // GPUI 测量文本时仍可按字换行，状态必须始终占一整行。
                                    .whitespace_nowrap()
                                    .pl(px(1.))
                                    .gap(px(4.))
                                    .relative()
                                    .top(px(1.))
                                    .text_size(px(11.))
                                    .text_color(if online { sk.green } else { sk.weak })
                                    .when_else(
                                        bc,
                                        |d| d.child("📡"),
                                        |d| {
                                            d.child(
                                                div()
                                                    .size(px(5.))
                                                    .rounded_full()
                                                    .relative()
                                                    .top(px(1.))
                                                    .bg(if online { sk.green } else { sk.weak }),
                                            )
                                        },
                                    )
                                    .child(tr(if bc {
                                        "全网同报"
                                    } else if online {
                                        "在线"
                                    } else {
                                        "离线"
                                    })),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(sk.sub)
                                    .child(c.map(Contact::meta).unwrap_or_default()),
                            ),
                    ),
            )
            .when(!bc, |d| {
                d.child(
                    tool("trash", tr("清空记录"), sk)
                        .size(px(28.))
                        .on_click(cx.listener(|s, _, w, cx| s.clear(s.key.clone(), false, w, cx))),
                )
            })
            .child(
                tool("refresh", tr("刷新"), sk)
                    .size(px(28.))
                    .on_click(cx.listener(|s, _, _, cx| {
                        let n = s.net.clone();
                        s.job(
                            async move {
                                net::announce(&n).await;
                                Ok(())
                            },
                            cx,
                        )
                    })),
            )
    }
    fn emoji_panel(&self, sk: Skin, w: &mut Window, cx: &Context<Self>) -> impl IntoElement {
        let mut panel = v_flex()
            .id("emoji-panel")
            .w(px(422.))
            .h(px(417.).min(w.viewport_size().height - px(185.)))
            .bg(sk.card)
            .border_1()
            .border_color(sk.line)
            .px(px(9.))
            .pt(px(10.))
            .pb(px(8.))
            .gap(px(8.))
            .rounded(px(8.))
            .shadow(sk.shadow(6., 24.))
            .occlude()
            .on_mouse_down_out(cx.listener(|s, _, _, cx| {
                s.unicode = false;
                s.stickers = None;
                cx.notify();
            }));
        if let Some(custom) = &self.stickers {
            panel = panel.child(custom.clone());
        } else {
            let mut grid = v_flex()
                .id("emoji-scroll")
                .min_h_0()
                .pr(px(6.))
                .flex_1()
                .overflow_y_scroll()
                .track_scroll(&self.emoji_scroll)
                .gap(px(4.));
            let emoji_family = crate::skin::emoji_family(cx);
            let all = EMOJI.split_whitespace().collect::<Vec<_>>();
            for (row, emojis) in all.chunks(9).enumerate() {
                let mut r = h_flex().justify_between().flex_none();
                for (col, &e) in emojis.iter().enumerate() {
                    r = r.child(
                        div()
                            .id(("unicode", row * 9 + col))
                            .size(px(40.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_size(px(24.))
                            .line_height(px(24.))
                            .when_some(emoji_family, |d, family| d.font_family(family))
                            .pt(px(2.))
                            .rounded(px(6.))
                            .hover(move |d| d.bg(sk.hover))
                            .child(e)
                            .on_click(cx.listener(move |s, _, w, cx| {
                                s.input.update(cx, |i, cx| i.insert(e, w, cx));
                                s.unicode = false;
                                cx.focus_view(&s.input, w);
                                cx.notify();
                            })),
                    );
                }
                grid = grid.child(r);
            }
            panel = panel.child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(grid)
                    .child(crate::skin::thumb(&self.emoji_scroll)),
            );
        }
        panel.child(
            h_flex()
                .border_t_1()
                .border_color(sk.line)
                .pt(px(6.))
                .gap(px(6.))
                .child(
                    Button::new("emoji-unicode-tab")
                        .ghost()
                        .p_0()
                        .w(px(34.))
                        .h(px(30.))
                        .rounded(px(6.))
                        .tooltip(tr("表情"))
                        // Ghost Button 的前景色由组件主题控制，直接给 SVG 指定应用配色。
                        .child(glyph("smile", 22.).text_color(
                            if self.stickers.is_none() || cx.theme().is_dark() {
                                sk.text
                            } else {
                                sk.sub
                            },
                        ))
                        .when(self.stickers.is_none(), |b| b.bg(sk.hover))
                        .on_click(cx.listener(|s, _, _, cx| {
                            s.stickers = None;
                            cx.notify();
                        })),
                )
                .when(self.key != BROADCAST, |d| {
                    d.child(
                        Button::new("custom-stickers")
                            .ghost()
                            .w(px(34.))
                            .h(px(30.))
                            .p_0()
                            .rounded(px(6.))
                            .when(self.stickers.is_some(), |b| b.bg(sk.hover))
                            .child(glyph("heart", 22.).text_color(
                                if self.stickers.is_some() || cx.theme().is_dark() {
                                    sk.text
                                } else {
                                    sk.sub
                                },
                            ))
                            .tooltip(tr("自定义表情"))
                            .on_click(cx.listener(|s, _, w, cx| {
                                match crate::stickers::Stickers::panel(
                                    s.net.clone(),
                                    s.key.clone(),
                                    s.rt.clone(),
                                    w,
                                    cx,
                                ) {
                                    Ok(panel) => s.stickers = Some(panel),
                                    Err(e) => s.error(e, cx),
                                }
                                cx.notify();
                            })),
                    )
                }),
        )
    }
    fn composer(&self, sk: Skin, w: &mut Window, cx: &Context<Self>) -> Div {
        let bc = self.key == BROADCAST;
        let draft = self.drafts.get(&self.key);
        let mut bar = h_flex().pt(px(7.)).px(px(12.)).gap(px(4.)).child(
            tool("smile", tr("表情"), sk).on_click(cx.listener(|s, _, _, cx| {
                s.unicode = !s.unicode;
                s.stickers = None;
                cx.notify();
            })),
        );
        if !bc {
            bar = bar.child(
                tool("batch", tr("群发"), sk).on_click(cx.listener(|s, _, w, cx| {
                    s.group(cx);
                    if s.picker.is_some() {
                        s.recipient_filter
                            .update(cx, |i, cx| i.set_value("", w, cx));
                        w.focus(&s.picker_focus);
                    }
                })),
            );
            for (id, label, dir) in [("attach", "文件", false), ("folder", "文件夹", true)] {
                bar = bar.child(
                    tool(id, tr(label), sk)
                        .on_click(cx.listener(move |s, _, w, cx| s.attach(dir, w, cx))),
                );
            }
            bar = bar.child(
                tool("shot", tr("截图"), sk).on_click(cx.listener(|s, _, w, cx| {
                    crate::shot::start(cx.weak_entity(), s.key.clone(), s.rt.clone(), w, cx)
                })),
            );
            for (lock, id, label) in [(true, "lock", "密码锁"), (false, "seal", "封书")] {
                if lock && !self.net.st.config().password_use {
                    continue;
                }
                let on = draft.is_some_and(|d| if lock { d.locked } else { d.secret });
                bar = bar.child(
                    tool(id, tr(label), sk)
                        .text_color(if on { sk.green } else { sk.sub })
                        .on_click(cx.listener(move |s, _, _, cx| {
                            let d = s.drafts.entry(s.key.clone()).or_default();
                            let flag = if lock { &mut d.locked } else { &mut d.secret };
                            *flag = !*flag;
                            cx.notify();
                        })),
                );
            }
        }
        let mut composer = v_flex()
            .relative()
            .flex_none()
            .bg(sk.alt)
            .border_t_1()
            .border_color(sk.line)
            .child(bar);
        if let Some((name, preview)) = draft.and_then(|d| d.reply.as_ref()) {
            composer =
                composer.child(
                    h_flex()
                        .mt(px(6.))
                        .mx(px(12.))
                        .px(px(12.))
                        .py(px(6.))
                        .gap(px(8.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(sk.line)
                        .bg(sk.card)
                        .text_color(sk.sub)
                        .text_size(px(12.))
                        .child(div().min_w_0().flex_1().truncate().child(
                            if crate::locale::english() {
                                format!("Reply to {name}: {preview}")
                            } else {
                                format!("回复 {name}：{preview}")
                            },
                        ))
                        .child(
                            Button::new("cancel-reply")
                                .ghost()
                                .p_0()
                                .size(px(20.))
                                .child("✕")
                                .tooltip(tr("取消引用"))
                                .on_click(cx.listener(|s, _, w, cx| {
                                    s.drafts.entry(s.key.clone()).or_default().reply = None;
                                    cx.focus_view(&s.input, w);
                                    cx.notify();
                                })),
                        ),
                );
        }
        if let Some(d) = draft.filter(|d| !d.paths.is_empty()) {
            let mut strip = h_flex()
                .flex_wrap()
                .items_start()
                .id("attachments")
                .max_h(px(148.))
                .overflow_y_scroll()
                .mx(px(12.))
                .mb(px(6.))
                .p(px(8.))
                .gap(px(8.))
                .border_1()
                .border_color(sk.line)
                .rounded(px(6.))
                .bg(sk.tint);
            for (i, path) in d.paths.iter().enumerate() {
                let p = std::path::PathBuf::from(path);
                let name = p
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let path = path.clone();
                strip = strip.child(
                    h_flex()
                        .gap(px(8.))
                        .py(px(4.))
                        .px(px(6.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(sk.line)
                        .bg(sk.card)
                        .child(if super::message::media(&p) {
                            div()
                                .size(px(42.))
                                .flex_none()
                                .overflow_hidden()
                                .rounded(px(4.))
                                .child(
                                    crate::media::thumbnail(p.clone())
                                        .size_full()
                                        .object_fit(ObjectFit::Cover),
                                )
                                .into_any_element()
                        } else {
                            h_flex()
                                .size(px(42.))
                                .justify_center()
                                .rounded(px(4.))
                                .bg(sk.tint)
                                .text_color(sk.sub)
                                .child(glyph("file", 20.))
                                .into_any_element()
                        })
                        .child(
                            div()
                                .max_w(px(220.))
                                .truncate()
                                .text_size(px(12.))
                                .child(name),
                        )
                        .child(
                            Button::new(("remove-file", i))
                                .ghost()
                                .compact()
                                .icon(IconName::Close)
                                .tooltip(tr("移除"))
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    if let Some(d) = s.drafts.get_mut(&s.key) {
                                        d.paths.retain(|p| p != &path);
                                    }
                                    cx.notify();
                                })),
                        ),
                );
            }
            composer = composer.child(strip);
        }
        let can_send = !self.sending
            && (!self.input.read(cx).value().trim().is_empty()
                || draft.is_some_and(|d| !d.paths.is_empty()));
        composer
            .child(
                div()
                    .key_context("ChatComposer")
                    .capture_action(cx.listener(|s, _: &gpui_component::input::Paste, _, cx| {
                        s.paste_attachment(cx)
                    }))
                    .on_action(
                        cx.listener(|s, _: &super::SendDraft, w, cx| {
                            s.composer_enter(false, w, cx)
                        }),
                    )
                    .on_action(cx.listener(|s, _: &super::DraftNewline, w, cx| {
                        s.composer_enter(true, w, cx)
                    }))
                    .mx(px(12.))
                    .mt(px(4.))
                    .child(
                        Input::new(&self.input)
                            .appearance(false)
                            .p_0()
                            .text_size(px(14.))
                            .h(px(88.)),
                    ),
            )
            .child(
                h_flex()
                    .px(px(12.))
                    .pt(px(4.))
                    .pb(px(10.))
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(sk.weak)
                            .relative()
                            .top(px(1.))
                            .child(tr("Enter 发送 / Ctrl+Enter 换行 / 可直接粘贴图片或文件")),
                    )
                    .child(
                        Button::new("send")
                            .ghost()
                            .child(
                                h_flex()
                                    .child(div().text_size(px(13.)).child(tr("发送")))
                                    .child(
                                        div().text_color(sk.sub).text_size(px(11.)).child("(S)"),
                                    ),
                            )
                            .text_color(sk.text)
                            .when(!can_send, |b| b.opacity(0.55))
                            .h(px(31.))
                            .px(px(22.))
                            .bg(sk.list)
                            .border_1()
                            .border_color(sk.border)
                            .rounded(px(4.))
                            .disabled(!can_send)
                            .on_click(cx.listener(|s, _, w, cx| s.send(w, cx))),
                    ),
            )
            .when(self.unicode, |d| {
                d.child(
                    div().absolute().left(px(12.)).top(px(-1.)).child(
                        deferred(
                            anchored()
                                .anchor(Corner::BottomLeft)
                                .snap_to_window()
                                .child(self.emoji_panel(sk, w, cx)),
                        )
                        .with_priority(1),
                    ),
                )
            })
    }
    fn recipients(&self, sk: Skin, cx: &Context<Self>) -> Div {
        let p = self.picker.as_ref().unwrap();
        let filter = self.contacts.len() > 8;
        let query = if filter {
            self.recipient_filter.read(cx).value().trim().to_lowercase()
        } else {
            String::new()
        };
        let mut list = v_flex()
            .id("recipients")
            .min_h_0()
            .p(px(6.))
            .overflow_y_scroll()
            .flex_1();
        let candidates = self
            .contacts
            .iter()
            .filter(|c| (!p.forward || c.key != self.key) && c.matches(&query))
            .collect::<Vec<_>>();
        let height = (47.
            + 52.
            + 2.
            + (12. + 44. * candidates.len() as f32).max(120.)
            + if filter { 46. } else { 0. })
        .min(480.);
        if candidates.is_empty() {
            list = list.child(
                div()
                    .text_center()
                    .p(px(18.))
                    .text_color(sk.sub)
                    .child(tr("没有可选的联系人")),
            );
        }
        let mut candidates = candidates;
        candidates.sort_by(|a, b| {
            (b.key == BROADCAST)
                .cmp(&(a.key == BROADCAST))
                .then(b.online.cmp(&a.online))
                .then_with(|| zh_cmp(&a.name, &b.name))
        });
        for (i, c) in candidates.into_iter().enumerate() {
            let bc = c.key == BROADCAST;
            let k = c.key.clone();
            let checked = p.keys.contains(&k);
            list = list.child(
                h_flex()
                    .id(("recipient", i))
                    .px(px(10.))
                    .h(px(44.))
                    .flex_none()
                    .gap(px(8.))
                    .rounded(px(6.))
                    .when(!c.online, |d| d.opacity(0.60))
                    .when(checked, |d| d.bg(sk.active))
                    .hover(move |d| d.bg(sk.hover))
                    .cursor_pointer()
                    .child(
                        div()
                            .flex_none()
                            .size(px(16.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(if checked { sk.green } else { sk.weak })
                            .when(checked, |d| {
                                d.bg(sk.green)
                                    .text_color(rgb(0xffffff))
                                    .text_size(px(12.))
                                    .text_center()
                                    .child("✓")
                            }),
                    )
                    .child(avatar(if bc { "?" } else { &c.name }, &k, 30.))
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .child(
                                h_flex()
                                    .gap(px(9.))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.5))
                                            .line_height(px(18.))
                                            .child(if bc { k.clone() } else { c.name.clone() }),
                                    )
                                    .when(!c.online, |d| {
                                        d.child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(sk.sub)
                                                .bg(sk.hover)
                                                .px(px(7.))
                                                .rounded(px(8.))
                                                .line_height(px(15.))
                                                .child(tr("离线")),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(sk.sub)
                                    .truncate()
                                    .line_height(px(14.))
                                    .when(!bc, |d| {
                                        d.child(if c.host.is_empty() {
                                            c.ip.clone()
                                        } else {
                                            c.host.clone()
                                        })
                                    }),
                            ),
                    )
                    .on_click(cx.listener(move |s, _, _, cx| {
                        if bc {
                            return;
                        }
                        if let Some(p) = &mut s.picker {
                            if p.keys.contains(&k) {
                                p.keys.retain(|v| v != &k)
                            } else {
                                p.keys.push(k.clone())
                            }
                        }
                        cx.notify();
                    })),
            );
        }
        sk.modal(340., px(height))
            .shadow(sk.shadow(10., 40.))
            .border_1()
            .border_color(sk.line)
            .track_focus(&self.picker_focus)
            .child(
                sk.heading(tr(if p.forward { "转发给" } else { "群发给" }))
                    .px(px(14.))
                    .h(px(47.))
                    .child(
                        Button::new("close-picker")
                            .ghost()
                            .p_0()
                            .size(px(22.))
                            .text_color(sk.sub)
                            .child(glyph("window-close", 8.))
                            .tooltip(tr("取消"))
                            .on_click(cx.listener(|s, _, w, cx| {
                                s.picker = None;
                                cx.focus_view(&s.input, w);
                                cx.notify();
                            })),
                    ),
            )
            .when(filter, |d| {
                d.child(
                    div()
                        .p(px(10.))
                        .child(Input::new(&self.recipient_filter).small().cleanable(true)),
                )
            })
            .child(list)
            .child(
                h_flex()
                    .justify_end()
                    .gap(px(8.))
                    .px(px(14.))
                    .py(px(10.))
                    .flex_none()
                    .border_t_1()
                    .border_color(sk.line)
                    .child(
                        sk.button("cancel-picker", tr("取消"), false)
                            .h(px(30.))
                            .px(px(14.))
                            .border_0()
                            .bg(sk.rail)
                            .on_click(cx.listener(|s, _, w, cx| {
                                s.picker = None;
                                cx.focus_view(&s.input, w);
                                cx.notify();
                            })),
                    )
                    .child(
                        sk.button("send-group", counted(tr("发送"), p.keys.len()), true)
                            .h(px(30.))
                            .px(px(14.))
                            .when(p.keys.is_empty(), |d| d.opacity(0.5))
                            .disabled(p.keys.is_empty())
                            .on_click(cx.listener(|s, _, w, cx| {
                                s.submit_group(cx);
                                cx.focus_view(&s.input, w);
                            })),
                    ),
            )
    }
    fn find_bar(&self, sk: Skin, cx: &Context<Self>) -> Div {
        let n = self.find_hits().len();
        let mut bar = h_flex()
            .flex_none()
            .px(px(12.))
            .py(px(6.))
            .gap(px(6.))
            .bg(sk.card)
            .border_b_1()
            .border_color(sk.line)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(26.))
                    .border_1()
                    .border_color(sk.border)
                    .rounded(px(4.))
                    .child(
                        Styled::h(Input::new(&self.finder).small().appearance(false), px(24.))
                            .px(px(8.))
                            .text_size(px(13.)),
                    ),
            )
            .child(
                div()
                    .w(px(42.))
                    .text_center()
                    .text_size(px(12.))
                    .text_color(sk.sub)
                    .child(format!("{}/{}", (self.find_index + 1).min(n), n)),
            );
        for (id, symbol, step, label) in [
            ("prev", "∧", -1, "上一处"),
            ("next", "∨", 1, "下一处"),
            ("exit-find", "×", 0, "关闭查找"),
        ] {
            bar = bar.child(
                Button::new(id)
                    .ghost()
                    .p_0()
                    .size(px(26.))
                    .text_color(sk.sub)
                    .child(symbol)
                    .tooltip(tr(label))
                    .when(n == 0 && step != 0, |b| b.opacity(0.35))
                    .disabled(n == 0 && step != 0)
                    .on_click(cx.listener(move |s, _, w, cx| {
                        if step == 0 {
                            s.close_find(w, cx);
                            cx.focus_view(&s.input, w);
                        } else {
                            s.step_find(Some(step), cx);
                        }
                    })),
            );
        }
        bar
    }
    fn message_item(&self, ix: usize, sk: Skin, w: &Window, cx: &Context<Self>) -> Div {
        // 列表项必须撑满列表宽度：虚拟列表按项自身宽度布局，不撑满时
        // 整行会缩到内容宽度，自己的气泡就贴不到右侧（看起来像被挤到中间）。
        let item = v_flex().w_full().px(px(18.));
        if self.has_older && ix == 0 {
            return item.child(
                Button::new("older")
                    .ghost()
                    .label(tr("加载更早消息"))
                    .on_click(cx.listener(|s, _, w, cx| {
                        s.limit = s.limit.saturating_add(300);
                        s.refresh(w, cx)
                    })),
            );
        }
        let i = ix - usize::from(self.has_older);
        let m = &self.messages[i];
        let day = super::message::separator_day(&self.messages, i);
        item.when_some(day, |item, day| {
            item.child(
                h_flex().justify_center().mt(px(8.)).mb(px(14.)).child(
                    div()
                        .py(px(2.))
                        .px(px(8.))
                        .rounded(px(3.))
                        .bg(sk.tint)
                        .line_height(px(12.))
                        .text_size(px(11.))
                        .text_color(sk.sub)
                        .child(
                            div()
                                .relative()
                                .top(px(1.))
                                .child(super::message::day_label(day)),
                        ),
                ),
            )
        })
        .child(self.row(
            i,
            m,
            sk,
            (w.viewport_size().width - px(60. + 232. + 36.)) * 0.62,
            cx,
        ))
    }

    fn conversation(&self, sk: Skin, w: &mut Window, cx: &Context<Self>) -> Div {
        let mut pane = v_flex().relative().min_w_0().flex_1().h_full().bg(sk.chat);
        if self.key.is_empty() {
            return pane
                .items_center()
                .justify_center()
                .gap(px(10.))
                .text_color(sk.weak)
                .child(glyph("empty", 72.))
                .child(tr("选择一个会话，开始聊天"))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(sk.border)
                        .child(tr("局域网内基于 IPMsg 协议（UDP/TCP 2425）")),
                );
        }
        let chat = cx.weak_entity();
        // 让 GPUI 按需测量真实气泡，不另外维护一套文本和附件的高度计算。
        let msgs = list(self.scroll.clone(), move |ix, w, cx| {
            chat.update(cx, |s, cx| s.message_item(ix, sk, w, cx))
                .unwrap_or_else(|_| div())
                .into_any_element()
        })
        .flex_1()
        .min_h_0()
        .pt(px(16.))
        .pb(px(4.));
        pane = pane
            .child(self.header(sk, cx))
            .when(self.finding, |d| d.child(self.find_bar(sk, cx)))
            .when(!self.status.is_empty(), |d| {
                d.child(
                    h_flex()
                        .gap_2()
                        .px(px(14.))
                        .py_1()
                        .bg(sk.card)
                        .text_color(sk.sub)
                        .text_size(px(12.))
                        .child(div().flex_1().child(self.status.clone()))
                        .child(
                            Button::new("clear-status")
                                .ghost()
                                .compact()
                                .icon(IconName::Close)
                                .on_click(cx.listener(|s, _, _, cx| {
                                    s.status.clear();
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                v_flex()
                    .id("message-viewport")
                    .relative()
                    .min_h_0()
                    .flex_1()
                    .child(msgs)
                    .child(crate::skin::thumb(&self.scroll)),
            );
        if self.selecting {
            let n = self.merged.len();
            let label = tr("已选 {n} 条").replace("{n}", &n.to_string());
            pane = pane.child(
                h_flex()
                    .gap(px(10.))
                    .py(px(8.))
                    .px(px(16.))
                    .bg(sk.alt)
                    .border_t_1()
                    .border_color(sk.line)
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.5))
                            .text_color(sk.sub)
                            .child(label),
                    )
                    .child(
                        sk.button("cancel-merge", tr("取消"), false)
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.selecting = false;
                                s.merged.clear();
                                cx.notify();
                            })),
                    )
                    .child(
                        sk.button("merge", tr("合并转发"), true)
                            .disabled(n == 0)
                            .on_click(cx.listener(|s, _, w, cx| {
                                s.merge(cx);
                                if s.picker.is_some() {
                                    s.recipient_filter
                                        .update(cx, |i, cx| i.set_value("", w, cx));
                                    w.focus(&s.picker_focus);
                                }
                            })),
                    ),
            );
        }
        pane = pane
            .child(self.composer(sk, w, cx))
            .when(self.key != BROADCAST, |d| {
                d.on_drop(cx.listener(|s, p: &ExternalPaths, _, cx| s.add_paths(p.paths(), cx)))
            });
        pane
    }
}
impl Render for Chat {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sk = Skin::get(cx);
        let title = crate::skin::titlebar(
            sk,
            w,
            self.close_with_memory(),
            self.desktop.minimize_handler(),
        );
        let body = h_flex()
            .flex_1()
            .min_h_0()
            .items_start()
            .child(self.rail(sk, cx))
            .child(self.sidebar(sk, cx))
            .child(self.conversation(sk, w, cx));
        let mut root = v_flex()
            .relative()
            .size_full()
            .bg(sk.chat)
            .text_color(sk.text)
            .text_size(px(14.))
            .line_height(relative(1.4))
            .track_focus(&self.text_focus)
            .child(self.text_selection_events(cx))
            .capture_key_down(cx.listener(|s, e, w, cx| s.key_down(e, w, cx)))
            .capture_action(cx.listener(|s, _: &gpui_component::input::Search, w, cx| {
                if s.settings.is_none()
                    && s.unlock_pkt.is_none()
                    && s.picker.is_none()
                    && !s.key.is_empty()
                    && !s.unicode
                {
                    s.finding = true;
                    cx.focus_view(&s.finder, w);
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            .child(title)
            .child(body);
        if self.picker.is_some() {
            root = root.child(
                sk.overlay()
                    .bg(rgba(0x00000059))
                    .child(crate::skin::backdrop().on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|s, _, w, cx| {
                            s.picker = None;
                            cx.focus_view(&s.input, w);
                            cx.notify();
                        }),
                    ))
                    .child(
                        self.recipients(sk, cx)
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()),
                    ),
            );
        }
        if self.unlock_pkt.is_some() {
            root = root.child(
                sk.overlay()
                    .child(crate::skin::backdrop().on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|s, _, w, cx| s.finish_unlock(false, w, cx)),
                    ))
                    .child(
                        v_flex()
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .w(px(360.))
                            .rounded(px(10.))
                            .bg(sk.card)
                            .shadow(sk.shadow(12., 40.))
                            .px(px(18.))
                            .pt(px(18.))
                            .pb(px(14.))
                            .gap(px(12.))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .child(tr("请输入本机设置的密码以查看此消息：")),
                            )
                            .child(
                                Styled::h(Input::new(&self.password), px(32.)).text_size(px(13.)),
                            )
                            .child(
                                h_flex()
                                    .justify_end()
                                    .gap(px(8.))
                                    .child(sk.button("pass-cancel", tr("取消"), false).on_click(
                                        cx.listener(|s, _, w, cx| s.finish_unlock(false, w, cx)),
                                    ))
                                    .child(sk.button("pass-ok", tr("确定"), true).on_click(
                                        cx.listener(|s, _, w, cx| s.finish_unlock(true, w, cx)),
                                    )),
                            ),
                    ),
            );
        }
        if let Some(v) = &self.settings {
            root = root.child(sk.overlay().child(crate::skin::backdrop()).child(v.clone()));
        }
        root
    }
}
