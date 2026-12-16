use super::{MINT, MUTED, PANEL};
use audio_engine::Clip;
use eframe::egui::{Align2, Color32, FontId, Sense, Ui, pos2, vec2};

pub struct Waveform {
    peaks: Vec<f32>,
    frames: usize,
    duration: f32,
}

impl Waveform {
    // Precompute a bounded preview on the same worker that decodes the WAV.
    pub fn new(clip: &Clip, rate: u32) -> Self {
        let frames = clip.frames().len();
        let peaks = clip
            .frames()
            .chunks(frames.div_ceil(2048))
            .map(|chunk| chunk.iter().flatten().map(|s| s.abs()).fold(0., f32::max))
            .collect();
        Self {
            peaks,
            frames,
            duration: frames as f32 / rate as f32,
        }
    }
}

/// Draw the waveform strip. The caller sizes it from the remaining window
/// height so several Channel Rack rows fit; 56 px is the floor at 990x620.
pub fn draw(ui: &mut Ui, wave: Option<&Waveform>, position: usize, height: f32) {
    let size = vec2(ui.available_width(), height.max(56.));
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 8, Color32::from_rgb(14, 17, 24));
    let mut plot = rect.shrink(14.);
    plot.min.y += 22.;
    let mid = plot.center().y;
    for i in 0..=8 {
        let x = plot.left() + plot.width() * i as f32 / 8.;
        painter.line_segment([pos2(x, plot.top()), pos2(x, plot.bottom())], (1., PANEL));
        if let Some(w) = wave
            && i % 2 == 0
        {
            let align = match i {
                0 => Align2::LEFT_TOP,
                8 => Align2::RIGHT_TOP,
                _ => Align2::CENTER_TOP,
            };
            painter.text(
                pos2(x, rect.top() + 9.),
                align,
                format!("{:.2} s", w.duration * i as f32 / 8.),
                FontId::monospace(12.),
                MUTED,
            );
        }
    }
    painter.line_segment([plot.left_center(), plot.right_center()], (1., PANEL));
    let Some(w) = wave else { return };
    let cursor = plot.left() + plot.width() * (position as f32 / w.frames as f32).min(1.);
    let bars = (plot.width() / 3.) as usize;
    for i in 0..bars {
        let start = i * w.peaks.len() / bars;
        let end = ((i + 1) * w.peaks.len() / bars).max(start + 1);
        let peak = w.peaks[start..end].iter().copied().fold(0., f32::max);
        let h = (plot.height() * 0.5 * peak).max(0.7);
        let x = plot.left() + (i as f32 + 0.5) * plot.width() / bars as f32;
        let color = if x < cursor {
            Color32::from_rgb(60, 120, 114)
        } else {
            MINT
        };
        painter.line_segment([pos2(x, mid - h), pos2(x, mid + h)], (2., color));
    }
    painter.line_segment(
        [pos2(cursor, plot.top()), pos2(cursor, plot.bottom())],
        (2., Color32::from_rgb(255, 170, 97)),
    );
}
