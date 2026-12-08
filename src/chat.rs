mod message;
mod view;
use crate::locale::tr;
use crate::{net, state::BROADCAST_SESSION_KEY as BROADCAST};
use gpui::{prelude::*, *};
use gpui_component::input::{InputEvent, InputState};
use serde_json::Value;
use std::{collections::HashMap, future::Future, sync::Arc};
use tokio::runtime::Handle;

actions!(open_ipmsg, [SendDraft, DraftNewline]);

fn update_message_rows(
    scroll: &ListState,
    old: &[Value],
    old_older: bool,
    new: &[Value],
    new_older: bool,
) {
    let old_count = old.len() + usize::from(old_older);
    let new_count = new.len() + usize::from(new_older);
    let unchanged = |a: usize, b: usize| {
        match (
            a.checked_sub(usize::from(old_older)),
            b.checked_sub(usize::from(new_older)),
        ) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                if old[a] != new[b] {
                    return false;
                }
                // 分隔线属于后一条消息；删除或插入前一行也可能改变它的高度。
                message::separator_day(old, a) == message::separator_day(new, b)
            }
            _ => false,
        }
    };
    let common = old_count.min(new_count);
    let prefix = (0..common).take_while(|&i| unchanged(i, i)).count();
    if prefix == old_count && prefix == new_count {
        return;
    }
    let suffix = (1..=common - prefix)
        .take_while(|&i| unchanged(old_count - i, new_count - i))
        .count();
    let removed = prefix..old_count - suffix;
    let top = scroll.logical_scroll_top();
    let anchor = removed.contains(&top.item_ix).then(|| {
        // “加载更早消息”消失时，用原窗口的第一条消息接替它作锚点。
        let old_index = top.item_ix.saturating_sub(usize::from(old_older));
        let find = |index| {
            let id = message::text_row(old.get(index)?);
            new.iter()
                .position(|m| message::text_row(m) == id)
                .map(|i| i + usize::from(new_older))
        };
        let same = find(old_index);
        ListOffset {
            item_ix: same.or_else(|| find(old_index + 1)).unwrap_or(prefix),
            offset_in_item: if same.is_some_and(|i| unchanged(top.item_ix, i)) {
                top.offset_in_item
            } else {
                px(0.)
            },
        }
    });
    // 保留未变行的测量值；如果锚点也被替换，按消息身份找回，而不是沿用旧下标。
    scroll.splice(removed, new_count - suffix - prefix);
    if let Some(anchor) = anchor {
        scroll.scroll_to(anchor);
    }
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn message_anchor_survives_history_changes() {
    let rows: Vec<_> = (0..5)
        .map(|pkt| serde_json::json!({"pkt": pkt, "ts": 1}))
        .collect();
    let scroll = ListState::new(0, ListAlignment::Top, px(100.));
    update_message_rows(&scroll, &[], false, &rows[..4], true);
    scroll.scroll_to(ListOffset {
        item_ix: 3,
        offset_in_item: px(17.),
    });
    // 窗口已满时，新消息挤掉一条旧消息，但阅读位置保持在同一条消息内。
    update_message_rows(&scroll, &rows[..4], true, &rows[1..], true);
    assert_eq!(scroll.logical_scroll_top().item_ix, 2);
    assert_eq!(scroll.logical_scroll_top().offset_in_item, px(17.));
    let mut recalled = rows[1..].to_vec();
    recalled[1]["recalled"] = true.into();
    update_message_rows(&scroll, &rows[1..], true, &recalled, true);
    assert_eq!(scroll.logical_scroll_top().item_ix, 2);
    assert_eq!(scroll.logical_scroll_top().offset_in_item, px(0.));
    let mut deleted = recalled.clone();
    deleted.remove(1);
    update_message_rows(&scroll, &recalled, true, &deleted, false);
    assert_eq!(scroll.item_count(), 3);
    assert_eq!(scroll.logical_scroll_top().item_ix, 1);
}

pub fn bind_composer_keys(cx: &mut App) {
    let composer = Some("ChatComposer > Input");
    cx.bind_keys([
        KeyBinding::new("enter", SendDraft, composer),
        KeyBinding::new("ctrl-enter", DraftNewline, composer),
        KeyBinding::new("shift-enter", DraftNewline, composer),
        KeyBinding::new("cmd-enter", DraftNewline, composer),
    ]);
}

#[derive(Default, Clone)]
struct Draft {
    clip: Option<String>,
    reply: Option<(String, String)>,
    text: String,
    paths: Vec<String>,
    secret: bool,
    locked: bool,
}
struct Recipients {
    draft: Draft,
    keys: Vec<String>,
    forward: bool,
}
impl Draft {
    fn body(&self, text: &str) -> String {
        match &self.reply {
            Some((_, q)) => format!("{}{q}{}\n{text}", tr("「"), tr("」")),
            None => text.to_owned(),
        }
    }
}
struct Contact {
    key: String,
    group: String,
    host: String,
    ip: String,
    away: bool,
    name: String,
    unread: u32,
    unread_ts: u64,
    online: bool,
}
pub struct Chat {
    desktop: crate::desktop::Desktop,
    net: Arc<net::NetCtx>,
    rt: Handle,
    contacts: Vec<Contact>,
    key: String,
    limit: usize,
    progress: HashMap<(String, u32, u32), (u64, u64)>,
    messages: Vec<Value>,
    input: Entity<InputState>,
    filter: Entity<InputState>,
    password: Entity<InputState>,
    drafts: HashMap<String, Draft>,
    sending: bool,
    status: String,
    scroll: ListState,
    has_older: bool,
    picker: Option<Recipients>,
    hits: Vec<Value>,
    search_epoch: u64,
    finder: Entity<InputState>,
    finding: bool,
    pattern: Option<regex::Regex>,
    find_index: usize,
    picker_focus: FocusHandle,
    emoji_scroll: ScrollHandle,
    recipient_filter: Entity<InputState>,
    stickers: Option<Entity<crate::stickers::Stickers>>,
    self_seed: String,
    highlighted: Option<(bool, u32)>,
    text_selection: Option<message::TextSelection>,
    text_focus: FocusHandle,
    _text_escape: Subscription,
    unicode: bool,
    selecting: bool,
    unlock_pkt: Option<u32>,
    merged: std::collections::HashSet<(bool, u32)>,
    settings: Option<Entity<crate::settings::Settings>>,
}
fn sealed(m: &Value) -> bool {
    m["dir"] == "in" && m["unlocked"] != true && (m["locked"] == true || m["secret"] == true)
}
fn matches_visible(m: &Value, re: &regex::Regex) -> bool {
    !sealed(m)
        && m["recalled"] != true
        && (m["text"].as_str().is_some_and(|t| re.is_match(t))
            || m["files"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|f| f["name"].as_str().is_some_and(|n| re.is_match(n))))
}
fn string(m: &Value, k: &str) -> String {
    m[k].as_str().unwrap_or_default().to_owned()
}
fn number(m: &Value, k: &str) -> u64 {
    m[k].as_u64().unwrap_or_default()
}
impl Chat {
    pub fn new(
        net: Arc<net::NetCtx>,
        rt: Handle,
        rx: async_channel::Receiver<()>,
        actions: async_channel::Sender<crate::desktop::Action>,
        events: async_channel::Receiver<crate::desktop::Action>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(w, cx)
                .multi_line(true)
                .rows(3)
                .placeholder(tr("输入消息"))
        });
        let filter = cx.new(|cx| InputState::new(w, cx).placeholder(tr("搜索联系人 / 聊天记录")));
        cx.subscribe(&filter, |s, i, e, cx| {
            if matches!(e, InputEvent::Change) {
                s.search(i.read(cx).value().to_string(), cx);
            }
        })
        .detach();
        cx.subscribe(&input, |_, _, e, cx| {
            if matches!(e, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        let finder = cx.new(|cx| InputState::new(w, cx).placeholder(tr("在本会话中查找")));
        cx.subscribe(&finder, |s, i, e, cx| {
            if matches!(e, InputEvent::Change) {
                let value = i.read(cx).value();
                let q = value.trim();
                s.pattern = (!q.is_empty())
                    .then(|| {
                        regex::RegexBuilder::new(&regex::escape(q))
                            .case_insensitive(true)
                            .build()
                            .ok()
                    })
                    .flatten();
                s.step_find(None, cx);
            }
        })
        .detach();
        let recipient_filter = cx.new(|cx| InputState::new(w, cx).placeholder(tr("查找联系人")));
        cx.subscribe(&recipient_filter, |_, _, e, cx| {
            if matches!(e, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        cx.observe_window_appearance(w, |s, w, cx| {
            if s.net.st.config().theme == "system" {
                crate::settings::apply_theme("system", w, cx);
                cx.notify();
            }
        })
        .detach();
        let password = cx.new(|cx| {
            InputState::new(w, cx)
                .masked(true)
                .placeholder(tr("开封口令"))
        });
        cx.spawn_in(w, async move |weak, cx| {
            while rx.recv().await.is_ok() {
                if weak.update_in(cx, |s, w, cx| s.refresh(w, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.observe_window_activation(w, |s, w, cx| {
            if w.is_window_active() {
                s.refresh(w, cx)
            } else {
                s.clear_text_selection(cx);
            }
        })
        .detach();
        let desktop = crate::desktop::Desktop::new(&net.st.config(), actions, &rt);
        // 关窗时先把窗口位置记进配置：有托盘就隐藏到托盘，没托盘就正常关闭（随后退出）。
        let close = if desktop.has_tray {
            let base = desktop.close_handler();
            let st = net.st.clone();
            Some(move |w: &mut gpui::Window| {
                Self::remember_window(&st, w);
                base(w);
            })
        } else {
            None
        };
        {
            let st = net.st.clone();
            w.on_window_should_close(cx, move |w, _| {
                Self::remember_window(&st, w);
                match &close {
                    Some(close) => {
                        close(w);
                        false
                    }
                    None => true,
                }
            });
        }
        cx.spawn_in(w, async move |weak, cx| {
            while let Ok(action) = events.recv().await {
                if weak
                    .update_in(cx, |s, w, cx| s.handle(action, w, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let chat_view = cx.entity().downgrade();
        let chat_window = w.window_handle().window_id();
        // 菜单会先消费 Esc；提前清掉选区，但仍让菜单正常关闭。
        let text_escape = cx.intercept_keystrokes(move |e, w, cx| {
            if e.keystroke.key == "escape" && w.window_handle().window_id() == chat_window {
                let _ = chat_view.update(cx, |s, cx| {
                    if !s.text_focus.is_focused(w) {
                        s.clear_text_selection(cx);
                    }
                });
            }
        });
        let first_run = net.st.config().nickname.trim().is_empty();
        let mut chat = Self {
            limit: 300,
            progress: HashMap::new(),
            desktop,
            net,
            rt,
            contacts: vec![],
            key: String::new(),
            messages: vec![],
            input,
            filter,
            password,
            drafts: HashMap::new(),
            sending: false,
            status: String::new(),
            scroll: ListState::new(0, ListAlignment::Top, px(100.)),
            has_older: false,
            picker: None,
            hits: vec![],
            unicode: false,
            selecting: false,
            unlock_pkt: None,
            merged: Default::default(),
            settings: None,
            stickers: None,
            recipient_filter,
            finder,
            finding: false,
            pattern: None,
            find_index: 0,
            picker_focus: cx.focus_handle(),
            emoji_scroll: ScrollHandle::new(),
            search_epoch: 0,
            highlighted: None,
            text_selection: None,
            text_focus: cx.focus_handle(),
            _text_escape: text_escape,
            self_seed: format!(
                "self-{}",
                hostname::get().unwrap_or_default().to_string_lossy()
            ),
        };
        if first_run {
            chat.open_settings(w, cx);
        }
        chat.refresh(w, cx);
        chat
    }
    fn handle(&mut self, a: crate::desktop::Action, w: &mut Window, cx: &mut Context<Self>) {
        use crate::desktop::Action::*;
        match a {
            Transfer(v) => {
                let k = (
                    string(&v, "key"),
                    number(&v, "pkt") as u32,
                    number(&v, "file_id") as u32,
                );
                if v["done"] == true || !v["error"].is_null() {
                    self.progress.remove(&k);
                } else {
                    self.progress
                        .insert(k, (number(&v, "transferred"), number(&v, "total")));
                }
                cx.notify();
            }
            Key(id) => {
                if let Some(a) = self.desktop.key(id) {
                    self.handle(a, w, cx)
                }
            }
            Open(key) => {
                cx.activate(true);
                w.activate_window();
                // 重新映射后合成器常把尺寸丢掉，恢复隐藏前的大小（详见 Desktop::restore）
                self.desktop.restore_size(w);
                let pending = key.or_else(|| {
                    self.contacts
                        .iter()
                        .filter(|c| c.unread > 0)
                        .max_by_key(|c| c.unread_ts)
                        .map(|c| c.key.clone())
                });
                if let Some(k) = pending {
                    self.select(k, w, cx)
                }
            }
            RefreshUsers => {
                let net = self.net.clone();
                self.rt.spawn(async move { net::announce(&net).await });
            }
            TrayHint => self.desktop.notify_tray_hint(&self.rt),
            Quit => cx.quit(),
            Shot => crate::shot::start(cx.weak_entity(), self.key.clone(), self.rt.clone(), w, cx),
            Absence(key, text) => {
                if key == self.key {
                    self.error(text, cx)
                }
            }
            Incoming(key) => {
                if !(w.is_window_active()
                    && self.key == key
                    && self.settings.is_none()
                    && self.picker.is_none())
                {
                    self.desktop.notify_message(key, &self.rt);
                }
            }
        }
    }
    /// 隐藏到托盘/退出前，把窗口位置与尺寸写进配置。
    ///
    /// 进程内的 hide/show 由 `Desktop` 记在内存里就够了；但用户可能关掉窗口后直接
    /// 退出程序，下次启动还想要原来的大小 —— 那只能落盘。
    /// 自绘标题栏的 X 与系统关闭都会走这里：先记窗口位置，再隐藏到托盘。
    ///
    /// gpui_component 的标题栏按钮默认直接 `remove_window()`，绕开 `on_window_should_close`，
    /// 所以「记住尺寸」必须挂在这个闭包里，不能只挂在系统关闭事件上。
    fn close_with_memory(&self) -> impl Fn(&mut gpui::Window) + Clone + 'static {
        let base = self.desktop.close_handler();
        let st = self.net.st.clone();
        move |w: &mut gpui::Window| {
            Self::remember_window(&st, w);
            base(w);
        }
    }
    fn remember_window(st: &std::sync::Arc<crate::state::AppState>, w: &gpui::Window) {
        let b = w.bounds();
        let mut cfg = st.config();
        cfg.win_bounds = vec![
            b.origin.x.into(),
            b.origin.y.into(),
            b.size.width.into(),
            b.size.height.into(),
        ];
        cfg.win_maximized = w.is_maximized();
        st.set_config(cfg);
        if let Err(e) = st.persist_config() {
            crate::oim_log!("保存窗口尺寸失败: {e}");
        }
    }
    fn scroll_to_row(&self, item_ix: usize) {
        self.scroll.scroll_to(ListOffset {
            item_ix,
            offset_in_item: px(0.),
        });
    }

    fn replace_messages(&mut self, messages: Vec<Value>) {
        let old_tail = self.messages.last().map(message::text_row);
        let follow = self.scroll.max_offset_for_scrollbar().height
            + self.scroll.scroll_px_offset_for_scrollbar().y
            <= px(2.);
        let has_older = messages.len() == self.limit;
        update_message_rows(
            &self.scroll,
            &self.messages,
            self.has_older,
            &messages,
            has_older,
        );
        self.has_older = has_older;
        self.messages = messages;
        if follow && self.messages.last().map(message::text_row) != old_tail {
            self.scroll_to_row(self.scroll.item_count());
        }
    }

    fn refresh(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let st = self.net.st.clone();
        let mut online = st.peers.snapshot();
        online.sort_by(|a, b| a.nickname.cmp(&b.nickname).then(a.key.cmp(&b.key)));
        self.contacts = st
            .history
            .list_sessions()
            .into_iter()
            .map(|s| Contact {
                online: false,
                host: s.host,
                ip: s.ip,
                away: false,
                group: s.group,
                name: if s.key == BROADCAST {
                    tr("广播").into()
                } else if s.nickname.is_empty() {
                    s.key.clone()
                } else {
                    s.nickname
                },
                key: s.key,
                unread: s.unread,
                unread_ts: s.unread_ts,
            })
            .collect();
        for p in online {
            if st.history.is_hidden(&p.key) {
                continue;
            }
            if let Some(c) = self.contacts.iter_mut().find(|c| c.key == p.key) {
                c.online = true;
                c.group = p.group;
                c.host = p.host;
                c.ip = p.ip;
                c.away = p.absence;
                if !p.nickname.is_empty() {
                    c.name = p.nickname;
                }
            } else {
                self.contacts.push(Contact {
                    name: if p.nickname.is_empty() {
                        p.key.clone()
                    } else {
                        p.nickname
                    },
                    group: p.group,
                    host: p.host,
                    ip: p.ip,
                    away: p.absence,
                    key: p.key,
                    unread: 0,
                    unread_ts: 0,
                    online: true,
                });
            }
        }
        if !self.key.is_empty() {
            self.replace_messages(st.history.read_history(&self.key, self.limit));
        }
        if self
            .text_selection
            .as_ref()
            .is_some_and(|selection| !self.messages.iter().any(|m| selection.matches(m)))
        {
            self.text_selection = None;
        }
        let unread = self.contacts.iter().map(|c| u64::from(c.unread)).sum();
        self.desktop.update_unread(unread, w);
        if w.is_window_active() && self.settings.is_none() && self.picker.is_none() {
            if st.config().auto_open_secret {
                for m in self
                    .messages
                    .iter()
                    .filter(|m| sealed(m) && m["locked"] != true && m["recalled"] != true)
                {
                    let n = self.net.clone();
                    let key = self.key.clone();
                    let pkt = number(m, "pkt") as u32;
                    self.rt.spawn(async move {
                        let _ = net::unlock_message(&n, &key, pkt, None).await;
                    });
                }
            }
            let pkts: Vec<_> = self
                .messages
                .iter()
                .filter(|m| m["dir"] == "in" && m["read"] != true && !sealed(m))
                .filter_map(|m| m["pkt"].as_u64().and_then(|v| v.try_into().ok()))
                .collect();
            if !pkts.is_empty() {
                let n = self.net.clone();
                let key = self.key.clone();
                self.rt.spawn(async move {
                    if net::mark_read_and_receipt(&n, &key, &pkts).await.is_ok() {
                        n.st.emit(crate::wire::evt::USERS_UPDATED, Value::Null);
                    }
                });
            }
        }
        cx.notify();
    }
    fn select(&mut self, key: String, w: &mut Window, cx: &mut Context<Self>) {
        self.drafts.entry(self.key.clone()).or_default().text =
            self.input.read(cx).value().to_string();
        self.limit = 300;
        self.text_selection = None;
        if self.key != key {
            self.messages.clear();
            self.has_older = false;
            self.scroll.reset(0);
        }
        self.key = key;
        self.close_find(w, cx);
        self.settings = None;
        self.picker = None;
        self.unicode = false;
        self.selecting = false;
        self.unlock_pkt = None;
        self.merged.clear();
        self.highlighted = None;
        self.stickers = None;
        self.status.clear();
        self.input.update(cx, |i, cx| {
            i.set_placeholder(
                if self.key == BROADCAST {
                    tr("发广播给全网…")
                } else {
                    tr("输入消息…")
                },
                w,
                cx,
            )
        });
        let draft = self.drafts.entry(self.key.clone()).or_default();
        self.input
            .update(cx, |s, cx| s.set_value(draft.text.clone(), w, cx));
        self.password.update(cx, |s, cx| s.set_value("", w, cx));
        self.refresh(w, cx);
        self.scroll_to_row(self.scroll.item_count());
        cx.focus_view(&self.input, w);
    }
    fn job<F>(&self, f: F, cx: &mut Context<Self>)
    where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        let task = self.rt.spawn(f);
        cx.spawn(async move |weak, cx| {
            let result = task.await.map_err(|e| e.to_string()).and_then(|r| r);
            let _ = weak.update(cx, |s, cx| {
                if let Err(e) = result {
                    s.status = e;
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn send(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.key.is_empty() || self.sending || self.settings.is_some() {
            return;
        }
        let key = self.key.clone();
        let text = self.input.read(cx).value().to_string();
        let d = self.drafts.entry(key.clone()).or_default().clone();
        if text.trim().is_empty() && d.paths.is_empty() {
            return;
        }
        self.text_selection = None;
        self.sending = true;
        self.status.clear();
        cx.notify();
        let n = self.net.clone();
        let k = key.clone();
        let t = d.body(&text);
        let reply = d.reply.clone();
        let sent = d.paths.clone();
        let clip_pos = if d.clip.as_ref().is_some_and(|p| sent.first() == Some(p)) {
            Some(0)
        } else {
            None
        };
        let task = self.rt.spawn(async move {
            if k == BROADCAST {
                net::broadcast_message(&n, &t).await
            } else {
                net::send_message_multi_opts(
                    &n,
                    &k,
                    &t,
                    d.paths,
                    net::MsgSendOpts {
                        secret: d.secret,
                        password: d.locked,
                        clip_pos,
                    },
                )
                .await
                .map(|_| ())
            }
        });
        cx.spawn_in(w, async move |weak, cx| {
            let result = task.await.map_err(|e| e.to_string()).and_then(|r| r);
            let _ = weak.update_in(cx, |s, w, cx| {
                s.sending = false;
                let follow = result.is_ok() && s.key == key;
                match result {
                    Err(e) => s.status = e,
                    Ok(()) => {
                        let draft = s.drafts.entry(key.clone()).or_default();
                        draft.paths.retain(|p| !sent.contains(p));
                        if draft.reply == reply {
                            draft.reply = None;
                        }
                        if draft.text == text {
                            draft.text.clear()
                        }
                        if s.key == key && s.input.read(cx).value().as_ref() == text {
                            s.input.update(cx, |i, cx| i.set_value("", w, cx));
                        }
                    }
                }
                s.refresh(w, cx);
                if follow {
                    s.scroll_to_row(s.scroll.item_count());
                }
            });
        })
        .detach();
    }
    fn attach(&mut self, dir: bool, w: &mut Window, cx: &mut Context<Self>) {
        let key = self.key.clone();
        cx.spawn_in(w, async move |weak, cx| {
            let dialog = rfd::AsyncFileDialog::new();
            let files = if dir {
                dialog.pick_folders().await
            } else {
                dialog.pick_files().await
            };
            if let Some(files) = files {
                let _ = weak.update(cx, |s, cx| {
                    let d = s.drafts.entry(key).or_default();
                    for f in files {
                        if let Some(p) = f.path().to_str() {
                            if !d.paths.iter().any(|x| x == p) {
                                d.paths.push(p.into());
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
    fn clear(&mut self, k: String, remove: bool, w: &mut Window, cx: &mut Context<Self>) {
        let who = self
            .contacts
            .iter()
            .find(|c| c.key == k)
            .map_or(k.as_str(), |c| c.name.as_str());
        let question = tr(if remove {
            "确定删除与「{who}」的会话吗？"
        } else {
            "确定清空与「{who}」的聊天记录吗？"
        })
        .replace("{who}", who);
        let detail = tr(if remove {
            "本地聊天记录将被删除且无法恢复（不影响对方）。对方再发消息时会重新出现。"
        } else {
            "本地记录将被删除且无法恢复（不影响对方）。"
        });
        // The prompt restores the previous focus. A context-menu item may already be gone.
        cx.focus_view(
            if self.key.is_empty() {
                &self.filter
            } else {
                &self.input
            },
            w,
        );
        let answer = w.prompt(
            PromptLevel::Warning,
            &question,
            Some(detail),
            &[
                PromptButton::cancel(tr("取消")),
                PromptButton::ok(tr(if remove { "删除" } else { "清空" })),
            ],
            cx,
        );
        cx.spawn_in(w, async move |weak, cx| {
            if answer.await != Ok(1) {
                return;
            }
            let _ = weak.update_in(cx, |s, w, cx| {
                if remove {
                    s.net.st.history.delete_contact(&k);
                    if s.key == k {
                        s.key.clear();
                        s.messages.clear();
                        s.has_older = false;
                        s.scroll.reset(0);
                    }
                    s.drafts.remove(&k);
                } else {
                    s.net.st.history.clear_history(&k);
                }
                s.hits.clear();
                s.refresh(w, cx);
            });
        })
        .detach();
    }
    fn group(&mut self, cx: &mut Context<Self>) {
        let mut d = self.drafts.get(&self.key).cloned().unwrap_or_default();
        d.text = self.input.read(cx).value().to_string();
        if d.text.trim().is_empty() && d.paths.is_empty() {
            self.error(tr("先输入消息或选择附件").into(), cx);
            return;
        }
        d.text = d.body(&d.text);
        self.picker = Some(Recipients {
            draft: d,
            keys: self
                .contacts
                .iter()
                .filter(|c| c.key == self.key && c.online)
                .map(|c| c.key.clone())
                .collect(),
            forward: false,
        });
        cx.notify();
    }
    pub fn error(&mut self, msg: String, cx: &mut Context<Self>) {
        self.status = msg;
        cx.notify();
    }
    pub fn stage_image(&mut self, key: String, pic: &Image, shot: bool, cx: &mut Context<Self>) {
        use base64::Engine as _;
        if shot && self.net.st.config().shot_copy_clipboard {
            cx.write_to_clipboard(ClipboardItem::new_image(pic));
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&pic.bytes);
        match net::stage_clipboard_image(&self.net.st.data_dir, &b64, pic.format.mime_type()) {
            Ok(path) => {
                let d = self.drafts.entry(key).or_default();
                let p = path.to_string_lossy().into_owned();
                d.paths.insert(0, p.clone());
                d.clip = Some(p);
            }
            Err(e) => self.status = e,
        }
        cx.notify();
    }
    fn add_paths(&mut self, paths: &[std::path::PathBuf], cx: &mut Context<Self>) {
        let d = self.drafts.entry(self.key.clone()).or_default();
        for path in paths {
            if let Some(p) = path.to_str() {
                if path.exists() && !d.paths.iter().any(|s| s == p) {
                    d.paths.push(p.into());
                }
            }
        }
        cx.notify();
    }
    fn submit_group(&mut self, cx: &mut Context<Self>) {
        let Some(Recipients { draft: d, keys, .. }) = self.picker.take() else {
            return;
        };
        self.text_selection = None;
        let n = self.net.clone();
        self.job(
            async move {
                let mut failures = vec![];
                for k in keys {
                    let opts = net::MsgSendOpts {
                        secret: d.secret,
                        password: d.locked,
                        clip_pos: if d.clip.is_some() && d.clip.as_ref() == d.paths.first() {
                            Some(0)
                        } else {
                            None
                        },
                    };
                    if let Err(e) =
                        net::send_message_multi_opts(&n, &k, &d.text, d.paths.clone(), opts).await
                    {
                        failures.push(format!("{k}: {e}"));
                    }
                }
                if failures.is_empty() {
                    Ok(())
                } else {
                    Err(failures.join("\n"))
                }
            },
            cx,
        );
        cx.notify();
    }
    fn merge(&mut self, cx: &mut Context<Self>) {
        let mut selected: Vec<_> = self
            .messages
            .iter()
            .filter(|m| {
                !sealed(m)
                    && m["recalled"] != true
                    && self
                        .merged
                        .contains(&(m["dir"] == "out", number(m, "pkt") as u32))
            })
            .collect();
        selected.sort_by_key(|m| number(m, "ts"));
        let text = selected
            .into_iter()
            .map(|m| {
                let name = if m["dir"] == "out" {
                    tr("我").into()
                } else {
                    string(&m["peer"], "nickname")
                };
                let mut parts = vec![format!("[{name}] {}", string(m, "text"))];
                parts.extend(
                    m["files"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|f| string(f, "name")),
                );
                parts.join(" ")
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            self.picker = Some(Recipients {
                draft: Draft {
                    text,
                    ..Default::default()
                },
                keys: vec![],
                forward: true,
            });
        }
        self.selecting = false;
        self.merged.clear();
        cx.notify();
    }
    fn finish_unlock(&mut self, submit: bool, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(pkt) = self.unlock_pkt.take().filter(|_| submit) {
            let pass = self.password.read(cx).value().to_string();
            let (n, k) = (self.net.clone(), self.key.clone());
            self.job(
                async move { net::unlock_message(&n, &k, pkt, Some(pass)).await },
                cx,
            );
        }
        self.password.update(cx, |i, cx| i.set_value("", w, cx));
        cx.focus_view(&self.input, w);
        cx.notify();
    }
    fn find_hits(&self) -> Vec<usize> {
        let Some(re) = &self.pattern else {
            return vec![];
        };
        self.messages
            .iter()
            .enumerate()
            .filter(|(_, m)| matches_visible(m, re))
            .map(|(i, _)| i)
            .collect()
    }
    fn step_find(&mut self, delta: Option<isize>, cx: &mut Context<Self>) {
        let hits = self.find_hits();
        self.highlighted = None;
        if !hits.is_empty() {
            self.find_index = delta.map_or(hits.len() - 1, |d| {
                (self.find_index as isize + d).rem_euclid(hits.len() as isize) as usize
            });
            let i = hits[self.find_index];
            let m = &self.messages[i];
            self.highlighted = Some((m["dir"] == "out", number(m, "pkt") as u32));
            self.scroll_to_row(i + usize::from(self.has_older));
        }
        cx.notify();
    }
    fn close_find(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.finding = false;
        self.pattern = None;
        self.highlighted = None;
        self.finder.update(cx, |i, cx| i.set_value("", w, cx));
    }
    fn composer_enter(&mut self, newline: bool, w: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some()
            || self.picker.is_some()
            || self.unlock_pkt.is_some()
            || self.unicode
        {
            return;
        }
        if self
            .input
            .update(cx, |i, cx| i.marked_text_range(w, cx).is_some())
        {
            return;
        }
        if newline {
            self.input.update(cx, |i, cx| i.insert("\n", w, cx));
            cx.notify();
        } else {
            self.send(w, cx);
        }
    }

    fn key_down(&mut self, e: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let key = &e.keystroke;
        if key.key == "escape" && self.clear_text_selection(cx) {
            cx.stop_propagation();
            w.prevent_default();
            return;
        }
        let mods = key.modifiers;
        if mods.shift
            && !mods.control
            && !mods.platform
            && !mods.alt
            && self.text_focus.is_focused(w)
            && self
                .text_selection
                .as_mut()
                .is_some_and(|s| s.extend(&key.key))
        {
            cx.notify();
            cx.stop_propagation();
            w.prevent_default();
            return;
        }
        if key.key == "c"
            && (mods.control || mods.platform)
            && !mods.alt
            && !mods.shift
            && self.text_focus.is_focused(w)
        {
            if let Some(text) = self.text_selection.as_ref().and_then(|s| s.selected_text()) {
                cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
                cx.stop_propagation();
                w.prevent_default();
                return;
            }
        }
        if self.unlock_pkt.is_some() {
            let k = e.keystroke.key.as_str();
            if k == "escape"
                || (k == "enter"
                    && !e.is_held
                    && self
                        .password
                        .update(cx, |i, cx| i.marked_text_range(w, cx).is_none()))
            {
                self.finish_unlock(k == "enter", w, cx);
                cx.stop_propagation();
                w.prevent_default();
            }
            return;
        }
        if let Some(view) = &self.settings {
            let handled = view.update(cx, |s, cx| {
                if s.record(e, w, cx) {
                    return true;
                }
                if e.keystroke.key == "escape" {
                    s.dismiss(cx);
                    return true;
                }
                false
            });
            if handled {
                cx.stop_propagation();
                w.prevent_default();
            }
            return;
        }
        if e.keystroke.key == "escape" && (self.picker.is_some() || self.unicode || self.selecting)
        {
            self.settings = None;
            self.picker = None;
            self.unicode = false;
            self.stickers = None;
            self.selecting = false;
            self.merged.clear();
            cx.focus_view(&self.input, w);
            self.refresh(w, cx);
            w.prevent_default();
            cx.stop_propagation();
            return;
        }
        if self.picker.is_none() && !self.unicode && !self.key.is_empty() {
            let k = &e.keystroke;
            if k.key == "f" && (k.modifiers.control || k.modifiers.platform) {
                self.finding = true;
                cx.focus_view(&self.finder, w);
                cx.notify();
                cx.stop_propagation();
                w.prevent_default();
                return;
            }
            if self.finding
                && (k.key == "escape"
                    || (k.key == "enter"
                        && self.finder.focus_handle(cx).is_focused(w)
                        && self
                            .finder
                            .update(cx, |i, cx| i.marked_text_range(w, cx).is_none())))
            {
                if k.key == "escape" {
                    self.close_find(w, cx);
                    cx.focus_view(&self.input, w);
                } else {
                    self.step_find(Some(if k.modifiers.shift { -1 } else { 1 }), cx);
                }
                cx.notify();
                cx.stop_propagation();
                w.prevent_default();
                return;
            }
        }
        if Keystroke::parse(
            &self
                .net
                .st
                .config()
                .close_hotkey
                .replace('+', "-")
                .to_lowercase(),
        )
        .ok()
        .as_ref()
            == Some(&e.keystroke)
        {
            self.desktop.close_handler()(w);
            cx.stop_propagation();
            return;
        }
    }

    fn paste_attachment(&mut self, cx: &mut Context<Self>) {
        if self.settings.is_some()
            || self.picker.is_some()
            || self.unicode
            || self.unlock_pkt.is_some()
            || self.key.is_empty()
            || self.key == BROADCAST
        {
            return;
        }
        if let Ok(paths) = arboard::Clipboard::new().and_then(|mut clip| clip.get().file_list()) {
            if !paths.is_empty() {
                self.add_paths(&paths, cx);
                cx.stop_propagation();
                return;
            }
        }
        if let Some(item) = cx.read_from_clipboard() {
            for entry in item.entries() {
                if let ClipboardEntry::Image(img) = entry {
                    self.stage_image(self.key.clone(), img, false, cx);
                    cx.stop_propagation();
                    return;
                }
            }
        }
    }

    fn open_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let view =
            cx.new(|cx| crate::settings::Settings::new(self.net.clone(), self.rt.clone(), w, cx));
        cx.subscribe_in(&view, w, |s, _, _: &DismissEvent, w, cx| {
            s.settings = None;
            s.finder
                .update(cx, |i, cx| i.set_placeholder(tr("在本会话中查找"), w, cx));
            s.recipient_filter
                .update(cx, |i, cx| i.set_placeholder(tr("查找联系人"), w, cx));
            s.password
                .update(cx, |i, cx| i.set_placeholder(tr("开封口令"), w, cx));
            s.filter.update(cx, |i, cx| {
                i.set_placeholder(tr("搜索联系人 / 聊天记录"), w, cx)
            });
            s.input.update(cx, |i, cx| {
                i.set_placeholder(
                    if s.key == BROADCAST {
                        tr("发广播给全网…")
                    } else {
                        tr("输入消息…")
                    },
                    w,
                    cx,
                )
            });
            if s.key.is_empty() {
                cx.focus_view(&s.filter, w)
            } else {
                cx.focus_view(&s.input, w)
            }
            s.refresh(w, cx);
        })
        .detach();
        self.unicode = false;
        self.settings = Some(view);
        cx.notify();
    }
    fn search(&mut self, query: String, cx: &mut Context<Self>) {
        self.search_epoch += 1;
        let epoch = self.search_epoch;
        self.hits.clear();
        cx.notify();
        if query.trim().is_empty() {
            return;
        }
        let st = self.net.st.clone();
        let rt = self.rt.clone();
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(180))
                .await;
            if weak
                .read_with(cx, |s, _| s.search_epoch != epoch)
                .unwrap_or(true)
            {
                return;
            }
            if let Ok(hits) = rt
                .spawn_blocking(move || st.history.search_history(query.trim(), None, 100))
                .await
            {
                weak.update(cx, |s, cx| {
                    if s.search_epoch == epoch {
                        s.hits = hits;
                        cx.notify();
                    }
                })
                .ok();
            }
        })
        .detach();
    }
}
#[cfg(test)]
mod tests {
    use super::{matches_visible, sealed};
    #[test]
    fn find_respects_envelopes_and_filenames() {
        let re = regex::RegexBuilder::new("draft")
            .case_insensitive(true)
            .build()
            .unwrap();
        let mut m = serde_json::json!({"dir":"in","secret":true,"files":[{"name":"Draft.txt"}]});
        assert!(!matches_visible(&m, &re));
        m["unlocked"] = true.into();
        assert!(matches_visible(&m, &re));
        m["recalled"] = true.into();
        assert!(!matches_visible(&m, &re));
    }
    use serde_json::json;
    #[test]
    fn envelope_visibility() {
        assert!(sealed(&json!({"dir":"in","locked":true})));
        assert!(sealed(&json!({"dir":"in","secret":true})));
        assert!(!sealed(&json!({"dir":"out","secret":true})));
        assert!(!sealed(&json!({"dir":"in","secret":true,"unlocked":true})));
    }
}
