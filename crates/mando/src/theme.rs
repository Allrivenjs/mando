//! Colores y estilos de la interfaz.
//!
//! Los tonos con nombre (verde, amarillo, azul…) son los de la terminal, así
//! que acompañan al tema que tengas puesto. Los intermedios, que una paleta
//! de 16 colores no trae (texto atenuado, fila bajo el cursor, bordes), se
//! calculan mezclando el fondo y el texto de la terminal y midiendo el
//! contraste. Si la terminal no dice sus colores queda lo que cualquiera
//! entiende: atenuado y vídeo inverso.

use mando_core::host::TermColors;
use mando_core::limits::{LimitWindow, fmt_left};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, BorderType, Padding};

type Rgb = (u8, u8, u8);

/// Contraste mínimo del texto atenuado, medido contra la fila seleccionada,
/// que es el fondo más desfavorable sobre el que se escribe.
const MIN_CONTRAST: f64 = 4.5;
/// Cuánto se acerca el fondo al texto en la fila bajo el cursor.
const SURFACE_MIX: f64 = 0.10;
/// Lo mismo para bordes y reglas: se ven sin competir con el contenido.
const FAINT_MIX: f64 = 0.30;

/// Cupo que queda, en porcentaje, por debajo del cual avisa y alarma.
const LEVEL_LOW: f64 = 40.0;
const LEVEL_CRITICAL: f64 = 15.0;

/// Colores de las series de las gráficas: uno por agente, siempre el mismo y
/// en este orden. Son tonos fijos y no los de la terminal porque los de
/// esta ya significan otra cosa (estados, cupos). Cada juego está medido
/// con su fondo: los vecinos se distinguen también con daltonismo. Sobre
/// fondo claro cinco no llegan a 3:1, por eso cada serie va siempre con su
/// nombre y su valor al lado.
const SERIES_DARK: [Rgb; 6] = [
    (0x33, 0x8C, 0xED),
    (0xE7, 0x66, 0x24),
    (0x00, 0xA8, 0x88),
    (0xD2, 0x8E, 0x05),
    (0xE2, 0x4D, 0x8B),
    (0xB3, 0x94, 0xF5),
];
const SERIES_LIGHT: [Rgb; 6] = [
    (0x25, 0x7D, 0xE0),
    (0xF4, 0x72, 0x30),
    (0x00, 0xB8, 0x94),
    (0xF2, 0xA6, 0x00),
    (0xEE, 0x7F, 0xAC),
    (0xB3, 0x94, 0xF5),
];
/// Sin saber los colores de la terminal, los suyos con nombre.
const SERIES_PLAIN: [Color; 6] =
    [Color::Blue, Color::LightRed, Color::Cyan, Color::Yellow, Color::Magenta, Color::LightGreen];
/// Luminancia del fondo desde la que la terminal cuenta como clara.
const LIGHT_FROM: f64 = 0.18;

fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let channel = |x: u8, y: u8| (f64::from(x) + (f64::from(y) - f64::from(x)) * t).round() as u8;
    (channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

/// Luminancia relativa, como la define WCAG.
fn luminance(color: Rgb) -> f64 {
    let linear = |c: u8| {
        let c = f64::from(c) / 255.0;
        if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * linear(color.0) + 0.7152 * linear(color.1) + 0.0722 * linear(color.2)
}

/// Razón de contraste entre dos colores, de 1 a 21.
pub fn contrast(a: Rgb, b: Rgb) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// El tono más apagado que todavía se lee bien sobre `on`: sale del fondo y
/// se acerca al texto hasta alcanzar el contraste mínimo.
fn muted_on(colors: TermColors, on: Rgb) -> Rgb {
    (1..=100)
        .map(|step| mix(colors.bg, colors.fg, f64::from(step) / 100.0))
        .find(|candidate| contrast(*candidate, on) >= MIN_CONTRAST)
        .unwrap_or(colors.fg)
}

fn rgb(color: Rgb) -> Color {
    Color::Rgb(color.0, color.1, color.2)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    muted: Style,
    faint: Style,
    selected: Style,
    series: [Color; 6],
}

impl Theme {
    pub fn new(colors: Option<TermColors>) -> Theme {
        match colors {
            Some(colors) => {
                let surface = mix(colors.bg, colors.fg, SURFACE_MIX);
                let series =
                    if luminance(colors.bg) < LIGHT_FROM { SERIES_DARK } else { SERIES_LIGHT };
                Theme {
                    muted: Style::new().fg(rgb(muted_on(colors, surface))),
                    faint: Style::new().fg(rgb(mix(colors.bg, colors.fg, FAINT_MIX))),
                    selected: Style::new().bg(rgb(surface)),
                    series: series.map(rgb),
                }
            }
            None => Theme {
                muted: Style::new().add_modifier(Modifier::DIM),
                faint: Style::new().add_modifier(Modifier::DIM),
                selected: Style::new().add_modifier(Modifier::REVERSED),
                series: SERIES_PLAIN,
            },
        }
    }

    /// Texto secundario: se lee, pero no compite con el principal.
    pub fn muted(&self) -> Style {
        self.muted
    }

    /// Bordes y reglas.
    pub fn faint(&self) -> Style {
        self.faint
    }

    /// Color de una serie en las gráficas. Las que no tienen lugar propio
    /// («otros») van en el tono neutro.
    pub fn series(&self, slot: usize) -> Style {
        self.series.get(slot).map_or(self.neutral(), |color| Style::new().fg(*color))
    }

    /// Barras de lo que no es una serie con color propio.
    pub fn neutral(&self) -> Style {
        self.muted
    }

    /// Fila bajo el cursor.
    pub fn selected(&self) -> Style {
        self.selected
    }

    pub fn strong(&self) -> Style {
        Style::new().add_modifier(Modifier::BOLD)
    }

    /// El único acento: cursor, títulos de panel, teclas. Los colores de
    /// estado no se usan para esto.
    pub fn accent(&self) -> Style {
        Style::new().fg(Color::Blue)
    }

    pub fn title(&self) -> Style {
        self.accent().add_modifier(Modifier::BOLD)
    }

    pub fn error(&self) -> Style {
        Style::new().fg(Color::Red)
    }

    /// Estado de una sesión abierta. El color nunca va solo: lo acompaña la
    /// palabra (`trabajando`, `esperándote`…).
    pub fn status(&self, status: &str) -> Style {
        Style::new().fg(match status {
            "busy" | "shell" => Color::Yellow,
            "idle" => Color::Green,
            "waiting" => Color::Red,
            _ => Color::Cyan,
        })
    }

    /// Sesión que estaba abierta en el último apagado.
    pub fn pending(&self) -> Style {
        Style::new().fg(Color::Magenta)
    }

    pub fn pinned(&self) -> Style {
        Style::new().fg(Color::Yellow)
    }

    /// Color de un cupo según lo que queda.
    pub fn level(&self, left_percent: f64) -> Style {
        Style::new().fg(if left_percent < LEVEL_CRITICAL {
            Color::Red
        } else if left_percent < LEVEL_LOW {
            Color::Yellow
        } else {
            Color::Green
        })
    }

    /// Marco de un panel: borde redondeado y tenue, título con acento y un
    /// espacio de aire a cada lado del contenido.
    pub fn pane(&self, title: impl Into<String>) -> Block<'static> {
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(self.faint)
            .title(Span::styled(format!(" {} ", title.into()), self.title()))
            .padding(Padding::horizontal(1))
    }

    /// Barra de lo que queda de un cupo: llena es entero, como una batería.
    pub fn meter(&self, left_percent: f64, width: usize) -> [Span<'static>; 2] {
        let filled = meter_cells(left_percent, width);
        [
            Span::styled("━".repeat(filled), self.level(left_percent)),
            Span::styled("━".repeat(width - filled), self.faint),
        ]
    }

    /// Una ventana de uso completa: nombre, barra, cuánto queda y cuándo se
    /// renueva. `name_width` alinea las barras de varias ventanas. Con
    /// `bar_width` 0 va sin barra, para donde no cabe.
    pub fn limit(
        &self,
        name: &str,
        window: &LimitWindow,
        now: i64,
        name_width: usize,
        bar_width: usize,
    ) -> Vec<Span<'static>> {
        let left = window.left_percent(now);
        let mut spans = vec![Span::styled(format!("{name:<name_width$}"), self.muted)];
        if bar_width > 0 {
            spans.push(Span::raw(" "));
            spans.extend(self.meter(left, bar_width));
        }
        spans.push(Span::styled(format!(" {:>3.0}%", left.floor()), self.level(left)));
        if let Some(ms) = window.renews_in(now) {
            spans.push(Span::styled(format!(" ↻ {}", fmt_left(ms)), self.muted));
        }
        spans
    }
}

/// Celdas llenas de una barra de `width`. Mientras quede algo se ve al menos
/// una, y mientras falte algo queda al menos una vacía: los extremos no
/// mienten por redondeo.
fn meter_cells(left_percent: f64, width: usize) -> usize {
    if width == 0 {
        return 0;
    }
    let left = left_percent.clamp(0.0, 100.0);
    let cells = (left / 100.0 * width as f64).round() as usize;
    if left <= 0.0 {
        0
    } else if left >= 100.0 {
        width
    } else {
        cells.clamp(1, width.saturating_sub(1).max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOCHA: TermColors = TermColors { fg: (0xCD, 0xD6, 0xF4), bg: (0x1E, 0x1E, 0x2E) };
    const LATTE: TermColors = TermColors { fg: (0x4C, 0x4F, 0x69), bg: (0xEF, 0xF1, 0xF5) };

    fn fg_of(style: Style) -> Rgb {
        match style.fg {
            Some(Color::Rgb(r, g, b)) => (r, g, b),
            other => panic!("se esperaba un color calculado, no {other:?}"),
        }
    }

    fn bg_of(style: Style) -> Rgb {
        match style.bg {
            Some(Color::Rgb(r, g, b)) => (r, g, b),
            other => panic!("se esperaba un fondo calculado, no {other:?}"),
        }
    }

    #[test]
    fn contrast_matches_the_known_extremes() {
        assert!((contrast((0, 0, 0), (255, 255, 255)) - 21.0).abs() < 0.01);
        assert!((contrast((90, 90, 90), (90, 90, 90)) - 1.0).abs() < 1e-9);
        // Simétrico: no importa cuál es el texto y cuál el fondo.
        assert_eq!(contrast(MOCHA.fg, MOCHA.bg), contrast(MOCHA.bg, MOCHA.fg));
    }

    #[test]
    fn muted_text_is_readable_on_the_page_and_on_the_selected_row() {
        for colors in [MOCHA, LATTE] {
            let theme = Theme::new(Some(colors));
            let (muted, surface) = (fg_of(theme.muted()), bg_of(theme.selected()));
            assert!(contrast(muted, surface) >= MIN_CONTRAST, "{colors:?}");
            assert!(contrast(muted, colors.bg) >= MIN_CONTRAST, "{colors:?}");
            // Sigue siendo secundario: menos contraste que el texto principal.
            assert!(contrast(muted, colors.bg) < contrast(colors.fg, colors.bg) - 1.0);
            // El texto principal también se lee sobre la fila seleccionada.
            assert!(contrast(colors.fg, surface) >= MIN_CONTRAST, "{colors:?}");
            // La fila seleccionada se distingue de la página sin gritar.
            let step = contrast(surface, colors.bg);
            assert!((1.1..1.6).contains(&step), "{colors:?}: {step}");
        }
    }

    #[test]
    fn each_series_keeps_its_color_and_shows_on_the_page() {
        let dark = Theme::new(Some(MOCHA));
        for (slot, expected) in SERIES_DARK.iter().enumerate() {
            let color = fg_of(dark.series(slot));
            assert_eq!(color, *expected);
            // Una marca de gráfica pide 3:1 contra su fondo.
            assert!(contrast(color, MOCHA.bg) >= 3.0, "{slot}: {}", contrast(color, MOCHA.bg));
        }
        // Una terminal clara usa los tonos medidos para fondo claro.
        assert_eq!(fg_of(Theme::new(Some(LATTE)).series(0)), SERIES_LIGHT[0]);
        // Lo que no tiene lugar propio va en neutro, no en un color inventado.
        assert_eq!(dark.series(SERIES_DARK.len()), dark.neutral());
        assert_eq!(Theme::new(None).series(1).fg, Some(Color::LightRed));
    }

    #[test]
    fn a_low_contrast_terminal_gets_its_own_text_color_as_muted() {
        let flat = TermColors { fg: (120, 120, 120), bg: (90, 90, 90) };
        assert_eq!(fg_of(Theme::new(Some(flat)).muted()), flat.fg);
    }

    #[test]
    fn without_terminal_colors_it_falls_back_to_plain_attributes() {
        let theme = Theme::new(None);
        assert_eq!(theme.selected(), Style::new().add_modifier(Modifier::REVERSED));
        assert_eq!(theme.muted().fg, None);
    }

    #[test]
    fn the_meter_never_rounds_away_the_extremes() {
        let cells = |left| meter_cells(left, 10);
        assert_eq!((cells(0.0), cells(100.0)), (0, 10));
        assert_eq!((cells(0.4), cells(4.0)), (1, 1));
        assert_eq!((cells(96.0), cells(99.9)), (9, 9));
        assert_eq!((cells(50.0), cells(26.0)), (5, 3));
        assert_eq!(meter_cells(50.0, 0), 0);
        assert_eq!(meter_cells(50.0, 1), 1);
    }

    #[test]
    fn a_limit_reads_name_bar_what_is_left_and_when_it_renews() {
        let theme = Theme::new(Some(MOCHA));
        let hour = 3_600_000;
        let text = |window: &LimitWindow, now| {
            theme
                .limit(&window.label(), window, now, 6, 10)
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        let week = LimitWindow::week(74.4, Some(30 * hour));
        assert_eq!(text(&week, 19 * hour), "semana ━━━━━━━━━━  25% ↻ 11h");
        // Ya renovada: entera y sin cuenta atrás.
        assert_eq!(text(&week, 31 * hour), "semana ━━━━━━━━━━ 100%");
        let five = LimitWindow::five_hours(100.0, None);
        assert_eq!(text(&five, 0), "5h     ━━━━━━━━━━   0%");
        // El color avisa antes de que se acabe.
        assert_eq!(theme.level(80.0).fg, Some(Color::Green));
        assert_eq!(theme.level(25.6).fg, Some(Color::Yellow));
        assert_eq!(theme.level(3.0).fg, Some(Color::Red));
    }
}
