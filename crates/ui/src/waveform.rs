use super::{MINT, MUTED, PANEL};
use audio_engine::Clip;
use eframe::egui::{Align2, Color32, FontId, Sense, Ui, pos2, vec2};

#[derive(Clone)]
pub struct Waveform {
    peaks: std::sync::Arc<[f32]>,
    stride: usize,
    frames: usize,
    duration: f32,
}

impl Waveform {
    // Precompute a bounded preview on the same worker that decodes the WAV.
    pub fn new(clip: &Clip, rate: u32) -> Self {
        Self::from_frames(clip.frames(), rate)
    }

    fn from_frames(samples: &[[f32; 2]], rate: u32) -> Self {
        let frames = samples.len();
        // Keep short attacks visible when zoomed into a single bar. Clones
        // share at most 256 KiB of peaks, even for long backing tracks.
        let stride = frames.div_ceil(65_536).max(64);
        let peaks = samples
            .chunks(stride)
            .map(|chunk| chunk.iter().flatten().map(|s| s.abs()).fold(0., f32::max))
            .collect();
        Self {
            peaks,
            stride,
            frames,
            duration: frames as f32 / rate as f32,
        }
    }

    /// Return the peak over every bucket touched by this display interval.
    fn peak(&self, start: usize, end: usize) -> f32 {
        if start >= self.frames || end <= start {
            return 0.;
        }
        let range = start / self.stride..end.min(self.frames).div_ceil(self.stride);
        self.peaks[range].iter().copied().fold(0., f32::max)
    }

    pub fn draw_peak(&self, start: usize, end: usize) -> Option<f32> {
        (start < self.frames).then(|| self.peak(start, end))
    }
}

pub fn draw(
    ui: &mut Ui,
    wave: Option<&Waveform>,
    position: usize,
    height: f32,
    name: &str,
) -> eframe::egui::Response {
    let (r, hit) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click_and_drag());
    let p = ui.painter();
    p.rect_filled(r, 7, PANEL);
    let muted = FontId::monospace(11.);
    let title = p.with_clip_rect(eframe::egui::Rect::from_min_max(
        r.min,
        r.right_bottom() - vec2(255., 0.),
    ));
    title.text(
        r.left_top() + vec2(14., 17.),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(16.),
        super::INK,
    );
    let Some(w) = wave else { return hit };
    p.text(
        r.right_top() + vec2(-14., 17.),
        Align2::RIGHT_CENTER,
        format!("Пробел   ·   Семпл     /     {:.3} s", w.duration),
        muted.clone(),
        MUTED,
    );
    let mut plot = r.shrink2(vec2(12., 8.));
    plot.min.y += 25.;
    p.rect_filled(plot, 4, Color32::from_rgb(15, 20, 27));
    for i in 0..=32 {
        let x = plot.left() + plot.width() * i as f32 / 32.;
        let strong = i % 4 == 0;
        p.line_segment(
            [
                pos2(x, plot.top()),
                pos2(
                    x,
                    if strong {
                        plot.bottom()
                    } else {
                        plot.top() + 4.
                    },
                ),
            ],
            (
                1.,
                if strong {
                    super::design::EDGE
                } else {
                    MUTED.gamma_multiply(0.5)
                },
            ),
        );
        if i % 8 == 0 && i != 32 {
            p.text(
                pos2(x + 5., plot.top() + 3.),
                Align2::LEFT_TOP,
                format!("{:.2}", w.duration * i as f32 / 32.),
                muted.clone(),
                MUTED,
            );
        }
    }
    plot.min.y += 13.;
    let cursor = plot.left() + plot.width() * (position as f32 / w.frames as f32).min(1.);
    let mid = plot.center().y;
    let bars = (plot.width() / 1.6) as usize;
    for i in 0..bars {
        let j = i * w.frames / bars;
        let k = ((i + 1) * w.frames / bars).max(j + 1);
        let peak = w.peak(j, k);
        let amp = (plot.height() * 0.49 * peak.sqrt()).max(0.65);
        let x = plot.left() + (i as f32 + 0.5) * plot.width() / bars as f32;
        let color = if x < cursor { MUTED } else { MINT };
        p.line_segment([pos2(x, mid - amp), pos2(x, mid)], (1.3, color));
        p.line_segment(
            [pos2(x, mid), pos2(x, mid + amp)],
            (1.3, color.gamma_multiply(0.72)),
        );
    }
    p.line_segment(
        [pos2(cursor, plot.top() - 12.), pos2(cursor, plot.bottom())],
        (1.5, super::ACCENT),
    );
    hit.on_hover_cursor(eframe::egui::CursorIcon::PointingHand)
        .on_hover_text("Клик или пробел для прослушивания · Тяните WAV в Playlist")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn playlist_columns_include_short_hits_between_pixel_centres() {
        let mut pcm = vec![[0., 0.]; 4097];
        pcm[651] = [0., -0.75];
        pcm[4096] = [0.25, 0.];
        let wave = Waveform::from_frames(&pcm, 48_000);
        assert_eq!(wave.peak(0, 512), 0.);
        assert_eq!(wave.peak(512, 1024), 0.75);
        assert_eq!(wave.peak(4096, 5000), 0.25);
        assert_eq!(wave.draw_peak(4097, 5000), None);
    }
}
