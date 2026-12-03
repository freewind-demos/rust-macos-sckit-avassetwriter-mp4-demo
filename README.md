# rust-macos-sckit-avassetwriter-mp4-demo

## 简介

这个 demo 只做一件事：在纯 Rust 里用 `objc2` 手写一个 Objective-C Delegate 类，接上 macOS 的 ScreenCaptureKit（`SCStream`），把屏幕实时帧喂给 `AVAssetWriter` 的硬件 H.264 编码器，最后落成一个 MP4 文件。

没有任何 Swift、没有任何 Objective-C 源文件，也没有桥接头文件：`SCStreamOutput` / `SCStreamDelegate` 这两个协议是用 `objc2::define_class!` 在 Rust 里直接实现的。界面用 `rune`，只有一个录制/停止按钮、已录帧数和时长。

## 快速开始

### 环境要求

macOS 14 或更高（ScreenCaptureKit 的 `SCStream` 从 12.3 起可用，但本项目按 14+ 编写）。Rust 1.85+（edition 2024）。第一次构建会从 GitHub 拉 rune 及其全套依赖，需要网络。

屏幕录制权限是系统级授权，不能由程序自己给：第一次真正点「录制」时系统会弹窗询问，也可以到「系统设置 → 隐私与安全性 → 屏幕录制」里手动勾选本程序。用 `cargo run` 跑时，被授权的主体是启动它的终端（Terminal / iTerm / VS Code），不是你写的这个二进制。

### 运行

```
cargo run
```

窗口里只有一个按钮：点「录制」开始采屏并硬编，再点一次「停止」结束并写成 MP4。输出文件固定写到系统临时目录下的 `sckit-avassetwriter-demo.mp4`，完整路径是 `std::env::temp_dir()` 拼上这个文件名；每次开始录制前会先删掉上一次的文件，因为 `AVAssetWriter` 不会覆盖已存在的文件。

只跑逻辑测试（不需要权限、不碰屏幕）：

```
cargo test
```

无头出图（真实 GPU 渲染但不弹窗），用来看界面长什么样：

```
cargo run -- --snap /tmp/idle.png --scale 2 --size 640x420
cargo run -- --snap /tmp/recorded.png --scale 2 --size 640x420 --scene recorded
```

第二个命令里的 `--scene recorded` 把界面钉在「录完 93 帧、0:03.1、已保存」的状态上，方便截图，不会真的录屏。

## 注意事项

**屏幕录制权限没给时，`SCShareableContent` 会给出一个空列表而不是一个明确的「没权限」错误。** 这个 demo 先调 `CGPreflightScreenCaptureAccess()` 预检，没权限就直接在界面上写「未授予屏幕录制权限」，省得对着 `no displays` 猜。授权之后必须重启进程，权限才会生效。

**H.264 与 `CVPixelBuffer` 都要求宽高是偶数。** H.264 默认用 4:2:0 色度采样，一个色度样本对应 2x2 亮度样本，宏块网格天然要求偶数边长。传奇数尺寸给 `AVAssetWriterInput` 或 `CVPixelBufferCreate` 时不会立刻报错，而是 `appendPixelBuffer` 返回 false、或者画面右边缘/下边缘出现撕裂式的花屏。所以本 demo 从显示器尺寸一路向下对齐到偶数，并且让 `SCStreamConfiguration` 的宽高与像素缓冲属性的宽高用的是同一份对齐后的数字——两处不一致时同样会出问题（帧被裁掉一条边或者尺寸对不上直接 append 失败）。对齐之前要先把点数乘上 `SCContentFilter` 的 `pointPixelScale` 换成真实像素，否则 Retina 屏会被录成一半分辨率。

**`CMSampleBuffer` 的时间戳是系统绝对时钟，不是从 0 开始。** 它是「机器开机以来」的时间，动辄几万秒。把它直接当 presentationTime 塞给 `AVAssetWriterInputPixelBufferAdaptor`，写出来的 MP4 会是一段几万秒的空档后面跟着几帧。本 demo 在第一帧回调时记下原点，之后每帧减去原点、再换到 600 的时基。`startSessionAtSourceTime` 传的也是 0，两边必须对上。

**采样缓冲的像素内存不属于你。** `SCStream` 交给你的是它自己复用的 IOSurface，下一帧回来就可能被覆写。所以回调里不能把这份缓冲的指针长期留着，也不能直接交给编码器去慢慢读。本 demo 的做法是锁住它、逐行拷进 adaptor 缓冲池给我们的那块缓冲、解锁，再 append。

**`finishWriting` 之后才能读文件。** 它是异步的，回调触发时文件才算写完；`stopCapture` 也要等它自己的 completion handler。顺序上先停流（回调不再进来）、再 `removeStreamOutput`、再 `markAsFinished`、最后 `finishWriting`，中间任何一步顺序反了都会让 writer 状态错乱。

**手动验证步骤**：`cargo run`，确认界面显示「就绪」和 0 帧。点「录制」，首次会弹权限窗，允许后按钮变红、帧数与时长开始跳动。录五六秒后点「停止」，状态变成「已保存 sckit-avassetwriter-demo.mp4」。然后用

```
ls -l "$(getconf DARWIN_USER_TEMP_DIR)"sckit-avassetwriter-demo.mp4
```

找到文件（或者直接在 Finder 里 `open` 那个路径），用 QuickTime 播放，确认画面是屏幕内容、时长与界面上的秒数一致。想确认编码器白名单也能用 `ffprobe` 看：`ffprobe -show_streams` 里的 `codec_name` 应该是 `h264`，`width` / `height` 应该是偶数。

本仓库的自动化验证只做到 `cargo build`、`cargo test` 和无头出图三件事，不会真的去录你的屏幕——录屏会干扰你当前的桌面操作。

## 教程

### 为什么要在 Rust 里手写一个 ObjC 类

`SCStream` 的帧是通过协议回调送出来的：`stream:didOutputSampleBuffer:ofType:`。这类「系统反向调用你」的接口没法用普通的 Rust 函数指针接，必须有一个真实的 Objective-C 对象当 delegate，并且这个对象的类要声明自己遵守 `SCStreamOutput` 与 `SCStreamDelegate`。

`objc2` 的 `define_class!` 就是干这个的：它在运行时调用 `objc_allocateClassPair` 建一个新类，把你的 Rust 方法注册成方法实现，再把类名注册进 ObjC 运行时。本 demo 里它长这样（省略了函数体）：

```rust
define_class!(
    #[unsafe(super(NSObject))]
    #[name = "DemoSCStreamOutput"]
    #[ivars = CaptureIvars]
    struct CaptureDelegate;

    unsafe impl NSObjectProtocol for CaptureDelegate {}

    unsafe impl SCStreamOutput for CaptureDelegate {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            self.encode_frame(sample_buffer);
        }
    }

    unsafe impl SCStreamDelegate for CaptureDelegate {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop_with_error(&self, _stream: &SCStream, error: &NSError) {
            // 把错误写进共享状态，UI 下一帧就能看到。
        }
    }
);
```

三个容易踩的点：

`unsafe impl NSObjectProtocol for CaptureDelegate {}` 这一行不能省。`SCStreamOutput` 和 `SCStreamDelegate` 都继承 `NSObjectProtocol`，而 `define_class!` 不会自动帮你补上这一层，缺了它编译期就会报「trait bound 不满足」。

`#[unsafe(method(...))]` 里的 selector 必须和头文件一字不差，包括冒号。这两个都是协议里的 optional 方法，写错名字不会有任何编译错误或运行时错误——只是永远不会被调用，表现为「点了录制、帧数一直是 0」。本 demo 的 selector 是对着 `~/.cargo/registry/src/*/objc2-screen-capture-kit-0.3.2/src/generated/SCStream.rs` 里的 `extern_protocol!` 声明逐个抄的，不是凭记忆写的。

`#[ivars = CaptureIvars]` 的字段就是实例变量。ObjC 的方法只有 `&self`，要改东西得靠内部可变性；本 demo 把「第一帧时间戳」放在 `Mutex<Option<CMTime>>` 里，因为回调来自另一条线程。实例变量必须在 `init` 之前就位：`Self::alloc().set_ivars(ivars)` 再 `msg_send![super(this), init]`，顺序反了会让 init 期间的任何回调读到未初始化的内存。

### 三条线程的分工

界面在主线程，采样回调在一条自建的串行 `DispatchQueue` 上，创建/销毁所有 ObjC 对象在一条专门的采集线程上。分清这三条线是这个 demo 里最要紧的结构决定：

```
UI 线程 ──指令(channel)──> 采集线程 ──创建/销毁──> SCStream / AVAssetWriter
   ↑                                            │
   └────只读快照 Arc<Mutex<Stats>>──── 采样回调线程（DispatchQueue）
```

`Retained<SCStream>`、`Retained<AVAssetWriter>` 这类句柄不是 `Send`，所以它们从来不跨线程搬运：采集线程负责建、负责拆，UI 线程只通过 `Arc<Mutex<Stats>>` 读一个帧数和一个秒数。回调要用的 adaptor 和 input 放在 delegate 的 ivars 里，跟着 ObjC 对象一起被 retain，天然活得比这次会话长。

采集线程自己还要放一个 `NSAutoreleasePool`：ObjC 的自动释放池是「每线程一个」的，主线程那个池管不到这条新线程，缺了它会看到内存只涨不还。

### 从显示器到 MP4 的完整链路

第一步是拿到可采集的内容。`getShareableContentWithCompletionHandler:` 是异步接口，本 demo 用一条 `std::sync::mpsc` channel 把「回调」转成「阻塞等待」——这不是偷懒，是因为接下来的所有步骤（建 filter、建 writer、开流）都必须在同一个线程上按顺序做。

拿到 `SCDisplay` 之后先算对齐后的宽高，再用它配 `SCStreamConfiguration`：`SCDisplay.width()` 返回的是点数（logical points），要乘上 `SCContentFilter.pointPixelScale()` 才是像素（内置 Retina 屏是 2 倍），乘完再向下取偶。像素格式选 `kCVPixelFormatType_32BGRA`，这是 ScreenCaptureKit 最省事的输出格式，也是 `AVAssetWriter` 直接吃得下的格式，中间不用再过一道格式转换；帧间隔用 `CMTimeMake(1, 30)`（绑定里是 `CMTime::new(1, 30)`）。

第二步是编码器。`AVAssetWriter` 用 `AVFileTypeMPEG4` 打开文件，`AVAssetWriterInput` 的 `outputSettings` 里必须给全三个键：`AVVideoCodecKey`（这里是 `AVVideoCodecTypeH264`）、`AVVideoWidthKey`、`AVVideoHeightKey`，少一个初始化时就会抛 ObjC 异常。`setExpectsMediaDataInRealTime(true)` 是实时流必须的，否则编码器会试图攒批。

`AVAssetWriterInputPixelBufferAdaptor` 的作用是提供一块「编码器友好」的缓冲池：池里的缓冲和编码器同源，省掉一次内部拷贝。给它传 `sourcePixelBufferAttributes` 时用的就是前面那份偶数宽高。这份属性字典的键来自 CoreVideo（`CFString`），而 adaptor 要的是 `NSDictionary`（`NSString` 键），两者是 toll-free bridged，本 demo 里用一个 `&CFString` 到 `&NSString` 的指针转换说明这件事。

第三步是一帧的处理，全在 `CaptureDelegate::encode_frame` 里：

```
CMSampleBuffer → image_buffer() → &CVPixelBuffer
   → 记下 / 减去第一帧时间戳
   → isReadyForMoreMediaData() 为假就丢帧
   → 从池里 create_pixel_buffer
   → lock 源 → 逐行 copy → unlock
   → adaptor.appendPixelBuffer:withPresentationTime:
```

`isReadyForMoreMediaData()` 为假时直接丢帧而不是等待，是实时采集该有的取舍：宁可掉一帧，也不要把回调队列堵住，堵住之后延迟只会越堆越大。

逐行拷贝而不是一次 `memcpy` 整块，是因为源和目标的 `CVPixelBufferGetBytesPerRow()` 由系统各自决定（通常按 64 字节对齐），两者不一定相等；一次拷整块会在 stride 不一致时把画面写成斜的。本 demo 每行拷 `min(源 stride, 目标 stride)` 字节，行数取两者高度的较小值。

第四步是收尾。`stopCapture` 等回调返回，摘掉 output，`markAsFinished`，再 `finishWritingWithCompletionHandler` 等回调返回——回调回来之后 MP4 才真正可读。这几个 completion handler 在本 demo 里都被转成 channel 上的阻塞等待，好处是「保存完成」这件事和界面上的状态切换是同一时刻，不会出现界面说「已保存」但文件还差最后几个字节的情况。

### 偶数对齐与时间换算为什么被抽成纯函数

`src/timing.rs` 里只有几个函数：`even_side`、`pixel_side`、`seconds_of`、`relative_time`、`format_duration`。它们不碰 ObjC、不碰 GPU、不需要屏幕录制权限，所以能被 `cargo test` 直接断言——而这个 demo 的其他部分（采集、编码）在自动化环境里没法验证。

其中 `even_side` / `pixel_side` 和 `relative_time` 正好对应上面两个最容易出错的地方：前者决定编码器收不收这帧、以及录下来的是不是原生分辨率，后者决定写出来的 MP4 时间轴对不对。测试里断言了「第一帧必须落在 0」「奇数边长向下取偶」「2 倍缩放下 1512 点得到 3024 像素」「scale 读不到时退回 1 倍」「反向时间戳夹到 0 而不是负数」这些具体行为。`CMTime` 是 `repr(C, packed(4))` 的结构体，字段是 pub 的，测试里直接构造即可，不需要 `unsafe` 的 `CMTimeMake`。

顺带一个编译期的坑：packed 结构体的字段不能直接取引用，`assert_eq!(time.value, 0)` 会触发 E0793（对未对齐字段创建引用是 UB），所以测试里先用一个小的取值函数把字段拷出来再比较。
