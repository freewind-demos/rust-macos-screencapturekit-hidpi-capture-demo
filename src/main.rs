//! HiDPI 抓屏 Demo：打开就显示鼠标所在显示器的「物理像素 / 逻辑点 / 倍率」，
//! 点一次 Capture 抓一张该屏的整屏截图，并按原像素展示。
//!
//! 三个坑（XPC 队列死锁、Retina 1x 发糊、Display P3 发灰）的来龙去脉写在 README。

mod bgra;
mod capture;
mod geometry;

use std::sync::{Arc, Mutex};

use rune::tok::{self, type_};
use rune::{AppSpec, Cx, El, Pixels, SurfaceFit, TextStyle, Tx, Waker, col, el, row, text};

use geometry::DisplayGeometry;

/// 空舞台上放大的倍率字，抓图之前它就是画面主角。
const BIG_SCALE: TextStyle = TextStyle::new(120.0, 600.0);

/// 后台线程写、界面帧里读的抓屏结果通道。
type Slot = Arc<Mutex<Option<Result<capture::Shot, String>>>>;

/// 已经解好的图，可以直接交给 GPU 的那一步。
struct Captured {
    pixels: Pixels,
    width: u32,
    height: u32,
}

/// 界面上的抓屏状态。只留三种，够表达「还没抓 / 正在抓 / 出错了」。
enum Status {
    Idle,
    Capturing,
    Failed(String),
}

struct State {
    /// 鼠标所在显示器的几何信息；打开时就能拿到，不需要屏幕录制权限。
    geometry: Option<DisplayGeometry>,
    captured: Option<Captured>,
    status: Status,
    slot: Option<Slot>,
    /// rune 的唤醒句柄：后台线程抓到图后用它叫醒窗口重绘。
    waker: Option<Waker>,
}

impl State {
    fn new() -> State {
        State {
            geometry: capture::current_geometry(),
            captured: None,
            status: Status::Idle,
            slot: None,
            waker: None,
        }
    }

    /// 点 Capture 时调用：起一个后台线程抓屏，结果丢进 slot。
    ///
    /// 为什么不在点击回调里直接抓：抓屏要等 XPC 回调，同步等会冻住主线程（窗口不重绘、
    /// 动画全停）。这里只负责起线程，界面靠 poll 每帧看一次 slot。
    fn start_capture(&mut self) {
        if matches!(self.status, Status::Capturing) {
            return;
        }
        let slot: Slot = Arc::new(Mutex::new(None));
        self.slot = Some(slot.clone());
        self.status = Status::Capturing;

        let waker = self.waker.clone();
        std::thread::spawn(move || {
            let result = capture::capture_mouse_display();
            if let Ok(mut pending) = slot.lock() {
                *pending = Some(result);
            }
            // 抓到之后必须主动唤醒：界面没有输入时不会自己出帧。
            if let Some(waker) = waker {
                waker();
            }
        });
    }

    /// 把后台线程的结果搬进 state，返回是否有变化（rune 用它决定要不要重绘）。
    fn take_capture_result(&mut self) -> bool {
        let Some(slot) = &self.slot else {
            return false;
        };
        let taken = slot.lock().ok().and_then(|mut pending| pending.take());
        let Some(result) = taken else {
            return false;
        };
        self.slot = None;
        match result {
            Ok(shot) => {
                self.geometry = Some(shot.geometry);
                self.captured = Some(Captured {
                    // from_rgba 直接吃掉 Vec，不额外拷一份。
                    pixels: Pixels::from_rgba(shot.width, shot.height, shot.rgba),
                    width: shot.width,
                    height: shot.height,
                });
                self.status = Status::Idle;
            }
            Err(message) => self.status = Status::Failed(message),
        }
        true
    }
}

fn poll(state: &mut State, _seconds: f64, _tx: &mut Tx) -> bool {
    state.take_capture_result()
}

fn view(state: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);

    // 像素尺寸优先显示真正抓到的图；还没抓就显示屏幕自身的 backing 像素尺寸。
    let (pixels_w, pixels_h) = state
        .captured
        .as_ref()
        .map(|c| (c.width, c.height))
        .or_else(|| {
            state
                .geometry
                .map(|g| (g.pixel_width as u32, g.pixel_height as u32))
        })
        .unwrap_or((0, 0));
    let pixel_label = format!("{pixels_w} × {pixels_h} px");
    let point_label = match state.geometry {
        Some(g) => format!("{:.0} × {:.0} pt", g.point_width, g.point_height),
        None => "— pt".to_string(),
    };
    let scale_label = match state.geometry {
        Some(g) => format!("scale {:.1}", g.scale()),
        None => "scale —".to_string(),
    };

    let capturing = matches!(state.status, Status::Capturing);
    let button = el()
        .key("capture")
        .role("button")
        .label("Capture")
        .focusable(true)
        .padding(8.0)
        .radius(8.0)
        .fill(tok::accent(0, dark))
        .opacity(if capturing { 0.4 } else { 1.0 })
        .on_press(|state: &mut State| state.start_capture())
        .child(text("Capture").font(type_::LABEL).color(t.knob));

    let header = row()
        .w_full()
        .items_center()
        .gap(16.0)
        .child(text("HiDPI Capture").font(type_::TITLE).color(t.text))
        .child(el().grow(1.0))
        .child(text(pixel_label).font(type_::MONO_CAPTION).color(t.text_secondary))
        .child(text(point_label).font(type_::MONO_CAPTION).color(t.text_secondary))
        .child(text(scale_label).font(type_::MONO_CAPTION).color(t.text))
        .child(button);

    // 图片舞台：抓到图就按比例铺满，没有就放一块空画布，中间是放大的倍率。
    let mut stage = el().key("stage").w_full().grow(1.0).radius(12.0).fill(t.card);
    stage = match &state.captured {
        Some(captured) => stage.pixels_fit(&captured.pixels, SurfaceFit::Fit),
        None => match &state.status {
            Status::Capturing => stage
                .center()
                .child(text("Capturing…").font(type_::BODY).color(t.text)),
            Status::Failed(message) => stage
                .center()
                .child(text(message.clone()).font(type_::BODY).color(t.text_secondary)),
            // 还没抓时把倍率放大摆在舞台中央：这就是这个 demo 要证明的那个数字。
            Status::Idle => {
                let big = match state.geometry {
                    Some(g) => format!("{:.0}×", g.scale()),
                    None => "—".to_string(),
                };
                stage
                    .center()
                    .child(text(big).font(BIG_SCALE).color(t.control_off))
            }
        },
    };

    col()
        .w_full()
        .h_full()
        .padding(16.0)
        .gap(12.0)
        .fill(t.bg)
        .child(header)
        .child(stage)
}

/// 无头出图（`--snap --scene shot`）用的示例图。
///
/// 真实抓屏要屏幕录制权限，无头验证给不出来；这张图按当前屏幕的真实像素尺寸生成，
/// 于是窗口里的「像素 / 点 / 倍率」三个数字与真机抓屏时完全一致。
/// 正常运行路径永远不会用到它（只有 `--scene shot` 会注入）。
fn preview(state: &State) -> Captured {
    let (width, height) = state
        .geometry
        .map(|g| (g.pixel_width as u32, g.pixel_height as u32))
        .unwrap_or((640, 400));
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let red = (x * 255 / width) as u8;
            let green = (y * 255 / height) as u8;
            let blue = if x > width / 2 && y > height / 2 { 240 } else { 40 };
            rgba.extend_from_slice(&[red, green, blue, 255]);
        }
    }
    Captured {
        pixels: Pixels::from_rgba(width, height, rgba),
        width,
        height,
    }
}

fn main() {
    rune::run(AppSpec::<State> {
        scenes: &[("shot", |state: &mut State| state.captured = Some(preview(state)))],
        setup: Some(|state, waker| state.waker = Some(waker)),
        poll: Some(poll),
        ..AppSpec::new("HiDPI Capture", (960.0, 640.0), State::new, view)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry() -> DisplayGeometry {
        DisplayGeometry {
            pixel_width: 2880,
            pixel_height: 1800,
            point_width: 1440.0,
            point_height: 900.0,
        }
    }

    #[test]
    fn a_finished_capture_becomes_the_stage_image() {
        let mut state = State::new();
        state.status = Status::Capturing;
        // 假一张 2×1 的红黑两像素图，验证结果搬运路径（线程、锁、Pixels 都不参与）。
        state.slot = Some(Arc::new(Mutex::new(Some(Ok(capture::Shot {
            geometry: geometry(),
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 0, 255],
        })))));

        assert!(state.take_capture_result());
        let captured = state.captured.as_ref().expect("图片应该已经就位");
        assert_eq!((captured.width, captured.height), (2, 1));
        assert!(matches!(state.status, Status::Idle));
        // 结果只能搬一次：slot 被取走后不会重复触发重绘。
        assert!(!state.take_capture_result());
    }

    #[test]
    fn a_failed_capture_surfaces_its_message() {
        let mut state = State::new();
        state.status = Status::Capturing;
        state.slot = Some(Arc::new(Mutex::new(Some(Err("用户拒绝了屏幕录制".to_string())))));

        assert!(state.take_capture_result());
        assert!(state.captured.is_none());
        match &state.status {
            Status::Failed(message) => assert_eq!(message, "用户拒绝了屏幕录制"),
            _ => panic!("失败状态应该保留原因"),
        }
    }
}
