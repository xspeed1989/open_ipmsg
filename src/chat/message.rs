use super::*;
use crate::skin::{avatar, glyph, menu_action, Skin};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    menu::{ContextMenuExt, PopupMenu},
    v_flex, ActiveTheme,
};
use icu_properties::{
    props::{Emoji, EmojiPresentation},
    CodePointSetData,
};
use std::{
    cell::RefCell,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
};
use unicode_segmentation::UnicodeSegmentation;

fn emoji_ranges(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let emoji = CodePointSetData::new::<Emoji>();
    let presentation = CodePointSetData::new::<EmojiPresentation>();
    text.grapheme_indices(true)
        .filter_map(move |(start, cluster)| {
            let base = cluster.chars().next()?;
            // 整个字素簇用同一个字体，避免拆开 ZWJ、肤色、旗帜和变体选择符。
            let colored = !cluster.contains('\u{fe0e}')
                && (presentation.contains(base)
                    || (emoji.contains(base)
                        && (cluster.contains('\u{fe0f}') || cluster.ends_with('\u{20e3}'))));
            colored.then_some(start..start + cluster.len())
        })
}

#[cfg(test)]
#[::core::prelude::v1::test]
fn emoji_highlights_keep_graphemes_and_existing_styles() {
    let text = "中👩🏽‍💻❤︎❤️🇨🇳1️⃣1☀️👍等";
    let ranges: Vec<_> = emoji_ranges(text).collect();
    assert_eq!(
        ranges.iter().map(|r| &text[r.clone()]).collect::<Vec<_>>(),
        ["👩🏽‍💻", "❤️", "🇨🇳", "1️⃣", "☀️", "👍"]
    );
    let selection = HighlightStyle {
        background_color: Some(red()),
        ..Default::default()
    };
    let styles: Vec<_> = combine_highlights(
        [(0..text.len(), selection)],
        emoji_highlights(text, Some("Noto Color Emoji")),
    )
    .collect();
    assert!(styles
        .iter()
        .all(|(_, s)| s.background_color == selection.background_color));
    assert_eq!(
        styles
            .into_iter()
            .filter(|(_, s)| s.font_family.is_some())
            .map(|(r, _)| r)
            .collect::<Vec<_>>(),
        ranges
    );
}

fn emoji_highlights<'a>(
    text: &'a str,
    family: Option<&'static str>,
) -> impl Iterator<Item = (Range<usize>, HighlightStyle)> + 'a {
    family.into_iter().flat_map(move |family| {
        emoji_ranges(text).map(move |range| {
            (
                range,
                HighlightStyle {
                    font_family: Some(family),
                    ..Default::default()
                },
            )
        })
    })
}

pub(super) struct TextSelection {
    row: (bool, u32, u64),
    body: SharedString,
    anchor: usize,
    end: usize,
    dragging: bool,
    vertical_goal: Option<Point<Pixels>>,
    layout: Rc<RefCell<TextLayout>>,
    painted: Rc<std::cell::Cell<bool>>,
}

pub(super) fn text_row(m: &Value) -> (bool, u32, u64) {
    (m["dir"] == "out", number(m, "pkt") as u32, number(m, "ts"))
}

// GPUI 返回 UTF-8 字节下标；反向拖动也要按正文顺序复制。
fn selection_range(text: &str, a: usize, b: usize) -> Option<Range<usize>> {
    (a != b && text.is_char_boundary(a) && text.is_char_boundary(b)).then(|| a.min(b)..a.max(b))
}

fn step_character(text: &str, index: usize, right: bool) -> usize {
    if right {
        index + text[index..].chars().next().map_or(0, char::len_utf8)
    } else {
        text[..index]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }
}

impl TextSelection {
    pub(super) fn extend(&mut self, key: &str) -> bool {
        if self.dragging {
            return false;
        }
        match key {
            "left" | "right" => {
                self.vertical_goal = None;
                self.end = step_character(&self.body, self.end, key == "right");
            }
            "up" | "down" => {
                let layout = self.layout.borrow();
                let bounds = layout.bounds();
                let line = layout.line_height();
                // 保留目标列和视觉行：短行或软换行的字节下标不一定能还原鼠标位置。
                let Some(goal) = self.vertical_goal.or_else(|| {
                    layout
                        .position_for_index(self.end)
                        .map(|p| p - bounds.origin)
                }) else {
                    return true;
                };
                let y = if key == "up" {
                    goal.y - line
                } else {
                    goal.y + line
                };
                if y < px(0.) {
                    self.end = 0;
                } else if y >= bounds.size.height {
                    self.end = self.body.len();
                } else {
                    self.vertical_goal = Some(point(goal.x, y));
                    self.end = text_index(&layout, bounds.origin + point(goal.x, y + line / 2.));
                    return true;
                }
                self.vertical_goal = None;
            }
            _ => return false,
        }
        true
    }

    pub(super) fn matches(&self, m: &Value) -> bool {
        self.row == text_row(m)
            && m["recalled"] != true
            && m["key_rotated"] != true
            && !sealed(m)
            && self.body.as_ref() == split_delayed(m["text"].as_str().unwrap_or("")).0
    }

    fn range(&self) -> Option<Range<usize>> {
        selection_range(&self.body, self.anchor, self.end)
    }

    pub(super) fn selected_text(&self) -> Option<&str> {
        self.body.get(self.range()?)
    }
}

fn text_index(layout: &TextLayout, position: Point<Pixels>) -> usize {
    if position.y >= layout.bounds().bottom() {
        layout.len()
    } else {
        layout.index_for_position(position).unwrap_or_else(|i| i)
    }
}

pub(super) fn media(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "webm"
        )
    })
}
fn bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1048576 {
        format!("{:.1} KB", n as f64 / 1024.)
    } else {
        format!("{:.1} MB", n as f64 / 1048576.)
    }
}
pub(super) fn local_time(m: &Value) -> Option<chrono::DateTime<chrono::Local>> {
    chrono::DateTime::from_timestamp(m["ts"].as_i64()?, 0).map(|t| t.with_timezone(&chrono::Local))
}
pub(super) fn separator_day(rows: &[Value], ix: usize) -> Option<chrono::NaiveDate> {
    let day = |i| rows.get(i).and_then(local_time).map(|t| t.date_naive());
    day(ix).filter(|date| Some(*date) != day(ix.wrapping_sub(1)))
}

pub(super) fn day_label(date: chrono::NaiveDate) -> String {
    use chrono::Datelike;
    let today = chrono::Local::now().date_naive();
    if today == date {
        return tr("今天").into();
    }
    let fmt = match (crate::locale::english(), date.year() == today.year()) {
        (true, true) => "%b %-d",
        (true, false) => "%b %-d, %Y",
        (false, true) => "%-m月%-d日",
        (false, false) => "%Y年%-m月%-d日",
    };
    date.format(fmt).to_string()
}
fn split_delayed(text: &str) -> (&str, Option<&str>) {
    static NOTE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\n?[ \t]*-{2,}[ \t]*\n?[ \t]*\(\s*IPMsg\s+Delayed\s+Send\s*:\s*([^)]*?)\s*\)\s*\z").unwrap()
    });
    match NOTE.captures(text) {
        Some(c) => (
            text[..c.get(0).unwrap().start()].trim_end(),
            Some(c.get(1).unwrap().as_str()),
        ),
        None => (text, None),
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn selection_uses_utf8_byte_boundaries() {
        let text = "甲中文\nABC123乙";
        let slice = |a, b| super::selection_range(text, a, b).and_then(|r| text.get(r));
        assert_eq!(slice(3, 9), Some("中文"));
        assert_eq!(slice(16, 3), Some("中文\nABC123"));
        assert_eq!(slice(10, 16), Some("ABC123"));
        assert_eq!(slice(4, 9), None);
        assert_eq!(slice(3, 3), None);
        assert_eq!(slice(3, 20), None);
    }

    #[test]
    fn shift_arrow_steps_over_utf8_characters() {
        let text = "甲A🙂";
        let step = |index, right| super::step_character(text, index, right);
        assert_eq!([step(0, true), step(3, true), step(4, true)], [3, 4, 8]);
        assert_eq!([step(8, false), step(4, false), step(3, false)], [4, 3, 0]);
        assert_eq!([step(0, false), step(8, true)], [0, 8]);
    }

    #[test]
    fn delayed_note_is_a_suffix() {
        let s = "正文\n----\n(IPMsg Delayed Send: 08/22 15:02 )";
        assert_eq!(super::split_delayed(s), ("正文", Some("08/22 15:02")));
        assert_eq!(super::split_delayed(&format!("{s} more")).1, None);
    }
}
fn quote(m: &Value) -> String {
    let text = string(m, "text");
    if m["kind"] == "file" {
        let name = files(m)
            .first()
            .and_then(|f| f["name"].as_str())
            .unwrap_or_default();
        return format!(
            "{} {}",
            tr("[文件]"),
            name.split_whitespace().collect::<Vec<_>>().join(" ")
        )
        .trim_end()
        .to_string();
    }
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = line.chars();
    let mut preview = chars.by_ref().take(30).collect::<String>();
    if chars.next().is_some() {
        preview.push('…')
    }
    preview
}
fn files(m: &Value) -> &[Value] {
    m["files"].as_array().map(Vec::as_slice).unwrap_or_default()
}
fn tail(out: bool, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |b, _, w, _| {
            let mut p = PathBuilder::fill();
            if out {
                p.move_to(b.origin);
                p.line_to(b.bottom_left());
                p.line_to(point(b.right(), b.center().y))
            } else {
                p.move_to(b.top_right());
                p.line_to(b.bottom_right());
                p.line_to(point(b.left(), b.center().y))
            }
            p.close();
            if let Ok(path) = p.build() {
                w.paint_path(path, color)
            }
        },
    )
    .absolute()
    .top(px(11.))
    .w(px(6.))
    .h(px(12.))
    .when(out, |d| d.right(px(-5.)))
    .when(!out, |d| d.left(px(-5.)))
}
impl Chat {
    pub(super) fn clear_text_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let cleared = self.text_selection.take().is_some();
        if cleared {
            cx.notify();
        }
        cleared
    }

    pub(super) fn text_selection_events(&self, cx: &Context<Self>) -> impl IntoElement {
        let painted = self.text_selection.as_ref().map(|s| s.painted.clone());
        let down = cx.listener(|s, e: &MouseDownEvent, _, cx| {
            if e.button == MouseButton::Left {
                s.clear_text_selection(cx);
            }
        });
        let moved = cx.listener(|s, e: &MouseMoveEvent, _, cx| {
            if e.pressed_button != Some(MouseButton::Left) {
                s.finish_text_drag(None, cx);
            } else if let Some(selection) = s
                .text_selection
                .as_mut()
                .filter(|s| s.dragging && s.painted.get())
            {
                let end = text_index(&selection.layout.borrow(), e.position);
                if end != selection.end {
                    selection.end = end;
                    cx.notify();
                }
            }
        });
        let up = cx.listener(|s, e: &MouseUpEvent, _, cx| {
            if e.button == MouseButton::Left {
                s.finish_text_drag(Some(e.position), cx);
            }
        });
        // 用窗口捕获阶段处理拖动：移出正文或在其它控件上松手也能结束。
        canvas(
            |_, _, _| (),
            move |_, _, w, _| {
                if let Some(painted) = painted {
                    painted.set(false);
                }
                w.on_mouse_event(move |e, phase, w, cx| {
                    if phase.capture() {
                        down(e, w, cx);
                    }
                });
                w.on_mouse_event(move |e, phase, w, cx| {
                    if phase.capture() {
                        moved(e, w, cx);
                    }
                });
                w.on_mouse_event(move |e, phase, w, cx| {
                    if phase.capture() {
                        up(e, w, cx);
                    }
                });
            },
        )
        .absolute()
    }

    fn finish_text_drag(&mut self, position: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        if let Some(selection) = self.text_selection.as_mut().filter(|s| s.dragging) {
            if let Some(position) = position.filter(|_| selection.painted.get()) {
                selection.end = text_index(&selection.layout.borrow(), position);
            }
            selection.dragging = false;
            // 单击也保留不可见的锚点，供 Shift+方向键开始选择。
            cx.notify();
        }
    }

    fn marked(
        &self,
        text: SharedString,
        sk: Skin,
        selection: Option<Range<usize>>,
        cx: &App,
    ) -> StyledText {
        let style = HighlightStyle {
            background_color: Some(
                if sk.text.l > 0.5 {
                    rgb(0x8a6d1f)
                } else {
                    rgb(0xffe08a)
                }
                .into(),
            ),
            color: Some(sk.text),
            ..Default::default()
        };
        let search = self.pattern.iter().flat_map(|r| r.find_iter(&text));
        let styled = StyledText::new(text.clone());
        // Linux 的 GPUI 每个 run 只传一个 family，主字体优先时已存在的单色字形不会回退。
        let emoji = emoji_highlights(&text, crate::skin::emoji_family(cx));
        let Some(selection) = selection else {
            return styled.with_highlights(combine_highlights(
                search.map(|m| (m.range(), style)),
                emoji,
            ));
        };
        let selected = HighlightStyle {
            background_color: Some(sk.link.opacity(0.35)),
            ..Default::default()
        };
        // 搜索命中与选区重叠时仅替换背景，保留原来的文字样式。
        let search = search.flat_map(|m| {
            let (start, end) = (m.start(), m.end());
            let a = selection.start.clamp(start, end);
            let b = selection.end.clamp(start, end);
            [
                (start..a, style),
                (
                    a..b,
                    HighlightStyle {
                        background_color: None,
                        ..style
                    },
                ),
                (b..end, style),
            ]
        });
        styled.with_highlights(combine_highlights(
            combine_highlights(search, [(selection.clone(), selected)]),
            emoji,
        ))
    }

    fn selectable_body(&self, m: &Value, body: &str, sk: Skin, cx: &Context<Self>) -> Div {
        let body = SharedString::from(body.to_owned());
        let selection = self.text_selection.as_ref().filter(|s| s.matches(m));
        let styled = self.marked(
            body.clone(),
            sk,
            selection.and_then(TextSelection::range),
            cx,
        );
        let layout = styled.layout().clone();
        let mut element = div().relative().child(styled);
        if self.selecting {
            return element;
        }
        if let Some(s) = selection {
            let (current, layout, painted) = (s.layout.clone(), layout.clone(), s.painted.clone());
            // 布局随滚动和换行改变；只把已绘制的新布局交给窗口拖动监听器。
            element = element.child(
                canvas(
                    |_, _, _| (),
                    move |_, _, w, _| {
                        // 行移出裁剪区时保留字节选区，不再用旧屏幕坐标更新端点。
                        painted.set(w.content_mask().bounds.intersects(&layout.bounds()));
                        *current.borrow_mut() = layout;
                    },
                )
                .absolute(),
            );
        }
        let row = text_row(m);
        element.cursor(CursorStyle::IBeam).on_mouse_down(
            MouseButton::Left,
            cx.listener(move |s, e: &MouseDownEvent, w, cx| {
                let anchor = text_index(&layout, e.position);
                s.text_selection = Some(TextSelection {
                    row,
                    body: body.clone(),
                    anchor,
                    end: anchor,
                    dragging: true,
                    vertical_goal: None,
                    layout: Rc::new(RefCell::new(layout.clone())),
                    painted: Rc::new(std::cell::Cell::new(true)),
                });
                w.focus(&s.text_focus);
                cx.notify();
            }),
        )
    }
    fn download(&self, key: String, pkt: u32, f: Value, cx: &mut Context<Self>) {
        let net = self.net.clone();
        self.job(
            async move {
                net::download_file_task(
                    &net,
                    &key,
                    pkt,
                    number(&f, "id") as u32,
                    &string(&f, "name"),
                    &string(&f, "rid"),
                    number(&f, "size"),
                    f["dir_entry"] == true,
                )
                .await
                .map(|_| ())
            },
            cx,
        )
    }
    fn open_file(&mut self, p: PathBuf, cx: &mut Context<Self>) {
        if media(&p)
            && !p
                .extension()
                .unwrap_or_default()
                .eq_ignore_ascii_case("webm")
        {
            let format = p
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if let Err(e) = crate::viewer::open(p, cx) {
                // 保留图片格式和失败原因，排查时不必提供本地文件路径。
                self.net
                    .st
                    .diag(&format!("viewer-open-failed format={format} error={e:?}"));
                self.error(e, cx)
            }
        } else {
            cx.open_with_system(&p)
        }
    }
    fn attachment(
        &self,
        m: &Value,
        f: &Value,
        j: usize,
        pkt: u32,
        sk: Skin,
        cx: &Context<Self>,
    ) -> AnyElement {
        let p = PathBuf::from(string(f, "path"));
        let fid = number(f, "id") as u32;
        // 元素 id 的稳定键：包号在低位之上、附件编号在低位，两者都稳定（不随列表重排变）
        let element_key = (pkt as usize) << 20 | (fid as usize & 0xfffff);
        let local = p.exists() && !p.as_os_str().is_empty();
        let out = m["dir"] == "out";
        let name = string(f, "name");
        let progress = self
            .progress
            .get(&(self.key.clone(), pkt, number(f, "id") as u32));
        if local && (out || f["state"] == "done") && media(&p) {
            let full = p.clone();
            // id 用「包号 + 附件编号」而不是列表序号：序号会随消息增删/重排变化，
            // 元素状态（GPUI 里含动画帧下标）就会串到别的图上（真机崩溃正是这么来的）
            return div()
                .id(("preview", element_key))
                .flex_none()
                .mt(px(6.))
                .max_w(px(266.))
                .rounded(px(6.))
                .when(
                    !p.starts_with(crate::emoji::emoji_dir(&self.net.st.data_dir)),
                    |d| d.bg(sk.card).p(px(3.)),
                )
                .cursor_pointer()
                .child(
                    crate::media::thumbnail(p)
                        .id(("image", element_key))
                        .rounded(px(4.))
                        .max_w(px(260.))
                        .max_h(px(200.))
                        .object_fit(ObjectFit::Contain),
                )
                .on_click(cx.listener(move |s, _, _, cx| s.open_file(full.clone(), cx)))
                .into_any_element();
        }
        let is_dir = f["dir_entry"] == true;
        let state = f["state"].as_str().unwrap_or_default();
        let key = self.key.clone();
        let action = |label: &'static str| {
            div()
                .id((label, j))
                .text_color(sk.link)
                .cursor_pointer()
                .hover(|d| d.underline())
                .child(tr(label))
        };
        let mut sub = h_flex()
            .flex_wrap()
            .gap(px(8.))
            .mt(px(2.))
            .text_size(px(11.5))
            .line_height(px(17.8))
            .text_color(sk.sub);
        if state == "imported" {
            sub = sub.child(div().text_color(sk.weak).child(tr("历史附件 · 仅文件名")));
        } else {
            if !is_dir {
                sub = sub.child(bytes(number(f, "size")));
            }
            if let Some(&(done, total)) = progress {
                sub = sub.child(if total == 0 {
                    bytes(done)
                } else {
                    format!("{}%", (done as f64 * 100. / total as f64).min(100.).round())
                });
                if total > 0 {
                    sub = sub.child(
                        div().w(px(90.)).h(px(4.)).rounded_full().bg(sk.line).child(
                            div()
                                .h_full()
                                .w(relative((done as f32 / total as f32).min(1.)))
                                .bg(sk.green),
                        ),
                    );
                }
            } else {
                let status = if out {
                    Some(if m["queued"] == true {
                        ("离线留言 · 对方上线后自动投递", sk.weak)
                    } else {
                        ("已发送", sk.green)
                    })
                } else {
                    match state {
                        "failed" => Some(("失败", sk.red)),
                        "done" if !local => Some(("本地文件已删除", sk.red)),
                        "done" => Some((
                            if f["enc"] == true {
                                "解密完成"
                            } else if is_dir {
                                "文件夹已保存"
                            } else {
                                "已保存"
                            },
                            sk.green,
                        )),
                        _ => None,
                    }
                };
                if let Some((label, color)) = status {
                    sub = sub.child(div().text_color(color).child(tr(label)));
                }
                if local && (out || matches!(state, "failed" | "done")) {
                    if !out {
                        let p = p.clone();
                        sub =
                            sub.child(action("打开").on_click(
                                cx.listener(move |s, _, _, cx| s.open_file(p.clone(), cx)),
                            ));
                    }
                    sub = sub
                        .child(action("所在文件夹").on_click(move |_, _, cx| cx.reveal_path(&p)));
                }
                if !out && matches!(state, "failed" | "done" | "pending") {
                    let f = f.clone();
                    sub = sub.child(
                        action(match state {
                            "failed" => "重试",
                            "done" => "重新下载",
                            _ => "下载",
                        })
                        .on_click(cx.listener(move |s, _, _, cx| {
                            s.download(key.clone(), pkt, f.clone(), cx)
                        })),
                    );
                }
            }
        }
        h_flex()
            .flex_none()
            .gap(px(8.))
            .mt(px(
                if j == 0 && m["text"].as_str().is_some_and(|s| !s.is_empty()) {
                    8.
                } else {
                    6.
                },
            ))
            .min_w(px(210.))
            .max_w_full()
            .px(px(10.))
            .py(px(7.))
            .rounded(px(6.))
            .border_1()
            .border_color(sk.line)
            .bg(if sk.text.l > 0.5 {
                rgba(0x1e1e1edb)
            } else {
                rgba(0xffffffd1)
            })
            .child(glyph(if is_dir { "folder" } else { "file" }, 26.).text_color(sk.sub))
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .max_w(px(220.))
                            .truncate()
                            .text_size(px(13.))
                            .line_height(px(20.15))
                            .child(self.marked(name.into(), sk, None, cx)),
                    )
                    .child(sub),
            )
            .into_any_element()
    }
    fn file_menu(
        menu: PopupMenu,
        view: WeakEntity<Self>,
        key: String,
        pkt: u32,
        f: Value,
        out: bool,
    ) -> PopupMenu {
        let p = PathBuf::from(string(&f, "path"));
        let mut menu = menu;
        if !p.as_os_str().is_empty() && p.exists() {
            let a = p.clone();
            menu = menu.item(menu_action("打开", view.clone(), move |s, _, cx| {
                s.open_file(a.clone(), cx)
            }));
            let a = p.clone();
            menu = menu.item(menu_action(
                "所在文件夹",
                view.clone(),
                move |_, _, cx| cx.reveal_path(&a),
            ));
            if p.is_file() {
                let a = p.clone();
                menu = menu.item(menu_action(
                    "另存附件",
                    view.clone(),
                    move |s, _, cx| {
                        let a = a.clone();
                        s.job(
                            async move {
                                let Some(dest) = rfd::AsyncFileDialog::new()
                                    .set_file_name(
                                        a.file_name().unwrap_or_default().to_string_lossy(),
                                    )
                                    .save_file()
                                    .await
                                else {
                                    return Ok(());
                                };
                                if a.canonicalize().ok() != dest.path().canonicalize().ok() {
                                    tokio::fs::copy(a, dest.path())
                                        .await
                                        .map_err(|e| e.to_string())?;
                                }
                                Ok(())
                            },
                            cx,
                        )
                    },
                ));
            }
            if media(&p) {
                menu = menu.item(menu_action(
                    "保存为表情",
                    view.clone(),
                    move |s, _, cx| {
                        let path = p.to_string_lossy().into_owned();
                        let st = s.net.st.clone();
                        s.job(
                            async move {
                                let r = crate::emoji::import_emoji(vec![path], &st).await?;
                                if let Some(reason) = r["skipped"][0]["reason"].as_str() {
                                    return Err(reason.into());
                                }
                                Ok(())
                            },
                            cx,
                        )
                    },
                ));
            }
        }
        if !out && f["state"] != "imported" {
            menu = menu.item(menu_action("重新下载", view, move |s, _, cx| {
                s.download(key.clone(), pkt, f.clone(), cx)
            }));
        }
        menu
    }
    pub(super) fn row(
        &self,
        ix: usize,
        m: &Value,
        sk: Skin,
        max_width: Pixels,
        cx: &Context<Self>,
    ) -> Div {
        let out = m["dir"] == "out";
        let pkt = number(m, "pkt") as u32;
        let key = self.key.clone();
        let secret = sealed(m);
        let picked = self.selecting && self.merged.contains(&(out, pkt));
        let (body, delayed) = split_delayed(if secret {
            ""
        } else {
            m["text"].as_str().unwrap_or("")
        });
        if m["recalled"] == true {
            let body = string(m, "text");
            return h_flex()
                .justify_center()
                .gap(px(5.))
                .mt(px(10.))
                .mb(px(14.))
                .text_size(px(12.))
                .text_color(sk.sub)
                .child(tr(if out {
                    "你撤回了一条消息"
                } else {
                    "对方撤回了一条消息"
                }))
                .when(out && m["kind"] == "text", |d| {
                    d.child(
                        Button::new(("reedit", ix))
                            .ghost()
                            .compact()
                            .text_color(sk.link)
                            .label(tr("重新编辑"))
                            .on_click(cx.listener(move |s, _, w, cx| {
                                s.drafts.entry(s.key.clone()).or_default().reply = None;
                                s.input.update(cx, |i, cx| i.set_value(body.clone(), w, cx));
                                cx.focus_view(&s.input, w);
                                cx.notify();
                            })),
                    )
                });
        }
        let name = if out {
            self.net.st.config().nickname
        } else {
            m["peer"]["nickname"]
                .as_str()
                .filter(|v| !v.is_empty())
                .or(m["peer"]["user"].as_str())
                .unwrap_or(&key)
                .into()
        };
        let seed = if out {
            "self"
        } else if key == BROADCAST {
            m["peer"]["ip"]
                .as_str()
                .filter(|ip| !ip.is_empty())
                .or(m["peer"]["key"].as_str())
                .unwrap_or("broadcast")
        } else {
            &key
        };
        let color = if out { sk.own } else { sk.peer };
        let mut bubble = v_flex()
            .relative()
            .flex_none()
            .max_w(max_width)
            .rounded(px(6.))
            .px(px(11.))
            .py(px(8.))
            .bg(color)
            .shadow(vec![BoxShadow {
                color: sk.tint,
                offset: point(px(0.), px(1.)),
                blur_radius: px(1.),
                spread_radius: px(0.),
            }])
            .text_size(px(14.))
            .line_height(px(21.7))
            .text_color(if out { sk.own_text } else { sk.text })
            .when(self.highlighted == Some((out, pkt)), |d| {
                d.border_1().border_color(sk.green)
            })
            .when(self.selecting && !secret, |d| {
                d.mt(px(18.)).child(
                    h_flex()
                        .absolute()
                        .top(px(-18.))
                        .left_0()
                        .right_0()
                        .h(px(18.))
                        .justify_center()
                        .child(
                            h_flex()
                                .size(px(18.))
                                .rounded_full()
                                .justify_center()
                                .border_1()
                                .border_color(if picked { sk.green } else { sk.border })
                                .when(picked, |d| {
                                    d.bg(sk.green)
                                        .text_color(white())
                                        .text_size(px(12.))
                                        .child("✓")
                                }),
                        ),
                )
            })
            .when(picked, |d| {
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(6.))
                        .border_2()
                        .border_color(sk.green),
                )
            })
            .child(tail(out, color));
        if secret {
            let locked = m["locked"] == true;
            bubble = bubble.child(
                h_flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .child("🔒")
                    .child(tr(if locked {
                        "密码保护的消息"
                    } else {
                        "封书：对方发来的保密消息"
                    }))
                    .child(
                        div()
                            .id(("unlock", ix))
                            .cursor_pointer()
                            .text_color(sk.link)
                            .child(tr("打开（开封）"))
                            .on_click(cx.listener(move |s, _, w, cx| {
                                if locked {
                                    s.unlock_pkt = Some(pkt);
                                    cx.focus_view(&s.password, w);
                                    cx.notify();
                                } else {
                                    let (n, k) = (s.net.clone(), s.key.clone());
                                    s.job(
                                        async move { net::unlock_message(&n, &k, pkt, None).await },
                                        cx,
                                    );
                                }
                            })),
                    ),
            );
        } else {
            if m["key_rotated"] == true {
                let last = self.messages[..ix]
                    .iter()
                    .rev()
                    .find(|v| {
                        v["dir"] == "out"
                            && v["recalled"] != true
                            && v["text"].as_str().is_some_and(|t| !t.is_empty())
                    })
                    .cloned();
                bubble = bubble
                    .child(tr("对方密钥已变更，请核对密钥指纹"))
                    .when_some(last, |b, prev| {
                        b.child(
                            Button::new(("resend", ix))
                                .ghost()
                                .compact()
                                .text_color(sk.link)
                                .label(tr("重发"))
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    let net = s.net.clone();
                                    let k = s.key.clone();
                                    let text = string(&prev, "text");
                                    let opts = net::MsgSendOpts {
                                        secret: prev["secret"] == true,
                                        password: prev["locked"] == true,
                                        clip_pos: None,
                                    };
                                    s.job(
                                        async move {
                                            net::send_message_multi_opts(
                                                &net,
                                                &k,
                                                &text,
                                                vec![],
                                                opts,
                                            )
                                            .await
                                            .map(|_| ())
                                        },
                                        cx,
                                    );
                                })),
                        )
                    });
            } else if !body.is_empty() {
                bubble = bubble.child(self.selectable_body(m, body, sk, cx));
            }
            let attachments = files(m);
            if attachments.iter().any(|f| {
                let path = PathBuf::from(string(f, "path"));
                !(media(&path) && path.exists() && (out || f["state"] == "done"))
            }) {
                // Measure wrapped file actions with the same width used to paint them.
                bubble = bubble.w(max_width.min(px(298.)));
            }
            for (j, f) in attachments.iter().enumerate() {
                bubble = bubble.child(self.attachment(m, f, j, pkt, sk, cx));
            }
        }
        // 放在气泡内容的末尾，让附件下方的状态行也共享气泡背景和内边距。
        let meta_color = if out {
            // 深色绿底需要更高的不透明度，避免小字发灰。
            sk.own_text
                .opacity(if cx.theme().is_dark() { 0.95 } else { 0.65 })
        } else {
            sk.sub
        };
        let stamp = local_time(m)
            .map(|t| t.format("%H:%M").to_string())
            .unwrap_or_default();
        let mut meta = h_flex()
            .justify_end()
            .items_center()
            .gap(px(5.))
            .mt(px(3.))
            .text_size(px(10.5))
            .line_height(px(12.))
            .text_color(meta_color);
        if m["secret"] == true || m["locked"] == true {
            meta = meta.child(format!("🔒 {}", tr("封书")));
        }
        if out && key != BROADCAST && m["rcpt"] == true && m["queued"] != true {
            let status = if m["read"] == true {
                "已读"
            } else if m["delivered"] == true {
                "已送达"
            } else {
                "未读"
            };
            meta = meta.child(tr(status));
        }
        bubble = bubble.child(meta.child(stamp).when(m["enc"] == true, |d| {
            d.child(glyph("lock-small", 10.).text_color(meta_color))
                .when(m["sig_ok"] == false, |d| {
                    d.child(div().text_color(sk.red).child("⚠"))
                })
        }));
        let mut col = v_flex()
            .min_w_0()
            .w(max_width)
            .when(out, |d| d.items_end())
            .when(!out, |d| d.items_start());
        if key == BROADCAST && !out {
            col = col.child(
                h_flex()
                    .gap(px(6.))
                    .mb(px(2.))
                    .text_size(px(12.))
                    .child(name.clone())
                    .child(div().text_color(sk.weak).child(string(&m["peer"], "ip"))),
            )
        }
        if secret || self.selecting {
            col = col.child(bubble)
        } else {
            let items = files(m).to_vec();
            let text = string(m, "text");
            let reply = (
                if out {
                    tr("我").to_string()
                } else {
                    name.clone()
                },
                quote(m),
            );
            let view = cx.weak_entity();
            let k = key.clone();
            let selected = self.text_selection.as_ref().filter(|s| s.matches(m));
            let selected_copy = selected
                .and_then(TextSelection::selected_text)
                .map(str::to_owned);
            if selected.is_some() {
                bubble = bubble.on_mouse_down_out(cx.listener(|s, e: &MouseDownEvent, _, cx| {
                    if e.button == MouseButton::Right {
                        s.clear_text_selection(cx);
                    }
                }));
            }
            col = col.child(bubble.context_menu(move |menu, w, cx| {
                let mut menu = menu.min_w(px(94.));
                let (label, copy) = if let Some(selected) = &selected_copy {
                    ("复制选中内容", selected.clone())
                } else if text.is_empty() {
                    (
                        "复制",
                        items
                            .iter()
                            .map(|f| string(f, "name"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                } else {
                    ("复制", text.clone())
                };
                if !copy.is_empty() {
                    menu = menu.item(menu_action(label, view.clone(), move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                    }));
                }
                if !reply.1.is_empty() {
                    let reply = reply.clone();
                    menu = menu.item(menu_action("回复", view.clone(), move |s, w, cx| {
                        s.drafts.entry(s.key.clone()).or_default().reply = Some(reply.clone());
                        cx.focus_view(&s.input, w);
                        cx.notify();
                    }));
                }
                let d = Draft {
                    text: text.clone(),
                    paths: items.iter().map(|f| string(f, "path")).collect(),
                    ..Default::default()
                };
                menu = menu.item(menu_action("转发", view.clone(), move |s, w, cx| {
                    if d.paths.iter().any(|p| !Path::new(p).exists()) {
                        s.error(tr("转发前请先下载附件").into(), cx);
                        return;
                    }
                    s.picker = Some(Recipients {
                        draft: d.clone(),
                        keys: vec![],
                        forward: true,
                    });
                    s.recipient_filter
                        .update(cx, |i, cx| i.set_value("", w, cx));
                    w.focus(&s.picker_focus);
                    cx.notify();
                }));
                if out && k != BROADCAST {
                    let k = k.clone();
                    menu = menu.item(menu_action("撤回", view.clone(), move |s, _, cx| {
                        let n = s.net.clone();
                        let k = k.clone();
                        s.job(async move { net::recall_message(&n, &k, pkt).await }, cx)
                    }));
                }
                menu = menu.item(menu_action("多选", view.clone(), move |s, _, cx| {
                    s.selecting = true;
                    s.merged.insert((out, pkt));
                    cx.notify();
                }));
                for f in &items {
                    let f = f.clone();
                    if items.len() == 1 {
                        menu =
                            Self::file_menu(menu.separator(), view.clone(), k.clone(), pkt, f, out)
                    } else {
                        let view = view.clone();
                        let k = k.clone();
                        menu = menu.submenu(string(&f, "name"), w, cx, move |sub, _, _| {
                            Self::file_menu(sub, view.clone(), k.clone(), pkt, f.clone(), out)
                        });
                    }
                }
                menu
            }));
        }
        let note = delayed
            .map(|time| {
                format!(
                    "{} {}",
                    tr("离线留言 · 原发送时间"),
                    if time.is_empty() { tr("未知") } else { time }
                )
            })
            .or_else(|| {
                (out && m["queued"] == true).then(|| tr("离线留言 · 对方上线后自动投递").to_owned())
            });
        if let Some(note) = note {
            col = col.child(
                div()
                    .mt(px(3.))
                    .text_size(px(11.))
                    .line_height(px(16.))
                    .text_color(sk.sub)
                    .child(note),
            );
        }
        h_flex()
            .relative()
            .items_start()
            .gap(px(10.))
            .mb(px(4.))
            .when(
                ix > 0 && key != BROADCAST && {
                    let prev = &self.messages[ix - 1];
                    prev["dir"] == m["dir"]
                        && prev["kind"] == m["kind"]
                        && number(m, "ts").saturating_sub(number(prev, "ts")) < 180
                        && local_time(prev).map(|t| t.date_naive())
                            == local_time(m).map(|t| t.date_naive())
                },
                |r| r.mt(px(-2.)),
            )
            .when(out, |d| d.flex_row_reverse())
            .child(avatar(&name, seed, 34.).mt(px(2.)))
            .child(div().id(("bubble", ix)).min_w_0().child(col))
            .when(self.selecting && !secret, |d| {
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .id(("select-message", ix))
                        .occlude()
                        .cursor_pointer()
                        .on_click(cx.listener(move |s, _, _, cx| {
                            if !s.merged.remove(&(out, pkt)) {
                                s.merged.insert((out, pkt));
                            }
                            cx.notify();
                        })),
                )
            })
    }
}
