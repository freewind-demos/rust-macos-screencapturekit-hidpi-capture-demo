# rust-macos-screencapturekit-hidpi-capture-demo

## 简介

用纯 Rust 调 macOS 的 ScreenCaptureKit，静默抓一张「鼠标所在那块显示器」的整屏截图，并按它的原生像素尺寸显示出来。

这个 demo 只验证一件事：**怎么抓出一张高清、颜色准确的截图**。为了这一件事，路上必须绕开三个坑，它们会各自毁掉一半效果：

1. ScreenCaptureKit 的回调跑在苹果内部的串行 XPC 队列上，在回调里同步等待另一个 SCK 回调 = 死锁，界面永远停在「抓取中」；
2. Retina 屏上用错尺寸 API，抓出来的是 1x 图，放到 2x 屏上就是糊的；
3. 显示器原生色域是 Display P3 时，把原生字节当 sRGB 上传，整张图发灰发浑。

界面打开就能看到当前屏幕的物理像素、逻辑点与倍率（这些读数不需要任何权限），点一次 Capture 抓图。抓到的图直接铺在窗口里。

## 快速开始

### 环境要求

- macOS 14 或更新（ScreenCaptureKit 的 `SCScreenshotManager` 从 macOS 14 开始有）。
- Rust 1.85+（本项目用 edition 2024）。
- 首次编译要从 git 拉 rune 与它的整套依赖（wgpu、winit 等），大约一两分钟；之后是增量编译。

### 运行

```bash
cargo run
```

窗口打开后点右上角的 Capture。第一次点会弹出系统的「屏幕录制」授权框，允许之后**再点一次**；如果之前拒绝过，需要去「系统设置 → 隐私与安全性 → 屏幕录制」里勾选运行它的终端（或这个可执行文件），然后重启该进程，权限才会生效。

不弹窗的验证方式（真实 GPU 渲染，但不出窗口）：

```bash
# 空舞台：显示真实的像素/点/倍率
cargo run -- --snap /tmp/default.png --scale 2 --size 960x640

# 带图：用一张按当前屏幕像素尺寸生成的示例图占位（真实抓图需要授权，无头环境给不了）
cargo run -- --snap /tmp/shot.png --scale 2 --size 960x640 --scene shot
```

纯逻辑的单元测试（倍率换算、BGRA 解包、后台结果搬运）：

```bash
cargo test
```

## 注意事项

**屏幕录制权限不能靠代码绕过。** macOS 14+ 的 TCC 会弹一次授权框，拒绝之后 `SCShareableContent` 的回调会带着 `NSError` 回来，界面会把这句话显示出来。改完系统设置必须重启进程，否则老进程拿到的还是旧的授权结果。

**第一次抓图会慢。** 授权框弹出来时回调一直不返回，要等用户点掉才继续。所以代码给等待设了 60 秒超时，超时只是兜底，避免后台线程永远挂着。

**别在后台线程之外等结果。** 抓屏本身要等 XPC 回调，如果在主线程上同步等，窗口会直接冻住（不重绘、不响应）。这个 demo 把抓屏整个扔到工作线程，结果放在 `Arc<Mutex<Option<Result<...>>>>` 里，界面每帧 `poll` 一次。

**HDR 屏会返回 64 位像素。** 没有动 `captureDynamicRange` 时默认是 SDR，输出就是 32 位 BGRA；一旦改成 HDR，SCK 会返回 `'RGhA'`（每像素 8 字节的半浮点），本 demo 会检测到 `bitsPerPixel != 32` 直接报错，而不是把半浮点当字节解出一张乱图。

**多屏是按鼠标位置选的。** 用 `CGEvent` 的指针位置和每块屏的 `CGDisplayBounds` 做包含判断；指针正好落在屏幕之间的空隙时退回第一块可用屏，不让抓图直接失败。

**这个 demo 只抓一张静图。** 不做录屏、不做窗口级抓取、不驻留后台。抓完的图直接在内存里给 rune 的 `Pixels`，不落盘。

## 教程

### 1. 先用 CoreGraphics 找到「鼠标在哪块屏」，算出倍率

这一步不需要任何权限，所以界面一打开就能显示真实的像素/点/倍率：

```rust
// 枚举所有活动显示器
CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count);
// 每块屏的逻辑点矩形 + 物理像素尺寸
let bounds = CGDisplayBounds(display_id);            // 逻辑点
let mode = CGDisplayCopyDisplayMode(display_id)?;
let pixel_width = CGDisplayMode::pixel_width(Some(&mode));   // 物理像素
```

`scale = pixel_width / bounds.width`。这里有个容易翻车的细节：**不能用 `CGDisplayPixelsWide`**。它在 Retina 上返回的是逻辑点宽度（1440），不是 backing 像素（2880），拿它算倍率永远得到 1.0，抓出来的图就是 1x 的糊图。真正的像素尺寸只有 display mode 的 `pixelWidth/pixelHeight` 才有。

同理，倍率不能四舍五入成整数：macOS 的「更多空间」缩放模式下这个比值可能是 1.67 这类非整数，写死 2.0 会让请求尺寸偏大或偏小，SCK 就会自己做缩放。

倍率换算与「点落在哪块屏」这两件事被抽成了 `src/geometry.rs` 里的纯函数，用单元测试锁死（包括 0 尺寸显示器这种异常值）。

### 2. 两段式回调：枚举不能等截图

ScreenCaptureKit 的两个 API 都是回调式的：

```rust
SCShareableContent::getShareableContentWithCompletionHandler(handler);   // 第一次：拿到可抓的显示器
SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(&filter, &config, shot); // 第二次：拿图
```

坑在于：这两个回调跑在**苹果框架内部同一条串行 XPC 队列**上。如果你在枚举回调里写 `rx.recv()` 等截图结果，截图回调就排在同一个队列后面永远轮不到，于是自己等自己——死锁，而且不报错，只是界面一直转圈。

本 demo 的写法是：

- 枚举回调里只做三件事：按 `displayID` 挑出目标 `SCDisplay`、建 `SCContentFilter`、**发起**截图请求（这个调用本身是异步的，立刻返回）；
- 枚举回调立刻返回，把 XPC 队列让出来；
- 真正等结果的是外面的工作线程（`mpsc::Receiver::recv_timeout`），它跟 XPC 队列不是同一条线程。

工作线程靠 `std::thread::spawn` 起，抓到图后写进共享槽位并调用 rune 的 `Waker` 唤醒窗口；界面的 `poll` 每一帧把槽位取走一次。这样从「点击」到「出图」全程主线程都没有阻塞过。

顺带一个对象生命周期的坑：`SCStreamConfiguration` 和 `SCContentFilter` 在枚举回调返回后就被捕获进了截图回调的 block 里（`let _alive = (&filter_keep, &config_keep);`），保证异步回调真正触发时它们还活着。

### 3. 要满分辨率：宽高喂像素，还要关掉缩放

```rust
config.setWidth(pixel_width);      // 物理像素，不是逻辑点
config.setHeight(pixel_height);
config.setScalesToFit(false);      // 请求尺寸大于源尺寸时也允许放大
config.setCaptureResolution(SCCaptureResolutionType::Best);  // 别让系统降采样省电
```

`width/height` 是像素单位。喂逻辑点的话，SCK 就按那个尺寸出图，等于自己在做 1x 降采样，后面的 UI 再怎么放大也补不回细节——这就是「Retina 发糊」的实际来源。

### 4. 颜色：强制 sRGB，再按真正的字节顺序解包

```rust
config.setColorSpaceName(kCGColorSpaceSRGB);                    // 关键一步
config.setPixelFormat(u32::from_be_bytes(*b"BGRA"));            // 'BGRA'
```

显示器原色域是 Display P3 时，SCK 默认交出的是 P3 编码的字节。这些字节里 R/G/B 数值的含义跟 sRGB 不同，当成 sRGB 直接上传给 GPU，颜色会整体发灰、发浑（同一个数值在 P3 里代表更饱和的颜色，但显示器按 sRGB 解释）。指定 `colorSpaceName = kCGColorSpaceSRGB` 让系统先做色彩空间转换，拿到的字节就可以当 sRGB 用了。

`'BGRA'` 在 CoreGraphics 的头文件里写作 **packed little-endian ARGB8888**：按内存顺序读是 B、G、R、A。rune 的 `Pixels::from_rgba` 要的是 R、G、B、A，所以必须换位，不然红蓝互换。

还有一个隐藏坑：`CGImage::bytes_per_row` 通常大于 `width * 4`（CoreGraphics 会把每行补齐到 16 字节边界）。解包时不按行步长跳，第二行开始就会整体斜切。`src/bgra.rs` 的 `bgra_to_rgba` 就是为这个写的纯函数，用假字节数组做了单元测试：通道顺序、行尾补齐、行步长非法、缓冲区截断四种情况。

### 5. 把图交给 UI

```rust
// 截图回调里：CGImage → RGBA 字节（必须当场拷走，回调返回后 CGImage 就可能被释放）
let provider = CGImage::data_provider(Some(image))?;
let bytes = CGDataProvider::data(Some(&provider))?.to_vec();
let rgba = bgra_to_rgba(width, height, bytes_per_row, &bytes)?;

// 界面上：直接当作可替换的像素图
stage.pixels_fit(&captured.pixels, SurfaceFit::Fit)
```

`Pixels::from_rgba` 直接吃掉 `Vec<u8>`，不额外拷贝；rune 上传纹理时读的就是这块内存。

### 代码结构

- `src/geometry.rs`：倍率换算 `DisplayGeometry::scale` 与点包含判断 `DisplayBounds::contains`，纯数学，有单元测试。
- `src/bgra.rs`：BGRA → RGBA 解包，纯字节运算，有单元测试。
- `src/capture.rs`：CoreGraphics 定位显示器 + ScreenCaptureKit 两段式抓图，全部在 macOS 上；其他平台是返回错误的空实现。
- `src/main.rs`：rune 界面、后台线程与结果搬运、`--scene shot` 用的示例图。
