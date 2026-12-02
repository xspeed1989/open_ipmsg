//! 在截图的物理像素上画一笔。预览、提交与导出共用同一块像素，不重采样。
use gpui::RenderImage;
use std::{collections::VecDeque, sync::Arc};
use tiny_skia::{IntRect, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform};

pub const TOOLS: [&str; 7] = ["移动", "矩形", "椭圆", "箭头", "画笔", "文字", "马赛克"];
pub const COLORS: [u32; 6] = [0xe64340, 0xff8c00, 0xffd400, 0x1aad19, 0x1e6fff, 0];
#[derive(Clone, Copy)]
pub struct Brush {
    pub tool: &'static str,
    pub color: u32,
    pub width: f32,
    pub block: usize,
}
impl Default for Brush {
    fn default() -> Self {
        Self {
            tool: TOOLS[0],
            color: COLORS[0],
            width: 3.,
            block: 10,
        }
    }
}

pub struct Raster {
    pub pixels: Pixmap,
    pub display: Arc<RenderImage>,
    undo: VecDeque<(IntRect, Pixmap)>,
}
pub fn texture(p: &Pixmap) -> Arc<RenderImage> {
    let mut bgra = p.data().to_vec();
    for p in bgra.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    let image = image::RgbaImage::from_raw(p.width(), p.height(), bgra).expect("pixmap byte count");
    Arc::new(RenderImage::new([image::Frame::new(image)]))
}
impl Raster {
    pub fn new(pixels: Pixmap) -> Self {
        Self {
            display: texture(&pixels),
            pixels,
            undo: VecDeque::new(),
        }
    }
    pub fn commit(&mut self, r: IntRect, p: &Pixmap) {
        if let Some(before) = self.pixels.clone_rect(r) {
            self.undo.push_back((r, before));
            while self.undo.len() > 20
                || (self.undo.len() > 3
                    && self.undo.iter().map(|(_, p)| p.data().len()).sum::<usize>()
                        > 64 * 1024 * 1024)
            {
                self.undo.pop_front();
            }
            self.replace(r, p);
        }
    }
    pub fn undo(&mut self) {
        if let Some((r, p)) = self.undo.pop_back() {
            self.replace(r, &p);
        }
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    fn replace(&mut self, r: IntRect, p: &Pixmap) {
        self.pixels.draw_pixmap(
            r.x(),
            r.y(),
            p.as_ref(),
            &PixmapPaint {
                blend_mode: tiny_skia::BlendMode::Source,
                ..Default::default()
            },
            Transform::identity(),
            None,
        );
        self.display = texture(&self.pixels);
    }
    pub fn patch(
        &self,
        sel: IntRect,
        brush: Brush,
        points: &[(f32, f32)],
        text: &str,
        k: f32,
    ) -> Option<(IntRect, Pixmap)> {
        let &(sx, sy) = points.first()?;
        let &(ex, ey) = points.last()?;
        let mut a = sx;
        let mut b = sy;
        let mut c = sx;
        let mut d = sy;
        for &(x, y) in points {
            a = a.min(x);
            b = b.min(y);
            c = c.max(x);
            d = d.max(y);
        }
        let margin = (16. * k + brush.width * k).ceil() as i32;
        let r = if brush.tool == "文字" {
            IntRect::from_ltrb(
                a.floor() as i32,
                b.floor() as i32,
                sel.right(),
                sel.bottom(),
            )?
        } else {
            IntRect::from_ltrb(
                a.floor() as i32 - margin,
                b.floor() as i32 - margin,
                c.ceil() as i32 + margin,
                d.ceil() as i32 + margin,
            )?
        }
        .intersect(&sel)?;
        let mut p = self.pixels.clone_rect(r)?;
        let (ox, oy) = (r.x() as f32, r.y() as f32);
        let (x, y, u, v) = (sx - ox, sy - oy, ex - ox, ey - oy);
        let area = Rect::from_ltrb(x.min(u), y.min(v), x.max(u), y.max(v));
        let mut path = PathBuilder::new();
        let mut paint = Paint::default();
        let red = (brush.color >> 16) as u8;
        let green = (brush.color >> 8) as u8;
        let blue = brush.color as u8;
        paint.set_color_rgba8(red, green, blue, 255);
        paint.anti_alias = true;
        match brush.tool {
            "矩形" => path.push_rect(area?),
            "椭圆" => path.push_oval(area?),
            "箭头" => {
                path.move_to(x, y);
                path.line_to(u, v);
                let angle = (v - y).atan2(u - x);
                for rad in [-0.55, 0.55] {
                    path.move_to(u, v);
                    path.line_to(
                        u - (8. + 2. * brush.width) * k * (angle + rad).cos(),
                        v - (8. + 2. * brush.width) * k * (angle + rad).sin(),
                    );
                }
            }
            "马赛克" => {
                let r = area?;
                let block = ((brush.block as f32 * k).round() as usize).max(1);
                let w = p.width() as usize;
                let right = (r.right().ceil() as usize).min(w);
                let bottom = (r.bottom().ceil() as usize).min(p.height() as usize);
                let data = p.pixels_mut();
                for by in (r.top() as usize..bottom).step_by(block) {
                    for bx in (r.left() as usize..right).step_by(block) {
                        let xx = (bx + block).min(right);
                        let yy = (by + block).min(bottom);
                        let mut sum = [0u64; 4];
                        for row in by..yy {
                            for px in &data[row * w + bx..row * w + xx] {
                                for (s, c) in sum.iter_mut().zip([
                                    px.red(),
                                    px.green(),
                                    px.blue(),
                                    px.alpha(),
                                ]) {
                                    *s += u64::from(c);
                                }
                            }
                        }
                        let n = ((xx - bx) * (yy - by)) as u64;
                        let [r, g, b, a] = sum.map(|c| (c / n) as u8);
                        let avg = tiny_skia::PremultipliedColorU8::from_rgba(r, g, b, a)?;
                        for row in by..yy {
                            data[row * w + bx..row * w + xx].fill(avg);
                        }
                    }
                }
            }
            "文字" => {
                if text.trim().is_empty() {
                    return None;
                }
                use cosmic_text::{Attrs, Buffer, Color, FontSystem, Metrics, Shaping, SwashCache};
                let mut fs = FontSystem::new();
                let mut buf = Buffer::new(
                    &mut fs,
                    Metrics::new(
                        (12. + brush.width * 4.) * k,
                        (12. + brush.width * 4.) * 1.2 * k,
                    ),
                );
                let mut buf = buf.borrow_with(&mut fs);
                buf.set_size(Some(p.width() as f32), Some(p.height() as f32));
                buf.set_text(text, &Attrs::new(), Shaping::Advanced);
                buf.shape_until_scroll(true);
                buf.draw(
                    &mut SwashCache::new(),
                    Color::rgb(red, green, blue),
                    |dx, dy, w, h, c| {
                        if let Some(r) =
                            Rect::from_xywh(x + dx as f32, y + dy as f32, w as f32, h as f32)
                        {
                            paint.set_color_rgba8(c.r(), c.g(), c.b(), c.a());
                            p.fill_rect(r, &paint, Transform::identity(), None);
                        }
                    },
                );
            }
            "画笔" => {
                path.move_to(x, y);
                for &(x, y) in points {
                    path.line_to(x - ox, y - oy);
                }
            }
            _ => return None,
        }
        if let Some(path) = path.finish() {
            p.stroke_path(
                &path,
                &paint,
                &Stroke {
                    width: brush.width * k,
                    line_cap: tiny_skia::LineCap::Round,
                    line_join: tiny_skia::LineJoin::Round,
                    ..Default::default()
                },
                Transform::identity(),
                None,
            );
        }
        Some((r, p))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stroke_stays_in_crop_and_undo_restores_exact_pixels() {
        let mut r = Raster::new(Pixmap::new(30, 25).unwrap());
        let sel = IntRect::from_xywh(7, 4, 10, 12).unwrap();
        let brush = Brush {
            tool: "画笔",
            ..Default::default()
        };
        let (region, p) = r.patch(sel, brush, &[(0., 8.), (29., 8.)], "", 1.).unwrap();
        r.commit(region, &p);
        assert!(r.pixels.pixel(9, 8).unwrap().alpha() > 0);
        assert_eq!(r.pixels.pixel(6, 8).unwrap().alpha(), 0);
        r.undo();
        assert!(r.pixels.data().iter().all(|v| *v == 0));
    }
}
