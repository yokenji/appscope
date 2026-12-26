//! All colours and borders. Views never name a colour themselves.

use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::BorderType;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeName {
    ModernDark,
    Colorful,
    Minimal,
}

impl ThemeName {
    pub const ALL: [Self; 3] = [Self::ModernDark, Self::Colorful, Self::Minimal];

    pub fn label(self) -> &'static str {
        match self {
            Self::ModernDark => "Modern dark",
            Self::Colorful => "Colorful",
            Self::Minimal => "Minimal",
        }
    }

    /// The name in the config file.
    pub fn key(self) -> &'static str {
        match self {
            Self::ModernDark => "modern-dark",
            Self::Colorful => "colorful",
            Self::Minimal => "minimal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Cpu,
    Memory,
    Net,
    Disk,
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub background: Color,
    pub text: Color,
    pub dim: Color,
    pub accent: Color,
    pub border: Color,
    pub selected: Color,
    pub track: Color,
    pub warn: Color,
    pub critical: Color,
    /// `None` draws no frame, only a title line.
    pub frame: Option<BorderType>,
    metrics: [Color; 4],
    /// Low, middle and high; replaces the metric colour in graphs and bars.
    gradient: Option<[Color; 3]>,
    colored_borders: bool,
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

impl Theme {
    pub fn new(name: ThemeName) -> Self {
        match name {
            ThemeName::ModernDark => Self {
                background: rgb(0x11141b),
                text: rgb(0xd6dbe5),
                dim: rgb(0x7f899b),
                accent: rgb(0x7aa2f7),
                border: rgb(0x5a667e),
                selected: rgb(0x232b3b),
                track: rgb(0x3a4458),
                warn: rgb(0xe5b567),
                critical: rgb(0xf0717a),
                frame: Some(BorderType::Rounded),
                metrics: [rgb(0x5fb3f9), rgb(0xb294f2), rgb(0x5fd3a4), rgb(0xf2a272)],
                gradient: None,
                colored_borders: false,
            },
            ThemeName::Colorful => Self {
                background: rgb(0x0c0c12),
                text: rgb(0xeeeeee),
                dim: rgb(0x8d8d9b),
                accent: rgb(0xffd75f),
                border: rgb(0x66667f),
                selected: rgb(0x33334d),
                track: rgb(0x47475a),
                warn: rgb(0xffc33d),
                critical: rgb(0xff5555),
                frame: Some(BorderType::Rounded),
                metrics: [rgb(0x57c7ff), rgb(0xff6ac1), rgb(0x5af78e), rgb(0xffa04d)],
                gradient: Some([rgb(0x3ddc84), rgb(0xf4e04d), rgb(0xff4b4b)]),
                colored_borders: true,
            },
            ThemeName::Minimal => Self {
                background: Color::Reset,
                text: rgb(0xc8c8c8),
                dim: rgb(0x808080),
                accent: rgb(0x8fb8de),
                border: rgb(0x555555),
                selected: rgb(0x303030),
                track: rgb(0x444444),
                warn: rgb(0xd9a441),
                critical: rgb(0xe0605e),
                frame: None,
                metrics: [rgb(0x9a9a9a); 4],
                gradient: None,
                colored_borders: false,
            },
        }
    }

    pub fn metric(&self, m: Metric) -> Color {
        self.metrics[m as usize]
    }

    /// Colour at a height between 0 and 1 in a graph.
    pub fn graph(&self, m: Metric, height: f64) -> Color {
        match self.gradient {
            Some([low, middle, high]) if height < 0.5 => mix(low, middle, height * 2.0).unwrap_or(high),
            Some([_, middle, high]) => mix(middle, high, height * 2.0 - 1.0).unwrap_or(high),
            None => self.metric(m),
        }
    }

    /// Colour of a usage bar; warns only when usage is high.
    pub fn level(&self, m: Metric, share: f64) -> Color {
        if share >= 0.9 {
            self.critical
        } else if share >= 0.75 {
            self.warn
        } else {
            self.graph(m, share)
        }
    }

    pub fn border_of(&self, m: Option<Metric>) -> Color {
        match m {
            Some(m) if self.colored_borders => self.metric(m),
            _ => self.border,
        }
    }

    pub fn base(&self) -> Style {
        Style::new().fg(self.text).bg(self.background)
    }

    pub fn dimmed(&self) -> Style {
        Style::new().fg(self.dim)
    }

    pub fn strong(&self) -> Style {
        Style::new().fg(self.accent).add_modifier(Modifier::BOLD)
    }
}

fn mix(a: Color, b: Color, t: f64) -> Option<Color> {
    let (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) = (a, b) else {
        return None;
    };
    let t = t.clamp(0.0, 1.0);
    let part = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * t).round() as u8;
    Some(Color::Rgb(part(r1, r2), part(g1, g2), part(b1, b2)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_change_only_when_usage_is_high() {
        let t = Theme::new(ThemeName::ModernDark);
        assert_eq!(t.level(Metric::Cpu, 0.1), t.level(Metric::Cpu, 0.7));
        assert_eq!(t.level(Metric::Cpu, 0.8), t.warn);
        assert_eq!(t.level(Metric::Cpu, 0.95), t.critical);
        let c = Theme::new(ThemeName::Colorful);
        assert_ne!(c.graph(Metric::Cpu, 0.0), c.graph(Metric::Cpu, 1.0));
    }
}
