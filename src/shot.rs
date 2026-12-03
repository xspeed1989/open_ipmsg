use crate::{
    annotation::{texture, Brush, Raster, COLORS, TOOLS},
    capture,
    chat::Chat,
    locale::tr,
    skin::glyph,
    state::BROADCAST_SESSION_KEY,
};
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    Disableable, Root,
};
use std::{
    cell::RefCell,
    io::{self, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tiny_skia::{IntRect, Pixmap};
use tokio::runtime::Handle;

static BUSY: AtomicBool = AtomicBool::new(false);
#[derive(Default)]
struct Session(RefCell<Vec<AnyWindowHandle>>);
impl Session {
    fn close(&self, w: &mut Window, cx: &mut App) {
        let others = self.0.take();
        let current = w.window_handle();
        w.remove_window();
        cx.defer(move |cx| {
            for window in others.into_iter().filter(|h| *h != current) {
                let _ = window.update(cx, |_, w, _| w.remove_window());
            }
        });
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}
fn capture_target(key: String, visible: bool) -> Option<String> {
    (visible && !key.is_empty() && key != BROADCAST_SESSION_KEY).then_some(key)
}

pub fn start(owner: WeakEntity<Chat>, key: String, rt: Handle, w: &mut Window, cx: &mut App) {
    if BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    // Snapshot before the screenshot overlay takes focus.
    let target = capture_target(key, w.is_window_visible());
    let session = Rc::new(Session::default());
    let mut displays = cx.displays();
    #[cfg(target_os = "linux")]
    let wayland = gpui::guess_compositor() == "Wayland";
    #[cfg(not(target_os = "linux"))]
    let wayland = false;
    if let Some(focused) = w.display(cx) {
        displays.sort_by_key(|d| d.id() == focused.id());
    }
    let task = rt.spawn_blocking(|| {
        let c = capture::capture_png(Duration::from_secs(15)).map_err(|e| e.message())?;
        Pixmap::decode_png(&c.png).map_err(|e| e.to_string())
    });
    w.spawn(cx, async move |cx| {
        let result = task.await.map_err(|e| e.to_string()).and_then(|p| p);
        let _ = cx.update(|_, cx| {
            let res = result.and_then(|pixels| {
                let desktop = displays.iter().map(|d| d.bounds()).reduce(|a, b| {
                    Bounds::from_corners(
                        point(a.left().min(b.left()), a.top().min(b.top())),
                        point(a.right().max(b.right()), a.bottom().max(b.bottom())),
                    )
                });
                let mut overlays = Vec::new();
                if let Some(desktop) = desktop.filter(|_| wayland && displays.len() > 1) {
                    for d in &displays {
                        let slice =
                            monitor_slice(d.bounds(), desktop, pixels.width(), pixels.height())
                                .and_then(|r| pixels.clone_rect(r))
                                .ok_or_else(|| tr("无有效选区").to_string())?;
                        overlays.push((
                            Some(WindowBounds::Fullscreen(d.bounds())),
                            Some(d.id()),
                            slice,
                        ));
                    }
                } else {
                    let bounds = desktop.map(|b| {
                        if wayland || displays.len() == 1 {
                            WindowBounds::Fullscreen(b)
                        } else {
                            WindowBounds::Windowed(b)
                        }
                    });
                    overlays.push((bounds, displays.last().map(|d| d.id()), pixels));
                }
                for (window_bounds, display_id, pixels) in overlays {
                    let (session, owner, target) = (session.clone(), owner.clone(), target.clone());
                    let windows = session.clone();
                    let result = cx.open_window(
                        WindowOptions {
                            window_bounds,
                            display_id,
                            kind: if wayland {
                                WindowKind::Floating
                            } else {
                                WindowKind::Normal
                            },
                            is_resizable: !wayland,
                            window_decorations: Some(WindowDecorations::Client),
                            titlebar: None,
                            ..Default::default()
                        },
                        move |w, cx| {
                            let on_close = session.clone();
                            w.on_window_should_close(cx, move |w, cx| {
                                on_close.close(w, cx);
                                false
                            });
                            let editor = cx.new(|cx| {
                                let focus = cx.focus_handle();
                                focus.focus(w);
                                Crop {
                                    session,
                                    raster: Raster::new(pixels),
                                    owner,
                                    target,
                                    focus,
                                    sel: None,
                                    drag: None,
                                    brush: Default::default(),
                                    points: vec![],
                                    patch: None,
                                    text_at: None,
                                    text: cx.new(|cx| {
                                        InputState::new(w, cx).placeholder(tr("标注文字"))
                                    }),
                                    status: String::new(),
                                    saved: None,
                                }
                            });
                            cx.new(|cx| Root::new(editor, w, cx))
                        },
                    );
                    match result {
                        Ok(handle) => windows.0.borrow_mut().push(handle.into()),
                        Err(e) => {
                            for window in windows.0.take() {
                                let _ = window.update(cx, |_, w, _| w.remove_window());
                            }
                            return Err(e.to_string());
                        }
                    }
                }
                Ok(())
            });
            if let Err(e) = res {
                owner.update(cx, |s, cx| s.error(e, cx)).ok();
            }
        });
    })
    .detach();
}

fn monitor_slice(
    mon: Bounds<Pixels>,
    desktop: Bounds<Pixels>,
    width: u32,
    height: u32,
) -> Option<IntRect> {
    let x = |p| {
        (f32::from(p - desktop.left()) * width as f32 / f32::from(desktop.size.width)).round()
            as i32
    };
    let y = |p| {
        (f32::from(p - desktop.top()) * height as f32 / f32::from(desktop.size.height)).round()
            as i32
    };
    IntRect::from_ltrb(
        x(mon.left()).max(0),
        y(mon.top()).max(0),
        x(mon.right()).min(width as i32),
        y(mon.bottom()).min(height as i32),
    )
}
#[derive(Clone, Copy)]
enum Drag {
    New(Point<Pixels>),
    Move(Bounds<Pixels>, Point<Pixels>),
    Resize(Bounds<Pixels>, i8, i8),
    Draw,
}
struct Crop {
    session: Rc<Session>,
    raster: Raster,
    owner: WeakEntity<Chat>,
    target: Option<String>,
    focus: FocusHandle,
    sel: Option<Bounds<Pixels>>,
    drag: Option<Drag>,
    brush: Brush,
    points: Vec<(f32, f32)>,
    patch: Option<(IntRect, Pixmap, Arc<RenderImage>)>,
    text_at: Option<Point<Pixels>>,
    text: Entity<InputState>,
    status: String,
    saved: Option<PathBuf>,
}
fn ordered(a: Point<Pixels>, b: Point<Pixels>) -> Bounds<Pixels> {
    Bounds::from_corners(
        point(a.x.min(b.x), a.y.min(b.y)),
        point(a.x.max(b.x), a.y.max(b.y)),
    )
}
fn moved(mut b: Bounds<Pixels>, delta: Point<Pixels>, screen: Bounds<Pixels>) -> Bounds<Pixels> {
    b.origin.x = (b.origin.x + delta.x).clamp(screen.left(), screen.right() - b.size.width);
    b.origin.y = (b.origin.y + delta.y).clamp(screen.top(), screen.bottom() - b.size.height);
    b
}
fn handles(r: Bounds<Pixels>) -> impl Iterator<Item = (i8, i8, Point<Pixels>)> {
    [-1, 0, 1].into_iter().flat_map(move |x| {
        [-1, 0, 1]
            .into_iter()
            .filter(move |y| x != 0 || *y != 0)
            .map(move |y| {
                (
                    x,
                    y,
                    point(
                        match x {
                            -1 => r.left(),
                            0 => r.center().x,
                            _ => r.right(),
                        },
                        match y {
                            -1 => r.top(),
                            0 => r.center().y,
                            _ => r.bottom(),
                        },
                    ),
                )
            })
    })
}
fn place(b: Bounds<Pixels>) -> Div {
    div()
        .absolute()
        .left(b.origin.x)
        .top(b.origin.y)
        .w(b.size.width)
        .h(b.size.height)
}
fn save_png(dir: &Path, stamp: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    for i in 1..=10000 {
        let suffix = if i == 1 {
            String::new()
        } else {
            format!("-{i}")
        };
        let p = dir.join(format!("截图-{stamp}{suffix}.png"));
        match std::fs::File::create_new(&p) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(bytes).and_then(|_| f.sync_all()) {
                    drop(f);
                    let _ = std::fs::remove_file(&p);
                    return Err(e);
                }
                return Ok(p);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}
impl Crop {
    // 多屏拼接的底图与当前屏幕比例可能不同：留黑边，不拉伸，所有取样都走同一变换。
    fn frame(&self, w: &Window) -> (Bounds<Pixels>, f32) {
        let vp = w.viewport_size();
        let p = &self.raster.pixels;
        let scale = (f32::from(vp.width) / p.width() as f32)
            .min(f32::from(vp.height) / p.height() as f32)
            .max(0.0001);
        let size = size(px(p.width() as f32 * scale), px(p.height() as f32 * scale));
        (
            Bounds::new(
                point(
                    (vp.width - size.width) * 0.5,
                    (vp.height - size.height) * 0.5,
                ),
                size,
            ),
            scale,
        )
    }
    fn pos(&self, p: Point<Pixels>, w: &Window) -> (f32, f32) {
        let (r, scale) = self.frame(w);
        (
            f32::from(p.x - r.left()) / scale,
            f32::from(p.y - r.top()) / scale,
        )
    }
    fn region(&self, w: &Window) -> Option<IntRect> {
        let sel = self.sel?;
        let (x, y) = self.pos(sel.origin, w);
        let (u, v) = self.pos(sel.bottom_right(), w);
        IntRect::from_ltrb(
            x.round().max(0.) as i32,
            y.round().max(0.) as i32,
            (u.round() as i32).min(self.raster.pixels.width() as i32),
            (v.round() as i32).min(self.raster.pixels.height() as i32),
        )
    }
    fn preview(&mut self, w: &mut Window, cx: &Context<Self>) {
        if let Some((_, _, old)) = self.patch.take() {
            let _ = w.drop_image(old);
        }
        let Some(sel) = self.region(w) else { return };
        if let Some((r, p)) = self.raster.patch(
            sel,
            self.brush,
            &self.points,
            &self.text.read(cx).value(),
            1. / self.frame(w).1,
        ) {
            let im = texture(&p);
            self.patch = Some((r, p, im));
        }
    }
    fn commit(&mut self, w: &mut Window) {
        if let Some((r, p, im)) = self.patch.take() {
            let _ = w.drop_image(im);
            let _ = w.drop_image(self.raster.display.clone());
            self.raster.commit(r, &p);
        }
        self.points.clear();
    }
    fn undo(&mut self, w: &mut Window) {
        if self.raster.can_undo() {
            let _ = w.drop_image(self.raster.display.clone());
            self.raster.undo();
        }
    }
    fn finish_text(&mut self, apply: bool, w: &mut Window, cx: &mut Context<Self>) {
        if self.text_at.take().is_some() {
            if apply {
                self.preview(w, cx);
                self.commit(w);
            }
            self.points.clear();
            self.focus.focus(w);
            cx.notify();
        }
    }
    fn down(&mut self, e: &MouseDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        self.finish_text(true, w, cx);
        let (frame, _) = self.frame(w);
        let p = e.position;
        if !frame.contains(&p) {
            return;
        }
        self.focus.focus(w);
        self.status.clear();
        self.saved = None;
        self.drag = Some(
            if let Some((r, x, y)) = self.sel.and_then(|r| {
                handles(r)
                    .find(|(_, _, h)| (h.x - p.x).abs() <= px(5.) && (h.y - p.y).abs() <= px(5.))
                    .map(|(x, y, _)| (r, x, y))
            }) {
                Drag::Resize(r, x, y)
            } else if let Some(r) = self.sel.filter(|r| r.contains(&p)) {
                if self.brush.tool == TOOLS[0] {
                    Drag::Move(r, p)
                } else {
                    self.points = vec![self.pos(p, w)];
                    if self.brush.tool == "文字" {
                        self.text_at = Some(p);
                        self.text.update(cx, |i, cx| i.set_value("", w, cx));
                        cx.focus_view(&self.text, w);
                        cx.notify();
                        return;
                    }
                    Drag::Draw
                }
            } else {
                self.sel = None;
                Drag::New(p)
            },
        );
        cx.notify();
    }
    fn motion(&mut self, p: Point<Pixels>, w: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.drag else { return };
        let (frame, _) = self.frame(w);
        let p = point(
            p.x.clamp(frame.left(), frame.right()),
            p.y.clamp(frame.top(), frame.bottom()),
        );
        match d {
            Drag::New(a) => self.sel = Some(ordered(a, p)),
            Drag::Move(r, a) => self.sel = Some(moved(r, p - a, frame)),
            Drag::Resize(r, x, y) => {
                let a = point(
                    if x < 0 { p.x } else { r.left() },
                    if y < 0 { p.y } else { r.top() },
                );
                let b = point(
                    if x > 0 { p.x } else { r.right() },
                    if y > 0 { p.y } else { r.bottom() },
                );
                self.sel = Some(ordered(a, b));
            }
            Drag::Draw => {
                if self.brush.tool != "画笔" {
                    self.points.truncate(1);
                }
                self.points.push(self.pos(p, w));
                self.preview(w, cx);
            }
        }
        cx.notify();
    }
    fn up(&mut self, p: Point<Pixels>, w: &mut Window, cx: &mut Context<Self>) {
        self.motion(p, w, cx);
        if matches!(self.drag.take(), Some(Drag::Draw)) {
            self.commit(w);
        }
        if self
            .sel
            .is_some_and(|s| s.size.width < px(2.) || s.size.height < px(2.))
        {
            self.sel = None;
        }
        cx.notify();
    }
    fn output(&mut self, act: &str, w: &mut Window, cx: &mut Context<Self>) {
        let Some(r) = self.region(w) else { return };
        let result = (|| {
            let png = self
                .raster
                .pixels
                .clone_rect(r)
                .ok_or_else(|| tr("无有效选区").to_string())?
                .encode_png()
                .map_err(|e| e.to_string())?;
            match (act, self.target.as_deref()) {
                ("保存", _) => {
                    let dir = dirs::picture_dir()
                        .or_else(|| dirs::home_dir().map(|p| p.join("Pictures")))
                        .ok_or(tr("找不到图片目录"))?
                        .join("OpenIPMsg 截图");
                    let path = save_png(
                        &dir,
                        &chrono::Local::now().format("%Y%m%d-%H%M%S").to_string(),
                        &png,
                    )
                    .map_err(|e| e.to_string())?;
                    self.status = format!(
                        "{}: {}",
                        tr("已保存"),
                        path.file_name().unwrap_or_default().to_string_lossy()
                    );
                    self.saved = Some(path);
                }
                ("复制", _) | (_, None) => {
                    cx.write_to_clipboard(ClipboardItem::new_image(&Image::from_bytes(
                        ImageFormat::Png,
                        png,
                    )));
                    self.session.close(w, cx);
                }
                (_, Some(key)) => {
                    if png.len() > 32 * 1024 * 1024 {
                        return Err(tr("截图过大（超过 32MB），无法发送").into());
                    }
                    self.owner
                        .update(cx, |s, cx| {
                            s.stage_image(
                                key.to_owned(),
                                &Image::from_bytes(ImageFormat::Png, png),
                                true,
                                cx,
                            )
                        })
                        .map_err(|e| e.to_string())?;
                    self.session.close(w, cx);
                }
            }
            Ok::<_, String>(())
        })();
        if let Err(e) = result {
            self.status = e;
        }
        cx.notify();
    }
    fn key(&mut self, e: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        if self.text_at.is_some() {
            match k.key.as_str() {
                "escape" => self.finish_text(false, w, cx),
                "enter" => {
                    use gpui::EntityInputHandler;
                    if self
                        .text
                        .update(cx, |i, cx| i.marked_text_range(w, cx).is_some())
                    {
                        return;
                    }
                    self.finish_text(true, w, cx)
                }
                _ => return,
            }
        } else {
            match k.key.as_str() {
                "escape" => self.session.close(w, cx),
                "enter" => self.output("确认", w, cx),
                "z" if k.modifiers.control || k.modifiers.platform => self.undo(w),
                "up" | "down" | "left" | "right" => {
                    if let Some(r) = self.sel {
                        let step = px(if k.modifiers.shift { 10. } else { 1. });
                        let delta = match k.key.as_str() {
                            "up" => point(px(0.), -step),
                            "down" => point(px(0.), step),
                            "left" => point(-step, px(0.)),
                            _ => point(step, px(0.)),
                        };
                        self.sel = Some(moved(r, delta, self.frame(w).0));
                    }
                }
                _ => return,
            }
        }
        w.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }
    fn toolbar(&self, sel: Bounds<Pixels>, w: &Window, cx: &Context<Self>) -> Div {
        let v = w.viewport_size();
        let width = px(if self.brush.tool == "马赛克" {
            642.
        } else {
            564.
        })
        .min(v.width);
        let y = if sel.bottom() + px(44.) <= v.height {
            sel.bottom() + px(8.)
        } else {
            (sel.top() - px(44.)).max(px(0.))
        };
        let sep = || div().mx(px(2.)).h(px(18.)).w(px(1.)).bg(rgba(0xffffff40));
        let active = rgb(0x1aad19);
        let light = rgb(0xeeeeee);
        let mut bar = h_flex()
            .absolute()
            .top(y)
            .left(sel.left().min(v.width - width).max(px(0.)))
            .h(px(36.))
            .max_w_full()
            .px(px(6.))
            .gap(px(4.))
            .rounded(px(6.))
            .bg(rgba(0x202020eb))
            .text_color(light)
            .occlude();
        let icon = |name: &'static str, label: &'static str, on: bool| {
            Button::new(name)
                .ghost()
                .tooltip(tr(label))
                .w(px(24.))
                .h(px(26.))
                .p_0()
                .child(glyph(name, 16.))
                .text_color(if on { active } else { light })
        };
        for (t, id) in TOOLS.into_iter().zip([
            "shot-move",
            "shot-rect",
            "shot-ellipse",
            "shot-arrow",
            "shot-pen",
            "shot-text",
            "shot-mosaic",
        ]) {
            bar = bar.child(icon(id, t, t == self.brush.tool).on_click(cx.listener(
                move |s, _, w, cx| {
                    s.finish_text(true, w, cx);
                    s.brush.tool = t;
                    cx.notify();
                },
            )));
        }
        bar = bar.child(sep());
        for (i, color) in COLORS.into_iter().enumerate() {
            bar = bar.child(
                div()
                    .id(("swatch", i))
                    .cursor_pointer()
                    .w(px(16.))
                    .h(px(26.))
                    .rounded(px(4.))
                    .bg(rgb(color))
                    .border_2()
                    .border_color(if color == self.brush.color {
                        rgba(0xffffffff)
                    } else {
                        rgba(0)
                    })
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.brush.color = color;
                        cx.notify();
                    })),
            );
        }
        bar = bar.child(sep());
        for width in [2usize, 3, 5] {
            bar = bar.child(
                Button::new(("width", width))
                    .ghost()
                    .w(px((width * 2 + 8) as f32))
                    .h(px(26.))
                    .p_0()
                    .tooltip(format!("{width} px"))
                    .child(div().size(px((width * 2) as f32)).rounded_full().bg(
                        if self.brush.width == width as f32 {
                            active
                        } else {
                            light
                        },
                    ))
                    .on_click(cx.listener(move |s, _, _, cx| {
                        s.brush.width = width as f32;
                        cx.notify();
                    })),
            );
        }
        if self.brush.tool == "马赛克" {
            for b in [6, 10, 16] {
                bar = bar.child(
                    Button::new(("block", b))
                        .ghost()
                        .size(px(22.))
                        .p_0()
                        .text_color(if self.brush.block == b { active } else { light })
                        .label(b.to_string())
                        .on_click(cx.listener(move |s, _, _, cx| {
                            s.brush.block = b;
                            cx.notify();
                        })),
                );
            }
        }
        bar = bar.child(sep());
        for (id, label) in [
            ("shot-undo", "撤销"),
            ("shot-copy", "复制"),
            ("shot-save", "保存"),
            ("shot-done", "确认"),
            ("shot-cancel", "取消"),
        ] {
            if id == "shot-copy" {
                bar = bar.child(sep());
            }
            bar = bar.child(
                icon(id, label, id == "shot-done")
                    .disabled(id == "shot-undo" && !self.raster.can_undo())
                    .on_click(cx.listener(move |s, _, w, cx| {
                        s.finish_text(true, w, cx);
                        match id {
                            "shot-undo" => s.undo(w),
                            "shot-cancel" => s.session.close(w, cx),
                            _ => s.output(label, w, cx),
                        }
                        cx.notify();
                    })),
            );
        }
        bar
    }
}
impl Render for Crop {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (frame, scale) = self.frame(w);
        let vp = w.viewport_size();
        let screen = Bounds::new(point(px(0.), px(0.)), vp);
        let shade = rgba(0x00000073);
        let green = rgb(0x1aad19);
        let mut surface = div()
            .absolute()
            .inset_0()
            .cursor(CursorStyle::Crosshair)
            .child(
                place(frame).child(
                    img(self.raster.display.clone())
                        .size_full()
                        .object_fit(ObjectFit::Fill),
                ),
            );
        if let Some((r, _, im)) = &self.patch {
            let b = Bounds::new(
                frame.origin + point(px(r.x() as f32 * scale), px(r.y() as f32 * scale)),
                size(px(r.width() as f32 * scale), px(r.height() as f32 * scale)),
            );
            surface = surface
                .child(place(b).child(img(im.clone()).size_full().object_fit(ObjectFit::Fill)));
        }
        if let Some(r) = self.sel {
            for (a, b) in [
                (screen.origin, point(screen.right(), r.top())),
                (point(screen.left(), r.bottom()), screen.bottom_right()),
                (point(screen.left(), r.top()), r.bottom_left()),
                (r.top_right(), point(screen.right(), r.bottom())),
            ] {
                surface = surface.child(place(Bounds::from_corners(a, b)).bg(shade));
            }
            surface = surface
                .child(
                    place(r.dilate(px(1.)))
                        .border_1()
                        .border_color(rgba(0xffffffe6)),
                )
                .child(place(r).border_1().border_color(green));
            for (_, _, p) in handles(r) {
                surface = surface.child(
                    div()
                        .absolute()
                        .left(p.x - px(4.))
                        .top(p.y - px(4.))
                        .size(px(8.))
                        .border_1()
                        .border_color(green)
                        .bg(rgb(0xffffff)),
                );
            }
            if let Some(region) = self.region(w) {
                surface = surface.child(
                    div()
                        .absolute()
                        .left(r.left())
                        .top((r.top() - px(22.)).max(px(0.)))
                        .bg(rgba(0x00000099))
                        .text_color(rgb(0xffffff))
                        .rounded(px(3.))
                        .px(px(6.))
                        .text_size(px(12.))
                        .child(format!("{} × {}", region.width(), region.height())),
                );
            }
        } else {
            surface = surface.child(
                div()
                    .absolute()
                    .inset_0()
                    .bg(shade)
                    .flex()
                    .items_start()
                    .justify_center()
                    .pt(px(24.))
                    .child(
                        div()
                            .bg(rgba(0x000000a6))
                            .rounded(px(4.))
                            .px(px(12.))
                            .py(px(6.))
                            .text_color(rgb(0xffffff))
                            .text_size(px(13.))
                            .child(tr("拖拽选择截图区域，Enter 确认，Esc 取消")),
                    ),
            );
        }
        let surface = surface
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|s, e, w, cx| s.down(e, w, cx)),
            )
            .on_mouse_move(cx.listener(|s, e: &MouseMoveEvent, w, cx| {
                if s.drag.is_some() {
                    if e.pressed_button == Some(MouseButton::Left) {
                        s.motion(e.position, w, cx)
                    } else {
                        s.up(e.position, w, cx)
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|s, e: &MouseUpEvent, w, cx| s.up(e.position, w, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|s, _, w, cx| s.session.close(w, cx)),
            );
        let mut root = div()
            .relative()
            .size_full()
            .bg(rgb(0))
            .overflow_hidden()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|s, e, w, cx| s.key(e, w, cx)))
            .child(surface);
        if let Some(sel) = self.sel.filter(|_| self.drag.is_none()) {
            root = root.child(self.toolbar(sel, w, cx));
        }
        if let Some(p) = self.text_at {
            root = root.child(
                div()
                    .absolute()
                    .left(p.x.min(vp.width - px(160.)))
                    .top(p.y.min(vp.height - px(32.)))
                    .w(px(160.))
                    .occlude()
                    .child(Input::new(&self.text)),
            );
        }
        if !self.status.is_empty() {
            let path = self.saved.clone();
            root = root.child(
                h_flex()
                    .absolute()
                    .bottom(px(16.))
                    .left(px(16.))
                    .gap_2()
                    .bg(rgb(0x262626))
                    .text_color(rgb(0xffffff))
                    .rounded(px(6.))
                    .px(px(10.))
                    .py(px(6.))
                    .child(self.status.clone())
                    .when_some(path, |d, p| {
                        d.child(
                            Button::new("reveal")
                                .ghost()
                                .text_color(rgb(0xffffff))
                                .label(tr("所在文件夹"))
                                .on_click(move |_, _, cx| cx.reveal_path(&p)),
                        )
                    }),
            );
        }
        root
    }
}
#[cfg(test)]
mod tests {
    use super::{capture_target, monitor_slice, moved, ordered, save_png, BROADCAST_SESSION_KEY};
    use gpui::{point, px, size, Bounds};

    #[test]
    fn screenshot_targets_only_visible_direct_chats() {
        let peer = "192.0.2.1";
        assert_eq!(capture_target(peer.into(), false), None);
        assert_eq!(capture_target(peer.into(), true).as_deref(), Some(peer));
        assert_eq!(capture_target(String::new(), true), None);
        assert_eq!(capture_target(BROADCAST_SESSION_KEY.into(), true), None);
    }
    #[test]
    fn capture_slices_align_across_negative_and_offset_outputs() {
        let left = Bounds::new(point(px(-1280.), px(180.)), size(px(1280.), px(720.)));
        let right = Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.)));
        let desktop = Bounds::new(point(px(-1280.), px(0.)), size(px(3200.), px(1080.)));
        let a = monitor_slice(left, desktop, 6400, 2160).unwrap();
        let b = monitor_slice(right, desktop, 6400, 2160).unwrap();
        assert_eq!((a.x(), a.y(), a.width(), a.height()), (0, 360, 2560, 1440));
        assert_eq!((b.x(), b.y(), b.width(), b.height()), (2560, 0, 3840, 2160));
    }
    #[test]
    fn reverse_drag_move_and_filename_collision() {
        let r = ordered(point(px(20.), px(30.)), point(px(10.), px(5.)));
        let frame = Bounds::new(point(px(0.), px(0.)), size(px(100.), px(80.)));
        assert_eq!(r.size, size(px(10.), px(25.)));
        assert_eq!(
            moved(r, point(px(200.), px(-90.)), frame).origin,
            point(px(90.), px(0.))
        );
        let dir = std::env::temp_dir().join(format!("ipmsg-shot-save-{}", std::process::id()));
        let a = save_png(&dir, "test", b"one").unwrap();
        let b = save_png(&dir, "test", b"two").unwrap();
        assert_ne!(a, b);
        assert_eq!(std::fs::read(a).unwrap(), b"one");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
