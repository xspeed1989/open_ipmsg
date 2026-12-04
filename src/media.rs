//! 以 GPUI 的动画图片绘制 WebM 表情；原文件不转码、不改动。
use gpui::{img, App, Asset, Img, RenderImage, Window};
use image::{Delay, Frame, RgbaImage};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

struct Webm;
impl Asset for Webm {
    type Source = PathBuf;
    type Output = Option<Arc<RenderImage>>;
    fn load(
        path: PathBuf,
        _: &mut App,
    ) -> impl std::future::Future<Output = Self::Output> + Send + 'static {
        async move { decode(&path).map(Arc::new) }
    }
}
fn decode(path: &Path) -> Option<RenderImage> {
    const SIDE: u32 = 128;
    const FRAME: usize = (SIDE * SIDE * 4) as usize;
    // 限制并行解码、像素数和帧数；完整视频仍可交给系统播放器。
    static SLOT: Mutex<()> = Mutex::new(());
    let _slot = SLOT.lock().ok()?;
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
        return None;
    }
    let exe = std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|p| p.is_absolute())
        .map(|p| {
            p.join(if cfg!(windows) {
                "ffmpeg.exe"
            } else {
                "ffmpeg"
            })
        })
        .find(|p| p.is_file())?;
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out=cmd.args(["-nostdin","-loglevel","error","-max_pixels","4194304","-threads","1","-protocol_whitelist","file","-f","matroska","-i"]).arg(path)
        .args(["-map","0:v:0","-an","-vf","fps=10,scale=128:128:force_original_aspect_ratio=decrease,pad=128:128:(ow-iw)/2:(oh-ih)/2","-frames:v","40","-pix_fmt","bgra","-threads","1","-f","rawvideo","pipe:1"]).stderr(Stdio::null()).output().ok()?;
    if !out.status.success() || out.stdout.is_empty() || out.stdout.len() % FRAME != 0 {
        return None;
    }
    let frames: Vec<_> = out
        .stdout
        .chunks_exact(FRAME)
        .filter_map(|p| RgbaImage::from_raw(SIDE, SIDE, p.to_vec()))
        .map(|im| Frame::from_parts(im, 0, 0, Delay::from_numer_denom_ms(100, 1)))
        .collect();
    Some(RenderImage::new(frames))
}
pub fn thumbnail(path: PathBuf) -> Img {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("webm"))
    {
        img(move |w: &mut Window, cx: &mut App| w.use_asset::<Webm>(&path, cx).flatten().map(Ok))
    } else {
        img(path)
    }
}
#[cfg(test)]
mod tests {
    /// 回归：GPUI 的动画帧下标是按元素 id 持久化的，同一 id 换了张数更少的图时会越界
    /// （真机崩溃日志：31 帧的图读到下标 44，panic 在 RenderImage::size/delay）。
    /// vendor/gpui 已改成「越界退回第一帧」，这里钉住它不会 panic。
    #[test]
    fn render_image_out_of_range_frame_does_not_panic() {
        use image::{Delay, Frame, RgbaImage};
        let one = || {
            Frame::from_parts(
                RgbaImage::new(4, 2),
                0,
                0,
                Delay::from_numer_denom_ms(100, 1),
            )
        };
        let im = gpui::RenderImage::new(vec![one(); 31]);
        assert_eq!(im.frame_count(), 31);
        assert_eq!(im.size(44), im.size(0));
        assert_eq!(im.delay(44), im.delay(0));
        let empty = gpui::RenderImage::new(Vec::<Frame>::new());
        assert_eq!(empty.frame_count(), 0);
        // 空图也不 panic
        let _ = empty.size(0);
        let _ = empty.delay(0);
    }

    #[test]
    #[ignore = "requires ffmpeg on PATH"]
    fn webm_preview() {
        assert!(super::decode(std::path::Path::new("tests/fixtures/sticker.webm")).is_some());
    }
}
