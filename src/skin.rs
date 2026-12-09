//! 原客户端的配色、头像与线性图标；全部由 GPUI 绘制。
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    scroll::ScrollbarHandle,
    v_flex, ActiveTheme, Icon, Theme,
};
use std::borrow::Cow;

#[derive(rust_embed::RustEmbed)]
#[folder = "icons/ui/"]
struct Glyphs;
pub struct Assets;
impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        if let Some(name) = path.strip_prefix("oim/") {
            return Ok(Glyphs::get(name).map(|v| v.data));
        }
        gpui_component_assets::Assets.load(path)
    }
    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let mut files = gpui_component_assets::Assets.list(path)?;
        files.extend(
            Glyphs::iter()
                .map(|s| format!("oim/{s}"))
                .filter(|s| s.starts_with(path))
                .map(Into::into),
        );
        Ok(files)
    }
}
struct EmojiFamily(Option<&'static str>);
impl Global for EmojiFamily {}

pub fn emoji_family(cx: &App) -> Option<&'static str> {
    cx.try_global::<EmojiFamily>().and_then(|family| family.0)
}

/// 内置的彩色 emoji 字体（Noto Color Emoji，SIL OFL-1.1，见 assets/fonts/LICENSE-NotoColorEmoji.txt）。
///
/// 发行版默认不装 emoji 字体（Arch 连 noto-fonts-emoji 都不是硬依赖），靠系统回退会掉到
/// 单色符号字体或方块上；二进制里直接带一份，渲染结果就不取决于是谁装的系统。
const NOTO_EMOJI: &[u8] = include_bytes!("../assets/fonts/NotoColorEmoji.ttf");

/// 把内置字体注册进 GPUI 的字体系统（要在建窗口之前调用）。
pub fn install_emoji_font(cx: &mut App) {
    match cx
        .text_system()
        .add_fonts(vec![std::borrow::Cow::Borrowed(NOTO_EMOJI)])
    {
        Ok(()) => crate::oim_log!("[font] 内置 emoji 字体已注册（Noto Color Emoji）"),
        Err(e) => crate::oim_log!("[font] 内置 emoji 字体注册失败：{e}"),
    }
}

#[derive(Clone, Copy)]
pub struct Skin {
    pub rail: Hsla,
    pub list: Hsla,
    pub hover: Hsla,
    pub active: Hsla,
    pub chat: Hsla,
    pub card: Hsla,
    pub alt: Hsla,
    pub line: Hsla,
    pub border: Hsla,
    pub peer: Hsla,
    pub own: Hsla,
    pub own_text: Hsla,
    pub text: Hsla,
    pub sub: Hsla,
    pub weak: Hsla,
    pub green: Hsla,
    pub red: Hsla,
    pub link: Hsla,
    pub mask: Hsla,
    pub tint: Hsla,
    pub shadow_color: Hsla,
}
impl Skin {
    pub fn get(cx: &App) -> Self {
        Self::palette(cx.theme().is_dark())
    }
    fn palette(dark: bool) -> Self {
        let c = |light, night| Hsla::from(rgb(if dark { night } else { light }));
        Self {
            rail: c(0xededed, 0x2b2b2b),
            list: c(0xf2f2f2, 0x262626),
            hover: c(0xe8e8e8, 0x303030),
            active: c(0xd5d5d5, 0x3a3a3a),
            chat: c(0xf5f5f5, 0x1e1e1e),
            card: c(0xffffff, 0x2d2d2d),
            alt: c(0xfafafa, 0x343434),
            line: c(0xdcdcdc, 0x3a3a3a),
            border: c(0xd9d9d9, 0x4a4a4a),
            peer: c(0xffffff, 0x2f2f2f),
            own: c(0x95ec69, 0x3e7a3a),
            own_text: c(0x191919, 0xeaeaea),
            text: c(0x191919, 0xe6e6e6),
            sub: c(0x8a8a8a, 0x9a9a9a),
            weak: c(0xb5b5b5, 0x767676),
            green: c(0x07c160, 0x2aa76a),
            red: c(0xfa5151, 0xf06a6a),
            link: c(0x576b95, 0x8ab0e8),
            mask: rgba(if dark { 0x0000008c } else { 0x00000059 }).into(),
            shadow_color: rgba(if dark { 0x00000099 } else { 0x00000040 }).into(),
            tint: rgba(if dark { 0xffffff0d } else { 0x00000008 }).into(),
        }
    }
    pub fn apply(cx: &mut App) {
        let s = Self::get(cx);
        let fonts = cx.text_system().all_font_names();
        if !cx.has_global::<EmojiFamily>() {
            // 候选按「彩色优先、单色兜底」排列：发行版不一定装 Noto Color Emoji
            // （Arch 默认就没有，是用户自己装的），有的装的是 Twemoji/JoyPixels；
            // 全都装不到时退回 Noto Emoji（单色，至少字形是 emoji 而不是豆腐块）。
            let candidates: &[&'static str] = if cfg!(target_os = "windows") {
                &["Segoe UI Emoji"]
            } else if cfg!(target_os = "macos") {
                &["Apple Color Emoji"]
            } else {
                &[
                    "Noto Color Emoji",
                    "Twemoji Mozilla",
                    "JoyPixels",
                    "EmojiOne Color",
                    "OpenMoji Color",
                    "Noto Emoji",
                ]
            };
            let family = candidates
                .iter()
                .copied()
                .find(|family| fonts.iter().any(|name| name == *family));
            match family {
                Some(family) => crate::oim_log!("[font] emoji 字体：{family}"),
                None => crate::oim_log!(
                    "[font] 没找到 emoji 字体（试过 {:?}），emoji 交给系统回退，可能显示为单色或方块",
                    candidates
                ),
            }
            // 未安装时保留系统回退，不强制指定不存在的 family（指定不存在的 family 会 panic）。
            cx.set_global(EmojiFamily(family));
        }
        let families = if cfg!(target_os = "linux") {
            [
                "Noto Sans CJK SC",
                "Microsoft YaHei",
                "PingFang SC",
                "Hiragino Sans GB",
                "Segoe UI",
            ]
        } else {
            [
                "Segoe UI",
                "Microsoft YaHei",
                "PingFang SC",
                "Hiragino Sans GB",
                "Noto Sans CJK SC",
            ]
        };
        let face = families
            .into_iter()
            .find(|f| fonts.iter().any(|name| name == f));
        let mono = [
            "SF Mono",
            "Menlo",
            "Consolas",
            "DejaVu Sans Mono",
            "Liberation Mono",
        ]
        .into_iter()
        .find(|f| fonts.iter().any(|n| n == f));
        let t = Theme::global_mut(cx);
        if let Some(mono) = mono {
            t.mono_font_family = mono.into();
        }
        if !cfg!(target_os = "macos") {
            if let Some(face) = face {
                t.font_family = face.into();
            }
        }
        t.shadow = false;
        t.scrollbar_show = gpui_component::scroll::ScrollbarShow::Always;
        t.scrollbar_thumb = if t.is_dark() {
            rgba(0xffffff38)
        } else {
            rgba(0x0000002e)
        }
        .into();
        t.scrollbar_thumb_hover = if t.is_dark() {
            rgba(0xffffff5c)
        } else {
            rgba(0x0000004d)
        }
        .into();
        t.scrollbar = transparent_black();
        t.radius = px(8.);
        t.font_size = px(14.);
        t.background = s.card;
        t.foreground = s.text;
        t.primary = s.green;
        t.primary_hover = s.green.opacity(0.88);
        t.primary_active = s.green;
        t.primary_foreground = rgb(0xffffff).into();
        t.secondary = s.alt;
        t.secondary_foreground = s.text;
        t.secondary_hover = s.hover;
        t.secondary_active = s.active;
        t.border = s.border;
        t.input = s.border;
        t.ring = s.green;
        t.muted = s.alt;
        t.muted_foreground = s.weak;
        t.popover = s.card;
        t.popover_foreground = s.text;
        t.title_bar = s.rail;
        t.title_bar_border = s.line;
        t.switch = s.border;
        t.switch_thumb = rgb(0xffffff).into();
        t.list_hover = s.hover;
        t.list_active = s.active;
        t.danger = s.red;
        t.link = s.link;
    }
    pub fn shadow(self, y: f32, blur: f32) -> Vec<BoxShadow> {
        vec![BoxShadow {
            color: self.shadow_color,
            offset: point(px(0.), px(y)),
            blur_radius: px(blur * 0.5),
            spread_radius: px(0.),
        }]
    }
    pub fn button(self, id: &'static str, label: impl Into<SharedString>, primary: bool) -> Button {
        Button::new(id)
            .ghost()
            .h(px(31.))
            .rounded(px(4.))
            .px(px(if primary { 21. } else { 20. }))
            .bg(if primary { self.green } else { self.alt })
            .when(!primary, |b| b.border_1().border_color(self.border))
            .text_color(if primary { white() } else { self.text })
            .child(
                div()
                    .text_color(if primary { white() } else { self.text })
                    .text_size(px(13.))
                    .line_height(px(19.))
                    .child(label.into()),
            )
    }
    pub fn modal(self, width: f32, height: Pixels) -> Div {
        v_flex()
            .w(px(width))
            .h(height)
            .max_w_full()
            .max_h_full()
            .overflow_hidden()
            .rounded(px(10.))
            .bg(self.card)
            .shadow(self.shadow(12., 40.))
            .text_color(self.text)
    }
    pub fn overlay(self) -> Div {
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(self.mask)
            .p(px(24.))
    }
    pub fn heading(self, title: &'static str) -> Div {
        h_flex()
            .h(px(44.))
            .flex_shrink_0()
            .px(px(16.))
            .border_b_1()
            .border_color(self.line)
            .child(div().flex_1().font_weight(FontWeight::BOLD).child(title))
    }
}
/// Only app content is modal. The window manager controls must remain usable.
pub fn backdrop() -> Div {
    div().absolute().inset_0().top(px(34.)).occlude()
}
/// Windows delegates hit testing to the OS (snap layouts); only Linux needs click handlers.
pub fn titlebar(
    sk: Skin,
    w: &Window,
    close: impl Fn(&mut Window) + Clone + 'static,
    minimize: impl Fn(&mut Window) + Clone + 'static,
) -> AnyElement {
    let brand = h_flex()
        .gap(px(6.))
        .child(
            div()
                .size(px(14.))
                .rounded(px(4.))
                .bg(linear_gradient(
                    135.,
                    linear_color_stop(rgb(0x2fd06e), 0.),
                    linear_color_stop(sk.green, 1.),
                ))
                .border_1()
                .border_color(rgba(0xffffff40)),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(sk.sub)
                .child(concat!("Open IPMsg v", env!("CARGO_PKG_VERSION"))),
        );
    if cfg!(target_os = "macos") {
        return gpui_component::TitleBar::new()
            .child(brand)
            .into_any_element();
    }
    let mut bar = h_flex()
        .h(px(34.))
        .flex_none()
        .bg(sk.rail)
        .border_b_1()
        .border_color(sk.line)
        .child(
            h_flex()
                .id("title-drag")
                .h_full()
                .flex_1()
                .pl(px(12.))
                .window_control_area(WindowControlArea::Drag)
                .when(cfg!(target_os = "linux"), |d| {
                    d.on_mouse_down(MouseButton::Left, |e, w, _| {
                        if e.click_count == 2 {
                            w.zoom_window();
                            w.refresh();
                        } else {
                            w.start_window_move()
                        }
                    })
                    .on_mouse_down(MouseButton::Right, |e, w, _| w.show_window_menu(e.position))
                })
                .child(brand),
        );
    for (id, area, label) in [
        ("window-min", WindowControlArea::Min, "最小化"),
        (
            if w.is_maximized() {
                "window-restore"
            } else {
                "window-max"
            },
            WindowControlArea::Max,
            "最大化 / 还原",
        ),
        ("window-close", WindowControlArea::Close, "关闭窗口"),
    ] {
        let close = close.clone();
        let minimize = minimize.clone();
        bar = bar.child(
            h_flex()
                .id(if area == WindowControlArea::Max {
                    "window-zoom"
                } else {
                    id
                })
                .h_full()
                .w(px(44.))
                .justify_center()
                .child(glyph(id, 10.))
                .hover(move |d| {
                    if id == "window-close" {
                        d.bg(sk.red).text_color(white())
                    } else {
                        d.bg(sk.hover)
                    }
                })
                .tooltip(move |w, cx| {
                    gpui_component::tooltip::Tooltip::new(crate::locale::tr(label)).build(w, cx)
                })
                .when(cfg!(windows), |d| d.window_control_area(area))
                .when(!cfg!(windows), |d| {
                    d.on_click(move |_, w, _| match id {
                        "window-min" => minimize(w),
                        "window-close" => close(w),
                        _ => {
                            w.zoom_window();
                            w.refresh();
                        }
                    })
                }),
        );
    }
    bar.into_any_element()
}
/// Use the GPUI prompt focus boundary (including focus restoration) with the original dialog skin.
pub fn install_prompts(cx: &mut App) {
    cx.set_prompt_builder(|level, message, detail, buttons, handle, w, cx| {
        let view = cx.new(|cx| Confirm {
            text: [Some(message), detail]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("\n"),
            buttons: buttons.to_vec(),
            danger: !matches!(level, PromptLevel::Info),
            focus: cx.focus_handle(),
        });
        handle.with_view(view, w, cx)
    });
}
struct Confirm {
    text: String,
    buttons: Vec<PromptButton>,
    danger: bool,
    focus: FocusHandle,
}
impl Focusable for Confirm {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl EventEmitter<PromptResponse> for Confirm {}
impl Render for Confirm {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let sk = Skin::get(cx);
        let cancel = self
            .buttons
            .iter()
            .position(|a| matches!(a, PromptButton::Cancel(_)));
        let ok = self
            .buttons
            .iter()
            .position(|a| matches!(a, PromptButton::Ok(_)));
        let mut actions = h_flex().justify_end().gap(px(8.));
        for (i, b) in self.buttons.iter().enumerate() {
            let primary = ok == Some(i);
            actions = actions.child(
                sk.button(
                    if primary {
                        "confirm-ok"
                    } else {
                        "confirm-cancel"
                    },
                    b.label().clone(),
                    primary,
                )
                .when(primary && self.danger, |b| b.bg(sk.red))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(PromptResponse(i)))),
            );
        }
        sk.overlay()
            .w(w.viewport_size().width)
            .h(w.viewport_size().height)
            .track_focus(&self.focus)
            .font_family(cx.theme().font_family.clone())
            .on_key_down(cx.listener(move |_, e: &KeyDownEvent, w, cx| {
                let target = match e.keystroke.key.as_str() {
                    "escape" => cancel,
                    "enter" if !e.is_held => ok,
                    _ => None,
                };
                if let Some(i) = target {
                    cx.emit(PromptResponse(i));
                    cx.stop_propagation();
                    w.prevent_default();
                }
            }))
            .child(backdrop().on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, _, cx| {
                    if let Some(i) = cancel {
                        cx.emit(PromptResponse(i));
                    }
                }),
            ))
            .child(
                v_flex()
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .w(px(360.))
                    .max_w_full()
                    .bg(sk.card)
                    .rounded(px(10.))
                    .shadow(sk.shadow(12., 40.))
                    .px(px(18.))
                    .pt(px(18.))
                    .pb(px(14.))
                    .gap(px(12.))
                    .text_color(sk.text)
                    .child(
                        div()
                            .text_size(px(13.5))
                            .line_height(px(21.6))
                            .child(self.text.clone()),
                    )
                    .child(actions),
            )
    }
}
pub fn glyph(name: &str, size: f32) -> Icon {
    Icon::default()
        .path(format!("oim/{name}.svg"))
        .size(px(size))
}
pub fn tool(name: &'static str, label: &'static str, s: Skin) -> Button {
    Button::new(name)
        .ghost()
        .child(glyph(
            name,
            match name {
                "gear" => 22.,
                "refresh" | "trash" => 15.,
                _ => 18.,
            },
        ))
        .tooltip(label)
        .rounded(px(6.))
        .w(px(30.))
        .h(px(30.))
        .p_0()
        .text_color(s.sub)
}
/// A 6px thumb flush with the scrolling surface. Keep the hit test and the paint
/// on the same bounds, including the last pixel when dragged to the bottom.
pub fn thumb<H: ScrollbarHandle + Clone>(handle: &H) -> impl IntoElement {
    let handle = handle.clone();
    let pre = handle.clone();
    canvas(
        move |b, w, _| {
            (pre.content_size().height > b.size.height && b.size.height > px(1.))
                .then(|| w.insert_hitbox(b, HitboxBehavior::Normal))
        },
        move |b, hit, w, cx| {
            let Some(hit) = hit else { return };
            let h = b.size.height;
            let max = handle.content_size().height - h;
            if max <= px(0.) {
                return;
            }
            let length = (h * (h / (h + max))).max(px(12.)).min(h);
            let range = h - length;
            if range <= px(0.) {
                return;
            }
            let top = b.top() + range * (-handle.offset().y / max).clamp(0., 1.);
            let thumb = Bounds::new(point(b.left(), top), size(b.size.width, length));
            let theme = cx.theme();
            w.paint_quad(
                fill(
                    thumb,
                    if hit.is_hovered(w) {
                        theme.scrollbar_thumb_hover
                    } else {
                        theme.scrollbar_thumb
                    },
                )
                .corner_radii(px(3.)),
            );
            let drag = w.use_keyed_state("thumb-drag", cx, |_, _| None::<Pixels>);
            let set = move |handle: &H, y: Pixels, offset: Pixels| {
                handle.set_offset(point(
                    handle.offset().x,
                    -max * ((y - offset - b.top()) / range).clamp(0., 1.),
                ));
            };
            let view = w.current_view();
            let h1 = handle.clone();
            let d1 = drag.clone();
            let id = hit.id;
            w.on_mouse_event(move |e: &MouseDownEvent, phase, w, cx| {
                if phase.bubble() && id.is_hovered(w) && e.button == MouseButton::Left {
                    let grab = if thumb.contains(&e.position) {
                        e.position.y - top
                    } else {
                        length * 0.5
                    };
                    d1.update(cx, |d, _| *d = Some(grab));
                    h1.start_drag();
                    set(&h1, e.position.y, grab);
                    cx.notify(view);
                    cx.stop_propagation();
                }
            });
            let d2 = drag.clone();
            let h2 = handle.clone();
            w.on_mouse_event(move |e: &MouseMoveEvent, _, _, cx| {
                if let Some(grab) = *d2.read(cx) {
                    if e.dragging() {
                        set(&h2, e.position.y, grab);
                        cx.notify(view);
                        cx.stop_propagation();
                    }
                }
            });
            w.on_mouse_event(move |e: &MouseUpEvent, _, _, cx| {
                if e.button == MouseButton::Left && drag.read(cx).is_some() {
                    drag.update(cx, |d, _| *d = None);
                    handle.end_drag();
                    cx.notify(view);
                }
            });
        },
    )
    .absolute()
    .top_0()
    .bottom_0()
    .right_0()
    .w(px(6.))
}
pub fn menu_action<T: 'static>(
    label: &'static str,
    view: WeakEntity<T>,
    f: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> gpui_component::menu::PopupMenuItem {
    gpui_component::menu::PopupMenuItem::element(move |_, _| {
        h_flex()
            .h(px(30.))
            .px(px(2.))
            .text_size(px(13.))
            .child(crate::locale::tr(label))
    })
    .on_click(move |_, w, cx| {
        view.update(cx, |s, cx| f(s, w, cx)).ok();
    })
}
fn avatar_color(seed: &str) -> u32 {
    const PALETTE: [u32; 10] = [
        0x7bb083, 0xe6a23c, 0x8f9dde, 0xd98bab, 0x67b5b5, 0xb58cd9, 0xc98a7a, 0x7fa650, 0x5f9ea8,
        0xa68a78,
    ];
    let hash = seed
        .encode_utf16()
        .fold(0u32, |h, c| h.wrapping_mul(31).wrapping_add(c.into()));
    PALETTE[hash as usize % 10]
}
pub fn avatar(name: &str, seed: &str, size: f32) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded(px((size * 0.1).max(4.)))
        .bg(rgb(avatar_color(seed)))
        .text_color(rgb(0xffffff))
        .text_size(px(size * 0.42))
        .font_weight(FontWeight::BOLD)
        .child(
            name.trim()
                .chars()
                .next()
                .unwrap_or('?')
                .to_ascii_uppercase()
                .to_string(),
        )
}
#[cfg(test)]
mod tests {
    #[test]
    fn legacy_colors() {
        use super::*;
        assert_eq!(avatar_color("A"), 0xb58cd9);
        assert_eq!(Skin::palette(false).own, Hsla::from(rgb(0x95ec69)));
        assert_eq!(Skin::palette(true).chat, Hsla::from(rgb(0x1e1e1e)));
    }
}
