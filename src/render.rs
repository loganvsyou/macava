//! Terminal drawing: vertical bars made of eighth-blocks with a colour
//! gradient from bottom to top.

use crossterm::{
    cursor::MoveTo,
    queue,
    style::{Color, Print, SetForegroundColor},
};
use std::io::{self, Write};

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

pub type Rgb = (u8, u8, u8);

pub struct Style {
    pub bar_width: u16,
    pub gap: u16,
    pub gradient: Vec<Rgb>,
    pub truecolor: bool,
}

impl Style {
    pub fn bar_count(&self, width: u16) -> usize {
        ((width + self.gap) / (self.bar_width + self.gap)).max(1) as usize
    }

    fn color_at(&self, t: f32) -> Color {
        let g = &self.gradient;
        let (r, gr, b) = if g.len() == 1 {
            g[0]
        } else {
            let pos = t.clamp(0.0, 1.0) * (g.len() - 1) as f32;
            let i = (pos as usize).min(g.len() - 2);
            let f = pos - i as f32;
            let lerp = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * f).round() as u8;
            (lerp(g[i].0, g[i + 1].0), lerp(g[i].1, g[i + 1].1), lerp(g[i].2, g[i + 1].2))
        };
        if self.truecolor {
            Color::Rgb { r, g: gr, b }
        } else {
            // Terminal.app on macOS 15 lacks 24-bit colour: use the 6x6x6 cube.
            let q = |c: u8| (c as u16 * 5 + 127) / 255;
            Color::AnsiValue((16 + 36 * q(r) + 6 * q(gr) + q(b)) as u8)
        }
    }
}

pub fn draw(out: &mut impl Write, bars: &[f32], w: u16, h: u16, style: &Style) -> io::Result<()> {
    if w == 0 || h == 0 || bars.is_empty() {
        return Ok(());
    }
    let n = bars.len() as u16;
    let total = n * (style.bar_width + style.gap) - style.gap;
    let x0 = w.saturating_sub(total) / 2;
    let mut line = String::with_capacity(total as usize * 3);

    for row in 0..h {
        let from_bottom = (h - 1 - row) as i32;
        line.clear();
        for (i, &v) in bars.iter().enumerate() {
            let eighths = (v * h as f32 * 8.0) as i32;
            let fill = eighths - from_bottom * 8;
            let ch = match fill {
                f if f >= 8 => '█',
                f if f <= 0 => ' ',
                f => BLOCKS[f as usize - 1],
            };
            line.extend(std::iter::repeat(ch).take(style.bar_width as usize));
            if i + 1 < bars.len() {
                line.extend(std::iter::repeat(' ').take(style.gap as usize));
            }
        }
        let t = if h > 1 { from_bottom as f32 / (h - 1) as f32 } else { 0.0 };
        queue!(out, MoveTo(x0, row), SetForegroundColor(style.color_at(t)), Print(&line))?;
    }
    out.flush()
}

pub fn parse_hex(s: &str) -> Option<Rgb> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}
