//! 三个平台共用的原生抓屏入口，不依赖窗口框架。
use std::time::Duration;

/// Windows BitBlt 的 32 位 BGRA 缓冲 → RGBA（stride 可能大于行宽）。
///
/// 唯一调用方是 `#[cfg(windows)] mod platform`，所以 Linux/macOS 构建下它是死代码 ——
/// 但它是**没有平台依赖的纯函数**，留在公共位置才能在本机（Linux）跑单测：
/// 行 stride 对齐、通道顺序这些坑（下面 `bgra_to_rgba_*` 那几条用例）正是靠本地
/// 测试守住的。为消一条 dead_code 告警把它塞进 Windows 模块，等于把这些验证挪到
/// 本机跑不到的目标上，不划算。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))] // 只有 Windows 的 BitBlt 抓屏会调
pub fn bgra_to_rgba(src: &[u8], w: u32, h: u32, stride: usize) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            let s = y * stride + x * 4;
            let d = (y * w as usize + x) * 4;
            if s + 3 < src.len() {
                out[d] = src[s + 2];
                out[d + 1] = src[s + 1];
                out[d + 2] = src[s];
                out[d + 3] = src[s + 3];
            }
        }
    }
    out
}

/// 抓屏失败分类：错误码给前端做分支，文案给用户看。
///
/// 变体按**构造它的平台**加 cfg：交叉编译 Windows 时（`cargo build --target
/// x86_64-pc-windows-gnu`）portal 与 macOS 权限这两个分支根本不参与编译，
/// 不加标注就会刷一串 `variants ... are never constructed`，把真正的告警淹掉。
/// 前端 `ERROR_CODES` 里保留全部错误码：它们描述的是「可能的失败」，不是本机能力。
#[derive(Debug)]
pub enum ShotErr {
    /// 系统没有可用的截图服务（未安装/未运行 xdg-desktop-portal）
    #[cfg(target_os = "linux")]
    PortalMissing(String),
    /// portal 返回了非 0 响应码（用户拒绝 / 后端出错）
    #[cfg(target_os = "linux")]
    PortalDenied(u32),
    /// portal 在规定时间内没有回响应（`capture_png` 的通道超时，各平台共用）
    Timeout,
    /// 图像解码失败：只有 Linux 的 portal 需要解 PNG 读尺寸
    /// （Windows 走 GDI + encode_png，macOS 用 ImageEncoder 直接编码，
    /// 两者都不解码现成的 PNG 字节）
    #[cfg(target_os = "linux")]
    Decode(String),
    /// macOS 未授予「屏幕录制」权限
    #[cfg(target_os = "macos")]
    MacPermission,
    /// 平台抓屏 API 失败
    CaptureFailed(String),
    /// 已有一次抓屏在途，这次直接拒绝（用户不需要处理，前端据码静默）
    Busy,
}

impl ShotErr {
    pub fn code(&self) -> &'static str {
        match self {
            #[cfg(target_os = "linux")]
            ShotErr::PortalMissing(_) => "PORTAL_MISSING",
            #[cfg(target_os = "linux")]
            ShotErr::PortalDenied(_) => "PORTAL_DENIED",
            ShotErr::Timeout => "PORTAL_TIMEOUT",
            #[cfg(target_os = "linux")]
            ShotErr::Decode(_) => "DECODE_FAILED",
            #[cfg(target_os = "macos")]
            ShotErr::MacPermission => "MAC_PERMISSION",
            ShotErr::CaptureFailed(_) => "CAPTURE_FAILED",
            ShotErr::Busy => "CAPTURE_BUSY",
        }
    }

    pub fn message(&self) -> String {
        match self {
            #[cfg(target_os = "linux")]
            ShotErr::PortalMissing(e) => format!("系统未提供截图服务（xdg-desktop-portal）：{e}"),
            #[cfg(target_os = "linux")]
            ShotErr::PortalDenied(c) => format!("截图请求被系统拒绝（响应码 {c}）"),
            ShotErr::Timeout => "截图超时：系统未在 15 秒内响应".into(),
            #[cfg(target_os = "linux")]
            ShotErr::Decode(e) => format!("截图数据解码失败：{e}"),
            #[cfg(target_os = "macos")]
            ShotErr::MacPermission => {
                // 「必须重启」不是客套：TCC 的屏幕录制授权对已运行的进程不生效，
                // 不重启的话用户授了权也还是抓不到图（见 platform::has_permission）
                "需要「屏幕录制」权限：系统设置 → 隐私与安全性 → 屏幕录制，\
                 勾选本应用后重启应用生效"
                    .into()
            }
            ShotErr::CaptureFailed(e) => format!("抓屏失败：{e}"),
            ShotErr::Busy => "正在截屏，请稍候".into(),
        }
    }
}

/// 一次抓屏的结果
pub struct Captured {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// PNG 字节 → 尺寸。只有 Linux 的 portal 直接给整张 PNG，需要从这里读尺寸；
/// Windows（GDI + encode_png）与 macOS（ImageEncoder + put_pixel 拼图）都是
/// 自己编码出 PNG，不经过本函数。
#[cfg(target_os = "linux")]
pub fn decode_captured(png: Vec<u8>) -> Result<Captured, ShotErr> {
    let img = image::load_from_memory(&png).map_err(|e| ShotErr::Decode(e.to_string()))?;
    let (width, height) = (img.width(), img.height());
    Ok(Captured { png, width, height })
}

/// 抓取整个工作区（原生物理像素）。
///
/// 放到独立线程并带超时：portal 的 Response 信号是阻塞等待的，不能占住
/// Tauri 命令所在的 tokio worker，也不能无限期挂起。
pub fn capture_png(timeout: Duration) -> Result<Captured, ShotErr> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(capture_png_inner());
    });
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => Err(ShotErr::Timeout),
    }
}

#[cfg(target_os = "linux")]
fn capture_png_inner() -> Result<Captured, ShotErr> {
    let raw = portal::screenshot_png()?;
    decode_captured(raw)
}

#[cfg(not(target_os = "linux"))]
fn capture_png_inner() -> Result<Captured, ShotErr> {
    platform::capture()
}

/// xdg-desktop-portal 客户端（Linux：X11 与 Wayland 同一条路径）
#[cfg(target_os = "linux")]
mod portal {
    use super::ShotErr;
    use std::collections::HashMap;
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

    const DEST: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";

    /// 非交互抓屏 → PNG 字节
    pub fn screenshot_png() -> Result<Vec<u8>, ShotErr> {
        let conn = Connection::session()
            .map_err(|e| ShotErr::PortalMissing(format!("无法连接会话总线: {e}")))?;
        // handle 路径可预测：/org/freedesktop/portal/desktop/request/<sender>/<token>
        let sender = conn
            .unique_name()
            .map(|n| n.trim_start_matches(':').replace('.', "_"))
            .ok_or_else(|| ShotErr::PortalMissing("会话总线没有唯一名".into()))?;
        let token = format!("oimshot{}", std::process::id());
        let handle = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");

        // 必须先订阅再调用：portal 的响应可能早于调用返回
        let req = Proxy::new(
            &conn,
            DEST,
            handle.as_str(),
            "org.freedesktop.portal.Request",
        )
        .map_err(|e| ShotErr::PortalMissing(e.to_string()))?;
        let mut signals = req
            .receive_signal("Response")
            .map_err(|e| ShotErr::PortalMissing(e.to_string()))?;

        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(token.as_str()));
        options.insert("interactive", Value::from(false));
        options.insert("modal", Value::from(false));

        let shot = Proxy::new(&conn, DEST, PATH, "org.freedesktop.portal.Screenshot")
            .map_err(|e| ShotErr::PortalMissing(e.to_string()))?;
        let returned: OwnedObjectPath = shot
            .call("Screenshot", &("", options))
            .map_err(|e| ShotErr::PortalMissing(e.to_string()))?;
        if returned.as_str() != handle {
            // portal 用了别的 handle（罕见）：改挂到实际路径上再等
            let req2 = Proxy::new(
                &conn,
                DEST,
                returned.as_str(),
                "org.freedesktop.portal.Request",
            )
            .map_err(|e| ShotErr::PortalMissing(e.to_string()))?;
            signals = req2
                .receive_signal("Response")
                .map_err(|e| ShotErr::PortalMissing(e.to_string()))?;
        }

        let msg = signals
            .next()
            .ok_or_else(|| ShotErr::PortalMissing("portal 未返回响应".into()))?;
        let (code, results): (u32, HashMap<String, OwnedValue>) = msg
            .body()
            .deserialize()
            .map_err(|e| ShotErr::Decode(e.to_string()))?;
        if code != 0 {
            return Err(ShotErr::PortalDenied(code));
        }
        let uri: &str = results
            .get("uri")
            .ok_or_else(|| ShotErr::Decode("响应里没有 uri".into()))?
            .try_into()
            .map_err(|_| ShotErr::Decode("uri 不是字符串".into()))?;
        let path = crate::file_uri_to_path(uri)
            .ok_or_else(|| ShotErr::Decode(format!("无法解析 uri: {uri}")))?;
        let bytes = std::fs::read(&path)
            .map_err(|e| ShotErr::CaptureFailed(format!("读取截图文件失败: {e}")))?;
        // portal 把 PNG 落在用户图片目录：读完即删，不留垃圾
        let _ = std::fs::remove_file(&path);
        Ok(bytes)
    }
}

/// 其余平台（非 Linux / Windows / macOS）：占位，保持 `platform::capture()` 在
/// 任何 target 上都存在，不参与实际功能。
#[cfg(all(
    not(target_os = "linux"),
    not(target_os = "windows"),
    not(target_os = "macos")
))]
mod platform {
    use super::ShotErr;

    pub fn capture() -> Result<super::Captured, ShotErr> {
        Err(ShotErr::CaptureFailed("当前平台尚未实现抓屏".into()))
    }
}

/// Windows：GDI BitBlt 抓整个虚拟桌面。
///
/// 选 BitBlt 而不是 DXGI Desktop Duplication：后者要求 D3D11 设备、在混合
/// 显卡/远程桌面下容易失败，而抓屏只需要「屏幕现在长什么样」这一件事。
#[cfg(target_os = "windows")]
mod platform {
    use super::{bgra_to_rgba, Captured, ShotErr};
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
        DIB_RGB_COLORS, SRCCOPY,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    pub fn capture() -> Result<Captured, ShotErr> {
        unsafe {
            // 虚拟桌面（所有显示的并集）：副屏在主屏左侧时 x 为负，必须按
            // 「虚拟桌面原点」抓，而不是按主屏原点
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN) as u32;
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN) as u32;
            if w == 0 || h == 0 {
                return Err(ShotErr::CaptureFailed("虚拟桌面尺寸为 0".into()));
            }
            let screen = GetDC(std::ptr::null_mut());
            let mem = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, w as i32, h as i32);
            // 句柄创建失败必须显式拒绝：CreateCompatibleBitmap 返回 NULL 时 BitBlt 会
            // 「成功」地画进 DC 自带的 1×1 单色位图，GetDIBits 再把它转成 32bpp ——
            // 结果是返回一张全屏黑白图，比直接报错难查得多。
            if mem.is_null() || bmp.is_null() {
                if !bmp.is_null() {
                    DeleteObject(bmp);
                }
                if !mem.is_null() {
                    DeleteDC(mem);
                }
                ReleaseDC(std::ptr::null_mut(), screen);
                return Err(ShotErr::CaptureFailed("创建 GDI 位图失败".into()));
            }
            let old = SelectObject(mem, bmp);
            // CAPTUREBLT 才能抓到分层窗口（否则只有桌面壁纸）
            let ok = BitBlt(
                mem,
                0,
                0,
                w as i32,
                h as i32,
                screen,
                x,
                y,
                SRCCOPY | CAPTUREBLT,
            );
            // 先摘下位图再谈别的：
            //  · DeleteObject 对「仍被选入 DC」的位图不会真正释放（每次失败泄漏一张全屏位图）
            //  · GetDIBits 的文档前置条件同样要求 hbmp 未被选入任何 DC
            SelectObject(mem, old);
            if ok == 0 {
                let e = std::io::Error::last_os_error();
                DeleteObject(bmp);
                DeleteDC(mem);
                ReleaseDC(std::ptr::null_mut(), screen);
                return Err(ShotErr::CaptureFailed(format!("BitBlt 失败（{e}）")));
            }
            let stride = ((w * 32 + 31) / 32 * 4) as usize;
            let mut buf = vec![0u8; stride * h as usize];
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    // 负高度 = 自顶向下，省掉一次翻转
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let lines = GetDIBits(
                mem,
                bmp,
                0,
                h,
                buf.as_mut_ptr() as *mut _,
                &mut info,
                DIB_RGB_COLORS,
            );
            DeleteObject(bmp);
            DeleteDC(mem);
            ReleaseDC(std::ptr::null_mut(), screen);
            // GetDIBits 返回「实际写回的行数」：少于 h 说明只拿到部分图像，
            // 当成成功会得到一张下半截全黑的图（比直接报错更难排查）
            if lines != h as i32 {
                return Err(ShotErr::CaptureFailed(format!(
                    "GetDIBits 只写回 {lines} 行（应为 {h} 行）"
                )));
            }
            let mut rgba = bgra_to_rgba(&buf, w, h, stride);
            // BitBlt 到 DIB 的 alpha 字节是未定义的（实测常见为 0）。若原样当成
            // 透明度用，PNG 会是一张全透明图 —— 抓屏必须强制不透明。
            for px in rgba.chunks_exact_mut(4) {
                px[3] = 255;
            }
            encode_png(rgba, w, h)
        }
    }

    fn encode_png(rgba: Vec<u8>, w: u32, h: u32) -> Result<Captured, ShotErr> {
        use image::ImageEncoder;
        let img = image::RgbaImage::from_raw(w, h, rgba)
            .ok_or_else(|| ShotErr::CaptureFailed("缓冲尺寸不匹配".into()))?;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
            .map_err(|e| ShotErr::CaptureFailed(format!("PNG 编码失败: {e}")))?;
        Ok(Captured {
            png,
            width: w,
            height: h,
        })
    }
}

/// macOS：CoreGraphics 逐显示器抓图，再按各自的 bounds 拼成一张虚拟桌面图。
#[cfg(target_os = "macos")]
mod platform {
    use super::{Captured, ShotErr};
    use core_graphics::display::CGDisplay;

    /// 未授权时 CGDisplayCreateImage 会静默返回一张只有桌面壁纸的图 ——
    /// 这是最难排查的失败形态，所以先做权限预检并给出明确文案。
    pub fn capture() -> Result<Captured, ShotErr> {
        if !has_permission() {
            return Err(ShotErr::MacPermission);
        }
        let ids =
            CGDisplay::active_displays().map_err(|e| ShotErr::CaptureFailed(format!("{e:?}")))?;
        // 多屏按 bounds 的并集拼接：副屏排在主屏左侧/上方时原点为负
        let mut shots = Vec::new();
        let mut min_x = i64::MAX;
        let mut min_y = i64::MAX;
        let mut max_x = i64::MIN;
        let mut max_y = i64::MIN;
        for id in ids {
            let display = CGDisplay::new(id);
            let b = display.bounds();
            min_x = min_x.min(b.origin.x as i64);
            min_y = min_y.min(b.origin.y as i64);
            max_x = max_x.max((b.origin.x + b.size.width) as i64);
            max_y = max_y.max((b.origin.y + b.size.height) as i64);
            let img = display
                .image()
                .ok_or_else(|| ShotErr::CaptureFailed(format!("抓取显示器 {id} 失败")))?;
            shots.push((b, img));
        }
        if shots.is_empty() {
            return Err(ShotErr::CaptureFailed("没有可用显示器".into()));
        }
        // bounds 是逻辑点、image 是物理像素，Retina 上差 2 倍。
        //
        // 简报这里写的是 `img.bounds()`，但 core-graphics 0.24.0 的 `CGImage`
        // **没有** `bounds()` 方法（只有 `width()/height()`），照抄会直接编译不过。
        // 而它想算的就是「一点等于几像素」—— 分母换成显示器自身的 bounds 既成立，
        // 也才与下面的 ox/oy 同源。若沿用 img 自身的尺寸，比值恒为 1.0：
        // Retina 上画布只有真实画面的 1/4，PNG 里只剩左上角那一块。
        let scale = shots
            .first()
            .map(|(b, img)| img.width() as f64 / b.size.width.max(1.0))
            .unwrap_or(1.0);
        let w = ((max_x - min_x) as f64 * scale).round() as u32;
        let h = ((max_y - min_y) as f64 * scale).round() as u32;
        let mut canvas = image::RgbaImage::new(w, h);
        for (b, img) in shots {
            let sw = img.width();
            let sh = img.height();
            let mut data = vec![0u8; sw * sh * 4];
            let ctx = core_graphics::context::CGContext::create_bitmap_context(
                Some(data.as_mut_ptr() as *mut _),
                sw,
                sh,
                8,
                sw * 4,
                &core_graphics::color_space::CGColorSpace::create_device_rgb(),
                core_graphics::base::kCGImageAlphaPremultipliedLast,
            );
            ctx.draw_image(
                core_graphics::geometry::CGRect::new(
                    &core_graphics::geometry::CGPoint::new(0.0, 0.0),
                    &core_graphics::geometry::CGSize::new(sw as f64, sh as f64),
                ),
                &img,
            );
            // 该屏在画布里的物理像素原点
            let ox = ((b.origin.x as i64 - min_x) as f64 * scale).round() as i64;
            let oy = ((b.origin.y as i64 - min_y) as f64 * scale).round() as i64;
            for y in 0..sh {
                for x in 0..sw {
                    let si = (y * sw + x) * 4;
                    let dx = ox + x as i64;
                    let dy = oy + y as i64;
                    if dx < 0 || dy < 0 || dx >= w as i64 || dy >= h as i64 {
                        continue;
                    }
                    canvas.put_pixel(
                        dx as u32,
                        dy as u32,
                        image::Rgba([data[si], data[si + 1], data[si + 2], data[si + 3]]),
                    );
                }
            }
        }
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(canvas.as_raw(), w, h, image::ExtendedColorType::Rgba8)
            .map_err(|e| ShotErr::CaptureFailed(format!("PNG 编码失败: {e}")))?;
        Ok(Captured {
            png,
            width: w,
            height: h,
        })
    }

    /// macOS 的 TCC 屏幕录制权限预检 + 申请。
    ///
    /// 简报的写法是自己声明
    /// `extern "C" { fn CGPreflightScreenCaptureAccess() -> bool; }`，
    /// 理由是「core-graphics 0.24 不导出这个符号」。这句与 0.24.0 的实际源码不符：
    /// `core_graphics::access::ScreenCaptureAccess::preflight()`（src/access.rs）
    /// 正是它的安全封装，且该模块就挂在 `target_os = "macos"` 下，可直接用。
    /// 另外该符号的 C 原型返回 `boolean_t`（c_uint，4 字节），而 Rust 的 `bool`
    /// 只有 1 字节，手写 `-> bool` 是 ABI 不匹配（aarch64 上属未定义行为）。
    /// 因此改为复用 crate 自带的封装，不再自行声明外部符号。
    ///
    /// 同样用 `ScreenCaptureAccess::request()`（同一个 crate 源码里
    /// `CGRequestScreenCaptureAccess()` 的封装，返回值同样是 `boolean_t` 比较后再转
    /// `bool`）：**只 preflight 不 request 是一个死循环** —— 系统设置里那份
    /// 「屏幕录制」清单只登记「申请过」的应用，首次运行的应用根本不在列表里，
    /// 用户按提示去设置里翻不到本应用，也就永远授权不了；而 preflight 又永远失败。
    /// 所以预检失败时必须发出一次申请，让系统把本应用登记进去。
    fn has_permission() -> bool {
        let access = core_graphics::access::ScreenCaptureAccess;
        if access.preflight() {
            return true;
        }
        // 申请本身在首次运行时可能返回 false（用户还没点授权），也可能已经 true；
        // 这次调用的意义在于「让本应用出现在系统设置的清单里」，返回值不作为放行依据，
        // 一律回到预检结论：本次仍按未授权处理，用户授权并重启后才能抓屏。
        let granted_now = access.request();
        oim_log!("[shot] 屏幕录制权限未授予（本次申请结果：{granted_now}），已请求系统登记本应用");
        false
    }
}
