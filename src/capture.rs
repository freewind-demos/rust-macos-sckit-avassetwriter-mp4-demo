//! 屏幕采集 + 硬件编码这一半：`SCStream` 的 ObjC 代理、`AVAssetWriter` 的配置与收尾。
//!
//! 线程模型是本文件最需要先想清楚的地方，三句话：
//! - 采集线程（本文件 `Recorder::new` 里 spawn 的那条）独占创建/销毁所有 ObjC 对象；
//! - 采样回调跑在我们自己建的串行 `DispatchQueue` 上，不碰主线程；
//! - 主线程（UI）只能通过 `Arc<Mutex<Stats>>` 读计数，通过 channel 发指令。
//! 这样 ObjC 对象永远只在一条线程上被创建和释放，Rust 侧也没有把 `Retained<_>` 跨线程搬来搬去。

use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAssetWriter, AVAssetWriterInput, AVAssetWriterInputPixelBufferAdaptor, AVFileTypeMPEG4, AVMediaTypeVideo, AVVideoCodecKey,
    AVVideoCodecTypeH264, AVVideoHeightKey, AVVideoWidthKey,
};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_graphics::CGPreflightScreenCaptureAccess;
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool, CVPixelBufferUnlockBaseAddress, kCVReturnSuccess,
    kCVPixelBufferHeightKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSArray, NSAutoreleasePool, NSDictionary, NSError, NSNumber, NSString, NSURL};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput, SCStreamOutputType,
    SCWindow,
};

use crate::timing::{pixel_side, relative_time, seconds_of};

/// MP4 常用的时基。600 能整除常见的 24/25/30/50/60 fps，不会因为换算产生每帧都在抖的时间戳。
const OUTPUT_TIMESCALE: i32 = 600;
/// 目标帧率：屏幕采集按 30fps 走，够演示硬编，也不至于让队列一次堆几十帧。
const FRAME_RATE: i32 = 30;

/// 录制流程对外暴露的阶段。UI 只看这个枚举和两个数字。
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Idle,
    Starting,
    Recording,
    Finishing,
    Saved(PathBuf),
    Failed(String),
}

/// 主线程与采集线程之间唯一共享的状态。比较两个快照就能知道要不要重绘。
#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    pub phase: Phase,
    pub frames: u64,
    pub seconds: f64,
}

impl Stats {
    fn new() -> Self {
        Self { phase: Phase::Idle, frames: 0, seconds: 0.0 }
    }
}

enum Command {
    Start,
    Stop,
}

/// UI 侧握着的把手：发指令 + 读快照。真正的 ObjC 对象都在采集线程里。
pub struct Recorder {
    commands: Sender<Command>,
    stats: Arc<Mutex<Stats>>,
}

impl Recorder {
    pub fn new() -> Self {
        let (commands, incoming) = mpsc::channel();
        let stats = Arc::new(Mutex::new(Stats::new()));
        let worker_stats = Arc::clone(&stats);
        thread::Builder::new()
            .name("sckit-encoder".into())
            .spawn(move || worker(incoming, worker_stats))
            .expect("无法创建采集线程");
        Self { commands, stats }
    }

    /// 当前状态快照。锁中毒时退化成默认值而不是 panic：UI 不该因为一次回调出事而崩掉。
    pub fn snapshot(&self) -> Stats {
        self.stats.lock().map(|s| s.clone()).unwrap_or(Stats::new())
    }

    pub fn start(&self) {
        let _ = self.commands.send(Command::Start);
    }

    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }
}

impl Default for Recorder {
    fn default() -> Self {
        Self::new()
    }
}

/// 一次录制会话持有的全部 ObjC 对象。它只在采集线程里存活，用完即 drop。
struct Session {
    stream: Retained<SCStream>,
    writer: Retained<AVAssetWriter>,
    input: Retained<AVAssetWriterInput>,
    delegate: Retained<CaptureDelegate>,
    queue: dispatch2::DispatchRetained<DispatchQueue>,
    url: PathBuf,
}

fn worker(commands: Receiver<Command>, stats: Arc<Mutex<Stats>>) {
    // 采集线程会创建大量 Objective-C 对象，自己放一个 autorelease pool：
    // 主线程那个 pool 管不到这条线程，缺了它会看到「对象一直涨、内存不还」。
    let pool = unsafe { NSAutoreleasePool::new() };
    let mut session: Option<Session> = None;
    while let Ok(command) = commands.recv() {
        match command {
            Command::Start => {
                // 连点两次开始不会开出两条流：已经有会话就直接忽略。
                if session.is_none() {
                    session = open_session(&stats);
                }
            }
            Command::Stop => {
                if let Some(finished) = session.take() {
                    close_session(finished, &stats);
                }
            }
        }
    }
    drop(pool);
}

fn set_phase(stats: &Arc<Mutex<Stats>>, phase: Phase) {
    if let Ok(mut stats) = stats.lock() {
        stats.phase = phase;
    }
}

fn set_failed(stats: &Arc<Mutex<Stats>>, message: impl Into<String>) {
    set_phase(stats, Phase::Failed(message.into()));
}

fn open_session(stats: &Arc<Mutex<Stats>>) -> Option<Session> {
    set_phase(stats, Phase::Starting);
    match build_session(stats) {
        Ok(session) => {
            set_phase(stats, Phase::Recording);
            Some(session)
        }
        Err(message) => {
            set_failed(stats, message);
            None
        }
    }
}

/// 老老实实按「先权限、再内容、再编码器、最后开流」的顺序做，任何一步失败都返回一句能直接显示的中文。
fn build_session(stats: &Arc<Mutex<Stats>>) -> Result<Session, String> {
    // 先问权限：没有屏幕录制授权时，后面 SCShareableContent 会给出一个空列表，
    // 错误信息只有「no displays」，远不如这里直接说清楚。
    if !CGPreflightScreenCaptureAccess() {
        return Err("未授予屏幕录制权限".into());
    }

    let content = shareable_content().ok_or("获取可共享内容失败")?;
    let displays = unsafe { content.displays() };
    if displays.len() == 0 {
        return Err("没有可用显示器".into());
    }
    let display = displays.objectAtIndex(0);

    let excluded = NSArray::<SCWindow>::from_slice(&[]);
    let filter = unsafe { SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &excluded) };

    // 关键一步：向偶数对齐后再去配采集流，并且这个偶数尺寸同时用于
    // SCStreamConfiguration 与像素缓冲属性，两边必须完全一致。
    // `SCDisplay.width()` 是点数，乘上这个滤波器的像素缩放才是真实像素（Retina 上是 2 倍）。
    let scale = unsafe { filter.pointPixelScale() } as f64;
    let width = pixel_side(unsafe { display.width() } as i64, scale) as usize;
    let height = pixel_side(unsafe { display.height() } as i64, scale) as usize;

    let configuration = unsafe { SCStreamConfiguration::new() };
    unsafe {
        configuration.setWidth(width);
        configuration.setHeight(height);
        // BGRA 是 ScreenCaptureKit 最省事的格式，也是 AVAssetWriter 直接吃得下的格式，
        // 中间不需要 vImage 之类再转一道。
        configuration.setPixelFormat(kCVPixelFormatType_32BGRA);
        configuration.setScalesToFit(true);
        configuration.setShowsCursor(true);
        // 队列深度决定回调积压上限；积压太多时 fail 掉旧帧比无上限堆积更好。
        configuration.setQueueDepth(6);
        configuration.setMinimumFrameInterval(CMTime::new(1, FRAME_RATE));
    }

    let url = std::env::temp_dir().join("sckit-avassetwriter-demo.mp4");
    // AVAssetWriter 不会覆盖已有文件：目标存在时 startWriting 直接返回 false，
    // 且错误信息只有一句 "Cannot create file"，所以先删干净。
    let _ = std::fs::remove_file(&url);
    let ns_url = NSURL::from_file_path(&url).ok_or("输出路径无法转成 file URL")?;

    let writer = unsafe {
        AVAssetWriter::initWithURL_fileType_error(AVAssetWriter::alloc(), &ns_url, AVFileTypeMPEG4.unwrap())
    }
    .map_err(|error| format!("创建 AVAssetWriter 失败: {}", describe_error_ref(&error)))?;

    // 编码参数：H.264 + 偶数宽高。这三个键是「完整指定」的最低要求，缺一个 init 就会抛异常。
    let keys = unsafe { [AVVideoCodecKey.unwrap(), AVVideoWidthKey.unwrap(), AVVideoHeightKey.unwrap()] };
    let values: Vec<Retained<AnyObject>> = vec![
        unsafe { Retained::cast_unchecked(copy_static_string(AVVideoCodecTypeH264.unwrap())) },
        unsafe { Retained::cast_unchecked(NSNumber::new_usize(width)) },
        unsafe { Retained::cast_unchecked(NSNumber::new_usize(height)) },
    ];
    let settings: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_retained_objects(&keys, &values);

    let input = unsafe {
        AVAssetWriterInput::initWithMediaType_outputSettings(
            AVAssetWriterInput::alloc(),
            AVMediaTypeVideo.unwrap(),
            Some(&settings),
        )
    };
    // 实时流不能等编码器「攒够一批」再收，必须允许边到边编。
    unsafe { input.setExpectsMediaDataInRealTime(true) };
    if !unsafe { writer.canAddInput(&input) } {
        return Err("编码器拒绝了这组参数（宽高或码率非法）".into());
    }
    unsafe { writer.addInput(&input) };

    // 像素缓冲属性里同样写偶数宽高：adaptor 的缓冲池按这份属性造缓冲，
    // 与上面采集流的尺寸不一致时，append 会失败或者画面被裁掉一条边。
    let attribute_keys = unsafe {
        [
            cf_string_as_ns_string(kCVPixelBufferPixelFormatTypeKey),
            cf_string_as_ns_string(kCVPixelBufferWidthKey),
            cf_string_as_ns_string(kCVPixelBufferHeightKey),
        ]
    };
    let attribute_values: Vec<Retained<AnyObject>> = vec![
        unsafe { Retained::cast_unchecked(NSNumber::new_u32(kCVPixelFormatType_32BGRA)) },
        unsafe { Retained::cast_unchecked(NSNumber::new_usize(width)) },
        unsafe { Retained::cast_unchecked(NSNumber::new_usize(height)) },
    ];
    let attributes: Retained<NSDictionary<NSString, AnyObject>> =
        NSDictionary::from_retained_objects(&attribute_keys, &attribute_values);
    let adaptor = unsafe {
        AVAssetWriterInputPixelBufferAdaptor::initWithAssetWriterInput_sourcePixelBufferAttributes(
            AVAssetWriterInputPixelBufferAdaptor::alloc(),
            &input,
            Some(&attributes),
        )
    };
    let pool = unsafe { adaptor.pixelBufferPool() };

    if !unsafe { writer.startWriting() } {
        return Err(format!("startWriting 失败: {}", unsafe { describe_writer_error(&writer) }));
    }
    // 会话起点钉在 0：回调里会把每个绝对时间戳减去第一帧，得到的相对时间正好对上这条时间轴。
    unsafe { writer.startSessionAtSourceTime(CMTime::new(0, OUTPUT_TIMESCALE)) };

    // 采样回调放在自建串行队列上：SCStream 的默认队列由系统内部决定，
    // 自己建一条能让「回调线程」这件事在代码里显式可见。
    let queue = DispatchQueue::new("demo.sckit.samples", None);

    let delegate = CaptureDelegate::new(adaptor, input.clone(), pool, Arc::clone(stats), width, height);
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &configuration,
            Some(ProtocolObject::from_ref(&*delegate)),
        )
    };
    unsafe {
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*delegate),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .map_err(|error| format!("addStreamOutput 失败: {}", error.localizedDescription()))?;
    }
    start_capture(&stream)?;

    Ok(Session { stream, writer, input, delegate, queue, url })
}

fn close_session(session: Session, stats: &Arc<Mutex<Stats>>) {
    set_phase(stats, Phase::Finishing);
    let Session { stream, writer, input, delegate, queue, url } = session;

    // 顺序不能反：先停流（回调不再进来），再摘 output、封 input，最后 finishWriting。
    // 反过来会让 finishWriting 与 appendPixelBuffer 撞在同一份 writer 状态上。
    // 先立这个旗子：`stopCapture` 返回时仍可能有一两个已排队但没跑完的采样回调，
    // 它们要靠这个标记自行退出，否则会与下面的 `markAsFinished` / `finishWriting` 撞车。
    delegate.ivars().closed.store(true, Ordering::Relaxed);
    let stopped = stop_capture(&stream);
    unsafe {
        let _ = stream.removeStreamOutput_type_error(ProtocolObject::from_ref(&*delegate), SCStreamOutputType::Screen);
    }
    unsafe { input.markAsFinished() };

    let finished = finish_writing(&writer);
    drop(queue);
    match (stopped, finished) {
        (Err(message), _) => set_failed(stats, message),
        (Ok(()), Ok(())) => set_phase(stats, Phase::Saved(url)),
        (Ok(()), Err(message)) => set_failed(stats, message),
    }
}

/// `getShareableContentWithCompletionHandler` 是异步的，这里用 channel 把一次回调转成一次阻塞等待。
/// 20 秒的上限只是保底，正常情况几十毫秒就回来了。
fn shareable_content() -> Option<Retained<SCShareableContent>> {
    let (sender, receiver) = mpsc::channel();
    let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let content = unsafe { Retained::retain(content) };
        let message = unsafe { error.as_ref() }.map(describe_error_ref);
        let _ = sender.send((content, message));
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
    match receiver.recv_timeout(Duration::from_secs(20)) {
        Ok((Some(content), _)) => Some(content),
        Ok((None, message)) => {
            eprintln!("SCShareableContent: {}", message.unwrap_or_else(|| "无错误信息".into()));
            None
        }
        Err(error) => {
            eprintln!("SCShareableContent 超时: {error}");
            None
        }
    }
}

fn start_capture(stream: &SCStream) -> Result<(), String> {
    let (sender, receiver) = mpsc::channel();
    let handler = RcBlock::new(move |error: *mut NSError| {
        let message = unsafe { error.as_ref() }.map(describe_error_ref);
        let _ = sender.send(message);
    });
    unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };
    match receiver.recv_timeout(Duration::from_secs(20)) {
        Ok(None) => Ok(()),
        Ok(Some(message)) => Err(format!("startCapture 失败: {message}")),
        Err(error) => Err(format!("startCapture 超时: {error}")),
    }
}

fn stop_capture(stream: &SCStream) -> Result<(), String> {
    let (sender, receiver) = mpsc::channel();
    let handler = RcBlock::new(move |error: *mut NSError| {
        let message = unsafe { error.as_ref() }.map(describe_error_ref);
        let _ = sender.send(message);
    });
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&handler)) };
    match receiver.recv_timeout(Duration::from_secs(20)) {
        Ok(None) => Ok(()),
        Ok(Some(message)) => Err(format!("stopCapture 失败: {message}")),
        Err(error) => Err(format!("stopCapture 超时: {error}")),
    }
}

/// `finishWriting` 也是异步的：它会等编码器把尾部数据刷完（可能几十毫秒到几秒）。
/// 这里阻塞在 channel 上等回调，正好让「保存完成」与 UI 上的状态切换对齐。
fn finish_writing(writer: &AVAssetWriter) -> Result<(), String> {
    let (sender, receiver) = mpsc::channel();
    let handler = RcBlock::new(move || {
        let _ = sender.send(());
    });
    unsafe { writer.finishWritingWithCompletionHandler(&handler) };
    match receiver.recv_timeout(Duration::from_secs(60)) {
        Ok(()) => {
            // 回调没带错误信息，得自己问 writer 的状态。
            let status = unsafe { writer.status() };
            match status.0 {
                2 => Ok(()), // AVAssetWriterStatusCompleted
                _ => Err(format!("finishWriting 失败: {}", unsafe { describe_writer_error(writer) })),
            }
        }
        Err(error) => Err(format!("finishWriting 超时: {error}")),
    }
}

fn describe_error_ref(error: &NSError) -> String {
    error.localizedDescription().to_string()
}

unsafe fn describe_writer_error(writer: &AVAssetWriter) -> String {
    match unsafe { writer.error() } {
        Some(error) => describe_error_ref(&error),
        None => "writer 状态不是 completed，且没有给出错误信息".into(),
    }
}

/// 静态 NSString（比如 `AVVideoCodecTypeH264`）要放进 `NSDictionary` 得先拿到一个 `Retained`。
/// 这些常量字符串由框架永生持有，retain 一次只是把「借来的引用」变成「我持有的引用」。
fn copy_static_string(value: &NSString) -> Retained<NSString> {
    unsafe { Retained::retain(value as *const NSString as *mut NSString) }.expect("静态字符串不可能为空")
}

/// `CFString` 与 `NSString` 是 toll-free bridged：同一块内存，只是 Rust 侧的类型名不同。
/// 像素缓冲属性的键来自 CoreVideo（CFString），而 adaptor 要的是 NSDictionary（NSString 键）。
unsafe fn cf_string_as_ns_string(value: &CFString) -> &'static NSString {
    unsafe { &*(value as *const CFString as *const NSString) }
}

/// 采样回调要用的全部东西。放在 ivars 里，跟着 ObjC 对象一起被 retain/release。
struct CaptureIvars {
    adaptor: Retained<AVAssetWriterInputPixelBufferAdaptor>,
    input: Retained<AVAssetWriterInput>,
    pool: Option<Retained<CVPixelBufferPool>>,
    stats: Arc<Mutex<Stats>>,
    /// 第一帧的时间戳。只在第一次回调时写入，此后所有帧都以它为原点。
    origin: Mutex<Option<CMTime>>,
    /// 会话收尾时置位：此后到达的采样回调一律不碰 writer。
    closed: AtomicBool,
    width: usize,
    height: usize,
}

define_class!(
    // 继承 NSObject：`SCStreamOutput` / `SCStreamDelegate` 都是 NSObject 协议的子协议。
    #[unsafe(super(NSObject))]
    // 显式给个唯一类名，方便在 lldb / Instruments 里认出来这把是我们自己定义的类。
    #[name = "DemoSCStreamOutput"]
    #[ivars = CaptureIvars]
    struct CaptureDelegate;

    // 两个采集协议都继承 NSObject 协议，必须先显式声明这一层，否则协议实现不成立。
    unsafe impl NSObjectProtocol for CaptureDelegate {}

    unsafe impl SCStreamOutput for CaptureDelegate {
        // selector 必须一字不差：`stream:didOutputSampleBuffer:ofType:`。
        // 这是协议里的 optional 方法，写错名字不会报错，只会永远收不到帧。
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output_sample_buffer(
            &self,
            _stream: &SCStream,
            sample_buffer: &CMSampleBuffer,
            r#type: SCStreamOutputType,
        ) {
            // 同一个 output 以后可能被加上音频/麦克风类型，这里只处理屏幕帧。
            if r#type.0 != SCStreamOutputType::Screen.0 {
                return;
            }
            self.encode_frame(sample_buffer);
        }
    }

    unsafe impl SCStreamDelegate for CaptureDelegate {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop_with_error(&self, _stream: &SCStream, error: &NSError) {
            let message = error.localizedDescription().to_string();
            if let Ok(mut stats) = self.ivars().stats.lock() {
                stats.phase = Phase::Failed(message);
            }
        }
    }
);

impl CaptureDelegate {
    fn new(
        adaptor: Retained<AVAssetWriterInputPixelBufferAdaptor>,
        input: Retained<AVAssetWriterInput>,
        pool: Option<Retained<CVPixelBufferPool>>,
        stats: Arc<Mutex<Stats>>,
        width: usize,
        height: usize,
    ) -> Retained<Self> {
        let ivars = CaptureIvars {
            adaptor,
            input,
            pool,
            stats,
            origin: Mutex::new(None),
            closed: AtomicBool::new(false),
            width,
            height,
        };
        // 先 assign ivars 再 init：objc2 要求 ivars 在 `init` 之前就位，否则 init 期间的
        // 任何回调都会读到未初始化的内存。
        let this = Self::alloc().set_ivars(ivars);
        unsafe { msg_send![super(this), init] }
    }

    /// 一帧的完整路径：拿到 CVPixelBuffer → 锁住读数据 → 拷进编码器自己的缓冲 → 附上相对时间送编。
    fn encode_frame(&self, sample_buffer: &CMSampleBuffer) {
        let ivars = self.ivars();

        if ivars.closed.load(Ordering::Relaxed) {
            return;
        }

        // sample buffer 里包的就是 CVPixelBuffer。`image_buffer()` 返回的是一份 +1 的引用，
        // 这里持有到本帧处理完，下一帧不会把它从脚下抽走。
        let Some(image) = (unsafe { sample_buffer.image_buffer() }) else { return };
        // SAFETY: CVImageBuffer 就是 CVPixelBuffer 的基类型（CoreVideo 里两者是同一个 CF 类型）。
        let source: &CVPixelBuffer = &image;

        let presentation = unsafe { sample_buffer.presentation_time_stamp() };
        // 第一帧落原点；之后每帧都减它。缺了这一步，写出的 MP4 开头会是一段几万秒的空档
        // （因为 CMSampleBuffer 带的是系统绝对时钟）。
        let origin = {
            let Ok(mut origin) = ivars.origin.lock() else { return };
            *origin.get_or_insert(presentation)
        };

        // 编码器忙的时候直接丢帧：实时采集宁可掉帧，也不要阻塞回调队列把延迟越堆越大。
        if !unsafe { ivars.input.isReadyForMoreMediaData() } {
            return;
        }

        let mut raw: *mut CVPixelBuffer = std::ptr::null_mut();
        let slot = NonNull::from(&mut raw);
        // 优先用 adaptor 的缓冲池：池里的缓冲和编码器同源，能少一次像素格式转换。
        let created = match &ivars.pool {
            Some(pool) => unsafe { CVPixelBufferPool::create_pixel_buffer(None, pool, slot) },
            None => unsafe {
                CVPixelBufferCreate(None, ivars.width, ivars.height, kCVPixelFormatType_32BGRA, None, slot)
            },
        };
        if created != kCVReturnSuccess {
            return;
        }
        let Some(raw) = NonNull::new(raw) else { return };
        // SAFETY: `create_pixel_buffer` 返回的是 +1 持有的缓冲，交给 CFRetained 在作用域结束时释放。
        let destination = unsafe { CFRetained::from_raw(raw) };

        if !copy_pixels(source, &destination) {
            return;
        }

        let time = relative_time(presentation, origin, OUTPUT_TIMESCALE);
        if unsafe { ivars.adaptor.appendPixelBuffer_withPresentationTime(&destination, time) } {
            if let Ok(mut stats) = ivars.stats.lock() {
                stats.frames += 1;
                stats.seconds = seconds_of(time);
            }
        }
    }
}

/// 把源帧的像素逐行拷到目标缓冲。锁与解锁必须成对，且两个缓冲的锁都在同一个作用域内释放。
///
/// 为什么要自己拷：`SCStream` 给的缓冲归采集系统所有，下一帧回来就被复用；
/// 直接把它塞给编码器会让编码器读到正在被覆写的内存，出现撕裂或花屏。
fn copy_pixels(source: &CVPixelBuffer, destination: &CVPixelBuffer) -> bool {
    // SAFETY: 两个缓冲都来自本帧已经校验过的 CVPixelBuffer，锁/解锁成对调用。
    if unsafe { CVPixelBufferLockBaseAddress(source, CVPixelBufferLockFlags::ReadOnly) } != kCVReturnSuccess {
        return false;
    }
    let locked =
        unsafe { CVPixelBufferLockBaseAddress(destination, CVPixelBufferLockFlags::empty()) } == kCVReturnSuccess;
    if locked {
        let source_stride = CVPixelBufferGetBytesPerRow(source);
        let destination_stride = CVPixelBufferGetBytesPerRow(destination);
        let rows = CVPixelBufferGetHeight(destination).min(CVPixelBufferGetHeight(source));
        // 两边的 stride 都由系统决定（通常按 64 字节对齐），不一定相等，所以只能逐行拷。
        // 一次拷多少取两者较小的 stride，避免写越界。
        let bytes = source_stride.min(destination_stride);
        let source_base = CVPixelBufferGetBaseAddress(source) as *const u8;
        let destination_base = CVPixelBufferGetBaseAddress(destination) as *mut u8;
        if !source_base.is_null() && !destination_base.is_null() {
            for row in 0..rows {
                // SAFETY: 两个缓冲都已锁住，行号 < rows <= 高度，列偏移 < stride，落在各自分配范围内。
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        source_base.add(row * source_stride),
                        destination_base.add(row * destination_stride),
                        bytes,
                    );
                }
            }
        }
        unsafe { CVPixelBufferUnlockBaseAddress(destination, CVPixelBufferLockFlags::empty()) };
    }
    unsafe { CVPixelBufferUnlockBaseAddress(source, CVPixelBufferLockFlags::ReadOnly) };
    locked
}
