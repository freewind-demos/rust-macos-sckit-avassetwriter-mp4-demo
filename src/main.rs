//! 界面只有三样东西：一帧计数、一段时长、一个录制/停止按钮。
//! 采集与编码全在 `capture` 模块，这里只读快照、发指令。

mod capture;
mod timing;

use std::path::PathBuf;
use std::time::Duration;

use rune::tok::{self, motion, type_};
use rune::{AppSpec, Cx, El, Tx, col, el, row, text};

use capture::{Phase, Recorder, Stats};

struct Ui {
    recorder: Recorder,
    /// 上一帧已经画出去的状态快照。`poll` 只需比较新快照与它，就知道要不要重绘。
    shown: Stats,
    /// 无头出图（`--scene`）专用：场景已经把画面钉在某个状态，别再让真实记录器的快照盖掉它。
    frozen: bool,
}

impl Default for Ui {
    fn default() -> Self {
        let recorder = Recorder::new();
        let shown = recorder.snapshot();
        Self { recorder, shown, frozen: false }
    }
}

fn phase_label(phase: &Phase) -> String {
    match phase {
        Phase::Idle => "就绪".into(),
        Phase::Starting => "启动采集".into(),
        Phase::Recording => "录制中".into(),
        Phase::Finishing => "写入 MP4".into(),
        // 只显示文件名：完整路径在临时目录里，长到会溢出卡片。
        Phase::Saved(path) => format!("已保存 {}", file_name(path)),
        Phase::Failed(message) => message.clone(),
    }
}

fn file_name(path: &PathBuf) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

fn view(state: &Ui, cx: &mut Cx<Ui>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let stats = &state.shown;
    // 录制中把主按钮换成红色：颜色本身就说明了「现在在录」，不用额外写解释文字。
    let running = matches!(stats.phase, Phase::Recording | Phase::Starting);
    let ink = if dark { t.bg } else { t.knob };

    let title = text("SCStream · H.264 MP4").font(type_::TITLE).color(t.text);
    let counters = row()
        .gap(40.0)
        .child(field("帧数", stats.frames.to_string(), t.text_secondary, t.text))
        .child(field("时长", timing::format_duration(stats.seconds), t.text_secondary, t.text));

    let button_label = if running { "停止" } else { "录制" };
    let button = el()
        .key("record")
        .role("button")
        .label(button_label)
        .focusable(true)
        .w(132.0)
        .h(36.0)
        .radius(10.0)
        .center()
        .fill(if running { tok::accent(2, dark) } else { tok::accent(0, dark) })
        .motion(motion::SNAPPY)
        .on_press(|state: &mut Ui| match state.shown.phase {
            Phase::Recording | Phase::Starting => state.recorder.stop(),
            _ => state.recorder.start(),
        })
        .child(text(button_label).font(type_::TITLE).color(ink));

    col()
        .w_full()
        .h_full()
        .center()
        .fill(t.bg)
        .child(
            col()
                .key("card")
                .w(420.0)
                .padding(28.0)
                .gap(22.0)
                .radius(16.0)
                .fill(t.card)
                .shadow(12.0, 28.0, t.shadow)
                .child(title)
                .child(counters)
                .child(button)
                .child(text(phase_label(&stats.phase)).font(type_::BODY).color(t.text_secondary)),
        )
}

fn field(label: &str, value: String, label_color: rune::Color, value_color: rune::Color) -> El {
    col()
        .w(110.0)
        .gap(4.0)
        .child(text(label).font(type_::SECTION).color(label_color))
        .child(text(value).font(tok::TextStyle::new(22.0, 600.0)).color(value_color))
}

/// 录制中要一直刷新时长：`wake_after(ZERO)` 等于「下一帧继续叫我」，
/// 不做这件事窗口只会在有鼠标事件时重绘，秒数会一顿一顿地跳。
fn poll(state: &mut Ui, _seconds: f64, tx: &mut Tx) -> bool {
    if state.frozen {
        return false;
    }
    let latest = state.recorder.snapshot();
    if matches!(latest.phase, Phase::Starting | Phase::Recording | Phase::Finishing) {
        tx.wake_after(Duration::ZERO);
    }
    if latest != state.shown {
        state.shown = latest;
        return true;
    }
    false
}

fn main() {
    let spec = AppSpec::<Ui> {
        // 无头出图时用 --scene recorded 直接看「录完」的样子，不必真的录一段屏幕。
        scenes: &[("recorded", |state: &mut Ui| {
            state.frozen = true;
            state.shown = Stats {
                phase: Phase::Saved(PathBuf::from("/tmp/sckit-avassetwriter-demo.mp4")),
                frames: 93,
                seconds: 3.1,
            };
        })],
        poll: Some(poll),
        ..AppSpec::new("SCStream H.264 MP4", (520.0, 320.0), Ui::default, view)
    };
    rune::run(spec);
}
