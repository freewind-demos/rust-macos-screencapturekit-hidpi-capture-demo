//! 抓一张「鼠标当前所在那块屏」的高清截图。
//!
//! 两件事在这里完成，而且都不牵扯 UI：
//! 1. 用 CoreGraphics 找到鼠标所在显示器，读出它的像素尺寸、点尺寸与倍率（这一步不需要任何权限）；
//! 2. 用 ScreenCaptureKit 抓这张图，把 CGImage 的 BGRA 字节解包成 RGBA。

use crate::geometry::DisplayGeometry;

/// 一次抓屏的结果：图本身，加上它来自哪块屏、多大。
pub struct Shot {
    /// 抓的这块屏的几何信息（像素/点/倍率）。
    pub geometry: DisplayGeometry,
    /// 实际输出像素宽（应该是 geometry.pixel_width，对不上说明被 SCK 缩过）。
    pub width: u32,
    /// 实际输出像素高。
    pub height: u32,
    /// 直通 alpha 的 sRGB RGBA8，行从上到下。
    pub rgba: Vec<u8>,
}

#[cfg(target_os = "macos")]
mod platform {
    use std::sync::mpsc;
    use std::time::Duration;

    use block2::RcBlock;
    use objc2::AnyThread;
    use objc2::rc::Retained;
    use objc2_core_graphics::{
        CGDataProvider, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGError, CGEvent,
        CGGetActiveDisplayList, CGImage, kCGColorSpaceSRGB,
    };
    use objc2_foundation::{NSArray, NSError};
    use objc2_screen_capture_kit::{
        SCCaptureResolutionType, SCContentFilter, SCDisplay, SCScreenshotManager,
        SCShareableContent, SCStreamConfiguration, SCWindow,
    };

    use super::Shot;
    use crate::bgra::bgra_to_rgba;
    use crate::geometry::{DisplayBounds, DisplayGeometry};

    /// 一次能枚举的显示器上限。多屏用户很少超过这个数，省掉一次动态分配。
    const MAX_DISPLAYS: usize = 16;

    /// 等截图回调的上限。第一次会弹出「屏幕录制」授权框，用户看完再点是正常的，
    /// 所以给足 60 秒，超时只是兜底，避免后台线程永远挂着。
    const CAPTURE_TIMEOUT: Duration = Duration::from_secs(60);

    /// 鼠标所在显示器的几何信息。只用 CoreGraphics，不触发屏幕录制授权，
    /// 所以窗口一打开就能显示像素/点/倍率。
    pub fn current_geometry() -> Option<DisplayGeometry> {
        target_display().map(|target| target.geometry)
    }

    /// 抓鼠标所在显示器的一整屏。
    ///
    /// 调用方必须放在工作线程：这里会阻塞等 XPC 回调，放主线程会卡住窗口。
    pub fn capture_mouse_display() -> Result<Shot, String> {
        let target = target_display().ok_or_else(|| "找不到可用显示器".to_string())?;
        let (tx, rx) = mpsc::channel::<Result<RawShot, String>>();

        // ---- 第一段：枚举可用内容 ----
        // 这个 block 跑在 ScreenCaptureKit 内部那条串行 XPC 队列上。
        // 大忌是在它里面 recv() 等截图完成：截图回调也排在同一个队列后面，
        // 同步等待等于自己等自己，界面会永久卡在「抓取中」。
        // 正确做法：只在这里挑出 SCDisplay、发起截图请求，然后立刻返回；
        // 真正等结果的是外面的工作线程。
        let tx_enum = tx.clone();
        let display_id = target.display_id;
        let pixel_width = target.geometry.pixel_width;
        let pixel_height = target.geometry.pixel_height;
        let content_handler: RcBlock<dyn Fn(*mut SCShareableContent, *mut NSError)> =
            RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
                let Some(content) = (unsafe { content.as_ref() }) else {
                    let _ = tx_enum.send(Err(error_text(error)));
                    return;
                };

                let displays = unsafe { content.displays() };
                let Some(display) = find_display(&displays, display_id) else {
                    let _ = tx_enum.send(Err("目标显示器在枚举结果里消失了".to_string()));
                    return;
                };

                // 排除任何窗口 = 抓整块屏（桌面 + Dock 一起），这是「整屏截图」的语义。
                let excluded = NSArray::<SCWindow>::new();
                let filter = unsafe {
                    SCContentFilter::initWithDisplay_excludingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &excluded,
                    )
                };

                let config = unsafe { SCStreamConfiguration::new() };
                unsafe {
                    // 宽高必须喂物理像素：喂逻辑点的话 SCK 会自己缩放，Retina 上直接变糊。
                    config.setWidth(pixel_width);
                    config.setHeight(pixel_height);
                    config.setShowsCursor(true);
                    // 允许放大输出，否则当请求尺寸大于源尺寸时 SCK 会缩回去。
                    config.setScalesToFit(false);
                    // Best 才会用满 backing 分辨率，Automatic 在省电模式会偷偷降采样。
                    config.setCaptureResolution(SCCaptureResolutionType::Best);
                    // 'BGRA' = packed little-endian ARGB8888，与下面的解包函数对应。
                    config.setPixelFormat(u32::from_be_bytes(*b"BGRA"));
                    // 关键：强制 sRGB。显示器原生是 Display P3 时，直接把原生字节当 sRGB
                    // 上传会让整张图发灰发浑，这一步让系统先替我们做色彩空间转换。
                    config.setColorSpaceName(kCGColorSpaceSRGB);
                }

                // 把 filter/config 也捕获进截图回调：SCK 的 completion 是异步的，
                // 枚举 block 早就返回了，这里多留一份强引用保证回调触发时对象还活着。
                let filter_keep = filter.clone();
                let config_keep = config.clone();
                let tx_shot = tx_enum.clone();
                let shot_handler: RcBlock<dyn Fn(*mut CGImage, *mut NSError)> =
                    RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
                        let _alive = (&filter_keep, &config_keep);
                        let Some(image) = (unsafe { image.as_ref() }) else {
                            let _ = tx_shot.send(Err(error_text(error)));
                            return;
                        };
                        let _ = tx_shot.send(unsafe { decode_image(image) });
                    });

                unsafe {
                    SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                        &filter,
                        &config,
                        Some(&shot_handler),
                    );
                }
                // 立刻返回：让 XPC 队列空出来，截图完成后再投递 shot_handler。
            });

        unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&content_handler) };

        // ---- 第二段：在工作线程上等结果 ----
        match rx.recv_timeout(CAPTURE_TIMEOUT) {
            Ok(Ok(raw)) => Ok(Shot {
                geometry: target.geometry,
                width: raw.width,
                height: raw.height,
                rgba: raw.rgba,
            }),
            Ok(Err(message)) => Err(message),
            Err(_) => Err("等待截图超时".to_string()),
        }
    }

    /// 抓屏之后的原始像素，还没跟显示器信息拼起来。
    struct RawShot {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    }

    /// 从 CGImage 里取像素并解包。必须在截图回调里同步做完：
    /// 回调返回后这张 CGImage 就可能被释放，不能把指针存下来留到以后用。
    unsafe fn decode_image(image: &CGImage) -> Result<RawShot, String> {
        let width = CGImage::width(Some(image));
        let height = CGImage::height(Some(image));
        let bytes_per_row = CGImage::bytes_per_row(Some(image));
        let bits_per_pixel = CGImage::bits_per_pixel(Some(image));
        if bits_per_pixel != 32 {
            return Err(format!("意外的像素位深：{bits_per_pixel} bit"));
        }
        if width == 0 || height == 0 {
            return Err("截图为空".to_string());
        }

        let provider = CGImage::data_provider(Some(image))
            .ok_or_else(|| "CGImage 没有数据源".to_string())?;
        // CGDataProviderCopyData 返回一份自有拷贝，拷完之后无论 CGImage 何时释放都安全。
        let data = CGDataProvider::data(Some(&provider))
            .ok_or_else(|| "CGImage 数据为空".to_string())?;
        let bytes = data.to_vec();

        let rgba = bgra_to_rgba(width, height, bytes_per_row, &bytes)
            .ok_or_else(|| format!("像素布局不符：{width}x{height}, 每行 {bytes_per_row} 字节"))?;
        Ok(RawShot {
            width: width as u32,
            height: height as u32,
            rgba,
        })
    }

    /// 在 SCShareableContent 的显示器列表里按 displayID 找回对应的 SCDisplay。
    /// 不能按数组下标取：列表顺序不保证跟 CGGetActiveDisplayList 一致。
    fn find_display(displays: &NSArray<SCDisplay>, display_id: u32) -> Option<Retained<SCDisplay>> {
        for index in 0..displays.count() {
            let display = displays.objectAtIndex(index);
            if unsafe { display.displayID() } == display_id {
                return Some(display);
            }
        }
        None
    }

    /// 鼠标所在的显示器，附带它的 CoreGraphics displayID 与几何信息。
    struct Target {
        display_id: u32,
        geometry: DisplayGeometry,
    }

    fn target_display() -> Option<Target> {
        let mut ids = [0u32; MAX_DISPLAYS];
        let mut count = 0u32;
        let error = unsafe {
            CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count)
        };
        if error != CGError::Success {
            return None;
        }

        let pointer = pointer_location();
        let mut fallback = None;
        for &display_id in &ids[..count as usize] {
            let bounds = CGDisplayBounds(display_id);
            let rect = DisplayBounds {
                x: bounds.origin.x,
                y: bounds.origin.y,
                width: bounds.size.width,
                height: bounds.size.height,
            };
            let Some(geometry) = geometry_of(display_id, rect) else {
                continue;
            };
            let target = Target { display_id, geometry };
            // CGEvent 的 location 与 CGDisplayBounds 同为左上原点的全局坐标，可直接比较。
            if rect.contains(pointer) {
                return Some(target);
            }
            fallback.get_or_insert(target);
        }
        // 指针落在屏幕间隙（或镜像屏坐标异常）时退回第一块可用屏，别让抓屏直接失败。
        fallback
    }

    /// 读某块屏的两套尺寸：CGDisplayMode 给物理像素，CGDisplayBounds 给逻辑点。
    ///
    /// 这就是避开「Retina 1x 发糊」的关键：`CGDisplayPixelsWide` 之类返回的是点，
    /// 真正的高清尺寸只能从 display mode 的 pixelWidth/pixelHeight 拿。
    fn geometry_of(display_id: u32, bounds: DisplayBounds) -> Option<DisplayGeometry> {
        let mode = CGDisplayCopyDisplayMode(display_id)?;
        let pixel_width = CGDisplayMode::pixel_width(Some(&mode));
        let pixel_height = CGDisplayMode::pixel_height(Some(&mode));
        if pixel_width == 0 || pixel_height == 0 {
            return None;
        }
        Some(DisplayGeometry {
            pixel_width,
            pixel_height,
            point_width: bounds.width,
            point_height: bounds.height,
        })
    }

    /// 当前鼠标位置（全局坐标，左上原点）。
    fn pointer_location() -> (f64, f64) {
        // CGEventCreate(NULL) 得到一个带当前指针位置的临时事件；
        // 万一构造失败，CGEventGetLocation(NULL) 本身也会返回当前指针位置。
        let point = match CGEvent::new(None) {
            Some(event) => CGEvent::location(Some(&event)),
            None => CGEvent::location(None),
        };
        (point.x, point.y)
    }

    /// 把 NSError 变成一行中文提示。没有错误对象时给一句兜底文案。
    fn error_text(error: *mut NSError) -> String {
        match unsafe { error.as_ref() } {
            Some(error) => error.localizedDescription().to_string(),
            None => "抓屏失败".to_string(),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    pub fn current_geometry() -> Option<DisplayGeometry> {
        None
    }

    pub fn capture_mouse_display() -> Result<Shot, String> {
        Err("ScreenCaptureKit 只在 macOS 上存在".to_string())
    }
}

pub use platform::{capture_mouse_display, current_geometry};
