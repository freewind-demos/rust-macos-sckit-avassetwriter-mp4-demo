//! 与挑系统 API 无关的纯数学：像素尺寸的偶数对齐、CMTime 的相对时间换算、时长文本。
//!
//! 单独抽出来的理由：这几件事是这个 demo 里唯一可以在没有屏幕录制权限、
//! 没有 GPU、没有 ObjC 运行时的情况下断言的逻辑，用 `cargo test` 就能盯住。

use objc2_core_media::{CMTime, CMTimeFlags};

/// 把任意像素边长对齐到偶数（向下取，最小 2）。
///
/// 为什么要对齐：H.264 的默认 profile 用 4:2:0 色度采样，一个色度样本对应 2x2 的亮度样本，
/// 所以宏块网格要求宽高都是偶数；`AVAssetWriterInput` 与 `CVPixelBufferCreate` 拿到奇数尺寸时
/// 不会立刻报错，而是编码失败或者画面右/下边缘撕裂（花屏）。
/// 向下取偶而不是四舍五入：取偶后一定小于等于原尺寸，不会因放大而越出显示器范围。
pub fn even_side(value: i64) -> i64 {
    if value < 2 { 2 } else { value - value.rem_euclid(2) }
}

/// 把「显示器点数 × backing scale」算成真实的像素边长，并对齐到偶数。
///
/// `SCDisplay.width()` 给的是点数（logical points），而 `SCStreamConfiguration` 的宽高、
/// 像素缓冲的宽高都是像素。Retina 屏的 scale 是 2，不乘就会把 2880x1800 的屏幕录成 1440x900。
pub fn pixel_side(points: i64, scale: f64) -> i64 {
    // scale 异常（NaN / 0 / 负数）时退回 1.0，宁可录小一点，不能录出一个 2x2 的视频。
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    even_side((points as f64 * scale).round() as i64)
}

/// CMTime 的秒数（timescale 非法时按 0 处理，避免除零得到 NaN 污染后续取整）。
pub fn seconds_of(time: CMTime) -> f64 {
    if time.timescale <= 0 {
        return 0.0;
    }
    time.value as f64 / time.timescale as f64
}

/// 把绝对时间戳换成「相对第一帧」的时间，并换到统一的输出时基上。
///
/// 为什么要减第一帧：`AVAssetWriterInputPixelBufferAdaptor` 的 presentationTime 是相对
/// 会话起点（我们 `startSessionAtSourceTime` 传的是 0）的时间轴，而 `CMSampleBuffer`
/// 带的是系统的绝对时钟（机器开机以来的时间，动辄几万秒）。直接往 adaptor 塞绝对时间，
/// 写出的 MP4 会是一段「几万秒空档 + 末尾几帧」的视频。
///
/// 为什么同时换时基：SCStream 给的 timescale 可能是 1_000_000_000 级，
/// 而 MP4 里常用 600，先把秒数算出来再乘目标 timescale，可避免整数溢出与累加误差。
pub fn relative_time(presentation: CMTime, origin: CMTime, timescale: i32) -> CMTime {
    let seconds = (seconds_of(presentation) - seconds_of(origin)).max(0.0);
    let value = (seconds * timescale as f64).round() as i64;
    CMTime {
        value,
        timescale,
        // 手写 CMTime 结构体而不是走 CMTimeMake：CMTimeMake 是 unsafe 的 C 函数，
        // 而这里只是把三个已知字段填好，安全地构造出一个可用的 CMTime。
        flags: CMTimeFlags::Valid,
        epoch: 0,
    }
}

/// 时长文本，形如 `0:03.4` / `1:05.0`：主界面只有一个字段，不需要毫秒。
pub fn format_duration(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 { seconds } else { 0.0 };
    // 先把整个时长换成「十分之一秒」的整数，再拆分/秒。
    // 若先算分钟再对秒四舍五入，59.96s 会变成 0:60.0（分不进位），是个很隐蔽的显示 bug。
    let total_tenths = (total * 10.0).round() as u64;
    let minutes = total_tenths / 600;
    let rest = total_tenths % 600;
    format!("{}:{:02}.{}", minutes, rest / 10, rest % 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试里手工造 CMTime：结构体字段是 pub 的，不需要 unsafe 的 CMTimeMake。
    fn time(value: i64, timescale: i32) -> CMTime {
        CMTime { value, timescale, flags: CMTimeFlags::Valid, epoch: 0 }
    }

    // CMTime 在绑定里是 `#[repr(C, packed(4))]`，直接 `assert_eq!(t.value, ..)` 会为字段
    // 创建一个未对齐的引用（编译器直接报 E0793）。所以先拷成普通值再比较。
    fn value_of(time: CMTime) -> i64 {
        time.value
    }

    fn timescale_of(time: CMTime) -> i32 {
        time.timescale
    }

    fn is_valid(time: CMTime) -> bool {
        time.flags.contains(CMTimeFlags::Valid)
    }

    #[test]
    fn odd_sides_are_rounded_down_to_even() {
        assert_eq!(even_side(1920), 1920, "偶数原样保留");
        assert_eq!(even_side(1921), 1920, "奇数向下取偶");
        assert_eq!(even_side(1729), 1728);
        assert_eq!(even_side(1080), 1080);
        assert_eq!(even_side(1), 2, "过小的尺寸兜底到 2，避免 0 尺寸缓冲");
        assert_eq!(even_side(0), 2);
        assert_eq!(even_side(-7), 2);
    }

    #[test]
    fn zero_size_display_still_yields_even_pair() {
        // 真实场景：显示器分辨率或窗口尺寸异常时，宽高都退化成 2，而不是 0。
        assert_eq!((even_side(0), even_side(0)), (2, 2));
        assert_eq!(even_side(1513) % 2, 0);
    }

    #[test]
    fn retina_scale_is_applied_before_evening_out() {
        // 1512x982 点的内置屏，2 倍缩放下是 3024x1964 像素，两边都是偶数。
        assert_eq!(pixel_side(1512, 2.0), 3024);
        assert_eq!(pixel_side(982, 2.0), 1964);
        // 外接屏常见 1 倍：2560x1440 点就是 2560x1440 像素。
        assert_eq!(pixel_side(2560, 1.0), 2560);
        // 1 倍下的奇数分辨率（比如 1367）也得被拉回偶数。
        assert_eq!(pixel_side(1367, 1.0), 1366);
        // scale 读不到时退回 1.0，而不是算出 0 或 NaN。
        assert_eq!(pixel_side(800, 0.0), 800);
        assert_eq!(pixel_side(800, f64::NAN), 800);
        assert_eq!(pixel_side(800, -2.0), 800);
    }

    #[test]
    fn first_frame_becomes_time_zero() {
        let origin = time(3_000_000, 1_000_000_000);
        let first = relative_time(origin, origin, 600);
        assert_eq!(value_of(first), 0, "第一帧必须落在 0，否则 MP4 前面会多出一段空档");
        assert_eq!(timescale_of(first), 600);
        assert!(is_valid(first), "标志位要带上 Valid，否则 adaptor 认为时间非法");
    }

    #[test]
    fn later_frames_are_relative_offsets_in_the_output_timescale() {
        let origin = time(3_000_000, 1_000_000_000); // 0.003s
        let frame = time(1_503_000_000, 1_000_000_000); // 1.503s
        let rel = relative_time(frame, origin, 600);
        assert_eq!(seconds_of(rel), 1.5, "1.503 - 0.003 = 1.5 秒");
        assert_eq!(value_of(rel), 900, "1.5 秒在 600 时基上是 900");
    }

    #[test]
    fn timescales_differing_is_handled_by_going_through_seconds() {
        let origin = time(0, 1);
        let frame = time(1, 3); // 1/3 秒
        assert_eq!(value_of(relative_time(frame, origin, 600)), 200);
        // 反向（时间戳早于起点）夹到 0，不产生负时间：负的 presentationTime 会被 adaptor 拒绝。
        assert_eq!(value_of(relative_time(time(-5, 1), time(0, 1), 600)), 0);
    }

    #[test]
    fn invalid_timescale_does_not_produce_nan() {
        let bad = time(10, 0);
        assert_eq!(seconds_of(bad), 0.0);
        assert_eq!(value_of(relative_time(bad, time(0, 1), 600)), 0);
    }

    #[test]
    fn duration_text_keeps_one_decimal() {
        assert_eq!(format_duration(0.0), "0:00.0");
        assert_eq!(format_duration(3.44), "0:03.4");
        assert_eq!(format_duration(65.0), "1:05.0");
        assert_eq!(format_duration(59.96), "1:00.0", "进位不能出现 0:60.0");
        assert_eq!(format_duration(-1.0), "0:00.0");
        assert_eq!(format_duration(f64::NAN), "0:00.0");
    }
}
