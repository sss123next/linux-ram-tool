//! Цвет: семантические роли и палитры.
//!
//! Разделение принципиальное: `view` знает, **что значит** строка (остаток баланса,
//! слепая зона, «нет» в матрице возможностей), и помечает её тоном. Тема знает,
//! **как выглядит** тон, и только. Поэтому строка «НЕ УЧТЕНО» красится в цвет
//! остатка, а не потому что в тексте встречается буква «К», и на светлой теме она
//! остаётся видимой, а не превращается в белое по белому.
//!
//! Три палитры: `edge` (Tokyo Night Storm, RGB), `dark` и `light` — только
//! 16 базовых ANSI-цветов, чтобы выживать в терминале без truecolor и на светлом
//! фоне. Резолвинг глубины цвета делает сам терминал/`ratatui`.

use std::fmt;
use std::str::FromStr;

use ratatui::style::{Color, Modifier, Style};

/// Имя темы из `--theme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeName {
    Edge,
    Dark,
    Light,
}

impl ThemeName {
    pub fn all() -> &'static [ThemeName] {
        &[ThemeName::Edge, ThemeName::Dark, ThemeName::Light]
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeName::Edge => "edge",
            ThemeName::Dark => "dark",
            ThemeName::Light => "light",
        }
    }

    /// Для отказа: «Available: …» должно перечислять ровно то, что принимается.
    pub fn list() -> String {
        Self::all()
            .iter()
            .map(|n| n.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl fmt::Display for ThemeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ThemeName {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "edge" => Ok(ThemeName::Edge),
            "dark" => Ok(ThemeName::Dark),
            "light" => Ok(ThemeName::Light),
            _ => Err(()),
        }
    }
}

/// Что строка означает. Единственный способ покрасить интерфейс честно: тон
/// ставит тот, кто видит данные, а не тот, кто их рисует.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Обычный текст.
    Text,
    /// Служебное: линейка, «…ещё N», сноски, разрезы.
    Muted,
    /// Заголовок таблицы.
    Header,
    /// Измерено и благополучно.
    Ok,
    /// Тесно, но не страшно.
    Warn,
    /// Плохо: критический запас, отсутствующая возможность.
    Bad,
    /// Разрушительное: боевой режим, взведённое действие.
    Danger,
    /// Дыра в учёте — приоритет №1 проекта, обязана бросаться в глаза.
    Unaccounted,
    /// Неизмеримо нашим namespace. Отличается от нуля именно цветом: ноль — факт,
    /// «?» — признание незнания.
    Blind,
}

/// Полная палитра TUI: имя + 11 цветов + 4 модификатора.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub name: ThemeName,

    pub border: Color,
    pub title: Color,
    pub text: Color,
    pub muted: Color,
    pub header: Color,

    pub ok: Color,
    pub warn: Color,
    pub bad: Color,
    pub danger: Color,
    pub unaccounted: Color,
    pub blind: Color,

    pub header_modifier: Modifier,
    pub danger_modifier: Modifier,
    pub unaccounted_modifier: Modifier,
    /// Чем помечается выделенная строка поверх её собственного тона.
    pub sel_modifier: Modifier,
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

impl Theme {
    /// `edge` — Tokyo Night Storm, тема по умолчанию.
    pub fn edge() -> Self {
        Theme {
            name: ThemeName::Edge,
            border: rgb(0x41, 0x48, 0x68),
            title: rgb(0x7a, 0xa2, 0xf7),
            text: rgb(0xc0, 0xca, 0xf5),
            muted: rgb(0x73, 0x7c, 0x9f),
            header: rgb(0x7a, 0xa2, 0xf7),
            ok: rgb(0x9e, 0xce, 0x6a),
            warn: rgb(0xe0, 0xaf, 0x68),
            bad: rgb(0xf7, 0x76, 0x8e),
            danger: rgb(0xf7, 0x76, 0x8e),
            unaccounted: rgb(0xbb, 0x9a, 0xf7),
            blind: rgb(0x73, 0xda, 0xca),
            header_modifier: Modifier::BOLD,
            danger_modifier: Modifier::BOLD,
            unaccounted_modifier: Modifier::BOLD,
            sel_modifier: Modifier::REVERSED,
        }
    }

    /// `dark` — только базовые ANSI: работает в 16-цветном терминале и в `screen`.
    pub fn dark() -> Self {
        Theme {
            name: ThemeName::Dark,
            border: Color::DarkGray,
            title: Color::Cyan,
            text: Color::White,
            muted: Color::DarkGray,
            header: Color::Cyan,
            ok: Color::Green,
            warn: Color::Yellow,
            bad: Color::Red,
            danger: Color::Red,
            unaccounted: Color::Magenta,
            blind: Color::Blue,
            header_modifier: Modifier::BOLD,
            danger_modifier: Modifier::BOLD,
            unaccounted_modifier: Modifier::BOLD,
            sel_modifier: Modifier::REVERSED,
        }
    }

    /// `light` — для светлого фона, где тёмно-серый нечитаем.
    pub fn light() -> Self {
        Theme {
            name: ThemeName::Light,
            border: Color::Gray,
            title: Color::Blue,
            text: Color::Black,
            muted: Color::Gray,
            header: Color::Blue,
            ok: Color::Green,
            warn: Color::Yellow,
            bad: Color::Red,
            danger: Color::Red,
            unaccounted: Color::Magenta,
            blind: Color::Blue,
            header_modifier: Modifier::BOLD,
            danger_modifier: Modifier::BOLD,
            unaccounted_modifier: Modifier::BOLD,
            sel_modifier: Modifier::REVERSED,
        }
    }

    /// Тема по имени; регистр и пробелы не важны. `None` — неизвестное имя, и
    /// решение «падать или брать edge» принимает вызывающий.
    pub fn from_name(name: &str) -> Option<Self> {
        name.parse::<ThemeName>().ok().map(Self::of)
    }

    pub fn of(name: ThemeName) -> Self {
        match name {
            ThemeName::Edge => Self::edge(),
            ThemeName::Dark => Self::dark(),
            ThemeName::Light => Self::light(),
        }
    }

    /// Стиль строки по её тону.
    pub fn style(&self, tone: Tone) -> Style {
        let (fg, m) = match tone {
            Tone::Text => (self.text, Modifier::empty()),
            Tone::Muted => (self.muted, Modifier::empty()),
            Tone::Header => (self.header, self.header_modifier),
            Tone::Ok => (self.ok, Modifier::empty()),
            Tone::Warn => (self.warn, Modifier::empty()),
            Tone::Bad => (self.bad, Modifier::empty()),
            Tone::Danger => (self.danger, self.danger_modifier),
            Tone::Unaccounted => (self.unaccounted, self.unaccounted_modifier),
            Tone::Blind => (self.blind, Modifier::empty()),
        };
        Style::default().fg(fg).add_modifier(m)
    }

    /// Выделенная строка: тон сохраняется, поверх ложится метка выделения.
    pub fn selected(&self, tone: Tone) -> Style {
        self.style(tone).add_modifier(self.sel_modifier)
    }

    pub fn border_style(&self) -> Style {
        Style::default().fg(self.border)
    }

    pub fn title_style(&self) -> Style {
        Style::default().fg(self.title).add_modifier(Modifier::BOLD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TONES: [Tone; 9] = [
        Tone::Text,
        Tone::Muted,
        Tone::Header,
        Tone::Ok,
        Tone::Warn,
        Tone::Bad,
        Tone::Danger,
        Tone::Unaccounted,
        Tone::Blind,
    ];

    fn themes() -> Vec<Theme> {
        ThemeName::all().iter().copied().map(Theme::of).collect()
    }

    #[test]
    fn test_theme_name_roundtrip_and_listing() {
        for n in ThemeName::all() {
            assert_eq!(n.as_str().parse::<ThemeName>().ok(), Some(*n));
        }
        for n in ThemeName::all() {
            assert!(
                ThemeName::list().contains(n.as_str()),
                "список для сообщения об ошибке обязан полное имя: {}",
                ThemeName::list()
            );
        }
    }

    #[test]
    fn test_theme_name_is_forgiving_about_case_but_not_about_nonsense() {
        assert_eq!("EDGE".parse::<ThemeName>().ok(), Some(ThemeName::Edge));
        assert_eq!(" Dark ".parse::<ThemeName>().ok(), Some(ThemeName::Dark));
        assert!("solarized".parse::<ThemeName>().is_err());
        assert!("".parse::<ThemeName>().is_err());
        assert!(Theme::from_name("LIGHT").is_some());
        assert!(Theme::from_name("light ").is_some());
        assert!(Theme::from_name("monokai").is_none());
    }

    /// Пустое поле = неокрашенная строка, то есть ровно та проблема, из-за которой
    /// светлая тема когда-то дала «белое по белому».
    #[test]
    fn test_every_tone_is_painted_in_every_theme() {
        for t in themes() {
            for tone in TONES {
                let s = t.style(tone);
                assert_ne!(
                    s.fg,
                    Some(Color::Reset),
                    "тон {tone:?} в теме {} не имеет цвета",
                    t.name
                );
            }
        }
    }

    /// Два тона одного цвета — значит одна из ролей не видна. Различимы обязаны
    /// быть именно стили, а не только цвета: `bad`/`danger` делят красный.
    #[test]
    fn test_tones_are_distinguishable_within_a_theme() {
        for t in themes() {
            let mut seen: Vec<(Tone, Style)> = TONES.iter().map(|&x| (x, t.style(x))).collect();
            seen.sort_by_key(|(tone, _)| *tone as u8);
            for pair in seen.windows(2) {
                let ((a, sa), (b, sb)) = (&pair[0], &pair[1]);
                assert_ne!(sa, sb, "тона {a:?} и {b:?} в теме {} неразличимы", t.name);
            }
        }
    }

    /// Смысл существования `light`: она обязана отличаться от тёмных по всем
    /// базовым ролям, иначе «сменить тему» ничего не меняет.
    #[test]
    fn test_themes_differ_from_each_other() {
        let edge = Theme::edge();
        let dark = Theme::dark();
        let light = Theme::light();
        assert_ne!(edge.text, dark.text);
        assert_ne!(edge.border, light.border);
        assert_ne!(dark.text, light.text, "светлый фон требует тёмного текста");
        assert_ne!(dark.border, light.border);
        assert_ne!(edge.unaccounted, dark.unaccounted);
    }

    #[test]
    fn test_selection_keeps_the_tone_and_adds_a_mark() {
        for t in themes() {
            for tone in TONES {
                let base = t.style(tone);
                let sel = t.selected(tone);
                assert_eq!(sel.fg, base.fg, "выделение не имеет права съесть тон");
                assert!(
                    sel.add_modifier.contains(t.sel_modifier),
                    "выделение обязано быть помечено"
                );
            }
        }
    }
}
