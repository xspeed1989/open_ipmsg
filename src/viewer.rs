use crate::{locale::tr, skin::menu_action};
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    menu::ContextMenuExt,
    v_flex, InteractiveElementExt, Root, TitleBar,
};
use std::{io::Cursor, path::PathBuf, sync::Arc};

pub fn open(path: PathBuf, cx: &mut App) -> Result<(), String> {
    let size = image::image_dimensions(&path).map_err(|e| e.to_string())?;
    if u64::from(size.0) * u64::from(size.1) > 32_000_000 {
        return Err(tr("图片过大").into());
    }
    let title: SharedString = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
        .into();
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::centered(gpui::size(px(1000.), px(720.)), cx)),
            window_min_size: Some(gpui::size(px(360.), px(280.))),
            titlebar: Some(TitlebarOptions {
                title: Some(title.clone()),
                ..TitleBar::title_bar_options()
            }),
            window_decorations: Some(WindowDecorations::Client),
            ..Default::default()
        },
        move |w, cx| {
            let viewer = cx.new(|cx| {
                let focus = cx.focus_handle();
                focus.focus(w);
                Viewer {
                    path,
                    title,
                    size,
                    zoom: None,
                    pan: Default::default(),
                    drag: None,
                    turns: 0,
                    rotated: None,
                    focus,
                    status: String::new(),
                }
            });
            cx.new(|cx| Root::new(viewer, w, cx))
        },
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}
struct Viewer {
    path: PathBuf,
    title: SharedString,
    size: (u32, u32),
    zoom: Option<f32>,
    pan: Point<Pixels>,
    drag: Option<Point<Pixels>>,
    turns: u8,
    rotated: Option<Arc<Image>>,
    focus: FocusHandle,
    status: String,
}
impl Viewer {
    fn rotate(&mut self) -> Result<(), image::ImageError> {
        let next = (self.turns + 1) % 4;
        self.rotated = if next == 0 {
            None
        } else {
            let orig = image::open(&self.path)?;
            let raster = match next {
                1 => orig.rotate90(),
                2 => orig.rotate180(),
                _ => orig.rotate270(),
            };
            let mut out = Cursor::new(Vec::new());
            raster.write_to(&mut out, image::ImageFormat::Png)?;
            Some(Arc::new(Image::from_bytes(
                ImageFormat::Png,
                out.into_inner(),
            )))
        };
        self.turns = next;
        Ok(())
    }
    fn action(&mut self, i: usize, fit: f32, w: &mut Window, cx: &mut Context<Self>) {
        let scale = self.zoom.unwrap_or(fit);
        match i {
            0 | 1 => {
                let z = (scale * if i == 0 { 1. / 1.2 } else { 1.2 }).clamp(fit * 0.1, 16.);
                self.zoom = Some(z);
            }
            2 => {
                self.zoom = if self.zoom.is_some() || fit >= 1. {
                    None
                } else {
                    Some(1.)
                };
                self.pan = Default::default();
            }
            3 => {
                if let Err(e) = self.rotate() {
                    self.status = e.to_string()
                }
            }
            4 => cx.reveal_path(&self.path),
            5 => {
                w.remove_window();
                return;
            }
            _ => {
                self.zoom = None;
                self.pan = Default::default();
            }
        }
        cx.notify();
    }
    fn save_as(&self, w: &mut Window, cx: &mut Context<Self>) {
        let path = self.path.clone();
        cx.spawn_in(w, async move |view, cx| {
            let Some(dest) = rfd::AsyncFileDialog::new()
                .set_file_name(path.file_name().unwrap_or_default().to_string_lossy())
                .save_file()
                .await
            else {
                return;
            };
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    view.update(cx, |s, cx| {
                        s.status = e.to_string();
                        cx.notify()
                    })
                    .ok();
                    return;
                }
            };
            if let Err(e) = dest.write(&bytes).await {
                view.update(cx, |s, cx| {
                    s.status = e.to_string();
                    cx.notify()
                })
                .ok();
            }
        })
        .detach();
    }
}
impl Render for Viewer {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (x, y) = if self.turns % 2 == 0 {
            self.size
        } else {
            (self.size.1, self.size.0)
        };
        let size = w.viewport_size();
        let height = (size.height - px(38.)).max(px(1.));
        let fit = (f32::from(size.width) / x as f32)
            .min(f32::from(height) / y as f32)
            .min(1.)
            .max(0.0001);
        let scale = self.zoom.unwrap_or(fit);
        let pic_w = px(x as f32 * scale);
        let pic_h = px(y as f32 * scale);
        let pic = self
            .rotated
            .clone()
            .map(img)
            .unwrap_or_else(|| img(self.path.clone()));
        let mut bar = h_flex()
            .flex_none()
            .h(px(38.))
            .pl(px(if cfg!(target_os = "macos") { 78. } else { 12. }))
            .pr(px(6.))
            .gap(px(2.))
            .text_color(rgb(0xbbbbbb))
            .bg(rgb(0x262626))
            .border_b_1()
            .border_color(rgb(0x000000))
            .child(
                div()
                    .id("title")
                    .h_full()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .window_control_area(WindowControlArea::Drag)
                    .on_mouse_down(MouseButton::Left, |e, w, _| {
                        if e.click_count == 2 {
                            w.zoom_window()
                        } else {
                            w.start_window_move()
                        }
                    })
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.5))
                            .child(self.title.clone()),
                    ),
            );
        for (i, (label, tip)) in [
            ("－", "缩小"),
            ("＋", "放大"),
            (
                if self.zoom.is_some() {
                    tr("适应")
                } else {
                    "1:1"
                },
                "适应窗口 / 原始大小",
            ),
            ("⟳", "旋转"),
            ("📂", "所在文件夹"),
            ("✕", "关闭查看器"),
        ]
        .into_iter()
        .enumerate()
        {
            if i == 2 {
                bar = bar.child(
                    div()
                        .min_w(px(40.))
                        .text_right()
                        .text_size(px(11.5))
                        .text_color(rgb(0x888888))
                        .child(format!("{:.0}%", scale * 100.)),
                );
            }
            bar = bar.child(
                Button::new(("viewer", i))
                    .ghost()
                    .label(label)
                    .tooltip(tr(tip))
                    .w(px(30.))
                    .h(px(26.))
                    .p_0()
                    .text_size(px(13.))
                    .text_color(rgb(0xbbbbbb))
                    .on_click(cx.listener(move |s, _, w, cx| s.action(i, fit, w, cx))),
            );
        }
        let view = cx.weak_entity();
        let stage = div()
            .id("image-stage")
            .relative()
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .cursor(if self.drag.is_some() {
                CursorStyle::ClosedHand
            } else if self.zoom.is_some() {
                CursorStyle::OpenHand
            } else {
                CursorStyle::PointingHand
            })
            .child(
                pic.id("viewer-image")
                    .absolute()
                    .left((size.width - pic_w) * 0.5 + self.pan.x)
                    .top((height - pic_h) * 0.5 + self.pan.y)
                    .w(pic_w)
                    .h(pic_h),
            )
            .on_double_click(cx.listener(move |s, _, w, cx| s.action(2, fit, w, cx)))
            .on_scroll_wheel(cx.listener(move |s, e: &ScrollWheelEvent, w, cx| {
                let dy = e.delta.pixel_delta(px(16.)).y;
                if dy != px(0.) {
                    s.action(usize::from(dy > px(0.)), fit, w, cx)
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|s, e: &MouseDownEvent, _, cx| {
                    if s.zoom.is_some() {
                        s.drag = Some(e.position - s.pan);
                        cx.notify()
                    }
                }),
            )
            .on_mouse_move(cx.listener(|s, e: &MouseMoveEvent, _, cx| {
                if let Some(origin) = s.drag {
                    if e.pressed_button == Some(MouseButton::Left) {
                        s.pan = e.position - origin;
                    } else {
                        s.drag = None;
                    }
                    cx.notify()
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|s, _, _, cx| {
                    s.drag = None;
                    cx.notify()
                }),
            )
            .context_menu(move |menu, _, _| {
                menu.item(menu_action("另存为", view.clone(), |s, w, cx| {
                    s.save_as(w, cx)
                }))
                .item(menu_action(
                    "所在文件夹",
                    view.clone(),
                    |s, _, cx| cx.reveal_path(&s.path),
                ))
            });
        v_flex()
            .size_full()
            .bg(rgb(0x1c1c1c))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(move |s, e: &KeyDownEvent, w, cx| {
                let k = &e.keystroke;
                let i = match k.key.as_str() {
                    "escape" => 5,
                    "w" if k.modifiers.control || k.modifiers.platform => 5,
                    "=" | "+" => 1,
                    "-" => 0,
                    "0" => 6,
                    "r" => 3,
                    _ => return,
                };
                s.action(i, fit, w, cx)
            }))
            .child(bar)
            .child(div().flex_1().min_h_0().child(stage))
            .when(!self.status.is_empty(), |d| {
                d.child(div().text_color(rgb(0xffffff)).child(self.status.clone()))
            })
    }
}
