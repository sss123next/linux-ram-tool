//! TUI: слои реестра, drill-down и live-обновление.
//!
//! Разделение намеренное: арифметика — в `ledger`, текст — в `view`, здесь только
//! раскладка, клавиши и терминал. `App` и `row_lines` — чистые, поэтому проверяются
//! тестами без TTY, а отрисовка — на `TestBackend`.
//!
//! Слои (плоскости) не дублируют друг друга: `баланс` отвечает «сколько»,
//! `процессы`/`cgroup`/`tmpfs` — «кто», `возможности` — «что вообще доступно этому
//! запуску» (root ≠ все возможности: cgroup может быть смонтирован read-only).

use std::io::{self, Stdout};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};

use crate::control::{self, Engine, Journal, Pending};
use crate::ledger::{du, Snapshot};
use crate::theme::{Theme, ThemeName, Tone};
use crate::view::{self, Toned};

/// Плоскости реестра. Порядок = порядок клавиш 1..6.
///
/// `Cgroup` и `Ns` разделены: в ядре это разные подсистемы, и у namespaces нет ни
/// одного счётчика байт. Прежняя вкладка «cgroup/namespaces» смешивала их и потому
/// показывала неправду.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plane {
    Balance,
    Processes,
    Cgroup,
    Ns,
    Shmem,
    Caps,
}

impl Plane {
    pub const ALL: [Plane; 6] = [
        Plane::Balance,
        Plane::Processes,
        Plane::Cgroup,
        Plane::Ns,
        Plane::Shmem,
        Plane::Caps,
    ];

    /// Подсказка по подготовительным клавишам этой плоскости. `c` (подтвердить)
    /// одна на все ступени, поэтому её здесь нет. Пусто там, где ступеней нет:
    /// показать «действия доступны», когда их нет, — то же враньё, что и `0` вместо
    /// «недоступно». `o` в процессах уехала на `m`: та же буква в дереве cgroup
    /// сворачивает ветку, а один ряд не может значить два разных действия.
    pub fn steps_hint(self) -> &'static str {
        match self {
            Plane::Processes => {
                crate::t!("s стоп/продолжить · m остудить · p выгрузить")
            }
            Plane::Cgroup => {
                crate::t!("f заморозить · h потолок · x сжать · v вид · o свернуть")
            }
            Plane::Shmem => view::du_steps(),
            Plane::Balance | Plane::Ns | Plane::Caps => "",
        }
    }

    /// Клавиша **просмотра** этой плоскости. В `steps_hint` её нет намеренно: ступень
    /// лестницы что-то исполняет, а эта только читает, и смешивать их — значить
    /// врать про «нет доступных действий» там, где их правда нет.
    pub fn peek_hint(self) -> &'static str {
        match self {
            Plane::Ns => crate::t!("e внутрь домена"),
            _ => "",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Plane::Balance => "баланс",
            Plane::Processes => "процессы",
            Plane::Cgroup => "cgroup",
            Plane::Ns => "namespaces",
            Plane::Shmem => "tmpfs+shm",
            Plane::Caps => "возможности",
        }
    }

    fn shifted(self, delta: isize) -> Plane {
        let n = Self::ALL.len() as isize;
        let i = Self::ALL.iter().position(|p| *p == self).unwrap_or(0) as isize;
        Self::ALL[(((i + delta) % n) + n) as usize % Self::ALL.len()]
    }
}

/// Какое окно сейчас поверх экрана. Варианты, а не «одна строка текста»: у отказа
/// не должно быть шанса притвориться подтверждением — окно, которое жмёт Enter и
/// при этом показывает отказ, это готовый инцидент.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dialog {
    /// Взведённый удар: `y` исполняет, любая другая клавиша снимает.
    Confirm,
    /// Причина целиком — та, что не влезла в футер.
    Refusal(String),
    /// Запрос подтверждения выхода (есть невзятое взведённое действие).
    Quit,
    /// Карта клавиш текущего контекста (`?`).
    Keys,
    /// Правый клик: действия над выбранным рядом.
    Menu(view::Menu),
}

/// Прямоугольники последнего кадра. Hit-test и размер страницы обязаны брать
/// ровно те же rects, что нарисованы, — иначе клик однажды ударит не по
/// подсвеченному ряду, а это проверяется только на живом экране.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Geom {
    /// Таблица целиком, с рамкой; если открыт drill-down — его левая часть, там,
    /// где лежат ряды.
    pub table: Option<Rect>,
    /// Нижняя строка: по ней опознаются клики по цифрам плоскостей и вкладок.
    pub tabs: Option<Rect>,
    /// Сколько рядов данных влезает в окно прокрутки (PgDn).
    pub page: usize,
    /// Какие колонки нижней строки куда ведут.
    pub hits: Vec<(u16, u16, view::Hit)>,
    /// Прямоугольник последнего окна: клики внутри меню становятся пунктом, клики
    /// мимо — закрывают окно.
    pub popup: Option<Rect>,
    /// Сколько колонок нижней строки осталось под статус. Футер дописывает статус
    /// последним, и всё, что длиннее остатка, ratatui обрезает молча — поэтому
    /// «вмещается ли отказ» решается по этому числу. Нуль означает, что футер ещё
    /// ни разу не рисовали: пока не доказано обратное, считаем, что не влезет.
    pub status_room: usize,
}

/// Окно по центру. Шире трёх четвертей экрана оно не распухает даже ради очень
/// длинного пути: окно, съевшее экран, не показывает тот ряд, ради которого его
/// открыли.
fn popup_rect(lines: usize, width: usize, area: Rect) -> Rect {
    let wide = usize::from(area.width);
    let tall = usize::from(area.height);
    let w = width
        .clamp(20, wide.max(20))
        .min((wide * 3 / 4).max(20))
        .min(wide.max(1)) as u16;
    let h = (lines + 2).min(tall.max(1)) as u16;
    Rect::new(
        area.x + (area.width.saturating_sub(w)) / 2,
        area.y + (area.height.saturating_sub(h)) / 2,
        w,
        h,
    )
}

pub struct App {
    pub snap: Snapshot,
    pub plane: Plane,
    /// Индекс строки данных (без шапки и линейки).
    pub sel: usize,
    /// Первый видимый индекс строки данных — окно прокрутки.
    pub viewport: usize,
    pub status: String,
    /// Тон строки статуса: «отказ» и «БОЕВОЙ РЕЖИМ» обязаны выглядеть иначе, чем
    /// «обновлено», и решение о этом тоне принимается там, где текст рождается.
    pub status_tone: Tone,
    /// Сколько записей показывать в объёмных плоскостях.
    pub limit: usize,
    /// Drill-down по выделенной строке (`i`/Enter).
    pub detail: bool,
    /// Двухшаговое подтверждение: Staged → Armed → исполнено.
    pub pending: Option<Pending>,
    /// Окно поверх экрана. Решение живёт в `pending`, окно только показывает и
    /// спрашивает: оно не имеет доступа к `Engine` и не может ничего исполнить.
    pub dialog: Option<Dialog>,
    /// Геометрия последнего кадра. Клик по экрану без неё нельзя превратить в
    /// ряд, а PgDn — в число строк; считается она ровно один раз, в `draw`, и
    /// оттуда же берутся прямоугольники для hit-test — иначе клик и подсветка
    /// однажды разойдутся, и это станет видно только по чужому удалённому файлу.
    pub geom: Geom,
    /// Ловим ли мышь. `false` (--no-mouse) — терминал распоряжается ею сам, и ни
    /// один клик до приложения не доходит вовсе.
    pub mouse: bool,
    /// Прошлый клик по ряду — по нему опознается двойной.
    pub last_click: Option<(usize, Instant)>,
    /// По умолчанию — боевой режим выключен: клавиша `c` сначала только показывает,
    /// что бы произошло. `d` переключает.
    pub dry_run: bool,
    /// Как показывать cgroup-плоскость: плоский список по «своему» (по умолчанию) или
    /// дерево. Состояние живёт здесь и уходит и в грид, и в drill-down, и в цели:
    /// порядок рядов и порядок адресатов обязаны быть одним и тем же порядком.
    pub cgroups: view::Tree,
    /// Что нашли «внутри» домена namespaces. Хранится вместе с `leader`: снимок
    /// обновился, домен мог уехать, и кэш обязан либо совпасть с ним, либо молчать —
    /// показать содержимое чужого домена под нашим курсором хуже, чем не показать ничего.
    pub inside: Option<(u32, crate::ledger::inside::Inside)>,
    /// Открытое окно домена (`e` на плоскости namespaces). Это только состояние
    /// просмотра: данные окна — в `inside`, один и тот же замер на окно и на
    /// drill-down плоскости. `None` — окна нет.
    pub win: Option<Window>,
    /// Браузер деревьев tmpfs **нашей** mount namespace — то, что показывает
    /// плоскость `tmpfs+shm`, когда открыта. Живёт в `App`, а не в плоскости, потому
    /// что переходы между плоскостями не обязаны сбрасывать путь: пользователь
    /// вернётся туда, где был, а курсор при смене плоскости возвращается в 0 (см.
    /// `set_plane`) и в деревне тоже.
    pub du: du::Browser,
    /// Предел обхода деревьев tmpfs (`--du-budget`, `--du-depth`, `--du-per-dir`).
    /// Живёт отдельно от браузера и движка, потому что оба пересобираются на refresh
    /// (движок — в `refresh`), а бюджет — это настройка запуска, а не состояние снимка.
    pub du_budget: du::Budget,
    pub theme: Theme,
    /// Активный язык — зеркало [`crate::i18n`] в состоянии `App`. Язык живёт в
    /// глобальном состоянии процесса, но подпись кадра обязана быть функцией
    /// состояния: прочитанный из глобальной переменной, он дал бы двум равным
    /// состояниям разные подписи (и наоборот — смену языка без смены подписи, то
    /// есть экран, не перерисованный после `l`).
    pub lang: &'static str,
    /// Откуда приходят данные. Меняет вид строки состояния: в ручном режиме экран
    /// сам не обновится, и промолчать об этом — значит позволить залежавшемуся кадру
    /// притворяться живым.
    pub cadence: Cadence,
    pub engine: Engine,
    pub journal: Journal,
}

/// Окно «внутри домена»: две вкладки — процессы домена и tmpfs, примонтированные
/// внутри его mount namespace.
///
/// Окно модальное и живёт на той же координате `sel`/`viewport`, что и плоскость:
/// ряды окна адресуются так же честно, как ряды плоскости, поэтому `c` бьёт ровно по
/// подсвеченной строке. `back` — курсор плоскости, который окно загораживает; при
/// закрытии он возвращается, иначе каждый glance бросал бы пользователя в начало
/// списка доменов.
///
/// `Clone` здесь нет намеренно: браузер содержит курсор и результат обхода, и копия
/// окна означала бы две ветки одного дерева с разными курсорами — ровно та гонка,
/// из-за которой ряд и адресат разъезжаются.
#[derive(Debug)]
pub struct Window {
    pub leader: u32,
    pub name: String,
    pub members: Vec<u32>,
    pub own_pid_ns: bool,
    pub tab: view::InsideTab,
    pub back: usize,
    /// Дерево tmpfs **внутри** домена — тот же браузер, что и на плоскости `tmpfs`,
    /// только с адресом через `/proc/<carrier>/root`. `None` — ещё не открывали.
    pub du: Option<du::Browser>,
}

impl Window {
    /// Заголовок вкладки с курсором — то, что видно в шапке таблицы.
    pub fn tabs_line(&self) -> String {
        view::InsideTab::ALL
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if *t == self.tab {
                    format!("[{} {}]", i + 1, t.title())
                } else {
                    format!(" {} {} ", i + 1, t.title())
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Через кого идём в чужое `/proc/<pid>/root`: любой участник домена, только не мы
    /// сами. Защита от самоубийства отказала бы удару по собственному pid, а
    /// mount namespace у всех участников один — и взгляд на то же дерево тоже.
    pub fn carrier(&self) -> u32 {
        let me = std::process::id();
        self.members
            .iter()
            .copied()
            .find(|p| *p != me)
            .unwrap_or(self.leader)
    }
}

impl App {
    pub fn new(snap: Snapshot) -> Self {
        Self::with_theme(snap, Theme::edge())
    }

    pub fn with_theme(snap: Snapshot, theme: Theme) -> Self {
        let engine = Engine::new(&snap);
        App {
            snap,
            plane: Plane::Balance,
            sel: 0,
            viewport: 0,
            status: String::new(),
            status_tone: Tone::Text,
            limit: 60,
            detail: false,
            pending: None,
            dialog: None,
            geom: Geom::default(),
            mouse: true,
            last_click: None,
            dry_run: true,
            cgroups: view::Tree::default(),
            inside: None,
            win: None,
            du: du::Browser::new(du::Place::Ours),
            du_budget: du::Budget::default(),
            theme,
            lang: crate::i18n::code(),
            cadence: Cadence::default(),
            engine,
            journal: Journal::default(),
        }
    }

    /// Единственный способ сказать что-нибудь пользователю: текст и его тон
    /// разводятся вместе, чтобы «отказ» не мог приехать нейтральным цветом.
    pub fn say(&mut self, text: impl Into<String>, tone: Tone) {
        self.status = text.into();
        self.status_tone = tone;
    }

    // -------------------------------------------------------------- браузер --
    //
    // Дерево tmpfs на экране одно: либо на плоскости `tmpfs+shm`, либо на вкладке
    // «tmpfs внутри домена». Курсор у браузера свой (он переживает вход и выход),
    // но `sel` по-прежнему задаёт активный ряд, а ряды и адресаты выдаёт один
    // проход `view::du_table` — поэтому `c` не способен попасть не на ту строку.

    /// Какой браузер сейчас на экране; `None` — экран показывает не дерево.
    pub fn du_shown(&self) -> Option<&du::Browser> {
        if let Some(w) = self.win.as_ref() {
            return match (w.tab, w.du.as_ref()) {
                (view::InsideTab::Tmpfs, Some(b)) => Some(b),
                _ => None,
            };
        }
        (self.plane == Plane::Shmem).then_some(&self.du)
    }

    /// То же для записи.
    fn du_shown_mut(&mut self) -> Option<&mut du::Browser> {
        if let Some(w) = self.win.as_mut() {
            return match (w.tab, w.du.as_mut()) {
                (view::InsideTab::Tmpfs, Some(b)) => Some(b),
                _ => None,
            };
        }
        if self.plane == Plane::Shmem {
            Some(&mut self.du)
        } else {
            None
        }
    }

    /// Ряды дерева, если оно на экране. Их порядок = порядок адресатов.
    pub fn du_rows(&self) -> Option<Vec<view::DuRow>> {
        self.du_shown().map(|b| view::du_table(b, &self.snap).rows)
    }

    /// Подсвеченный ряд дерева.
    pub fn du_row(&self) -> Option<view::DuRow> {
        self.du_rows()?.into_iter().nth(self.sel)
    }

    /// Вкладка tmpfs без снятого списка filesystem'ов — снять его сейчас, на
    /// нажатии. В каждый кадр этого делать нельзя: дёшево только `refresh_roots`.
    fn ensure_du_win(&mut self) {
        // Бюджет копируем до захвата `self.win`: поле — настройка запуска, а не
        // состояние окна, и окно домена обязано получить тот же предел.
        let budget = self.du_budget;
        let Some(w) = self.win.as_mut() else {
            return;
        };
        if w.tab != view::InsideTab::Tmpfs {
            return;
        }
        let carrier = w.carrier();
        if !matches!(w.du.as_ref(), Some(b) if b.at.probe_pid() == carrier) {
            w.du = Some(du::Browser::with_budget(
                du::Place::Through(carrier),
                budget,
            ));
        }
    }

    /// `Enter`: спуститься — в filesystem'у с верхнего уровня или в каталог. Отказ
    /// звучит словами: курсор на файле и просьба «войти» — это неведение, а не
    /// молчание.
    pub fn du_enter(&mut self) {
        let Some(row) = self.du_row() else {
            self.say("на экране нет дерева tmpfs".to_owned(), Tone::Warn);
            return;
        };
        let inner = match &row {
            view::DuRow::Fs { mountpoint }
            | view::DuRow::Dir {
                inner: mountpoint, ..
            } => mountpoint.clone(),
            view::DuRow::Up => {
                self.du_leave();
                return;
            }
            // Ряд «где мы» — то, где мы уже стои́м: спуск по нему вёл бы в тот же
            // каталог, а молчание читалось бы как сломанная клавиша.
            view::DuRow::Here { path } => {
                self.say(
                    format!("{path}: мы уже здесь — вниз ведут узлы под заголовком"),
                    Tone::Warn,
                );
                return;
            }
            // Служебный ряд не назван путём, но назван собой: отказ обязан назвать
            // то, что человек видит в ряду, а не «?».
            view::DuRow::Note(text) => {
                self.say(
                    format!("{text}: входить некуда — это не каталог"),
                    Tone::Warn,
                );
                return;
            }
            other => {
                self.say(
                    format!(
                        "{}: входить некуда — это не каталог",
                        other.path().unwrap_or("?")
                    ),
                    Tone::Warn,
                );
                return;
            }
        };
        self.pending = None;
        let cursor = self.sel;
        if let Some(b) = self.du_shown_mut() {
            b.cursor = cursor;
            b.enter(&inner);
        }
        let shown = self
            .du_shown()
            .and_then(|b| b.current())
            .unwrap_or("")
            .to_owned();
        let err = self
            .du_shown()
            .and_then(|b| b.scan.as_ref())
            .and_then(|s| s.err.clone());
        self.sel = self.du_shown().map_or(0, |b| b.cursor);
        self.viewport = 0;
        let rows = self.selectable();
        self.clamp_sel(rows);
        match err {
            // Переход уже случился: показываем причину на том пути, куда зашли, а
            // не обещаем, что «не вошли» — экран-то показывает именно его.
            Some(e) => self.say(format!("{shown}: {e}"), Tone::Bad),
            None => self.say(format!("{shown} · рядов {rows}"), Tone::Muted),
        }
    }

    /// `Backspace`/`h`: наверх — из дерева в список filesystem'ов.
    pub fn du_leave(&mut self) {
        let cursor = self.sel;
        let mut moved = false;
        let mut back = 0;
        let mut where_ = String::new();
        if let Some(b) = self.du_shown_mut() {
            b.cursor = cursor;
            if b.leave() {
                moved = true;
                back = b.cursor;
                // Выше дерева — список filesystem'ов, а не путь. Соврать здесь
                // «/» — и человек ищет корень не той ФС.
                where_ = match b.current() {
                    Some(p) => b.at.outer(p),
                    None => crate::i18n::tr("список filesystem'ов").to_owned(),
                };
            }
        }
        if !moved {
            self.say(
                "выше некуда — это список filesystem'ов; окно закрывает Esc".to_owned(),
                Tone::Muted,
            );
            return;
        }
        self.sel = back;
        self.pending = None;
        let rows = self.selectable();
        self.clamp_sel(rows);
        self.viewport = 0;
        self.say(
            crate::i18n::fill(crate::t!("наверх: {}"), &[&where_]),
            Tone::Muted,
        );
    }

    /// `e` на дереве: переснять текущий уровень. Обход живёт здесь, а не в кадре:
    /// он стоит `read_dir`-ов и в каждый тик запускать его нельзя.
    pub fn du_rescan(&mut self) {
        let Some(at) = self
            .du_shown()
            .map(|b| b.at.outer(b.current().unwrap_or("/")))
        else {
            self.say("на экране нет дерева tmpfs".to_owned(), Tone::Warn);
            return;
        };
        let cursor = self.sel;
        if let Some(b) = self.du_shown_mut() {
            b.cursor = cursor;
            b.rescan();
        }
        self.pending = None;
        let rows = self.selectable();
        self.clamp_sel(rows);
        match self
            .du_shown()
            .and_then(|b| b.scan.as_ref())
            .and_then(|s| s.err.clone())
        {
            Some(e) => self.say(format!("{at}: {e}"), Tone::Bad),
            None => self.say(format!("переснято {at} · рядов {rows}"), Tone::Muted),
        }
    }

    /// `l` — язык интерфейса на лету, как `t` для темы: список замкнут
    /// собранными каталогами, поэтому «сломанного языка» не бывает. Возвращает
    /// код, его название и покрытие каталога — сообщить о переключении без
    /// покрытия значит выдать «включили» за «переведено».
    pub fn cycle_language(&mut self) -> (&'static str, &'static str, usize, usize) {
        let all = crate::i18n::available();
        let i = all.iter().position(|l| l.code == self.lang).unwrap_or(0);
        let next = &all[(i + 1) % all.len()];
        // Зеркало обязано показать то, что язык действительно стал этим кодом;
        // отказ принять код (его быть не может для собранного языка, но путь
        // один) оставил бы на экране язык, которого нет.
        let applied = if crate::i18n::set(next.code) {
            next.code
        } else {
            crate::i18n::code()
        };
        self.lang = applied;
        let native = all
            .iter()
            .find(|l| l.code == applied)
            .map_or(applied, |l| l.native);
        let (done, total) = crate::i18n::coverage(applied);
        (applied, native, done, total)
    }

    /// `t` — переключение темы на лету, как `/theme` в конфиге: имена замкнуты,
    /// неизвестного имени не существует, а значит и «сломанной темы» не бывает.
    pub fn cycle_theme(&mut self) -> ThemeName {
        let all = ThemeName::all();
        let i = all.iter().position(|n| *n == self.theme.name).unwrap_or(0);
        let next = all[(i + 1) % all.len()];
        self.theme = Theme::of(next);
        next
    }

    /// Drill-down: что известно про выделенную строку.
    pub fn detail_lines(&self) -> Vec<Toned> {
        // Дерево tmpfs — на экране оно или нет, решают вкладка окна и плоскость;
        // подробности обязаны объяснять подсвеченный ряд, а не ряд под ним.
        if let Some(b) = self.du_shown() {
            return match self.du_row() {
                Some(row) => view::du_detail(b, &row),
                None => vec![Toned::new("под курсором нет строки", Tone::Muted)],
            };
        }
        if let Some(row) = self.win_row() {
            if let Some(i) = self.win_data() {
                return view::inside_row_detail(i, &row);
            }
        }
        match self.plane {
            Plane::Balance => view::balance_detail(&self.snap, self.sel),
            Plane::Processes => view::process_detail(&self.snap, self.sel),
            Plane::Cgroup => view::cgroup_detail(&self.snap, self.sel, &self.cgroups),
            Plane::Ns => {
                view::ns_detail(&self.snap, self.sel, self.inside.as_ref().map(|(_, i)| i))
            }
            // Досюда видно только пустой список filesystem'ов: объяснять нечего, и
            // врать про «детали» несуществующей строки незачем.
            Plane::Shmem => vec![Toned::new("под курсором нет строки", Tone::Muted)],
            Plane::Caps => view::cap_detail(&self.snap, self.sel),
        }
    }

    /// Данные окна: замер обязан принадлежать тому домену, который окно открыло.
    /// Расхождение — это не «пустое окно», а сломанный инвариант, и показать в нём
    /// содержимое соседнего домена нельзя.
    pub fn win_data(&self) -> Option<&crate::ledger::inside::Inside> {
        let w = self.win.as_ref()?;
        self.inside
            .as_ref()
            .filter(|(leader, _)| *leader == w.leader)
            .map(|(_, found)| found)
    }

    /// Таблица вкладки открытого окна. Вкладка tmpfs — не здесь: её рисует браузер
    /// (`du_table_shown`), и ряды там другого типа.
    pub fn win_table(&self) -> Option<view::InsideTable> {
        let w = self.win.as_ref()?;
        if w.tab != view::InsideTab::Pids {
            return None;
        }
        let found = self.win_data()?;
        Some(view::inside_table(found))
    }

    /// Что адресует ряд под курсором окна (`None` — окна нет или курсор на служебном
    /// ряду). Порядок рядов даёт та же `win_table`, что рисует сетку, поэтому курсор
    /// и адресат физически не могут разойтись.
    pub fn win_row(&self) -> Option<view::InsideRow> {
        self.win_table()
            .and_then(|t| t.rows.into_iter().nth(self.sel))
    }

    /// Снимает содержимое домена: одна точка для `e` и для обновления, чтобы окно и
    /// drill-down плоскости показывали один и тот же замер.
    fn probe(
        &self,
        leader: u32,
        members: &[u32],
        own_pid_ns: bool,
    ) -> crate::ledger::inside::Inside {
        let table: std::collections::HashMap<u32, u64> = self
            .snap
            .owners
            .processes
            .iter()
            .map(|p| (p.pid, p.pss_kb))
            .collect();
        crate::ledger::inside::inspect(leader, members, own_pid_ns, &|pid| table.get(&pid).copied())
    }

    /// `e` — открыть окно домена под курсором (или переснять его, если окно уже
    /// открыто на этом же домене).
    pub fn open_domain(&mut self) {
        self.pending = None;
        let target = self
            .snap
            .namespaces
            .domains
            .get(self.sel)
            .map(|d| (d.leader, d.pids.clone(), d.ours, d.leader_name.clone()))
            .or_else(|| {
                self.win
                    .as_ref()
                    .map(|w| (w.leader, w.members.clone(), w.own_pid_ns, w.name.clone()))
            });
        let Some((leader, members, own_pid_ns, name)) = target else {
            self.say("под курсором нет домена", Tone::Warn);
            return;
        };
        let found = self.probe(leader, &members, own_pid_ns);
        let msg = format!(
            "{name}: участников {} · монтирований {} · tmpfs {}",
            found.pids.len(),
            found.mounts.len(),
            found.tmpfs.len()
        );
        match found.mounts_err.as_ref().or(found.pids_err.as_ref()) {
            None => self.say(format!("{msg} · снято по нажатию `e`"), Tone::Ok),
            Some(why) => self.say(format!("{msg} · прочитано не всё: {why}"), Tone::Warn),
        }
        let back = self.win.as_ref().map(|w| w.back).unwrap_or(self.sel);
        let same = self.win.as_ref().is_some_and(|w| w.leader == leader);
        self.detail = true;
        self.inside = Some((leader, found));
        self.win = Some(Window {
            leader,
            name,
            members,
            own_pid_ns,
            tab: self
                .win
                .as_ref()
                .filter(|_| same)
                .map(|w| w.tab)
                .unwrap_or(view::InsideTab::Pids),
            back,
            du: None,
        });
        // Ряды окна — другие ряды: курсор обязан остаться в них, а не в прежней
        // длине плоскости.
        self.sel = if same { self.sel } else { 0 };
        self.viewport = 0;
        self.ensure_du_win();
        let rows = self.selectable();
        self.clamp_sel(rows);
    }

    /// Esc — закрыть окно, вернув курсор плоскости, который оно загораживало. Кэш
    /// содержимого остаётся: drill-down плоскости по лидеру сверяется и врать не будет.
    pub fn close_domain(&mut self) {
        let Some(w) = self.win.take() else { return };
        self.pending = None;
        self.sel = w.back;
        let rows = self.selectable();
        self.clamp_sel(rows);
        self.say("окно закрыто", Tone::Muted);
    }

    /// Переключить вкладку окна.
    pub fn shift_tab(&mut self, delta: isize) {
        let Some(w) = self.win.as_mut() else { return };
        w.tab = w.tab.shifted(delta);
        self.reset_tab_view();
    }

    /// `1`/`2` в окне — вкладка напрямую: подпись внизу обещает именно это, и
    /// клавиша обязана делать то, что написана рядом с ней.
    pub fn set_tab(&mut self, idx: usize) -> bool {
        let Some(w) = self.win.as_mut() else {
            return false;
        };
        let Some(&tab) = view::InsideTab::ALL.get(idx) else {
            return false;
        };
        if w.tab == tab {
            return true;
        }
        w.tab = tab;
        self.reset_tab_view();
        true
    }

    /// Новый набор рядов — новый курсор: Окно переключили, старые координаты в другом
    /// списке означали бы удар по не тому ряду.
    fn reset_tab_view(&mut self) {
        self.pending = None;
        self.sel = 0;
        self.viewport = 0;
        self.ensure_du_win();
        let rows = self.selectable();
        self.clamp_sel(rows);
        if let Some(w) = &self.win {
            // На вкладке tmpfs `e` переснимает дерево, а не домен: сказать про `e`
            // «снято по нажатию» здесь значило бы обещать не то, что делает клавиша.
            let hint = match w.tab {
                view::InsideTab::Pids => "снято по нажатию `e`".to_owned(),
                view::InsideTab::Tmpfs => "filesystem'ы сняты, дерево — по Enter".to_owned(),
            };
            self.say(format!("вкладка: {} · {hint}", w.tab.title()), Tone::Muted);
        }
    }

    /// Ставит подтверждение и говорит о нём одним тоном для любой клавиши: окно и
    /// плоскость обязаны объясняться одинаково, иначе «ступени нет» начнёт выглядеть
    /// по-разному в зависимости от того, куда смотрит курсор.
    fn set_pending(&mut self, next: Option<Pending>) {
        self.pending = next;
        self.status = match &self.pending {
            Some(p) => p.prompt(self.dry_run),
            None => "для этой строки такой ступени нет".into(),
        };
        self.status_tone = match &self.pending {
            Some(p) => pending_tone(Some(p), self.dry_run),
            None => Tone::Warn,
        };
    }

    /// Взводит ступень по результату разрешения ряда: `Ok` — готовим действие и
    /// спрашиваем окном, `Err` — названный отказ ряда, `None` — клавиша здесь
    /// вообще ни к чему. В окне пустого отказа не бывает: ряд обязан объяснить,
    /// почему он не бьётся.
    fn stage(&mut self, target: Option<Result<control::Action, String>>) {
        match target {
            Some(Ok(action)) => {
                self.set_pending(Some(Pending::Staged(action)));
                // Окно, а не строка состояния: подтверждать то, что не дочитано,
                // — это не подтверждение.
                self.dialog = Some(Dialog::Confirm);
            }
            Some(Err(why)) => {
                self.pending = None;
                self.refuse(why);
            }
            None => self.set_pending(None),
        }
    }

    /// `c` на текущем ряду: дерево tmpfs — если оно на экране, иначе ряд окна,
    /// иначе ряд плоскости.
    fn confirm_target(&self) -> Option<Result<control::Action, String>> {
        if let Some(b) = self.du_shown() {
            let row = self.du_row()?;
            return Some(control::du_step(b.at, &row, 'c'));
        }
        if self.win.is_some() {
            let row = self.win_row()?;
            return Some(control::inside_step(&row, 'c'));
        }
        control::target_for(&self.snap, self.plane, self.sel, &self.cgroups).map(Ok)
    }

    /// Мягкая ступень на текущем ряду.
    /// Разрешитель ряда ответил `None` — это не «такой клавиши тут нет», а «ряд не
    /// даёт цели»: две разные вещи, и называться они обязаны по-разному. Молча
    /// проглотить удар значило бы отправить человека искать клавишу, которая есть.
    fn spoken(
        key: char,
        found: Option<control::Action>,
    ) -> Option<Result<control::Action, String>> {
        found.map(Ok).or_else(|| {
            view::step_name(key).map(|name| {
                Err(crate::i18n::fill(
                    crate::t!("{}: этот ряд не даёт цели для ступени"),
                    &[&name],
                ))
            })
        })
    }

    fn soft_step(&self, code: KeyCode) -> Option<Result<control::Action, String>> {
        let key = match code {
            KeyCode::Char(k) => k,
            _ => return None,
        };
        // На дереве tmpfs мягких ступеней нет ни у чего, и ряд обязан сказать это
        // словами: проглотить `s` молча — значит соврать, будто клавиша не здешняя.
        if let Some(b) = self.du_shown() {
            let row = self.du_row()?;
            return Some(control::du_step(b.at, &row, key));
        }
        if self.win.is_some() {
            let row = self.win_row()?;
            return Some(control::inside_step(&row, key));
        }
        match (code, self.plane) {
            (KeyCode::Char('s'), Plane::Processes) => {
                Self::spoken('s', control::stop_toggle(&self.snap, self.sel))
            }
            (KeyCode::Char('m'), Plane::Processes) => {
                Self::spoken('m', control::chill_target(&self.snap, self.sel))
            }
            (KeyCode::Char('p'), Plane::Processes) => {
                Self::spoken('p', control::pageout_target(&self.snap, self.sel))
            }
            (KeyCode::Char('f'), Plane::Cgroup) => Self::spoken(
                'f',
                control::freeze_toggle(&self.snap, self.sel, &self.cgroups),
            ),
            (KeyCode::Char('h'), Plane::Cgroup) => Self::spoken(
                'h',
                control::cap_target(&self.snap, self.sel, &self.cgroups),
            ),
            (KeyCode::Char('x'), Plane::Cgroup) => Self::spoken(
                'x',
                control::reclaim_target(&self.snap, self.sel, &self.cgroups),
            ),
            // «Чужая» клавиша больше не молчит и не притворяется местной. Раньше
            // `f` на процессах уходила в `stage(None)` и отвечала «для этой строки
            // такой ступени нет» — про ступень, о которой никто не спрашивал.
            _ => view::step_name(key).map(|name| {
                let key = key.to_string();
                Err(crate::i18n::fill(
                    crate::t!("{}: на этом ряду клавиша {} не применяется; ? покажет карту клавиш"),
                    &[&name, &key],
                ))
            }),
        }
    }

    // --- окно поверх экрана -----------------------------------------------------

    /// Сказать причину. Ту, которую нижняя строка вмещает целиком, — в футер; ту,
    /// которую не вмещает, — ещё и окном по центру: обрезанный по ширине экрана
    /// отказ читается как другой отказ, а «не влезло» здесь не диагноз, а
    /// потерянный диагноз.
    fn refuse(&mut self, why: impl Into<String>) {
        let why: String = why.into();
        let tone = if why.starts_with("отказ") {
            Tone::Warn
        } else {
            Tone::Muted
        };
        self.say(why.clone(), tone);
        // Мера — свободные колонки нарисованного футера, а не половина полоски
        // вкладок. Прежняя мера обещала футер отказу, который влезал в 75 колонок
        // из 150, — а до места статуса в футере эти колонки не доживали, и
        // английский отказ исчезал с экрана целиком, тогда как тот же отказ по-
        // русски (87 колонок) честно раскрывался окном. Язык не должен решать,
        // увидит ли человек причину.
        if view::cols(&why) > self.geom.status_room {
            self.dialog = Some(Dialog::Refusal(why));
        }
    }

    /// Ступенька назад. Esc нигде не выходит из программы: раньше вне окна он
    /// убивал процесс целиком, и путь наружу из дерева tmpfs стоил мониторинга.
    fn back(&mut self) {
        if self.du_shown().is_some() {
            // На верхнем уровне du (список ФС) «выйти из du» некуда — Esc обязан
            // закрыть окно namespace целиком, а не печатать «выше некуда».
            if self.du_shown().and_then(|b| b.current()).is_none() && self.win.is_some() {
                self.close_domain();
                return;
            }
            self.du_leave();
        } else if self.win.is_some() {
            self.close_domain();
        } else {
            self.say(crate::t!("здесь отступать некуда: выход — q"), Tone::Muted);
        }
    }

    /// Снять взведённое и назвать, что именно снято: «действие снято» без имени
    /// удара не отличается от «удара и не было».
    fn cancel(&mut self) {
        match self.pending.take() {
            Some(p) => {
                let what = p.prompt(self.dry_run);
                self.say(
                    crate::i18n::fill(crate::t!("снято: {}"), &[&what]),
                    Tone::Muted,
                )
            }
            None => self.say(crate::t!("снимать нечего"), Tone::Muted),
        }
    }

    /// Ряд под курсором — заголовок окна. Берётся та же строка кадра, что человек
    /// видит подсвеченной, а не пересобранное название: окно и экран обязаны
    /// говорить об одном и том же объекте.
    fn row_title(&self) -> String {
        let g = self.grid();
        row_lines(&g, 64)
            .get(2 + self.sel)
            .map(|s| s.trim_end().to_owned())
            .unwrap_or_else(|| "?".to_owned())
    }

    /// Сколько рядов влезает в окно прокрутки. Пока кадр не нарисован, берём
    /// разумный экран: тесты без отрисовки не должны падать в арифметику с нулём.
    fn page_len(&self) -> usize {
        self.geom.page.max(1)
    }

    /// PgUp/PgDn — страница, а не «четыре шага»: на списке в четыреста cgroup
    /// колесом или стрелкой до нужной строки не доползти.
    fn page(&mut self, delta: isize) {
        let rows = self.selectable();
        let step = self.page_len() as isize;
        self.move_sel(delta.saturating_mul(step), rows);
    }

    /// Пункты правого клика. Разрешатели — те же `confirm_target`/`soft_step`, что
    /// у клавиш: меню не может обещать действие, которого клавиша не сделает, и не
    /// может ударить по ряду, который подсветила бы не клавиша.
    fn menu(&self) -> view::Menu {
        let mut items: Vec<view::MenuItem> = Vec::new();
        let add = |key: char, items: &mut Vec<view::MenuItem>| {
            let Some(name) = view::step_name(key) else {
                return;
            };
            let step = if key == 'c' {
                self.confirm_target()
            } else {
                self.soft_step(KeyCode::Char(key))
            };
            match step {
                Some(Ok(a)) => items.push(view::MenuItem {
                    key,
                    what: format!("{name} — {}", a.describe()),
                    tone: Tone::Warn,
                    dead: false,
                }),
                // Мёртвый пункт остаётся в меню и говорит почему: скрыть его —
                // значит оставить человека искать клавишу, которой нет. Причина
                // сама начинается с имени ступени, и второй раз напечатать её —
                // значит украсть у неё же место на строке.
                Some(Err(why)) => {
                    let said = why
                        .strip_prefix(&format!("{name}: "))
                        .is_some_and(|rest| !rest.is_empty());
                    items.push(view::MenuItem {
                        key,
                        what: if said { why } else { format!("{name}: {why}") },
                        tone: Tone::Blind,
                        dead: true,
                    })
                }
                None => {}
            }
        };
        // Сначала навигация этого ряда, потом ступени: человек пришёл за «что
        // сделать с этим рядом», а не за списком всех клавиш программы.
        if self.du_shown().is_some() {
            items.push(view::MenuItem {
                key: '\r',
                what: crate::t!("войти в каталог").to_owned(),
                tone: Tone::Muted,
                dead: false,
            });
            items.push(view::MenuItem {
                key: '\u{8}',
                what: crate::t!("наверх").to_owned(),
                tone: Tone::Muted,
                dead: false,
            });
            items.push(view::MenuItem {
                key: 'e',
                what: crate::t!("переснять это дерево").to_owned(),
                tone: Tone::Muted,
                dead: false,
            });
        }
        if self.win.is_some() {
            items.push(view::MenuItem {
                key: 'i',
                what: crate::t!("подробности ряда").to_owned(),
                tone: Tone::Muted,
                dead: false,
            });
        }
        if self.plane == Plane::Cgroup {
            items.push(view::MenuItem {
                key: 'v',
                what: if self.cgroups.flat {
                    crate::t!("вид: дерево").to_owned()
                } else {
                    crate::t!("вид: плоский список").to_owned()
                },
                tone: Tone::Muted,
                dead: false,
            });
        }
        for k in ['c', 's', 'm', 'p', 'f', 'h', 'x'] {
            add(k, &mut items);
        }
        view::Menu {
            title: self.row_title(),
            items,
            sel: 0,
        }
    }

    /// Исполнить пункт меню: тот же путь, что прошла бы клавиша. Само по себе
    /// меню ничего не исполняет — ступень останавливается на окне подтверждения.
    fn menu_fire(&mut self, i: usize) {
        let Some(Dialog::Menu(m)) = &self.dialog else {
            return;
        };
        let (key, dead, why) = match m.items.get(i) {
            Some(it) => (it.key, it.dead, it.what.clone()),
            None => return,
        };
        self.dialog = None;
        if dead {
            // Мёртвый пункт и есть отказ, напечатанный строкой. Строка могла
            // свернуть хвост — а отказ, у которого отрезали причину, это отказ,
            // который не прочитали. Поэтому произносим его целиком: короткая
            // форма ляжет в футер, длинная раскроется окном.
            self.refuse(why);
            return;
        }
        match key {
            '\r' if self.du_shown().is_some() => self.du_enter(),
            '\r' => self.detail = !self.detail,
            '\u{8}' => self.du_leave(),
            'i' => self.detail = !self.detail,
            // `v`/`o` — чистые клавишные обработчики: вызывать их тем же ударом
            // дешевле, чем переписывать логику свёрток вторым местом.
            'v' | 'o' => {
                self.on_key(KeyCode::Char(key), KeyModifiers::NONE);
            }
            'e' if self.du_shown().is_some() => self.du_rescan(),
            'e' => {
                self.open_domain();
            }
            'c' => {
                let target = self.confirm_target();
                self.stage(target);
            }
            other => {
                let staged = self.soft_step(KeyCode::Char(other));
                self.stage(staged);
            }
        }
    }

    /// Клавиша внутри окна. Возвращает `true`, если пора наружу.
    fn on_dialog_key(&mut self, code: KeyCode) -> bool {
        let dialog = match self.dialog.take() {
            Some(d) => d,
            None => return false,
        };
        match dialog {
            Dialog::Confirm => match code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    // Окно закрыто, удар взведён — исполнит цикл: обработчик
                    // клавиш обязан оставаться чистой функцией от снапшота.
                    if let Some(Pending::Staged(a)) = self.pending.clone() {
                        self.pending = Some(Pending::Armed(a));
                    }
                    false
                }
                // `c` внутри окна запрещена: этот удар она уже дала, а букве,
                // которая то ли повторяет, то ли отменяет, нельзя владеть двумя
                // ролями. Окно при этом остаётся — спрятать подтверждение за
                // отказом значило бы заставить человека подтверждать вслепую.
                KeyCode::Char('c') => {
                    self.dialog = Some(Dialog::Confirm);
                    self.say(
                        crate::t!("удар уже взведён: y исполнит, u снимет, c здесь запрещена"),
                        Tone::Warn,
                    );
                    false
                }
                _ => {
                    self.pending = None;
                    self.cancel();
                    false
                }
            },
            Dialog::Quit => {
                if matches!(code, KeyCode::Char('y') | KeyCode::Enter) {
                    return true;
                }
                self.say(crate::t!("выход отменён"), Tone::Muted);
                false
            }
            Dialog::Refusal(_) | Dialog::Keys => false,
            Dialog::Menu(mut m) => match code {
                KeyCode::Down | KeyCode::Char('j') => {
                    m.shift(1);
                    self.dialog = Some(Dialog::Menu(m));
                    false
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    m.shift(-1);
                    self.dialog = Some(Dialog::Menu(m));
                    false
                }
                KeyCode::Enter | KeyCode::Char('y') => {
                    let sel = m.sel;
                    self.dialog = Some(Dialog::Menu(m));
                    self.menu_fire(sel);
                    false
                }
                _ => false,
            },
        }
    }

    /// Экран → смысл. Всё из прямоугольников последнего кадра: клик не имеет права
    /// выбрать ряд, который подсветился бы иначе.
    fn hit(&self, x: u16, y: u16) -> Option<view::Hit> {
        // Попадания по цифрам записаны отрезками по строке футера, поэтому проверка
        // обязана смотреть и на row: иначе клик по любой строке в колонке цифры
        // уехал бы на другую плоскость вместо того, чтобы выбрать ряд.
        if let Some(t) = self.geom.tabs {
            if y == t.y {
                for &(a, b, ref hit) in &self.geom.hits {
                    if x >= a && x < b {
                        return Some(*hit);
                    }
                }
            }
        }
        let table = self.geom.table?;
        if y < table.y || y >= table.y + table.height {
            return None;
        }
        // Верх рамки вместе с липкой шапкой — страница назад, нижняя рамка —
        // вперёд: полосы рамки не скрывают данных, в отличие от ряда списка.
        // Отдать под кнопку ряд данных значило бы потерять ровно ту строку, по
        // которой человек собирался бить.
        if y >= table.y + table.height.saturating_sub(1) {
            return Some(view::Hit::Page(1));
        }
        let first = table.y + 3;
        if y < first {
            return Some(view::Hit::Page(-1));
        }
        let idx = self.viewport + usize::from(y - first);
        if idx < self.selectable() {
            Some(view::Hit::Row(idx))
        } else {
            None
        }
    }

    /// Точка внутри открытого окна. Удар по окну не имеет права проходить сквозь
    /// него к ряду, спрятанному под ним: человек целился в окно.
    fn in_popup(&self, x: u16, y: u16) -> bool {
        self.geom.popup.is_some_and(|r| {
            x >= r.x
                && x < r.x.saturating_add(r.width)
                && y >= r.y
                && y < r.y.saturating_add(r.height)
        })
    }

    /// Пункт меню под курсором. Пункт обязан лежать ровно на своей строке — окно
    /// меню для того и не переносит строки (`view::elide`), чтобы «третья строка»
    /// значила «третий пункт», а не «куда-то сюда».
    fn popup_item(&self, x: u16, y: u16) -> Option<usize> {
        let rect = self.geom.popup?;
        if !self.in_popup(x, y) {
            return None;
        }
        let Dialog::Menu(menu) = self.dialog.as_ref()? else {
            return None;
        };
        // Тело начинается на строке под рамкой, а нулевая строка тела — имя ряда,
        // не пункт.
        let i = usize::from(y).checked_sub(usize::from(rect.y) + 2)?;
        menu.items.get(i).map(|_| i)
    }

    /// Мышь. Ничего не исполняет: выбор ряда, прокрутка, переход, вкладки и меню —
    /// всё, на что имеет право удар.
    ///
    /// Возвращает решительно ничего, и это не лень: у клавиш возврат значит «выйти»,
    /// и первое же колесо над окном, верни я `true` ради «обработано», честно
    /// сворачивало приложение без единого слова. Выход живёт на клавиатуре, и пусть
    /// мышь не сможет попросить его даже по ошибке.
    pub fn on_mouse(&mut self, m: MouseEvent) {
        if !self.mouse {
            return;
        }
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                // Терминал, шлющий ещё и релиз колеса (tmux шлёт), даёт на один
                // щелчок два события: на `\e[<65;x;ym` crossterm отдаёт ровно тот же
                // `ScrollDown`, что и на `M`, и отличить релиз на этом слое нельзя —
                // в событии нет ни времени, ни знака press/release. Шаг станет двумя
                // щелчками. Гасить повторы таймером хуже: настоящий быстрый скролл
                // приходит теми же парами за десятки миллисекунд, и он прав.
                let dir = if m.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                };
                // Колесо над окном меню двигает выбор в окне, а не список за ним:
                // иначе `›` показывает пункт, до которого колесо не дотянулось, а
                // обещанные в окне «стрелки — выбор» оказываются клавиатурной
                // привилегией.
                if let Some(Dialog::Menu(mut menu)) = self.dialog.take() {
                    if self.in_popup(m.column, m.row) {
                        menu.shift(i32::try_from(dir).unwrap_or(1));
                        self.dialog = Some(Dialog::Menu(menu));
                        return;
                    }
                    self.dialog = Some(Dialog::Menu(menu));
                }
                let rows = self.selectable();
                self.move_sel(dir * WHEEL_ROWS, rows);
            }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                let back = m.kind == MouseEventKind::ScrollLeft;
                if self.win.is_some() {
                    self.shift_tab(if back { -1 } else { 1 });
                } else {
                    self.cycle_plane(back);
                }
            }
            MouseEventKind::Down(button) => {
                let right = button == MouseButton::Right;
                // Удар по открытому окну не проходит сквозь него к ряду за окном.
                // Пункт меню под курсором равен нажатию его клавиши — то есть
                // раскрывает подтверждение, а не исполняет; правая кнопка пункт не
                // выбирает: её дело было меню открыть.
                if self.in_popup(m.column, m.row) {
                    let item = if right {
                        None
                    } else {
                        self.popup_item(m.column, m.row)
                    };
                    if let Some(i) = item {
                        self.menu_fire(i);
                    }
                    return;
                }
                match self.hit(m.column, m.row) {
                    Some(view::Hit::Row(i)) if right => {
                        self.pending = None;
                        self.sel = i;
                        let rows = self.selectable();
                        self.clamp_sel(rows);
                        let menu = self.menu();
                        self.dialog = Some(Dialog::Menu(menu));
                    }
                    Some(view::Hit::Row(i)) => {
                        let double = self
                            .last_click
                            .is_some_and(|(prev, at)| prev == i && at.elapsed() < DOUBLE_CLICK);
                        self.last_click = Some((i, Instant::now()));
                        self.sel = i;
                        let rows = self.selectable();
                        self.clamp_sel(rows);
                        if double {
                            if self.du_shown().is_some() {
                                self.du_enter();
                            } else {
                                self.detail = !self.detail;
                            }
                        }
                    }
                    Some(view::Hit::Plane(_)) | Some(view::Hit::Tab(_)) if right => {
                        self.dialog = None;
                    }
                    Some(view::Hit::Plane(i)) => {
                        if let Some(&p) = Plane::ALL.get(i) {
                            self.set_plane(p);
                        }
                    }
                    Some(view::Hit::Tab(i)) => {
                        self.set_tab(i);
                    }
                    Some(view::Hit::Page(dir)) => self.page(i64::from(dir) as isize),
                    None if self.dialog.is_some() => {
                        // Клик мимо окна закрывает его; подтверждение при этом
                        // снимается, а не живёт под следующими кликами.
                        if matches!(self.dialog, Some(Dialog::Confirm)) {
                            self.pending = None;
                        }
                        self.dialog = None;
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    /// Карта клавиш того, что сейчас на экране (`?`). Подпись футера — та же, что
    /// здесь: если ряд куда-то ведёт, он обязан быть в обоих списках.
    fn keys_lines(&self) -> Vec<Toned> {
        let mut out: Vec<Toned> = Vec::new();
        for (key, what) in [
            ("j/k ↑/↓", crate::t!("ряд выше/ниже")),
            ("PgUp/PgDn", crate::t!("страница")),
            ("g/G", crate::t!("первый ряд / последний")),
            ("1..6 / Tab", crate::t!("плоскости")),
            ("i", crate::t!("подробности ряда")),
            ("c", crate::t!("ступень: окно, затем y")),
            ("y", crate::t!("исполнить взведённое")),
            ("u", crate::t!("снять взведённое")),
            ("d", crate::t!("dry-run ↔ боевой режим")),
            ("z", crate::t!("откатить последний обратимый шаг")),
            ("r", crate::t!("обновить снимок")),
            ("t / l", crate::t!("палитра / язык")),
            ("Esc", crate::t!("шаг назад: дерево → окно → верх")),
            (
                "q",
                crate::t!("выход (с подтверждением, если что-то взведено)"),
            ),
            ("Ctrl+C", crate::t!("выход")),
        ] {
            out.push(Toned::new(
                // Тире между клавишей и её именем — пунктуация, а не фраза: как
                // перевод ни подставь, запись «ключ == значение» ничего не меняет.
                format!("{key} — {what}"),
                Tone::Text,
            ));
        }
        let steps = self.plane.steps_hint();
        if !steps.is_empty() {
            out.push(Toned::new(
                crate::i18n::fill(crate::t!("ряды этой плоскости: {}"), &[&steps.to_owned()]),
                Tone::Ok,
            ));
        }
        if !self.plane.peek_hint().is_empty() {
            out.push(Toned::new(self.plane.peek_hint().to_owned(), Tone::Ok));
        }
        if self.du_shown().is_some() {
            out.push(Toned::new(view::du_steps().to_owned(), Tone::Ok));
        }
        if self.mouse {
            out.push(Toned::new(
                crate::t!(
                    "колесо — ряды · клик — выбрать · двойной клик — войти · правая кнопка — меню"
                ),
                Tone::Muted,
            ));
        } else {
            out.push(Toned::new(
                crate::t!("мышь выключена (--no-mouse)"),
                Tone::Blind,
            ));
        }
        out.push(Toned::new(
            crate::t!("любая клавиша закроет это окно"),
            Tone::Muted,
        ));
        out
    }

    /// Что показать в окне. Строки уже с тонами: окно не решает, что страшно, оно
    /// только переносит туда то, что решил ряд.
    fn dialog_lines(&self) -> Vec<Toned> {
        match &self.dialog {
            None => Vec::new(),
            Some(Dialog::Confirm) => match &self.pending {
                Some(p) => view::confirm_lines(&p.clone(), self.dry_run),
                // Пустое модальное окно — тюрьма без стен: показать подтверждение
                // без взведённого удара нечего, и окно обязано сказать это, а не
                // встать посреди экрана чистой рамкой.
                None => vec![Toned::new(
                    crate::t!("взведённого удара нет — окно закрыто по любой клавише"),
                    Tone::Warn,
                )],
            },
            Some(Dialog::Refusal(why)) => view::refusal_lines(why),
            Some(Dialog::Quit) => view::quit_lines(
                match &self.pending {
                    Some(p) => Some(p.action()),
                    None => None,
                },
                self.journal.entries.len(),
                self.engine.revert_count(),
            ),
            Some(Dialog::Keys) => self.keys_lines(),
            Some(Dialog::Menu(m)) => view::menu_lines(m),
        }
    }

    fn dialog_title(&self) -> String {
        match &self.dialog {
            Some(Dialog::Confirm) => format!(" {} ", crate::t!("подтверждение")),
            // Признак отказа не локализуется: по нему решается и код возврата.
            Some(Dialog::Refusal(_)) => " отказ ".to_owned(),
            Some(Dialog::Quit) => format!(" {} ", crate::t!("выход")),
            Some(Dialog::Keys) => format!(" {} ", crate::t!("клавиши")),
            Some(Dialog::Menu(_)) => format!(" {} ", crate::t!("меню ряда")),
            None => String::new(),
        }
    }

    /// Всё, что пользователь видит в этот момент, свёрнуто в одну строку. Совпала с
    /// прошлой — значит перерисовывать нечего; не совпала — рисуем новый кадр.
    ///
    /// Размер терминала входит в подпись: после ресайза обязан выйти новый кадр, даже
    /// если данные не шевельнулись. Тема — тоже: смена палитры меняет каждый пиксель,
    /// оставив текстовую сетку прежней. Режим списка cgroup — тоже: он меняет порядок и состав рядов, ничего не трогая в снимке. Шаг опроса — тоже: ручной режим подписан в строке
    /// состояния, и две картины с разными режимами не имеют права сойтись в одну
    /// подпись. Подпись строится по тем же данным, что и
    /// экран, поэтому равные подписи обязаны давать равный экран — иначе «пропустить
    /// кадр» означало бы «потерять кадр» (`test_signature_agrees_with_the_rendered_screen`).
    pub fn frame_sig(&self, w: u16, h: u16) -> String {
        use std::fmt::Write;
        let mut s = String::new();
        let _ = writeln!(
            s,
            "{w}x{h}\u{1}{}\u{1}sel={}\u{1}top={}\u{1}{}\u{1}{}\u{1}{}\u{1}cgs={}+{}\u{1}lang={}\u{1}cad={}",
            self.plane.title(),
            self.sel,
            self.viewport,
            if self.dry_run { "dry" } else { "live" },
            if self.detail { "detail" } else { "" },
            self.theme.name,
            self.cgroups.flat as u8,
            self.cgroups.folded.len(),
            self.lang,
            self.cadence
                .step()
                .map_or_else(|| "manual".to_owned(), |d| format!("{d:?}")),
        );
        for line in view::summary_lines(&self.snap) {
            let _ = writeln!(s, "{line}\u{2}{:?}", line.tone);
        }
        // Открытое окно меняет и заголовок таблицы, и её содержимое, и подписи
        // вкладок: без метки окна две разные картины одной плоскости имели бы равные
        // подписи, а кадр обязан выходить на любую смену экрана.
        if let Some(w) = &self.win {
            let _ = writeln!(s, "\u{1}win={} {}\u{1}tab={:?}", w.leader, w.name, w.tab);
        }
        // Дерево tmpfs — часть картины: путь, курсор и пометки о неполноте. Без них
        // вход в каталог или отказ в нём имели бы подпись прежнего экрана, и кадр не
        // вышел бы вовсе.
        if let Some(b) = self.du_shown() {
            let scan = b.scan.as_ref();
            let _ = writeln!(
                s,
                "\u{1}du={}\u{2}{}\u{2}{}\u{2}{}\u{2}{}\u{2}{}+{}\u{2}{}",
                b.at.outer(b.current().unwrap_or("/")),
                b.cursor,
                scan.map_or("-", |s| if s.truncated { "trunc" } else { "ok" }),
                scan.map_or("-", |s| if s.denied > 0 { "denied" } else { "-" }),
                scan.and_then(|s| s.err.as_deref()).unwrap_or("-"),
                b.roots.len(),
                b.roots.iter().filter(|r| r.unreadable.is_some()).count(),
                b.roots_err.as_deref().unwrap_or("-"),
            );
        }
        let g = self.grid();
        for line in row_lines(&g, (w as usize).saturating_sub(2)) {
            let _ = writeln!(s, "{line}");
        }
        for tone in row_tones(&g) {
            let _ = write!(s, "\u{2}{tone:?}");
        }
        if self.detail {
            for line in self.detail_lines() {
                let _ = writeln!(s, "{line}\u{2}{:?}", line.tone);
            }
        }
        let pending = match &self.pending {
            None => String::new(),
            Some(Pending::Staged(a)) => format!("взведено: {a:?}"),
            Some(Pending::Armed(a)) => format!("готово: {a:?}"),
        };
        let _ = write!(
            s,
            "\u{1}{}\u{1}{:?}\u{1}{pending}",
            self.status, self.status_tone
        );
        // Окно — часть картины мира: два состояния, отличающиеся только открытым
        // подтверждением, обязаны давать разные подписи, иначе «пропустить кадр»
        // означало бы «не показать подтверждение».
        if let Some(d) = &self.dialog {
            let _ = write!(
                s,
                "\u{1}dlg={}",
                match d {
                    Dialog::Confirm => "confirm".to_owned(),
                    Dialog::Refusal(t) => format!("refusal:{t}"),
                    Dialog::Quit => "quit".to_owned(),
                    Dialog::Keys => "keys".to_owned(),
                    Dialog::Menu(m) => format!(
                        "menu:{}:{}:{}",
                        m.sel,
                        m.title,
                        m.items.iter().map(|i| i.what.len()).sum::<usize>()
                    ),
                }
            );
        }
        s
    }

    /// Живой снимок: `/proc` + обход cgroup-дерева. Дорого, поэтому по таймеру.
    pub fn refresh(&mut self) -> Result<()> {
        self.snap = crate::ledger::snapshot()?;
        // Права и отсчёт RAM относятся к моменту действия: пересобираем движок.
        self.engine = Engine::new(&self.snap);
        // Бюджет — настройка запуска, а не состояние снимка: переживаёт пересборку.
        self.engine.du_budget = self.du_budget;
        // Снимок новый — «внутри» снято со старого: пусть лучше исчезнет, чем
        // висит под курсором, который теперь показывает другой мир.
        self.inside = None;
        // Занятость filesystem'ов меняется без нашего участия: список ФС и его цифры
        // — дешёвые, их переснимаем каждый тик. Деревья — только по `e`.
        self.du.refresh_roots();
        // Открытое окно переживает обновление, только если домен в новом снимке жив и
        // это всё тот же лидер: окно переснимается, а не показывается по старым данным.
        let mut closed: Option<String> = None;
        if let Some(leader) = self.win.as_ref().map(|w| w.leader) {
            match self
                .snap
                .namespaces
                .domains
                .iter()
                .find(|d| d.leader == leader)
            {
                Some(d) => {
                    let members = d.pids.clone();
                    let own_pid_ns = d.ours;
                    let found = self.probe(leader, &members, own_pid_ns);
                    self.inside = Some((leader, found));
                    if let Some(w) = self.win.as_mut() {
                        w.members = members;
                        w.own_pid_ns = own_pid_ns;
                        // Носитель уехал на другой pid — дерево снимается заново: путь
                        // через `/proc/<прежний>/root` больше не обещает ту же mount
                        // namespace, а показывать чужое дерево под своим заголовком
                        // нельзя.
                        let carrier = w.carrier();
                        if !matches!(w.du.as_ref(), Some(b) if b.at.probe_pid() == carrier) {
                            w.du = None;
                        }
                        if let Some(b) = w.du.as_mut() {
                            b.refresh_roots();
                        }
                    }
                }
                None => {
                    self.win = None;
                    closed = Some(format!("домен с лидером {leader} исчез"));
                }
            }
        }
        self.ensure_du_win();
        // Рядов стало другое число — и в окне, и на плоскости: курсор обязан остаться
        // в данных.
        let rows = self.selectable();
        self.clamp_sel(rows);
        // Причина закрытия важнее рутинного «обновлено»: проглотив её, мы оставили бы
        // пользователя с окном, которое просто пропало.
        let done = crate::t!("обновлено: {} процессов", self.snap.owners.processes.len());
        match closed {
            Some(why) => self.say(format!("окно закрыто: {why} · {done}"), Tone::Warn),
            None => self.say(done, Tone::Ok),
        }
        Ok(())
    }

    /// Исполнить взведённое действие и сразу обновить снимок: эффект нужно видеть,
    /// а не предполагать. Журнал пишется и на dry-run — «что я мог натворить».
    pub fn fire(&mut self) {
        let Some(Pending::Armed(action)) = self.pending.clone() else {
            return;
        };
        self.pending = None;
        // Окно подтверждения держалось ради этого удара; после него оно должно
        // уйти, иначе итог действия утонет в собственном подтверждении.
        if matches!(self.dialog, Some(Dialog::Confirm)) {
            self.dialog = None;
        }
        let out = self.engine.run(&action, self.dry_run);
        log::debug!(
            "[fire] action={action:?} dry_run={} outcome={out}",
            self.dry_run,
        );
        let tone = outcome_tone(&out);
        let outcome_str = out.to_string();
        self.status = outcome_str.clone();
        self.status_tone = tone;
        self.journal.push(out);
        if !self.dry_run {
            let _ = self.refresh();
            // refresh() выше перетирает статус на «обновлено: N процессов» —
            // возвращаем исход действия, чтобы пользователь видел результат.
            self.status = outcome_str;
            // Снятый узел обязан исчезнуть с экрана сразу же: список, в котором он
            // остался, врёт и про занятую RAM, и про то, что удалять дальше.
            if matches!(
                action,
                control::Action::RemoveTmpfsFile { .. } | control::Action::RemoveTmpfsTree { .. }
            ) {
                if let Some(b) = self.du_shown_mut() {
                    b.rescan();
                }
            }
        }
    }

    pub fn grid(&self) -> view::Grid {
        // Открытое окно рисует свою таблицу вместо таблицы плоскости: оно модальное,
        // и держать под ним ещё одну сетку — значит путать, куда смотрит курсор.
        if let Some(t) = self.win_table() {
            return t.grid;
        }
        // Дерево tmpfs — общее для двух входов: вкладка окна и плоскость `tmpfs+shm`
        // рисуются одной и той же конструкцией, поэтому и ряды у них означают одно.
        if let Some(b) = self.du_shown() {
            return view::du_table(b, &self.snap).grid;
        }
        match self.plane {
            Plane::Balance => view::balance_grid(&self.snap),
            Plane::Processes => view::process_grid(&self.snap, self.limit),
            Plane::Cgroup => view::cgroup_grid(&self.snap, &self.cgroups),
            Plane::Ns => view::ns_grid(&self.snap, self.limit),
            Plane::Shmem => view::du_table(&self.du, &self.snap).grid,
            Plane::Caps => view::cap_grid(&self.snap),
        }
    }

    /// Число рядов, которые **называют адресный объект**. Служебные строки грида
    /// («ИТОГО», «…ещё N», подписи причин) рядами данных не являются: если `sel`
    /// на них заедет, `i` и удар покажут/тронут объект, который не подсвечен.
    /// Число обязано совпадать с тем, что адресуют `view::detail_lines` и
    /// `control::target_for`.
    pub fn selectable(&self) -> usize {
        // В окне курсор идёт по всем рядам таблицы, включая служебные («показаны
        // крупнейшие 12», «…ещё N точек»): счётчик обязан совпадать с подсвеченным
        // рядом, иначе подсветка и адресат разъедутся. Служебный ряд честно отвечает
        // «такой ступени нет», а не подсвечивает соседа.
        if let Some(t) = self.win_table() {
            return t.rows.len();
        }
        if let Some(b) = self.du_shown() {
            return view::du_table(b, &self.snap).rows.len();
        }
        match self.plane {
            Plane::Balance | Plane::Caps => self.grid().len(),
            Plane::Processes => view::ranked_processes(&self.snap).len().min(self.limit),
            // Дерево и слепые зоны рисуются целиком и подряд — ряд за рядом.
            Plane::Cgroup => {
                view::plane_cgroups(&self.snap, &self.cgroups).len() + self.snap.blind_spots.len()
            }
            Plane::Ns => self.snap.namespaces.domains.len().min(self.limit),
            Plane::Shmem => view::du_table(&self.du, &self.snap).rows.len(),
        }
    }

    /// `sel` обязан оставаться в данных: после обновления набор мог уменьшиться.
    pub fn clamp_sel(&mut self, rows: usize) {
        if rows == 0 {
            self.sel = 0;
            self.viewport = 0;
        } else {
            self.sel = self.sel.min(rows - 1);
        }
        // Курсор браузера — то, что восстановится при подъёме; оставить его за
        // границей означало бы вернуться на ряд, которого больше нет.
        if let Some(b) = self.du_shown_mut() {
            b.clamp(rows);
        }
    }

    pub fn move_sel(&mut self, delta: isize, rows: usize) {
        // Сместелись — цель подтверждения больше не та: снимаем.
        self.pending = None;
        self.clamp_sel(rows);
        self.sel = if delta < 0 {
            self.sel.saturating_sub(delta.unsigned_abs())
        } else {
            self.sel
                .saturating_add(delta as usize)
                .min(rows.saturating_sub(1))
        };
    }

    pub fn jump_sel(&mut self, to_end: bool, rows: usize) {
        self.pending = None;
        self.clamp_sel(rows);
        self.sel = if to_end { rows.saturating_sub(1) } else { 0 };
        self.viewport = if to_end { self.sel } else { 0 };
    }

    pub fn set_plane(&mut self, plane: Plane) {
        self.pending = None;
        // Сменили плоскость — окно домена закрыто: оно относится к одному домену
        // namespaces и на другой плоскости показало бы чужие данные.
        self.win = None;
        // Модальное окно относится к ряду прежней плоскости: оставить его висеть
        // над другим списком — значит просить подтвердить то, чего человек уже не
        // видит.
        self.dialog = None;
        self.plane = plane;
        self.sel = 0;
        self.viewport = 0;
    }

    pub fn cycle_plane(&mut self, backwards: bool) {
        let p = self.plane.shifted(if backwards { -1 } else { 1 });
        self.set_plane(p);
    }

    /// `true` — выход.
    pub fn on_key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        if mods.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('c')) {
            // Ctrl+C — аварийный выход, и требовать от него второго нажатия нельзя.
            // Но и молча съесть взведённый удар он не вправе: показываем, что
            // теряется, и требуем повторного сигнала.
            if self.pending.is_some() && !matches!(self.dialog, Some(Dialog::Quit)) {
                self.dialog = Some(Dialog::Quit);
                return false;
            }
            return true;
        }
        // Окно модальное: пока оно открыто, клавиши принадлежат ему. Отказ и
        // справка закрываются любой клавишей, подтверждение — только `y`.
        if self.dialog.is_some() {
            return self.on_dialog_key(code);
        }
        let rows = self.selectable();
        match code {
            KeyCode::Char('q') => {
                if self.pending.is_some() {
                    self.dialog = Some(Dialog::Quit);
                    false
                } else {
                    true
                }
            }
            // Esc — шаг назад, а не выход из программы: дерево → список
            // filesystem'ов → закрыть окно домена → «дальше некуда». Выходит `q`.
            // Раньше Esc вне окна убивал процесс целиком, и путь наружу из дерева
            // стоил пользователю запущенного мониторинга.
            KeyCode::Esc => {
                self.back();
                false
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_sel(1, rows);
                false
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_sel(-1, rows);
                false
            }
            // Страница — ровно окно прокрутки, а не «десять строк»: список из
            // четырёхсот cgroup стрелкой не листают.
            KeyCode::PageDown => {
                self.page(1);
                false
            }
            KeyCode::PageUp => {
                self.page(-1);
                false
            }
            // Карта клавиш текущего контекста: ряды этой плоскости, навигация
            // дерева, окна и мыши. Подсказка внизу строит тот же список.
            KeyCode::Char('?') => {
                self.dialog = Some(Dialog::Keys);
                false
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.jump_sel(false, rows);
                false
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.jump_sel(true, rows);
                false
            }
            // Tab в окне переключает его вкладки; вне окна — плоскости. Разные вещи,
            // одна клавиша: пока открыто окно, других плоскостей на экране нет.
            KeyCode::Tab => {
                if self.win.is_some() {
                    self.shift_tab(1);
                } else {
                    self.cycle_plane(false);
                }
                false
            }
            KeyCode::BackTab => {
                if self.win.is_some() {
                    self.shift_tab(-1);
                } else {
                    self.cycle_plane(true);
                }
                false
            }
            // Enter в дереве tmpfs — спуск, а не drill-down: ряд дерева уже назван
            // своим путём, и «показать подробности» рядом с ним означало бы отдать
            // клавишу, обещанную в подсказке, соседу.
            KeyCode::Enter if self.du_shown().is_some() => {
                self.du_enter();
                false
            }
            // `Backspace`/`h` — выход из дерева в список filesystem'ов; `e` — переснять
            // только его, не трогая общий снимок.
            KeyCode::Backspace | KeyCode::Char('h') if self.du_shown().is_some() => {
                self.du_leave();
                false
            }
            KeyCode::Char('e') if self.du_shown().is_some() => {
                self.du_rescan();
                false
            }
            KeyCode::Char('i') | KeyCode::Enter => {
                self.detail = !self.detail;
                false
            }
            KeyCode::Char('d') => {
                self.dry_run = !self.dry_run;
                self.pending = None;
                if self.dry_run {
                    self.say("dry-run: ничего не исполняется", Tone::Muted);
                } else {
                    self.say("БОЕВОЙ РЕЖИМ", Tone::Danger);
                }
                false
            }
            KeyCode::Char('u') => {
                self.pending = None;
                self.say("действие снято", Tone::Muted);
                false
            }
            // `c` — единственная разрушающая клавиша, и она больше не «второе
            // нажатие той же буквы»: `c` готовит удар и открывает окно, где видно
            // адресат, эффект и обратимость; `y` исполняет. Прежний ритуал `c`→`c`
            // подтверждал то, чего человек не дочитал: фраза не влезала в строку
            // состояния и обрезалась по ширине терминала.
            KeyCode::Char('c') => {
                match self.pending.take() {
                    None => self.stage(self.confirm_target()),
                    // Окно уже открыто — значит `c` нажали второй раз. Внутри окна
                    // `c` запрещена намеренно: две одинаковые клавиши подряд это и
                    // был тот самый невнимательный удар.
                    Some(p @ Pending::Staged(_)) => {
                        self.pending = Some(p);
                        self.dialog = Some(Dialog::Confirm);
                    }
                    Some(p @ Pending::Armed(_)) => {
                        self.pending = Some(p);
                        self.refuse(crate::t!(
                            "удар уже взведён: исполняет y, снимает u — вторая `c` ничего не добавляет"
                        ));
                    }
                }
                false
            }
            // `v` — режим cgroup-плоскости: плоский список по «своему» ↔ дерево. По
            // умолчанию плоский: вопрос на живой машине «кто держит память», а дерево
            // на сотни cgroup — это прокрутка. Иерархия остаётся под той же клавишей.
            KeyCode::Char('v') if self.plane == Plane::Cgroup => {
                self.pending = None;
                self.cgroups.flat = !self.cgroups.flat;
                let rows = self.selectable();
                self.clamp_sel(rows);
                self.say(
                    if self.cgroups.flat {
                        "cgroup: плоский список по «своему» — по убыванию, «?» в хвосте"
                    } else {
                        "cgroup: дерево, родитель раньше детей"
                    },
                    Tone::Muted,
                );
                false
            }
            // `o` на плоском списке — отказ, а не тишина: клавиша знает про свёртки,
            // а свёрток здесь нет, и молчаливое «ничего не произошло» читалось бы как
            // «свернуть нечего», хотя на самом деле смотреть надо в дереве.
            KeyCode::Char('o') if self.plane == Plane::Cgroup && self.cgroups.flat => {
                self.pending = None;
                self.say(
                    "cgroup: в плоском списке сворачивать нечего — все ряды уже на экране; v вернёт дерево",
                    Tone::Muted,
                );
                false
            }
            // `o` в дереве сворачивает/разворачивает поддерево под курсором. Свернутая
            // ветка не исчезает: её «своё» остаётся отдельной строкой, а итог считается
            // по всем рядам, включая спрятанные.
            KeyCode::Char('o') if self.plane == Plane::Cgroup && !self.cgroups.flat => {
                self.pending = None;
                let target = view::plane_cgroups(&self.snap, &self.cgroups)
                    .get(self.sel)
                    .map(|c| {
                        (
                            c.path.clone(),
                            view::has_children(&self.snap, &c.path),
                            c.path.replace(crate::ledger::cgroup::MOUNT, ""),
                        )
                    });
                match target {
                    None => self.say("под курсором нет cgroup", Tone::Warn),
                    Some((path, foldable, name)) => {
                        if !self.cgroups.toggle(&path, foldable) {
                            self.say(
                                format!("{name}: сворачивать нечего — детей в нашем дереве нет"),
                                Tone::Warn,
                            );
                        } else {
                            let rows = self.selectable();
                            self.clamp_sel(rows);
                            let folded = self.cgroups.folded.contains(path.as_str());
                            self.say(
                                format!(
                                    "{name}: {}",
                                    if folded {
                                        "свёрнуто"
                                    } else {
                                        "развёрнуто"
                                    }
                                ),
                                Tone::Muted,
                            );
                        }
                    }
                }
                false
            }
            // `e` — «заглянуть внутрь» домена: окно с двумя вкладками (процессы и
            // tmpfs его namespace). Отдельное нажатие, а не кадр: `read_dir` по чужим
            // tmpfs в каждом тике — обход чужих деревьев без единой на то просьбы.
            // Здесь только чтение: ничего не взводится.
            KeyCode::Char('e') if self.plane == Plane::Ns => {
                self.open_domain();
                false
            }
            // Мягкие ступени лестницы: клавиша только готовит действие, подтверждение
            // по-прежнему в окне (`c` → `y`). `s` — стоп/продолжить, `f` — заморозка
            // cgroup, `h` — потолок memory.high, `x` — memory.reclaim, `m`/`p` —
            // остудить и выгрузить страницы процесса (мёртвая ступень откажет на
            // валидации). `o` из этого списка уехала на `m`: в дереве cgroup она
            // сворачивает ветку, и одна буква на два ряда не имеет права.
            // В окне домена те же клавиши работают над процессом домена: ряд окна
            // называется тем же адресом, что и ряд плоскости.
            KeyCode::Char('s')
            | KeyCode::Char('m')
            | KeyCode::Char('f')
            | KeyCode::Char('h')
            | KeyCode::Char('x')
            | KeyCode::Char('o')
            | KeyCode::Char('p') => {
                let staged = self.soft_step(code);
                self.stage(staged);
                false
            }
            // `t` — палитра: только вид, никаких данных и никаких прав.
            KeyCode::Char('t') => {
                let name = self.cycle_theme();
                self.say(format!("тема: {name}"), Tone::Muted);
                false
            }
            // `z` — откат последнего обратимого шага этого запуска (стоп, freeze,
            // memory.high). Необратимое в стек не попадало, поэтому и не откатится.
            KeyCode::Char('z') => {
                match self.engine.undo(self.dry_run) {
                    Some(o) => {
                        let tone = outcome_tone(&o);
                        self.status = o.to_string();
                        self.status_tone = tone;
                        self.journal.push(o);
                        if !self.dry_run {
                            let _ = self.refresh();
                        }
                    }
                    None => self.say("откатывать нечего: обратимых шагов не было", Tone::Muted),
                }
                false
            }
            // `l` — язык интерфейса. Покрытие печатается сразу же: на пустом
            // каталоге экран не меняется, и без чисел переключение выглядело бы
            // обещанием перевода.
            KeyCode::Char('l') => {
                let (code, native, done, total) = self.cycle_language();
                self.say(
                    crate::t!(
                        "язык: {} ({}) · перевод {} из {}",
                        code,
                        native,
                        done,
                        total
                    ),
                    Tone::Muted,
                );
                false
            }
            KeyCode::Char(c @ '1'..='9') => {
                let idx = c as usize - '1' as usize;
                // В окне 1/2 — его вкладки (подпись внизу именно это и обещает);
                // остальные цифры остаются плоскостями, и окно при этом закрывается.
                if self.set_tab(idx) {
                    return false;
                }
                if let Some(&p) = Plane::ALL.get(idx) {
                    self.set_plane(p);
                }
                false
            }
            KeyCode::Char('r') => {
                if let Err(e) = self.refresh() {
                    self.say(format!("ошибка обновления: {e}"), Tone::Bad);
                }
                false
            }
            _ => {
                // Любая посторонняя клавиша снимает подтверждение: взведённое действие
                // не должно пережить случайное нажатие.
                self.pending = None;
                false
            }
        }
    }
}

/// Обрезка/дополнение ячейки до ширины в символах (не байтах — иначе кириллица рвёт сетку).
fn fit(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let n = s.chars().count();
    if n <= width {
        let mut t = s.to_string();
        t.push_str(&" ".repeat(width - n));
        t
    } else {
        let cut: String = s.chars().take(width - 1).collect();
        format!("{cut}…")
    }
}

fn line_of(cells: &[String], widths: &[usize]) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(widths.len());
    for (i, width) in widths.iter().enumerate() {
        let raw = cells.get(i).map(String::as_str).unwrap_or("");
        let cell = fit(raw, *width);
        // Хвост строки не растягиваем отступами — иначе мусорный «хвост» лезет в терминал.
        parts.push(if i + 1 == widths.len() {
            cell.trim_end().to_string()
        } else {
            cell
        });
    }
    parts.join("  ").trim_end().to_string()
}

const COL_MIN: usize = 4;

fn total_width(widths: &[usize]) -> usize {
    widths.iter().sum::<usize>() + 2 * widths.len().saturating_sub(1)
}

/// Сетка → готовые строки: шапка, линейка, данные. Колонки выровнены, всё влезает в `width`.
pub fn row_lines(g: &view::Grid, width: usize) -> Vec<String> {
    let ncols = g.header.len().max(1);
    let mut widths = vec![0usize; ncols];
    for row in std::iter::once(&g.header).chain(g.rows.iter().map(|r| &r.cells)) {
        for (i, cell) in row.iter().enumerate().take(ncols) {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    // Если не влезает — режем самую широкую колонку: она и есть главный ворд.
    // Вариант «урезать только последнюю» ломался на длинном первом столбце (cgroup-пути).
    while total_width(&widths) > width {
        let Some((i, w)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
            break;
        };
        let w = *w;
        if w <= COL_MIN {
            break; // дальше резать нечего: оставляем переполнение, а не кашу из одной буквы
        }
        let excess = total_width(&widths) - width;
        // Насыщенная арифметика обязательна: на узком терминале excess бывает больше
        // самой широкой колонки, и обычное вычитание падало бы (0×0 pty — его частный случай).
        widths[i] = w.saturating_sub(excess).max(COL_MIN);
    }

    let rule = "─".repeat(total_width(&widths).min(width));
    let mut out = Vec::with_capacity(g.rows.len() + 2);
    out.push(line_of(&g.header, &widths));
    out.push(rule);
    for row in &g.rows {
        out.push(line_of(&row.cells, &widths));
    }
    out
}

/// Тоны строк ровно в том же порядке, что выдаёт `row_lines`: шапка, линейка,
/// данные. Разъехаться они не имеют права — иначе цвет поедет не на свою строку
/// (проверяется `test_row_lines_and_tones_stay_aligned`).
pub fn row_tones(g: &view::Grid) -> Vec<Tone> {
    let mut v = Vec::with_capacity(g.rows.len() + 2);
    v.push(Tone::Header);
    v.push(Tone::Muted);
    v.extend(g.tones());
    v
}

/// Чем подсветить подтверждение: удар, готовый сорваться, не имеет права выглядеть
/// так же спокойно, как «посмотреть, что бы было».
fn pending_tone(p: Option<&Pending>, dry_run: bool) -> Tone {
    match p {
        Some(Pending::Armed(_)) => Tone::Danger,
        Some(Pending::Staged(_)) if !dry_run => Tone::Danger,
        Some(Pending::Staged(_)) => Tone::Warn,
        None => Tone::Muted,
    }
}

/// Результат действия. Признак отказа один на весь проект — `detail` начинается с
/// «отказ:» (тот же признак читает `main`), и держим мы его в одном месте, а не
/// рассыпаем `starts_with` по интерфейсу.
fn outcome_tone(o: &control::Outcome) -> Tone {
    if o.detail.starts_with("отказ") {
        Tone::Bad
    } else if o.dry_run {
        Tone::Warn
    } else {
        Tone::Ok
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    // Тема — Copy: держим локальную копию, чтобы не одалживать `app` на весь кадр.
    let th = app.theme;
    let summary_text = view::summary_lines(&app.snap);
    // Шапка теперь больше трёх строк (запас до OOM + оговорки): фиксируем её по
    // содержимому, иначе таблицы срежут ровно те строки, где написано «КРИТИЧЕСКИ».
    let want = summary_text.len() as u16 + 2;
    let cap = area.height.saturating_sub(6).max(4);
    let [top, table, tabs] = Layout::vertical([
        Constraint::Length(want.min(cap)),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(area);

    let summary = Paragraph::new(
        summary_text
            .into_iter()
            .map(|l| Line::from(vec![Span::styled(l.text.clone(), th.style(l.tone))]))
            .collect::<Vec<Line>>(),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" реестр RAM ")
            .border_style(th.border_style())
            .title_style(th.title_style()),
    );
    f.render_widget(summary, top);

    let g = app.grid();
    app.clamp_sel(app.selectable());
    let rows_total = g.len();
    // Счётчик позиции считается по адресным рядам: «66/66» на 64 объектах врало бы
    // о том, сколько объектов вообще можно выбрать.
    let data_rows = app.selectable().max(1);
    let tones = row_tones(&g);

    // Drill-down справа: без него строка «1234 chrome 4.2 GiB» ничего не объясняет.
    let (table, detail_area) = if app.detail {
        let [a, b] = Layout::horizontal([Constraint::Percentage(65), Constraint::Percentage(35)])
            .areas(table);
        (a, Some(b))
    } else {
        (table, None)
    };

    let lines = row_lines(&g, usize::from(table.width.saturating_sub(2)));
    let body_h = table.height.saturating_sub(2) as usize;
    // Шапка липкая: 2 строки (шапка + линейка) всегда на месте, прокручиваем только данные.
    let rows_h = body_h.saturating_sub(2);
    if rows_h > 0 {
        if app.sel >= app.viewport + rows_h {
            app.viewport = app.sel + 1 - rows_h;
        }
        if app.sel < app.viewport {
            app.viewport = app.sel;
        }
        // Окно не имеет права уезжать за последний полный экран: `G` ставит
        // `viewport` на выбранный ряд, и если ниже строк меньше высоты окна, под
        // курсором оставалась дыра из пустых строк — ровно там, где лежат
        // `ИТОГО`, причины «?» и подпись ключа сортировки.
        let data_h = lines.len().saturating_sub(2);
        app.viewport = app.viewport.min(data_h.saturating_sub(rows_h));
    }
    // Тон берём по индексу строки кадра, а не по содержимому: цвет обязан ехать со
    // своей строкой, даже когда две строки выглядят одинаково.
    let tone_at = |idx: usize| tones.get(idx).copied().unwrap_or(Tone::Text);
    let mut visible: Vec<Line> = lines
        .iter()
        .take(2)
        .enumerate()
        .map(|(idx, s)| Line::from(vec![Span::styled(s.clone(), th.style(tone_at(idx)))]))
        .collect();
    for (off, s) in lines.iter().skip(2 + app.viewport).enumerate() {
        if visible.len() >= rows_h + 2 {
            break;
        }
        // Смещение от начала окна → абсолютный индекс строки: тон ищет выделение по
        // нему, иначе метка съедет на соседнюю строку после прокрутки.
        let tone = tone_at(2 + app.viewport + off);
        // Выделение — по тому же абсолютному индексу ряда данных: `off` один и тот же
        // в каждом окне, и сравнение его с `sel` после прокрутки подсветило бы не тот
        // ряд (или не подсветило бы ничего), а именно подсвеченный ряд бьёт `control`.
        let style = if app.viewport + off == app.sel {
            th.selected(tone)
        } else {
            th.style(tone)
        };
        visible.push(Line::from(vec![Span::styled(s.clone(), style)]));
    }
    let title = match &app.win {
        // Заголовок окна обязан сказать, ЧЕЙ это содержимое: «процессы домена» без
        // имени лидера — тот же анонимный список, что и без окна.
        Some(w) => format!(
            " {} · {} · {} строк · Esc закрыть ",
            w.tabs_line(),
            w.name,
            rows_total
        ),
        None => format!(" {} · {} строк ", app.plane.title(), rows_total),
    };
    f.render_widget(
        Paragraph::new(visible).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(th.border_style())
                .title_style(th.title_style()),
        ),
        table,
    );

    if let Some(area) = detail_area {
        let body: Vec<Line> = app
            .detail_lines()
            .into_iter()
            .map(|l| Line::from(vec![Span::styled(l.text.clone(), th.style(l.tone))]))
            .collect();
        f.render_widget(
            Paragraph::new(body).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" подробности ")
                    .border_style(th.border_style())
                    .title_style(th.title_style()),
            ),
            area,
        );
    }

    let muted = Style::default().fg(th.muted);
    // Нижняя строка — не только подпись, но и мышиная цель: клики по цифрам
    // плоскостей и вкладок опознаются по колонкам, которые мы считаем ровно так
    // же, как рисует ratatui. Расхождение here = клик не туда.
    let mut spans: Vec<Span> = Vec::new();
    let mut hits: Vec<(u16, u16, view::Hit)> = Vec::new();
    let mut x = tabs.x;
    let mut push =
        |spans: &mut Vec<Span>, x: &mut u16, text: String, hit: Option<view::Hit>, style: Style| {
            // Колонки, не символы: китайская подпись шире вдвое, и счётчик по
            // символам отправил бы клик по вкладке `6` в вкладку `5`.
            let n = view::cols(&text) as u16;
            if let Some(h) = hit {
                hits.push((*x, x.saturating_add(n), h));
            }
            *x = x.saturating_add(n);
            spans.push(Span::styled(text, style));
        };
    // Подписи внизу описывают то, что на экране: открытое окно — это свои вкладки и
    // свои ступени, а не плоскости, которых под окном сейчас не видно.
    // Ручной режим обязан быть видно без подсказки, и потому — в самом начале
    // строки: без метки кадр, пролежавший с запуска, неотличим от живого, а
    // молчаливое «всё обновляется» здесь враньё наравне с молчаливым нулём; в
    // хвосте строки метку съела бы отсечка на узком терминале — ровно там, где она
    // и нужна. Стиль как у выбранной вкладки: это факт о экране, а не справка.
    if let Some(note) = app.cadence.note() {
        push(
            &mut spans,
            &mut x,
            format!(" {note} ·"),
            None,
            Style::default()
                .fg(th.header)
                .add_modifier(th.header_modifier),
        );
    }
    let c_in_steps;
    if let Some(w) = &app.win {
        for (i, t) in view::InsideTab::ALL.iter().enumerate() {
            let style = if *t == w.tab {
                Style::default()
                    .fg(th.header)
                    .add_modifier(th.header_modifier)
            } else {
                muted
            };
            push(
                &mut spans,
                &mut x,
                format!(" {} {} ", i + 1, t.title()),
                Some(view::Hit::Tab(i)),
                style,
            );
            push(&mut spans, &mut x, " ".to_owned(), None, muted);
        }
        push(
            &mut spans,
            &mut x,
            "· Tab вкладки · Esc назад ".to_owned(),
            None,
            muted,
        );
        let steps = w.tab.steps_hint();
        c_in_steps = steps.contains("c ");
        if !steps.is_empty() {
            push(&mut spans, &mut x, format!("· {steps} "), None, muted);
        }
    } else {
        for (i, p) in Plane::ALL.iter().enumerate() {
            let style = if *p == app.plane {
                Style::default()
                    .fg(th.header)
                    .add_modifier(th.header_modifier)
            } else {
                muted
            };
            push(
                &mut spans,
                &mut x,
                format!(" {} {} ", i + 1, p.title()),
                Some(view::Hit::Plane(i)),
                style,
            );
            push(&mut spans, &mut x, " ".to_owned(), None, muted);
        }
        let steps = app.plane.steps_hint();
        c_in_steps = steps.contains("c ");
        if !steps.is_empty() {
            push(&mut spans, &mut x, format!("· {steps} · "), None, muted);
        }
        let peek = app.plane.peek_hint();
        if !peek.is_empty() {
            push(&mut spans, &mut x, format!("· {peek} "), None, muted);
        }
    }
    // Единственная точка, где обещана справка: рядовые подсказки перечисляют
    // ступени, карта клавиш — всё остальное.
    push(&mut spans, &mut x, "· ? ".to_owned(), None, muted);
    // Всё, что ниже, — тоже строка, и счётчик обязан идти вместе с краской:
    // проигнорированный здесь кусок крадёт у статуса колонки, которых тот и не
    // видел, и отказ уезжает в окно там, где футер ещё что-то вмещал (или
    // наоборот — молча теряет хвост там, где счётчик обещал место).
    if !c_in_steps {
        push(&mut spans, &mut x, "· c ".to_owned(), None, muted);
    }
    push(&mut spans, &mut x, "· d ".to_owned(), None, muted);
    push(
        &mut spans,
        &mut x,
        if app.dry_run {
            "(dry-run)".to_owned()
        } else {
            "БОЕВОЙ".to_owned()
        },
        None,
        th.style(if app.dry_run {
            Tone::Muted
        } else {
            Tone::Danger
        }),
    );
    push(&mut spans, &mut x, " · t ".to_owned(), None, muted);
    push(
        &mut spans,
        &mut x,
        th.name.to_string(),
        None,
        Style::default().fg(th.title),
    );
    // Язык на панели всегда, а не только сразу после `l`: пока каталог пуст,
    // экран на `en` выглядит русским, и без метки человек не отличил бы
    // «включили английский» от «перевели на английский».
    push(
        &mut spans,
        &mut x,
        format!(" · l {} ", app.lang),
        None,
        muted,
    );
    push(
        &mut spans,
        &mut x,
        format!(" · {}/{} · ", app.sel + 1, data_rows),
        None,
        muted,
    );
    // Что останется статусу — надо записать ДО того, как он напечатан: футер
    // режет хвост молча, и «вмещается» на глазок по половине строки означает
    // «исчезнет» ровно на тех терминалах, где человек и сидит.
    app.geom.status_room = usize::from(tabs.right().saturating_sub(x));
    spans.push(Span::styled(app.status.clone(), th.style(app.status_tone)));
    f.render_widget(Line::from(spans), tabs);

    // Геометрию сохраняем после того, как всё нарисовано, теми же прямоугольниками,
    // что ушли в `render_widget`: hit-test и PgDn обязаны видеть ровно тот кадр,
    // который человек видит.
    app.geom.table = Some(table);
    app.geom.tabs = Some(tabs);
    app.geom.page = rows_h;
    app.geom.hits = hits;
    app.geom.popup = None;

    // Окно — поверх всего, и рисуется последним: всё остальное под ним уже своих
    // тонов не переживёт.
    if app.dialog.is_some() {
        let lines = app.dialog_lines();
        let title = app.dialog_title();
        let width = lines
            .iter()
            .map(|l| view::cols(&l.text))
            .max()
            .unwrap_or(0)
            .saturating_add(2);
        let rect = popup_rect(lines.len(), width, area);
        // Окно меню кликабельно, поэтому его строки не переносятся, а сворачиваются:
        // пункт обязан лежать ровно на предсказуемой строке, иначе удар по третьему
        // пункту попал бы по четвёртому. Неприкасаемые окна переносятся свободно —
        // им важна полнота текста, а не геометрия.
        let clickable = matches!(app.dialog, Some(Dialog::Menu(_)));
        let inner = usize::from(rect.width.saturating_sub(2));
        let body: Vec<Line> = lines
            .iter()
            .map(|l| {
                let text = if clickable {
                    view::elide(&l.text, inner)
                } else {
                    l.text.clone()
                };
                Line::from(vec![Span::styled(text, th.style(l.tone))])
            })
            .collect();
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(th.selected(Tone::Header))
            .title_style(th.title_style());
        let para = Paragraph::new(body).block(block);
        let para = if clickable {
            para
        } else {
            para.wrap(ratatui::widgets::Wrap { trim: true })
        };
        f.render_widget(Clear, rect);
        f.render_widget(para, rect);
        app.geom.popup = Some(rect);
    }
}

/// Мышь по умолчанию включена: колесо и клик — единственный способ пролистать
/// список в четыреста cgroup без отрыва от дела. `--no-mouse` оставляет мышью
/// терминалу (копирование текста мышью без Shift — тот же случай).
fn setup(mouse: bool) -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    if mouse {
        execute!(stdout, EnableMouseCapture)?;
    }
    Ok(Terminal::new(CrosstermBackend::new(stdout))?)
}

fn teardown(term: &mut Terminal<CrosstermBackend<Stdout>>, mouse: bool) {
    if mouse {
        let _ = execute!(term.backend_mut(), DisableMouseCapture);
    }
    let _ = term.show_cursor();
    let _ = disable_raw_mode();
    let _ = execute!(term.backend_mut(), LeaveAlternateScreen);
}

fn draw_frame(term: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> io::Result<()> {
    term.draw(|f| draw(f, app))?;
    Ok(())
}

/// Как часто цикл зовёт `App::refresh`. `Manual` — будильника нет вовсе: данные
/// приходят только по `r`, и этот режим обязан быть подписан на экране, иначе
/// залежавшийся кадр неотличим от живого.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cadence {
    /// Опрос каждые `Duration`; на тишине шаг растягивает `backoff`.
    Timed(Duration),
    /// Только вручную (`r`): ни одного обхода `/proc` по будильнику.
    Manual,
}

impl Default for Cadence {
    fn default() -> Self {
        Self::Timed(REFRESH)
    }
}

impl Cadence {
    /// Шаг таймера; `None` — будильника нет.
    pub fn step(&self) -> Option<Duration> {
        match self {
            Self::Timed(d) => Some(*d),
            Self::Manual => None,
        }
    }

    /// Сколько спать в `event::poll`, пока ждём событие. Когда таймера нет, нельзя
    /// просто отдать `poll` бесконечность: путь до `poll(2)` идёт через умножение
    /// секунд на миллисекунды, и на таком значении он рискует переполниться.
    fn poll_budget(&self, next: Option<Instant>, now: Instant) -> Duration {
        match next {
            Some(due) => due.saturating_duration_since(now),
            None => POLL_SLICE,
        }
    }

    /// Метка режима для строки состояния; `None`, когда экран ведёт себя так, как
    /// все и ждут: таймер тикает, а `r` его просто ускоряет.
    pub fn note(&self) -> Option<&'static str> {
        match self {
            Self::Timed(_) => None,
            Self::Manual => Some(crate::t!("обновление только по r")),
        }
    }
}

/// Шаг live-обновления по умолчанию. `--refresh` перебивает его, а `--help` обязан
/// называть это же число — за согласованностью следит тест в `main.rs`.
pub const REFRESH: Duration = Duration::from_secs(10);
/// Абсолютная полка расхождения: дальше минуты данные начинают отставать от
/// реальности незаметно для пользователя.
const REFRESH_MAX: Duration = Duration::from_secs(60);
/// На сколько спит `event::poll`, когда будильника нет: одно пробуждение в секунду
/// ничего не стоит, зато не зависит от того, как crossterm переносит бесконечность
/// в миллисекунды `poll(2)`.
const POLL_SLICE: Duration = Duration::from_secs(1);
/// Окно двойного клика. Терминал считает `DoubleClick` не везде (xterm шлёт два
/// отдельных `Down`), поэтому собственный таймер надёжнее обещаний эмулятора.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// На сколько рядов катит колесо за один щелчок. Терминал не различает силу удара:
/// щелчок есть щелчок, а ползти по списку в четыреста cgroup по одному ряду —
/// значит отправить человека назад на стрелки.
const WHEEL_ROWS: isize = 3;

/// Пока кадр не меняется, обход `/proc` дорожает вдвое за пропуск (при шаге 10 с —
/// 10→20→40→60): дороже обхода в цикле ничего нет, а платить ему за отсутствие
/// изменений незачем. Любой клавишный ввод или изменившийся кадр возвращают шаг.
/// Полка не имеет права увести ниже настроенного шага: `--refresh 120` обязано
/// означать 120 с, а не «раз уж есть полка в минуту — шестьдесят».
fn backoff(skips: u32, interval: Duration) -> Duration {
    interval
        .saturating_mul(1u32 << skips.min(3))
        .min(REFRESH_MAX.max(interval))
}

/// Цикл рисует по событию, а не по будильнику: кадр выходит только когда подпись
/// экрана изменилась. Таймер остался, но он обновляет данные, а не терминал, и на
/// тихой машине растягивается вдвое за пропуск — до `REFRESH_MAX`, либо до самого
/// шага, если пользователь попросил его больше полки. `Cadence::Manual` выключает
/// будильник совсем: данные придут только по `r`, и режим подписан в строке
/// состояния. `event::poll` возвращается на первой же клавише, поэтому отзывчивость
/// от ожидания не страдает.
pub fn run(theme: Theme, cadence: Cadence, mouse: bool, du_budget: du::Budget) -> Result<()> {
    let mut app = App::with_theme(crate::ledger::snapshot()?, theme);
    app.cadence = cadence;
    app.mouse = mouse;
    // Бюджет — настройка командной строки и обязана доехать до всех трёх мест,
    // которые его читают: браузер (экран), движок (удаление) и поле `App`
    // (пере-применение при пересборке движка на refresh).
    app.du_budget = du_budget;
    app.engine.du_budget = du_budget;
    app.du.budget = du_budget;
    let mut term = setup(mouse)?;
    let mut last_sig = String::new();
    let mut skips = 0u32;
    // Первый снимок уже снят в `App::new`, поэтому следующий — через полный интервал,
    // а не немедленно: двойной обход `/proc` на старте был бы чистым расточительством.
    // В ручном режиме будильника нет вовсе — `next` так и остаётся `None`.
    let mut next = cadence.step().map(|step| Instant::now() + step);
    let result = loop {
        let size = term.size()?;
        let sig = app.frame_sig(size.width, size.height);
        if sig != last_sig {
            if let Err(e) = draw_frame(&mut term, &mut app) {
                break Err(e.into());
            }
            last_sig = sig;
            skips = 0;
        } else {
            skips += 1;
        }
        let budget = cadence.poll_budget(next, Instant::now());
        if event::poll(budget)? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    if app.on_key(k.code, k.modifiers) {
                        break Ok(());
                    }
                    // Взведённое действие исполняется здесь, а не в обработчике клавиш:
                    // обработчик обязан оставаться чистой функцией от снапшота.
                    if matches!(app.pending, Some(Pending::Armed(_))) {
                        app.fire();
                    }
                    // Интерес к машине вернулся: не растягиваем опрос.
                    skips = 0;
                    next = cadence.step().map(|step| Instant::now() + step);
                }
                Event::Mouse(m) => {
                    // Мышь — только выбор и навигация: исполнить удар она не имеет
                    // права, он всё так же проходит через окно подтверждения. И
                    // выйти ударом нельзя тоже — у обработчика на то нет возврата.
                    app.on_mouse(m);
                    skips = 0;
                    next = cadence.step().map(|step| Instant::now() + step);
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
        if next.is_some_and(|due| Instant::now() >= due) {
            if let Err(e) = app.refresh() {
                app.status = format!("ошибка обновления: {e}");
            }
            // Сюда заходим, только когда будильник есть: в ручном режиме `next` —
            // `None`, и данные двигает исключительно `r`.
            next = cadence
                .step()
                .map(|step| Instant::now() + backoff(skips, step));
        }
    };
    teardown(&mut term, mouse);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::fixture::snapshot;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::CellWidth;
    use ratatui::style::{Color, Modifier};

    fn app() -> App {
        App::new(snapshot())
    }

    /// Отрисовка на TestBackend → текст экрана (строки через \n).
    fn screen(app: &mut App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let frame = term.draw(|f| draw(f, app)).unwrap();
        frame
            .buffer
            .content()
            .chunks(w as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn test_render_shows_identity_gap_and_planes() {
        let text = screen(&mut app(), 100, 26);
        assert!(
            text.contains("НЕ УЧТЕНО"),
            "остаток обязан быть на экране:\n{text}"
        );
        assert!(
            text.contains("1.0 GiB"),
            "остаток обязан быть числом:\n{text}"
        );
        assert!(text.contains("PSI"), "PSI обязан быть в шапке:\n{text}");
        assert!(
            text.contains("баланс"),
            "активная плоскость подсвечена:\n{text}"
        );
        assert!(
            text.contains("cgroup") && text.contains("namespaces"),
            "две разные плоскости, а не одна «cgroup/namespaces»:\n{text}"
        );
        assert!(
            !text.contains("cgroup/namespaces"),
            "старая смешанная метка недопустима:\n{text}"
        );
    }

    #[test]
    fn test_plane_switch_changes_content() {
        let mut a = app();
        a.set_plane(Plane::Cgroup);
        assert!(screen(&mut a, 100, 26).contains("/user.slice/container"));
        a.set_plane(Plane::Shmem);
        assert!(screen(&mut a, 100, 26).contains("/dev/shm"));
        a.set_plane(Plane::Caps);
        assert!(screen(&mut a, 100, 26).contains("read-only"));
        a.set_plane(Plane::Processes);
        assert!(screen(&mut a, 100, 26).contains("PSS"));
    }

    #[test]
    fn test_keys_navigate_and_quit() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        let rows = a.selectable();
        assert!(rows > 5);
        assert!(!a.on_key(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(a.sel, 1);
        a.on_key(KeyCode::Char('k'), KeyModifiers::NONE);
        assert_eq!(a.sel, 0);
        a.on_key(KeyCode::Char('G'), KeyModifiers::NONE);
        assert_eq!(a.sel, rows - 1);
        a.on_key(KeyCode::Home, KeyModifiers::NONE);
        assert_eq!(a.sel, 0);
        assert!(
            a.on_key(KeyCode::Char('q'), KeyModifiers::NONE),
            "q обязан выходить"
        );
    }

    /// Подсвеченный ряд и объект подробностей/удара обязаны быть одним и тем же
    /// объектом: «ИТОГО» и «…ещё N» — не ряды данных, и `sel` на них заезжать
    /// не имеет права (иначе `i` покажет чужой cgroup, а удар ударит не по нему).
    #[test]
    fn test_selection_never_lands_on_a_service_row() {
        let mut a = app();
        for plane in Plane::ALL {
            a.set_plane(plane);
            let n = a.selectable();
            assert!(n > 0, "{plane:?}: ни одного адресного ряда");
            assert!(
                n <= a.grid().len(),
                "{plane:?}: адресных рядов {n} больше, чем нарисовано {}",
                a.grid().len()
            );
            a.on_key(KeyCode::Char('G'), KeyModifiers::NONE);
            assert!(a.sel < n, "{plane:?}: sel {} за данными ({n})", a.sel);
            let d = a.detail_lines();
            let texts: Vec<String> = d.iter().map(|t| t.text.clone()).collect();
            assert!(
                !texts.iter().any(|t| t == "нет строки"),
                "{plane:?}: sel {} указывает за конец данных: {texts:?}",
                a.sel
            );
        }
    }

    /// Список cgroup рисуется целиком и рядом со слепыми зонами, поэтому адрес
    /// «последний ряд» обязан попадать в слепую зону, а не в служебную строку.
    #[test]
    fn test_cgroup_selection_addresses_blind_spots_after_the_tree() {
        let mut a = app();
        a.set_plane(Plane::Cgroup);
        let tree = view::plane_cgroups(&a.snap, &view::Tree::default()).len();
        let blind = a.snap.blind_spots.len();
        assert_eq!(
            a.selectable(),
            tree + blind,
            "адресация = ряды + слепые зоны"
        );
        a.sel = tree;
        let texts: Vec<String> = a.detail_lines().iter().map(|t| t.text.clone()).collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("СЛЕПАЯ") || t.contains("слеп")),
            "первый ряд после списка — слепая зона: {texts:?}"
        );
    }

    #[test]
    fn test_plane_cycling_wraps_and_hotkeys_work() {
        let mut a = app();
        assert_eq!(a.plane, Plane::Balance);
        a.cycle_plane(true);
        assert_eq!(a.plane, Plane::Caps, "Tab назад обязан заворачивать");
        a.cycle_plane(false);
        assert_eq!(a.plane, Plane::Balance);
        a.on_key(KeyCode::Char('4'), KeyModifiers::NONE);
        assert_eq!(a.plane, Plane::Ns, "cgroup и namespaces — разные плоскости");
        a.on_key(KeyCode::Char('5'), KeyModifiers::NONE);
        assert_eq!(a.plane, Plane::Shmem);
        a.on_key(KeyCode::Char('6'), KeyModifiers::NONE);
        assert_eq!(
            a.plane,
            Plane::Caps,
            "шестая плоскость — последней клавишей"
        );
        a.on_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(a.plane, Plane::Balance);
    }

    #[test]
    fn test_ctrl_c_quits() {
        let mut a = app();
        assert!(a.on_key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    }

    #[test]
    fn test_clamp_sel_after_shrink() {
        let mut a = app();
        a.sel = 10_000;
        a.clamp_sel(7);
        assert_eq!(a.sel, 6, "селект обязан влезать в уменьшившийся набор");
        a.clamp_sel(0);
        assert_eq!(a.sel, 0);
    }

    #[test]
    fn test_row_lines_fits_width_and_keeps_columns() {
        let g = view::balance_grid(&snapshot());
        let lines = row_lines(&g, 60);
        assert!(lines[0].contains("компонент"));
        assert!(lines[1].starts_with('─'));
        for l in &lines {
            assert!(l.chars().count() <= 60, "строка не влезает в 60: {l:?}");
        }
        assert!(lines.iter().any(|l| l.starts_with("НЕ УЧТЕНО")));
    }

    /// Длинный первый столбец (cgroup-пути) не должен съедать экран: режем самое широкое.
    #[test]
    fn test_row_lines_truncates_the_widest_column_first() {
        let mut g = view::Grid::new(&["a", "note"]);
        g.push(vec!["pid-1234".into(), "y".repeat(200)], Tone::Text);
        let lines = row_lines(&g, 30);
        assert!(
            lines[2].starts_with("pid-1234"),
            "первая колонка режется в последнюю очередь"
        );
        assert!(lines[2].chars().count() <= 30);
        assert!(lines[2].ends_with('…'));
    }

    /// Разрушающая клавиша не имеет права сработать с одного нажатия — и не имеет
    /// права подтверждаться повторным нажатием той же буквы: человек обязан дочитать
    /// окно, а не считать удары. Поэтому `c` готовит удар и открывает окно, а
    /// исполняет его отдельная `y`.
    #[test]
    fn test_destructive_key_stages_a_window_and_y_arms_it() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        assert!(a.pending.is_none());
        a.on_key(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(
            matches!(a.pending, Some(control::Pending::Staged(_))),
            "первое нажатие только показывает план"
        );
        assert!(
            matches!(a.dialog, Some(Dialog::Confirm)),
            "план обязан открыться окном посреди экрана, а не строкой статуса"
        );
        // Повтор `c` над окном — запрещённый удар: не исполняет, не снимает, только
        // отказывается словами, и окно остаётся открытым (спрятать подтверждение за
        // отказом — значит заставить человека подтверждать вслепую). Иначе `c`
        // владела бы двумя смыслами сразу.
        a.on_key(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(
            matches!(a.dialog, Some(Dialog::Confirm)),
            "окно подтверждения не имеет права закрываться запрещённым ударом: {:?}",
            a.dialog
        );
        assert!(
            matches!(a.pending, Some(control::Pending::Staged(_))),
            "отказ не снимает взведённый план"
        );
        assert!(
            a.status.contains("запрещена"),
            "отказ обязан назвать клавишу: {}",
            a.status
        );
        assert!(a.journal.entries.is_empty(), "и тем более не исполняет");
        a.on_key(KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(
            matches!(a.pending, Some(control::Pending::Armed(_))),
            "`y` взводит"
        );
        assert!(a.dialog.is_none(), "окно закрыто — нечего держать открытым");
        a.fire();
        assert!(
            a.pending.is_none(),
            "исполненное действие не может остаться взведённым"
        );
        assert_eq!(a.journal.entries.len(), 1);
        let e = &a.journal.entries[0];
        assert!(e.dry_run, "по умолчанию dry-run");
        assert_ne!(
            e.detail, "ok",
            "dry-run не имеет права отрапортовать исполнение"
        );
    }

    /// `m`/`p` — мягкие ступени над процессом. До этих клавиш `MADV_PAGEOUT` был
    /// достижим только из тестов: ступень в лестнице числилась, а входа в неё не было.
    /// `o` здесь не участвует намеренно: одна буква не может значить «остудить» над
    /// процессом и «свернуть» над cgroup — остужение уехало на `m`.
    #[test]
    fn test_soft_page_steps_stage_the_selected_process() {
        for (key, want) in [('m', "MADV_COLD"), ('p', "MADV_PAGEOUT")] {
            let mut a = app();
            a.set_plane(Plane::Processes);
            a.on_key(KeyCode::Char(key), KeyModifiers::NONE);
            let Some(Pending::Staged(act)) = &a.pending else {
                panic!(
                    "`{key}` обязана готовить действие, а не исполнять: {:?}",
                    a.pending
                );
            };
            assert!(
                act.describe().starts_with(want),
                "{key} → {}",
                act.describe()
            );
            assert_eq!(a.status_tone, Tone::Warn, "подготовка в dry-run не красная");
            assert!(
                a.status.contains("y исполнит"),
                "нужно подтверждение, и оно обязано назвать клавишу: {}",
                a.status
            );
            assert!(
                matches!(a.dialog, Some(Dialog::Confirm)),
                "`{key}` готовит удар и открывает окно: {:?}",
                a.dialog
            );
        }
    }

    /// Ступень над процессом нельзя вызвать над балансом, и «чужая» клавиша обязана
    /// назвать своё имя и имя ряда, а не молчать и не врать про «такую ступень»:
    /// `o` на cgroup — сворачивание ветки, на балансе её нет, и человек обязан
    /// понять, что именно он нажал.
    #[test]
    fn test_page_steps_refuse_a_plane_without_a_process() {
        for key in ['s', 'm', 'o', 'p'] {
            let mut a = app();
            a.set_plane(Plane::Balance);
            a.on_key(KeyCode::Char(key), KeyModifiers::NONE);
            assert!(
                a.pending.is_none(),
                "`{key}` не придумывает цель на балансе"
            );
            assert!(
                a.status.contains("не применяется") && a.status.contains('?'),
                "отказ обязан назвать клавишу и указать на карту: {}",
                a.status
            );
            assert!(
                !a.status.starts_with(':'),
                "отказ обязан назвать ряд: {}",
                a.status
            );
        }
    }

    /// Дерево cgroup: `v` меняет режим, `o` сворачивает ветку, и ни то ни другое не
    /// `l` идёт по замкнутому списку собранных языков, называет новый код в
    /// статусе и двигает кадр. Язык — глобальное состояние процесса, поэтому тест
    /// держит замок языка: чужой тред рендера не должен увидеть чужой язык.
    #[test]
    fn test_language_key_is_a_closed_cycle_and_moves_the_frame() {
        let _lock = crate::i18n::lock_language();
        assert!(crate::i18n::set(crate::i18n::SOURCE));
        let mut a = app();
        assert_eq!(
            a.lang,
            crate::i18n::SOURCE,
            "App стартует на исходном языке"
        );
        let sig = a.frame_sig(80, 24);
        let all = crate::i18n::available();
        for (step, language) in all.iter().enumerate().skip(1) {
            a.on_key(KeyCode::Char('l'), KeyModifiers::NONE);
            assert_eq!(a.lang, language.code, "шаг {step}");
            assert!(
                a.status.contains(language.code),
                "новый код обязан называться в статусе: {}",
                a.status
            );
        }
        // За последним языком хода нет: цикл возвращается в исходный.
        a.on_key(KeyCode::Char('l'), KeyModifiers::NONE);
        assert_eq!(a.lang, crate::i18n::SOURCE, "список замкнут");
        // Язык входит в подпись кадра: остальное состояние не изменилось, и без
        // метки переключение не заставило бы экран перерисоваться.
        a.on_key(KeyCode::Char('l'), KeyModifiers::NONE);
        assert_ne!(a.frame_sig(80, 24), sig, "смена языка обязана двигать кадр");
        assert!(crate::i18n::set(crate::i18n::SOURCE));
    }

    /// притворяется управлением памятью — действие не взводится.
    #[test]
    fn test_cgroup_view_mode_and_folding_are_display_only() {
        let mut a = app();
        a.set_plane(Plane::Cgroup);
        let rows = a.selectable();
        assert!(a.cgroups.flat, "по умолчанию — плоский список по «своему»");
        a.on_key(KeyCode::Char('v'), KeyModifiers::NONE);
        assert!(!a.cgroups.flat, "`v` переводит в дерево");
        assert!(a.pending.is_none(), "смена вида не взводит действие");
        a.on_key(KeyCode::Char('v'), KeyModifiers::NONE);
        assert!(a.cgroups.flat, "`v` возвращает в плоский список");
        // `o` в плоском списке обязана отказаться словами, а не промолчать: клавиша
        // обещает свёртку, которой в этом виде нет.
        a.on_key(KeyCode::Char('o'), KeyModifiers::NONE);
        assert!(a.cgroups.folded.is_empty(), "в плоском списке свёрток нет");
        assert_eq!(a.selectable(), rows, "отказ не тронул список");
        assert!(
            a.status.contains("все ряды уже на экране"),
            "отказ обязан быть объяснён: {}",
            a.status
        );
        // Сворачиваем родительский узел (первый ряд дерева).
        a.on_key(KeyCode::Char('v'), KeyModifiers::NONE);
        let parent = view::plane_cgroups(&a.snap, &a.cgroups)[0].path.clone();
        a.sel = 0;
        a.on_key(KeyCode::Char('o'), KeyModifiers::NONE);
        assert!(a.cgroups.folded.contains(parent.as_str()), "{parent}");
        assert!(
            a.selectable() < rows,
            "свёрнутая ветка убирает ряды: {} → {}",
            rows,
            a.selectable()
        );
        assert!(a.pending.is_none(), "сворачивание не управление памятью");
        a.on_key(KeyCode::Char('o'), KeyModifiers::NONE);
        assert!(a.cgroups.folded.is_empty(), "`o` разворачивает обратно");
        assert_eq!(a.selectable(), rows, "ряды вернулись целиком");
        // Лист сворачивать нечего: отказать и сказать почему, а не отрапортовать
        // «свёрнуто» там, где с глаз не ушло ни одного ряда.
        let leaf = view::plane_cgroups(&a.snap, &a.cgroups)
            .iter()
            .find(|c| !view::has_children(&a.snap, &c.path))
            .map(|c| c.path.clone())
            .expect("в фикстуре есть лист");
        let idx = view::plane_cgroups(&a.snap, &a.cgroups)
            .iter()
            .position(|c| c.path == leaf)
            .unwrap();
        a.sel = idx;
        let before = a.selectable();
        a.on_key(KeyCode::Char('o'), KeyModifiers::NONE);
        assert!(!a.cgroups.folded.contains(leaf.as_str()), "{leaf}");
        assert_eq!(a.selectable(), before, "отказ не должен менять список");
        assert!(
            a.status.contains("детей в нашем дереве нет"),
            "отказ обязан быть объяснён: {}",
            a.status
        );
    }

    /// Подсказка на панели обязана называть только те ступени, что действительно
    /// привязаны к клавишам; на плоскостях без них — молчать.
    #[test]
    fn test_step_hint_names_only_the_steps_that_exist() {
        let procs = Plane::Processes.steps_hint();
        assert!(
            procs.contains("остудить") && procs.contains("выгрузить"),
            "{procs}"
        );
        assert!(Plane::Cgroup.steps_hint().contains("сжать"));
        // У tmpfs ступени появились вместе с браузером: если подпись молчит, а
        // клавиши работают — это та же ложь в другую сторону.
        let shmem = Plane::Shmem.steps_hint();
        assert!(
            shmem.contains("удалить") && shmem.contains("переснять") && shmem.contains("наверх"),
            "дерево обязано подписать свои клавиши: {shmem}"
        );
        for p in [Plane::Balance, Plane::Ns, Plane::Caps] {
            assert!(p.steps_hint().is_empty(), "у {p:?} ступеней нет");
        }
    }

    #[test]
    fn test_any_movement_disarms_the_action() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        a.on_key(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(a.pending.is_some());
        a.on_key(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(
            a.pending.is_none(),
            "цель сместилась — подтверждение протухло"
        );
        a.on_key(KeyCode::Char('c'), KeyModifiers::NONE);
        a.on_key(KeyCode::Char('u'), KeyModifiers::NONE);
        assert!(a.pending.is_none(), "u обязана снимать");
    }

    #[test]
    fn test_detail_panel_names_the_ghost_holder() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        let idx = view::ranked_processes(&a.snap)
            .iter()
            .position(|p| p.pid == 10)
            .expect("держатель");
        a.sel = idx;
        a.on_key(KeyCode::Enter, KeyModifiers::NONE);
        let text = screen(&mut a, 120, 30);
        assert!(
            text.contains("ПРИЗРАКИ"),
            "drill-down обязан назвать удалённый файл:\n{text}"
        );
        assert!(text.contains("/dev/shm/ghost"), "{text}");
    }

    #[test]
    fn test_selection_survives_narrow_terminal() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        a.jump_sel(true, a.grid().len());
        let text = screen(&mut a, 80, 10);
        assert!(text.contains("процессы"));
        assert!(a.sel < a.grid().len());
        assert!(
            a.viewport <= a.sel,
            "прокрутка не должна уводить выделенную строку"
        );
    }

    /// Цикл пропускает кадр по совпадению подписи, поэтому подпись обязана двигаться
    /// вслед за экраном: «пропустить кадр» не имеет права означать «потерять кадр».
    #[test]
    fn test_signature_agrees_with_the_rendered_screen() {
        let mut a = app();
        let s0 = a.frame_sig(100, 26);
        let t0 = screen(&mut a, 100, 26);
        assert_eq!(
            s0,
            a.frame_sig(100, 26),
            "без изменений подпись обязана стоять на месте"
        );
        assert_eq!(t0, screen(&mut a, 100, 26));

        a.snap.balance.unaccounted_kb = 5 * 1024 * 1024;
        assert_ne!(s0, a.frame_sig(100, 26), "число в шапке изменилось");
        assert_ne!(t0, screen(&mut a, 100, 26), "и экран за ним");

        let mut b = app();
        b.snap.balance.unaccounted_kb = a.snap.balance.unaccounted_kb;
        assert_eq!(
            b.frame_sig(100, 26),
            a.frame_sig(100, 26),
            "одинаковые данные обязаны давать одинаковую подпись"
        );
    }

    /// В подпись входит не только память, но и весь остальной видимый интерфейс.
    #[test]
    fn test_signature_covers_the_interface_not_only_the_data() {
        let base = app().frame_sig(90, 24);
        assert_ne!(base, app().frame_sig(90, 25), "ресайз — это новый кадр");
        assert_ne!(base, app().frame_sig(80, 24), "ширина меняет раскладку");

        let mut x = app();
        x.plane = Plane::Caps;
        assert_ne!(base, x.frame_sig(90, 24), "другая плоскость");

        let mut x = app();
        x.sel = 1;
        assert_ne!(
            base,
            x.frame_sig(90, 24),
            "подсветка строки — видимое изменение"
        );

        let mut x = app();
        x.viewport = 3;
        assert_ne!(base, x.frame_sig(90, 24), "прокрутка");

        let mut x = app();
        x.dry_run = false;
        assert_ne!(
            base,
            x.frame_sig(90, 24),
            "боевой режим обязан быть в подписи"
        );

        let mut x = app();
        x.detail = true;
        assert_ne!(base, x.frame_sig(90, 24), "drill-down");

        let mut x = app();
        x.status = "сделано".into();
        assert_ne!(base, x.frame_sig(90, 24), "строка статуса");

        let mut x = app();
        x.pending = Some(Pending::Staged(control::Action::Stop { pid: 4242 }));
        assert_ne!(base, x.frame_sig(90, 24), "взведённое действие");

        let mut x = app();
        x.pending = Some(Pending::Armed(control::Action::Stop { pid: 4242 }));
        assert_ne!(base, x.frame_sig(90, 24), "готовое к удару действие");
    }

    /// Модель решения, которое принимает цикл: кадр выходит по изменению подписи.
    /// Десять витков на неизменном состоянии обязаны нарисовать ровно один кадр.
    #[test]
    fn test_unchanged_state_paints_exactly_one_frame() {
        let a = app();
        let mut last = String::new();
        let mut draws = 0;
        for _ in 0..10 {
            let sig = a.frame_sig(80, 24);
            if sig != last {
                draws += 1;
                last = sig;
            }
        }
        assert_eq!(
            draws, 1,
            "без изменений экран обязан остаться в одиночестве"
        );
    }

    /// Растяжение опроса — только для тишины: дальше полки не идём, иначе данные
    /// начинают отставать от реальности незаметно. Полка обязана оставаться и
    /// полкой (ветка `.min` живая), и полом: увести таймер чаще настроенного шага —
    /// значит обновлять данные чаще, чем пользователь просил.
    #[test]
    fn test_polling_backs_off_only_while_nothing_changes() {
        assert_eq!(REFRESH, Duration::from_secs(10), "шаг по умолчанию — 10 с");
        assert_eq!(backoff(0, REFRESH), Duration::from_secs(10));
        assert_eq!(backoff(1, REFRESH), Duration::from_secs(20));
        assert_eq!(backoff(2, REFRESH), Duration::from_secs(40));
        assert_eq!(
            backoff(3, REFRESH),
            Duration::from_secs(60),
            "вот здесь полка и должна сработать"
        );
        assert_eq!(
            backoff(99, REFRESH),
            Duration::from_secs(60),
            "дальше полки не растягиваем"
        );
        assert_eq!(
            backoff(99, Duration::from_secs(2)),
            Duration::from_secs(16),
            "мелкий шаг дорастает до своей полки, не до минутной"
        );
        assert_eq!(
            backoff(99, Duration::from_secs(120)),
            Duration::from_secs(120),
            "полка не имеет права звать нас раньше настроенного шага"
        );
    }

    /// Ручной режим обязан быть подписан на экране и в подписи кадра: без метки
    /// кадр, пролежавший с запуска, неотличим от живого. В таймерном режиме метки
    /// быть не должно — иначе она обесценится и перестанет что-либо значить.
    #[test]
    fn test_manual_cadence_is_announced_and_timed_is_not() {
        assert_eq!(Cadence::default().step(), Some(REFRESH));
        assert_eq!(
            Cadence::Manual.step(),
            None,
            "у ручного режима будильника нет"
        );
        assert_eq!(
            Cadence::Timed(Duration::from_secs(4))
                .poll_budget(None, Instant::now() - Duration::from_secs(9)),
            POLL_SLICE,
            "без будильника poll спит долькой, а не бесконечностью"
        );

        let mut a = app();
        assert!(a.cadence.note().is_none(), "таймерный режим молчит честно");
        let shot = screen(&mut a, 200, 24);
        assert!(
            !shot.contains("только по r"),
            "в таймерном режиме метки на экране нет"
        );
        let timed_sig = a.frame_sig(200, 24);

        a.cadence = Cadence::Manual;
        let shot = screen(&mut a, 200, 24);
        assert!(
            shot.contains("только по r"),
            "ручной режим обязан быть подписан в строке состояния: {shot}"
        );
        assert_ne!(
            a.frame_sig(200, 24),
            timed_sig,
            "режим обязан входить в подпись кадра, иначе экран не перерисуется"
        );
    }

    /// Узкий терминал — не причина умирать: на pty 0×0 этот путь живьём и рухнул
    /// (`excess` оказался больше самой широкой колонки).
    #[test]
    fn test_narrow_terminal_trims_instead_of_panicking() {
        let g = app().grid();
        for w in [0usize, 1, 3, 7, 11, 20, 40] {
            let lines = row_lines(&g, w);
            assert_eq!(lines.len(), g.len() + 2, "на ширине {w} потеряны строки");
        }
        for (w, h) in [(8, 6), (12, 8), (20, 10), (40, 12)] {
            let text = screen(&mut app(), w, h);
            assert!(!text.is_empty(), "на {w}×{h} обязан быть хотя бы кадр");
        }
    }

    /// Кадр вместе с краской: построчно текст и цвет передней плоскости каждой
    /// клетки. Смотреть в `symbol()` и не смотреть в `fg` — та ошибка, из-за которой
    /// в xmpp-tui цвета «держались на ревью», а светлая тема выдавала белое по белому.
    fn painted(app: &mut App, w: u16, h: u16) -> Vec<(String, Vec<Color>)> {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let frame = term.draw(|f| draw(f, app)).unwrap();
        let cells = frame.buffer.content();
        (0..h as usize)
            .map(|y| {
                let row = &cells[y * w as usize..(y + 1) * w as usize];
                (
                    row.iter().map(|c| c.symbol()).collect::<String>(),
                    row.iter().map(|c| c.fg).collect::<Vec<_>>(),
                )
            })
            .collect()
    }

    /// Сколько колонок нижней строки кадра занято краской. Буфер хранит продолжение
    /// широкого символа отдельной клеткой с пробелом, и склейка `symbol()` в
    /// `screen` приписывает каждому иероглифу лишнюю колонку; здесь считаем клетками
    /// так же, как печатает себя сам `Buffer` — шириной клетки и пропуском тех, что
    /// она заняла. Пустой считается клетка, не тронутая стилем: пробел внутри
    /// подписи нарисован и стоит своей колонки.
    fn painted_cols(app: &mut App, w: u16, h: u16) -> usize {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let frame = term.draw(|f| draw(f, app)).unwrap();
        let cells = frame.buffer.content();
        let row = &cells[(h as usize - 1) * w as usize..][..w as usize];
        let mut end = 0usize;
        let mut covered = 0usize;
        for (i, c) in row.iter().enumerate() {
            if covered > 0 {
                covered -= 1;
                continue;
            }
            let n = usize::from(c.cell_width()).max(1);
            covered = n - 1;
            if c.fg != Color::Reset {
                end = i + n;
            }
        }
        end
    }

    /// Цвет первого символа первого вхождения `needle`. Индекс — в символах, а не в
    /// байтах: кириллица иначе сдвигает цвет на пару клеток вбок.
    fn color_of(rows: &[(String, Vec<Color>)], needle: &str) -> Color {
        let (text, fgs) = rows
            .iter()
            .find(|(t, _)| t.contains(needle))
            .unwrap_or_else(|| panic!("нет строки {needle:?} на экране"));
        let at = text.find(needle).unwrap();
        let idx = text[..at].chars().count();
        fgs[idx]
    }

    /// Цвет — часть кадра, а не приложение к нему: строка обязана приезжать на
    /// экран выкрашенной, иначе вся система тонов существует для галочки.
    #[test]
    fn test_tones_reach_the_screen_as_colors() {
        let th = Theme::edge();
        let rows = painted(&mut app(), 110, 30);
        assert_eq!(
            color_of(&rows, "НЕ УЧТЕНО"),
            th.unaccounted,
            "дыра в учёте обязана быть цвета дыры"
        );
        assert_eq!(
            color_of(&rows, "MemTotal"),
            th.text,
            "обычная строка — обычный цвет"
        );
        assert_ne!(
            color_of(&rows, "НЕ УЧТЕНО"),
            color_of(&rows, "MemTotal"),
            "остаток не имеет права выглядеть рядовой строкой"
        );

        let mut a = app();
        a.set_plane(Plane::Cgroup);
        let rows = painted(&mut a, 110, 30);
        assert_eq!(
            color_of(&rows, "СЛЕПАЯ ЗОНА"),
            th.blind,
            "слепая зона обязана отличаться и от нуля, и от остатка"
        );
        assert_ne!(color_of(&rows, "СЛЕПАЯ ЗОНА"), th.ok);
        assert_ne!(color_of(&rows, "СЛЕПАЯ ЗОНА"), th.unaccounted);
    }

    /// Светлая тема существует ровно ради одного: текст обязан остаться читаемым.
    #[test]
    fn test_the_light_theme_does_not_paint_white_on_white() {
        let th = Theme::light();
        let rows = painted(&mut App::with_theme(snapshot(), th), 110, 30);
        assert_eq!(color_of(&rows, "MemTotal"), th.text);
        assert_eq!(th.text, Color::Black, "на светлом фоне нужен тёмный текст");
        assert_eq!(color_of(&rows, "НЕ УЧТЕНО"), th.unaccounted);
        let mut dark = app();
        dark.theme = Theme::dark();
        assert_ne!(
            color_of(&painted(&mut dark, 110, 30), "MemTotal"),
            color_of(&rows, "MemTotal"),
            "темы обязаны различаться на экране, а не только в конфиге"
        );
    }

    /// Смена темы меняет каждый пиксель и ни одного символа: подпись кадра обязана
    /// это заметить, иначе оптимизация «рисуем по изменению» съест перекраску.
    #[test]
    fn test_switching_theme_repaints_the_screen() {
        let mut a = app();
        let sig = a.frame_sig(110, 30);
        let text = screen(&mut a, 110, 30);
        let before = painted(&mut a, 110, 30);

        assert!(
            !a.on_key(KeyCode::Char('t'), KeyModifiers::NONE),
            "`t` не имеет права выходить из TUI"
        );
        assert_eq!(a.theme.name, ThemeName::Dark);
        assert_ne!(sig, a.frame_sig(110, 30), "тема в составе подписи кадра");
        assert_ne!(
            before.iter().map(|r| r.1.clone()).collect::<Vec<_>>(),
            painted(&mut a, 110, 30)
                .iter()
                .map(|r| r.1.clone())
                .collect::<Vec<_>>(),
            "экран обязан перекраситься"
        );
        assert!(
            a.status.contains("dark"),
            "переключение подписано: {}",
            a.status
        );

        // Три темы по кругу — возврат в исходную, текст за это время не двигался.
        a.on_key(KeyCode::Char('t'), KeyModifiers::NONE);
        a.on_key(KeyCode::Char('t'), KeyModifiers::NONE);
        assert_eq!(a.theme.name, ThemeName::Edge);
        a.status.clear();
        assert_eq!(
            text,
            screen(&mut a, 110, 30),
            "цвета не имеют права менять текст"
        );
    }

    /// Строки сетки и их тона едут одним поездом: разъехались — и цвет сел не на
    /// свою строку, а это ровно то, чего не должно быть в честном интерфейсе.
    #[test]
    fn test_row_lines_and_tones_stay_aligned() {
        let g = view::cgroup_grid(&snapshot(), &view::Tree::default());
        let lines = row_lines(&g, 80);
        let tones = row_tones(&g);
        assert_eq!(lines.len(), tones.len(), "строки и тона по counts");
        assert_eq!(tones[0], Tone::Header);
        assert_eq!(tones[1], Tone::Muted, "линейка — служебная");
        assert_eq!(&tones[2..], g.tones().as_slice(), "данные едут без сдвига");
    }

    /// Статусная строка красится по смыслу события, а не одним цветом: отказ и
    /// «всё хорошо» не должны выглядеть одинаково.
    #[test]
    fn test_status_and_confirmation_tones_follow_the_event() {
        let out = |dry: bool, detail: &str| control::Outcome {
            action: "stop 4242".into(),
            step: "SIGSTOP",
            dry_run: dry,
            detail: detail.into(),
            released_kb: 0,
        };
        assert_eq!(
            outcome_tone(&out(true, "ok")),
            Tone::Warn,
            "dry-run — предупреждение"
        );
        assert_eq!(outcome_tone(&out(false, "ok")), Tone::Ok);
        assert_eq!(
            outcome_tone(&out(false, "отказ: EPERM")),
            Tone::Bad,
            "отказ обязан быть плохим цветом"
        );

        let armed = Pending::Armed(control::Action::Kill { pid: 4242 });
        let staged = Pending::Staged(control::Action::Kill { pid: 4242 });
        assert_eq!(pending_tone(Some(&armed), true), Tone::Danger);
        assert_eq!(pending_tone(Some(&staged), true), Tone::Warn);
        assert_eq!(pending_tone(Some(&staged), false), Tone::Danger);
        assert_eq!(pending_tone(None, true), Tone::Muted);

        let mut a = app();
        assert!(a.dry_run, "по умолчанию мы в сухом ходе");
        a.on_key(KeyCode::Char('d'), KeyModifiers::NONE);
        assert_eq!(
            a.status_tone,
            Tone::Danger,
            "боевой режим не бывает спокойным"
        );
        a.on_key(KeyCode::Char('d'), KeyModifiers::NONE);
        assert_eq!(a.status_tone, Tone::Muted);
    }

    /// Строки, которые тема пометила как выделенные. Проверка идёт по атрибуту
    /// символа, а не по тексту: именно подсвеченный ряд называют `i` и `control`.
    fn highlighted_rows(app: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let frame = term.draw(|f| draw(f, app)).unwrap();
        let cells = frame.buffer.content();
        (0..h as usize)
            .map(|y| &cells[y * w as usize..(y + 1) * w as usize])
            .filter(|row| row.iter().any(|c| c.modifier.contains(Modifier::REVERSED)))
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
            .collect()
    }

    /// Подсветка обязана ехать со своим рядом данных. `off` — смещение в окне,
    /// `sel` — абсолютный индекс: после первой страницы экрана сравнение их
    /// теряло выделение совсем, а «подсвечено не то» ударило бы не по тому объекту.
    #[test]
    fn test_highlight_follows_the_selected_row_after_scrolling() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        a.jump_sel(true, a.selectable());
        assert!(a.viewport > 0, "нужна прокрутка, иначе проверка пуста");
        let g = a.grid();
        let want = row_lines(&g, 108)[2 + a.sel].trim_end().to_string();
        let marked = highlighted_rows(&mut a, 110, 16);
        assert!(
            marked.iter().any(|l| l.contains(want.trim_end())),
            "sel={} окно {} — подсвечено не то: want=«{want}» got={marked:?}",
            a.sel,
            a.viewport
        );
    }

    /// Прокрутка обязана довести выбранную строку до экрана: выделение строки,
    /// которой в окне нет, — это не выделение, а обещание.
    #[test]
    fn test_selection_stays_visible_after_scrolling() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        let rows = a.grid().len();
        a.jump_sel(true, rows);
        assert!(
            a.viewport > 0,
            "список обязан быть длиннее экрана, иначе проверка пуста"
        );
        let g = a.grid();
        let want = row_lines(&g, 108)[2 + a.sel].clone();
        assert!(!want.is_empty(), "выбранная строка пуста");
        let text = screen(&mut a, 110, 14);
        assert!(
            text.contains(want.trim_end()),
            "выбранная строка «{want}» не доехала до экрана (окно {})",
            a.viewport
        );
    }

    /// Последний экран обязан быть полным. `G` ставит окно на выбранный ряд, и
    /// когда ниже строк не хватает на высоту окна, остаток заливалось пустотой —
    /// как раз там, где `ИТОГО`, причины «?» и подпись ключа сортировки: живое
    /// дерево из ~240 рядов на терминале 45 строк показывало 28 пустых строк.
    #[test]
    fn test_the_last_screen_is_full_not_a_hole() {
        let mut a = app();
        a.set_plane(Plane::Cgroup);
        a.jump_sel(true, a.selectable());
        let lines_of_grid = row_lines(&a.grid(), 108);
        let data_h = lines_of_grid.len() - 2;
        let caption = lines_of_grid
            .last()
            .map(|l| l.trim_end().to_string())
            .expect("подпись ключа сортировки — последний ряд грида");
        // Высота кадра подобрана так, чтобы под курсором оказалось меньше рядов,
        // чем влезает в окно, — ровно та ситуация, в которой дыра и появляется.
        // Высота окна берётся из кадра (рамка таблицы), а не из формул раскладки:
        // иначе тест проверял бы свои же допущения, а не экран.
        let shot = screen(&mut a, 110, 18);
        let lines: Vec<&str> = shot.lines().collect();
        let top = lines
            .iter()
            .rposition(|l| l.starts_with('┌'))
            .expect("верхняя рамка таблицы");
        let bottom = lines
            .iter()
            .rposition(|l| l.starts_with('└'))
            .expect("нижняя рамка таблицы");
        let rows_h = (bottom - top + 1) - 2 - 2;
        assert!(
            data_h.saturating_sub(a.sel + 1) < rows_h,
            "иначе проверка пуста: под курсором {} рядов при окне {} — дыре неоткуда взяться",
            data_h.saturating_sub(a.sel + 1),
            rows_h
        );
        assert!(
            a.viewport + rows_h <= data_h,
            "окно вылезло за последний ряд: {} + {} > {} — пустых строк под ним {}",
            a.viewport,
            rows_h,
            data_h,
            a.viewport + rows_h - data_h
        );
        let last_row: String = lines[bottom - 1]
            .chars()
            .filter(|c| *c != '│' && *c != ' ')
            .collect();
        assert!(
            !last_row.is_empty(),
            "под выбранным рядом дыра из пустых строк (окно {})",
            a.viewport
        );
        assert!(
            shot.contains(&caption),
            "ряд-подпись не доехал до последнего экрана: «{caption}»"
        );
    }

    /// `e` — только читает: ничего не взводится, кэш привязан к снятому домену, а
    /// найденное обязано доехать и до экрана, и до подписи кадра.
    #[test]
    fn test_peek_inside_reads_caches_and_never_arms() {
        let mut a = app();
        a.on_key(KeyCode::Char('4'), KeyModifiers::NONE);
        assert_eq!(a.plane, Plane::Ns);
        a.sel = 0;
        a.detail = true;
        let leader = a.snap.namespaces.domains[0].leader;
        let before = a.frame_sig(100, 30);
        a.on_key(KeyCode::Char('e'), KeyModifiers::NONE);
        assert!(a.pending.is_none(), "`e` не имеет права взводить действие");
        let (_, found) = a.inside.clone().expect("содержимое обязано закешироваться");
        assert_eq!(found.leader, leader, "кэш привязан к снятому домену");
        assert!(a.detail, "найденное показывается сразу");
        let text: String = a
            .detail_lines()
            .iter()
            .map(|l| l.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("наш номер"),
            "ряд окна обязан объяснять себя: {text}"
        );
        assert_ne!(
            a.frame_sig(100, 30),
            before,
            "новое содержимое — новый кадр"
        );
        // Esc выносит из окна, а не из программы; курсор возвращается куда был.
        a.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            a.win.is_none(),
            "`e` открывает окно, Esc обязан его закрыть"
        );
        // Курсор уехал на другой домен: чужой кэш обязан молчать, а не выдавать
        // содержимое первого домена за содержимое второго.
        a.sel = 1;
        let other: String = a
            .detail_lines()
            .iter()
            .map(|l| l.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !other.contains("окно домена"),
            "кэш одного домена не имеет права показываться под другим:\n{other}"
        );
        assert!(
            other.contains("заглянуть внутрь"),
            "предложение сделать это обязано остаться:\n{other}"
        );
    }

    // -- окно домена -------------------------------------------------------

    /// Окно над придуманным замером: живой `/proc` в тестах ходит своей волей, а
    /// проверять здесь надо перенос строки в цель, не больше.
    fn window_app() -> App {
        use crate::ledger::inside::{InnerMount, InnerPid, InnerTmpfs, Inside};
        let mut a = app();
        a.plane = Plane::Ns;
        a.detail = true;
        a.inside = Some((
            4242,
            Inside {
                leader: 4242,
                own_pid_ns: false,
                pids: vec![
                    InnerPid {
                        outer: 4242,
                        inner: Some(1),
                        levels: 2,
                        name: "лидер".into(),
                        pss_kb: Some(2048),
                    },
                    InnerPid {
                        outer: 4243,
                        inner: Some(2),
                        levels: 2,
                        name: "работник".into(),
                        pss_kb: None,
                    },
                ],
                pids_err: None,
                mounts: vec![
                    InnerMount {
                        mountpoint: "/dev/shm".into(),
                        fstype: "tmpfs".into(),
                        source: "tmpfs".into(),
                        dev: "0:37".into(),
                        opts: "rw".into(),
                        volatile: true,
                    },
                    InnerMount {
                        mountpoint: "/run/keep".into(),
                        fstype: "tmpfs".into(),
                        source: "tmpfs".into(),
                        dev: "0:37".into(),
                        opts: "rw".into(),
                        volatile: true,
                    },
                    InnerMount {
                        mountpoint: "/tmp/сборка".into(),
                        fstype: "tmpfs".into(),
                        source: "tmpfs".into(),
                        dev: "0:99".into(),
                        opts: "rw".into(),
                        volatile: true,
                    },
                ],
                mounts_err: None,
                tmpfs: vec![
                    InnerTmpfs {
                        mountpoint: "/dev/shm".into(),
                        dev: "0:37".into(),
                        also: vec!["/run/keep".into()],
                        via: "/proc/4242/root/dev/shm".into(),
                        used_kb: Some(4096),
                        total_kb: Some(65536),
                        unreadable: None,
                    },
                    InnerTmpfs {
                        mountpoint: "/tmp/сборка".into(),
                        dev: "0:99".into(),
                        also: vec![],
                        via: "/proc/4242/root/tmp/сборка".into(),
                        used_kb: None,
                        total_kb: None,
                        unreadable: Some("EACCES (13)".into()),
                    },
                ],
                volatile_mounts: 3,
                root_err: None,
                probed: 2,
            },
        ));
        a.win = Some(Window {
            leader: 4242,
            name: "сборка".into(),
            members: vec![4242, 4243],
            own_pid_ns: false,
            tab: view::InsideTab::Pids,
            back: 0,
            du: None,
        });
        a
    }

    /// Вкладки переключаются внутри окна: Tab, BackTab и цифра, плоскость при
    /// этом не двигается, а уход на другую плоскость окно закрывает.
    #[test]
    fn test_window_tabs_switch_in_place_and_leave_with_the_plane() {
        let mut a = window_app();
        let sig = a.frame_sig(100, 30);
        a.on_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(a.win.as_ref().unwrap().tab, view::InsideTab::Tmpfs);
        assert_eq!(a.plane, Plane::Ns, "Tab в окне не уносит с плоскости");
        assert_ne!(
            a.frame_sig(100, 30),
            sig,
            "вкладка — другой экран, его видно"
        );
        let body: String = row_lines(&a.grid(), 100).join("");
        assert!(
            body.contains("tmpfs внутри домена"),
            "вкладка обязана называться:\n{body}"
        );
        a.on_key(KeyCode::Char('1'), KeyModifiers::NONE);
        assert_eq!(
            a.win.as_ref().unwrap().tab,
            view::InsideTab::Pids,
            "цифра в окне — вкладка"
        );
        a.on_key(KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!(a.win.as_ref().unwrap().tab, view::InsideTab::Tmpfs);
        a.on_key(KeyCode::Char('3'), KeyModifiers::NONE);
        assert_eq!(a.plane, Plane::Cgroup);
        assert!(a.win.is_none(), "уход на другую плоскость закрывает окно");
    }

    /// Esc закрывает окно и возвращает курсор туда, где он стоял до входа.
    #[test]
    fn test_window_esc_closes_and_hands_the_cursor_back() {
        let mut a = window_app();
        let back = a.snap.namespaces.domains.len().saturating_sub(1);
        a.win.as_mut().unwrap().back = back;
        let before = a.frame_sig(100, 30);
        a.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            a.win.is_none(),
            "Esc над окном обязан закрыть окно, а не программу"
        );
        assert_eq!(a.sel, back, "курсор плоскости возвращается на снятое место");
        assert_eq!(a.status, "окно закрыто");
        assert_ne!(a.frame_sig(100, 30), before, "закрытое окно — другой кадр");
    }

    /// Курсор окна бьёт по тому, что под ним: процесс → сигналы, файл → unlink
    /// через носителя, точка монтирования и служебная строка → отказ с именем
    /// причины. Всё останавливается на ступени «взведено».
    #[test]
    fn test_window_cursor_strikes_its_own_row_and_refuses_the_rest() {
        let mut a = window_app();
        // Вкладка процессов: крупнейший — под курсором.
        assert!(matches!(a.win_row(), Some(view::InsideRow::Pid(4242))));
        a.on_key(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(
            matches!(
                a.pending,
                Some(Pending::Staged(control::Action::Kill { pid: 4242 }))
            ),
            "c над процессом домена взводит его: {:?}",
            a.pending
        );
        assert!(
            matches!(a.dialog, Some(Dialog::Confirm)),
            "план под курсором окна открывается окном, а не статусом"
        );
        a.on_key(KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(
            matches!(a.pending, Some(Pending::Armed(_))),
            "взводит только `y` внутри окна"
        );
        assert!(a.dialog.is_none(), "окно закрыто ударом");
        a.set_pending(None);
        a.sel = 1;
        a.on_key(KeyCode::Char('s'), KeyModifiers::NONE);
        assert!(
            matches!(
                a.pending,
                Some(Pending::Staged(control::Action::Stop { pid: 4243 }))
            ),
            "мягкая ступень берёт процесс под курсором, а не первого сверху: {:?}",
            a.pending
        );
        a.set_pending(None);

        // Плоскость tmpfs: курсор идёт по дереву, и `c` берёт путь из ряда под
        // курсором. Точка монтирования файлов не трогает — обязана отказать словами.
        a.set_plane(Plane::Shmem);
        if matches!(a.du_row(), Some(view::DuRow::Fs { .. })) {
            a.sel = 0;
            a.on_key(KeyCode::Char('c'), KeyModifiers::NONE);
            assert!(
                a.pending.is_none() && a.status.contains("точка монтирования"),
                "точка монтирования не бьётся и обязана объяснять почему: {}",
                a.status
            );
            // Длинный отказ раскрываем окном, а окно проглатывает следующий удар:
            // читаем и закрываем, иначе дальнейшие проверки стреляют в пустоту.
            a.on_key(KeyCode::Esc, KeyModifiers::NONE);
        }
        // Спуск: курсор обязан уехать в начало нового списка и остаться в нём.
        a.du_enter();
        assert_eq!(a.sel, 0, "спуск — новый список, курсор с нуля");
        let rows = a.du_rows().expect("дерево обязано быть адресным");
        let files: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| matches!(r, view::DuRow::File { .. }))
            .map(|(i, _)| i)
            .collect();
        if let Some(&i) = files.first() {
            a.sel = i;
            a.on_key(KeyCode::Char('c'), KeyModifiers::NONE);
            match a.pending.clone() {
                Some(Pending::Staged(control::Action::RemoveTmpfsFile { at, ref path, want })) => {
                    assert!(at.carrier().is_none(), "свои tmpfs без носителя");
                    assert_eq!(path, rows[i].path().unwrap(), "путь берётся из ряда");
                    assert_eq!(
                        want,
                        rows[i].stable(),
                        "курсор обязана быть идентичность ряда"
                    );
                }
                other => panic!("c над файлом обязана взвести unlink: {other:?}"),
            }
        }
        a.set_pending(None);
        // Служебная строка, путь наверх, ряд «где мы» и filesystem — не бьются ни
        // при каких раскладах, и отказ обязан назвать место, а не сослаться на
        // «служебность»: ряд «где мы» объясняет не список, а где мы стои́м.
        for row in [
            view::DuRow::Up,
            view::DuRow::Note("…".into()),
            view::DuRow::Fs {
                mountpoint: "/tmp".into(),
            },
            view::DuRow::Here {
                path: "/dev/shm/sub".into(),
            },
        ] {
            let why = control::du_step(du::Place::Ours, &row, 'c')
                .expect_err("не-узел не может быть целью");
            assert!(!why.is_empty(), "отказ обязан быть назван: {row:?}");
            if let view::DuRow::Here { path } = &row {
                assert!(
                    why.contains(path) && why.contains("место"),
                    "ряд «где мы» обязан быть отвергнут по имени и по причине: {why}"
                );
            }
        }
    }

    /// Правый клик — меню того ряда, что под курсором, и только из того, что
    /// клавиша на этом ряду действительно умеет: меню не имеет права обещать ступень
    /// чужого ряда и бить не по тому ряду, который подсветила бы клавиша. Мёртвый
    /// пункт остаётся и объясняет причину. Само меню ничего не исполняет — ступень
    /// останавливается там же, где останавливается клавиша: на окне подтверждения.
    #[test]
    fn test_right_click_menus_the_row_under_the_cursor() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        screen(&mut a, 90, 24);
        let n = a.selectable();
        assert!(n >= 2, "фикстура обязана давать список не из одного ряда");
        let row = (n - 1).min(a.page_len().saturating_sub(1));
        let (x, y) = row_pixel(&a, row, 90, 24);
        a.on_mouse(mclick(MouseEventKind::Down(MouseButton::Right), x, y));
        let Some(Dialog::Menu(menu)) = a.dialog.clone() else {
            panic!(
                "правый клик обязан открыть меню, а не исполнить: {:?}",
                a.dialog
            );
        };
        assert_eq!(a.sel, row, "клик сначала выбрал ряд");
        assert!(
            !menu.title.trim().is_empty() && menu.title != crate::t!("меню ряда"),
            "меню обязано называть ряд, по которому собирается бить: {:?}",
            menu.title
        );
        let keys: Vec<char> = menu.items.iter().map(|i| i.key).collect();
        assert!(
            keys.contains(&'c') && keys.contains(&'s') && keys.contains(&'p'),
            "у процесса должны быть его ступени: {keys:?}"
        );
        // Чужая ступень не исчезает из меню молча: она остаётся мёртвым пунктом и
        // говорит, почему. Живой её меню выдумать не имеет права.
        let live: Vec<char> = menu
            .items
            .iter()
            .filter(|i| !i.dead)
            .map(|i| i.key)
            .collect();
        assert!(
            !live.iter().any(|k| matches!(k, 'f' | 'h' | 'x')),
            "cgroup-ступень не может быть живая над процессом: {live:?}"
        );
        for item in menu.items.iter().filter(|i| i.dead) {
            let name = view::step_name(item.key).unwrap_or_default();
            assert!(
                item.what.chars().count() > name.chars().count() + 2,
                "мёртвый пункт обязан объяснить причину, а не только назваться: {:?}",
                item.what
            );
        }
        assert!(
            a.pending.is_none() && a.journal.entries.is_empty(),
            "меню ничего не готовит и не исполняет"
        );
        let i = menu
            .items
            .iter()
            .position(|it| !it.dead && it.key == 'c')
            .expect("над процессом `c` обязана быть живым пунктом");
        a.menu_fire(i);
        assert!(
            matches!(a.pending, Some(Pending::Staged(_))),
            "пункт меню готовит тот же удар, что клавиша: {:?}",
            a.pending
        );
        assert!(
            matches!(a.dialog, Some(Dialog::Confirm)),
            "и раскрывается тем же окном подтверждения"
        );
        assert!(
            a.journal.entries.is_empty(),
            "в dry-run даже пункт меню не имеет права исполнить"
        );
    }

    /// Клик по окну не проходит сквозь него к ряду за окном: он выбирает пункт
    /// меню. Иначе удар по окну менял бы подсветку невидимого списка и мог открыть
    /// подробности ряда, которого человек не видит.
    #[test]
    fn test_a_click_inside_the_window_hits_the_window() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        screen(&mut a, 90, 24);
        let (x, y) = row_pixel(&a, 1, 90, 24);
        a.on_mouse(mclick(MouseEventKind::Down(MouseButton::Right), x, y));
        let Some(Dialog::Menu(menu)) = a.dialog.clone() else {
            panic!("правый клик обязан открыть меню: {:?}", a.dialog);
        };
        // Геометрия окна рождается отрисовкой: без неё не узнать, где пункт.
        let shot: Vec<String> = screen(&mut a, 90, 24)
            .split('\n')
            .map(|s| s.trim_end().to_owned())
            .collect();
        let popup = a.geom.popup.expect("окно обязано оставить геометрию");
        let live = menu
            .items
            .iter()
            .position(|it| !it.dead && it.key == 'c')
            .expect("над процессом `c` живая");
        let item_y = popup.y + 2 + live as u16;
        assert!(item_y < popup.y + popup.height, "пункт влезает в окно");
        // Проверка «пункт на своей строке» — не вера в математику, а то, что
        // действительно напечатано на предсказанной строке кадра.
        let head: String = menu.items[live].what.chars().take(8).collect();
        assert!(
            shot[usize::from(item_y)].contains(&head),
            "пункт обязан лежать на строке {}: {head:?} не найдено в {:?}",
            item_y,
            shot[usize::from(item_y)]
        );
        a.on_mouse(mclick(
            MouseEventKind::Down(MouseButton::Left),
            popup.x + 4,
            item_y,
        ));
        assert!(
            matches!(a.pending, Some(Pending::Staged(_))),
            "клик по пункту готовит тот же удар, что его клавиша: {:?}",
            a.pending
        );
        assert!(
            matches!(a.dialog, Some(Dialog::Confirm)),
            "и раскрывается то же окно подтверждения"
        );
        assert!(
            a.journal.entries.is_empty(),
            "в dry-run клик по пункту не исполняет"
        );
    }

    /// Правая кнопка внутри окна не переоткрывает меню по месту клика: её дело было
    /// меню открыть, а не выбирать в нём.
    #[test]
    fn test_the_right_button_inside_the_window_changes_nothing() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        screen(&mut a, 90, 24);
        let (x, y) = row_pixel(&a, 1, 90, 24);
        a.on_mouse(mclick(MouseEventKind::Down(MouseButton::Right), x, y));
        screen(&mut a, 90, 24);
        let popup = a.geom.popup.expect("окно");
        let before = match &a.dialog {
            Some(Dialog::Menu(m)) => m.title.clone(),
            other => panic!("ожидалось меню, а тут {other:?}"),
        };
        // Строка имени ряда — не пункт; правая кнопка на ней не имеет права ничего
        // ни выбирать, ни исполнять.
        a.on_mouse(mclick(
            MouseEventKind::Down(MouseButton::Right),
            popup.x + 2,
            popup.y + 1,
        ));
        let after = match &a.dialog {
            Some(Dialog::Menu(m)) => m.title.clone(),
            other => panic!("окно не имеет права закрываться от правой кнопки: {other:?}"),
        };
        assert_eq!(before, after, "правая кнопка внутри окна ничего не меняет");
        assert_eq!(a.sel, 1, "и не двигает курсор за окном");
    }

    /// Мёртвый пункт обязан влезать в себя: имя ступени не печатается дважды, а
    /// иначе причина съедает собственный хвост. И произносится он целиком по
    /// клику — свёрнутая на строке причина читается как другой отказ.
    #[test]
    fn test_a_dead_item_names_the_step_once_and_speaks_in_full() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        screen(&mut a, 90, 24);
        let (x, y) = row_pixel(&a, 1, 90, 24);
        a.on_mouse(mclick(MouseEventKind::Down(MouseButton::Right), x, y));
        let Some(Dialog::Menu(menu)) = a.dialog.clone() else {
            panic!("правый клик обязан открыть меню: {:?}", a.dialog);
        };
        let dead: Vec<usize> = menu
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.dead)
            .map(|(i, _)| i)
            .collect();
        assert!(
            !dead.is_empty(),
            "чужая ступень обязана остаться в меню мёртвой пунктом"
        );
        for &i in &dead {
            let it = &menu.items[i];
            let name = view::step_name(it.key).unwrap_or_default();
            assert!(
                it.what.matches(name).count() <= 1,
                "имя ступени напечатано дважды — причине не осталось места: {:?}",
                it.what
            );
            let reason = it.what.strip_prefix(&format!("{name}: ")).unwrap_or("");
            assert!(
                reason.chars().count() > name.chars().count(),
                "мёртвый пункт обязан объяснить причину, а не только назваться: {:?}",
                it.what
            );
        }
        let i = dead[0];
        let why = menu.items[i].what.clone();
        a.menu_fire(i);
        assert!(
            a.pending.is_none() && a.journal.entries.is_empty(),
            "мёртвый пункт не готовит и не исполняет удар"
        );
        assert_eq!(
            a.status, why,
            "отказ произнесён тем же текстом, что и строка"
        );
        if let Some(Dialog::Refusal(w)) = &a.dialog {
            assert_eq!(w, &why, "окно показывает отказ целиком, без пересказа");
        }
    }

    /// Колесо над окном выбирает пункт, а не листует список за окном: `›` обязан
    /// показывать ровно тот пункт, который запустит `Enter`, — иначе метрика врёт.
    #[test]
    fn test_the_wheel_over_the_window_moves_the_menu_choice() {
        // Меню открывается одинаково в двух экземплярах: сравнение «колесо + Enter»
        // с прямым попаданием по пункту не требует клонировать состояние.
        let opened = || {
            let mut a = app();
            a.set_plane(Plane::Processes);
            screen(&mut a, 90, 24);
            let (x, y) = row_pixel(&a, 1, 90, 24);
            a.on_mouse(mclick(MouseEventKind::Down(MouseButton::Right), x, y));
            let Some(Dialog::Menu(m)) = a.dialog.clone() else {
                panic!("правый клик обязан открыть меню: {:?}", a.dialog);
            };
            (a, m)
        };
        let (mut a, menu) = opened();
        screen(&mut a, 90, 24);
        let popup = a.geom.popup.expect("окно обязано оставить геометрию");
        let row_before = a.sel;
        a.on_mouse(mclick(MouseEventKind::ScrollDown, popup.x + 2, popup.y + 3));
        let after = match &a.dialog {
            Some(Dialog::Menu(m)) => m.clone(),
            other => panic!("колесо над окном не имеет права закрыть меню: {other:?}"),
        };
        assert_eq!(
            after.sel,
            (menu.sel + 1) % after.items.len(),
            "колесо над окном двигает выбор"
        );
        assert_eq!(a.sel, row_before, "и не трогает ряд за окном");
        let sel = after.sel;
        a.on_key(KeyCode::Enter, KeyModifiers::NONE);
        let (mut b, _) = opened();
        b.menu_fire(sel);
        assert_eq!(
            format!("{:?}", b.pending),
            format!("{:?}", a.pending),
            "`›` показывает тот удар, который запустит Enter"
        );
        assert_eq!(b.status, a.status, "и тот же отказ, если пункт мёртв");
    }

    /// Окно меряется в колонках терминала, а не в символах: иероглифный пункт
    /// вдвое шире собственной длины в символах, и узкое окно молча отрезало бы ему
    /// хвост — то есть ровно причину отказа.
    #[test]
    fn test_the_window_is_measured_in_columns_not_in_characters() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        screen(&mut a, 150, 45);
        let (x, y) = row_pixel(&a, 1, 150, 45);
        a.on_mouse(mclick(MouseEventKind::Down(MouseButton::Right), x, y));
        let need = {
            let Some(Dialog::Menu(menu)) = a.dialog.as_mut() else {
                panic!("правый клик обязан открыть меню: {:?}", a.dialog);
            };
            menu.items[0].what = "冻结 cgroup：本行不适用按键 f；？会显示按键表".to_owned();
            view::cols(&menu.items[0].what)
        };
        assert!(
            need > "冻结 cgroup：本行不适用按键 f；？会显示按键表"
                .chars()
                .count(),
            "фикстура обязана быть шире в колонках, чем в символах"
        );
        let shot: Vec<String> = screen(&mut a, 150, 45)
            .split('\n')
            .map(str::to_owned)
            .collect();
        let popup = a.geom.popup.expect("окно обязано оставить геометрию");
        assert!(
            usize::from(popup.width) >= need + 2,
            "окно обязано вмещать пункт в колонках: ширина {}, нужно {}",
            popup.width,
            need + 2
        );
        let line = &shot[usize::from(popup.y) + 2];
        // Иероглиф занимает две клетки кадра, и тестовый экран рисует пустую
        // вторую: сравнение — по содержимому без клеточных промежутков.
        let packed: String = line.chars().filter(|c| *c != ' ').collect();
        assert!(
            packed.contains("会显示按键表"),
            "хвост иероглифного пункта обрезан рамкой: {line:?}"
        );
    }

    /// Отказ меряется остатком нарисованного футера, а не половину полоски вкладок.
    /// Статус — последняя часть нижней строки: после вкладок, ступеней, темы, языка
    /// и счётчика до него на 150 колонках доживает 66 колонок, и прежняя мера
    /// («влезет в половину строки» = 75) отправляла в футер 72-колоночный отказ,
    /// который не появлялся тогда нигде. Не влезло — значит окно.
    #[test]
    fn test_a_refusal_the_footer_cannot_paint_opens_a_window() {
        // Ровно та фраза, с которой это и случилось: английский отказ короче
        // русского на пару колонок и потому проходил прежнюю меру.
        let why = "freeze the cgroup: key f does not apply to this row; ? shows the key map";
        let mut tight = app();
        screen(&mut tight, 150, 40);
        let mut wide = app();
        screen(&mut wide, 400, 40);
        let (narrow_room, wide_room) = (tight.geom.status_room, wide.geom.status_room);
        assert!(
            narrow_room < view::cols(why) && view::cols(why) <= 75,
            "фикстура обязана не влезать в футер ({} колонок при {narrow_room} свободных), но проходить прежнюю меру в 75",
            view::cols(why)
        );
        assert!(
            wide_room > view::cols(why),
            "на 400 колонках отказ обязан влезать в футер: {wide_room} свободных"
        );
        tight.refuse(why);
        assert!(
            matches!(tight.dialog, Some(Dialog::Refusal(_))),
            "футеру осталось {narrow_room} колонок, отказу нужно {} — отказ обязан раскрываться окном, а не исчезать",
            view::cols(why)
        );
        assert_eq!(tight.status, why, "окно не отменяет статус");
        wide.refuse(why);
        assert!(
            wide.dialog.is_none(),
            "когда футер рисует фразу целиком, окно не нужно: свободно {wide_room} колонок"
        );
    }

    /// Нижняя строка считается в колонках: иероглиф шире символа вдвое, и счётчик
    /// по символам оставлял статусу колонки, которых нарисовано не было, а клик по
    /// вкладке `6` попадал в `5`.
    #[test]
    fn test_the_footer_accounting_is_in_columns_not_in_characters() {
        let _lock = crate::i18n::lock_language();
        assert!(
            crate::i18n::set("zh"),
            "китайский каталог обязан собираться"
        );
        let mut a = app();
        // Метка ручного режима — самая первая в футере и переводится, то есть
        // иероглифами. Без неё футер остался бы кириллицей, где символ и колонка
        // совпадают, и тест не проверял бы ничего. Статус очищен: он идёт ПОСЛЕ
        // отмеренного остатка и в сравнение краски с счётчиком не входит.
        a.cadence = Cadence::Manual;
        a.status.clear();
        let shot = screen(&mut a, 400, 40);
        let footer = shot
            .lines()
            .last()
            .unwrap_or_default()
            .trim_end()
            .to_owned();
        let drawn = painted_cols(&mut a, 400, 40);
        let counted = 400 - a.geom.status_room;
        assert!(
            footer.chars().any(|c| view::cols(&c.to_string()) == 2),
            "фикстура обязана быть иероглифной, иначе тест ничего не проверяет: {footer:?}"
        );
        assert_eq!(
            drawn, counted,
            "футер нарисован на {drawn} колонок, а учтено {counted}: счётчик отстал от краски"
        );
        let base = "冻结 cgroup：本行不适用按键 f；？会显示按键表";
        let room = a.geom.status_room;
        let mut why = String::new();
        while view::cols(&why) <= room {
            why.push_str(base);
        }
        assert!(
            why.chars().count() <= room,
            "фикстура обязана проходить старую меру по символам ({}), а не новую по колонкам: остаток {room}",
            why.chars().count()
        );
        a.refuse(&why);
        assert!(
            matches!(a.dialog, Some(Dialog::Refusal(_))),
            "отказ в {} колонок при {room} свободных не влез: окно, а не тишина",
            view::cols(&why)
        );
    }

    /// Колесо листает, левый клик выбирает, цифра в подписи меняет плоскость — и ни
    /// один удар мыши не имеет права исполнить разрушительное: мышь удобна ровно до
    /// тех пор, пока не опасна. С `--no-mouse` мышь не ловится вовсе, и выделенный
    /// текстом кусок остаётся выделенным.
    #[test]
    fn test_the_mouse_navigates_and_never_strikes() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        screen(&mut a, 90, 24);
        let n = a.selectable();
        assert!(n >= 2, "фикстура обязана давать список не из одного ряда");
        a.sel = 0;
        let row = (n - 1).min(a.page_len().saturating_sub(1)).max(1);
        let (x, y) = row_pixel(&a, row, 90, 24);
        a.on_mouse(mclick(MouseEventKind::Down(MouseButton::Left), x, y));
        assert_eq!(a.sel, row, "клик выбирает ряд под курсором");
        assert!(
            a.pending.is_none() && a.journal.entries.is_empty(),
            "клик по ряду не бьёт по нему"
        );
        a.on_mouse(mclick(MouseEventKind::ScrollUp, x, y));
        assert!(a.sel < row, "колесо вверх листает список");
        let step = a.page_len();
        assert!(step >= 1, "размер страницы задаёт отрисовка");
        a.sel = 0;
        a.on_key(KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(a.sel, step.min(n - 1), "PgDn — страница, а не четыре шага");
        a.on_key(KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(a.sel, 0, "PgUp — страница назад");
        // Перетаскивание — это выделение текста терминалом, а не навигация: курсор
        // стоит вверху, пиксель — внизу списка, и ряд не должен сместиться.
        a.sel = 0;
        a.on_mouse(mclick(MouseEventKind::Drag(MouseButton::Left), x, y));
        assert_eq!(a.sel, 0, "перетаскивание ничего не выбирает");
        // Флаг `--no-mouse`: мышь осталась у терминала, и удар не двигает интерфейс.
        a.mouse = false;
        a.on_mouse(mclick(MouseEventKind::ScrollDown, x, y));
        assert_eq!(a.sel, 0, "--no-mouse оставляет мышь терминалу");
        a.mouse = true;
        // Нижняя полоса рамки — «страница вперёд», верх вместе с липкой шапкой —
        // «назад»: полосы не скрывают данных, в отличие от ряда списка.
        let fy = a.geom.tabs.expect("футер обязан быть отрисован").y;
        let edge = (0..24u16)
            .find(|&y| matches!(a.hit(0, y), Some(view::Hit::Page(1))))
            .expect("у полосы «вперёд» обязан найтись пиксель");
        let was = a.sel;
        a.on_mouse(mclick(MouseEventKind::Down(MouseButton::Left), 0, edge));
        assert!(a.sel > was, "клик по нижней полосе листает страницу");
        // Цифра в футере: координату не угадываем, ищем её тем же hit-test'ом,
        // который построили настоящие прямоугольники кадра. И проверяем, что колонка
        // цифры не глотает ряды: попадание живёт в строке футера, а не в колонке.
        // Индекс попадания — позиция в `Plane::ALL`, а не напечатанная цифра: спутать
        // их — тест, который проверяет сам себя.
        let want = 2usize;
        let digit = (0..90u16)
            .find(|&x| matches!(a.hit(x, fy), Some(view::Hit::Plane(i)) if i == want))
            .expect("по третьей плоскости обязан найтись пиксель попадания");
        assert!(
            !matches!(a.hit(digit, edge), Some(view::Hit::Plane(_))),
            "колонка цифры не имеет права менять плоскость вне футера"
        );
        a.on_mouse(mclick(MouseEventKind::Down(MouseButton::Left), digit, fy));
        assert_eq!(a.plane, Plane::ALL[want], "клик по цифре меняет плоскость");
        assert!(a.journal.entries.is_empty(), "и ничего не исполняет");
    }

    /// Удар мыши для тестов: у колеса кнопки нет, поэтому `kind` несёт всё, а здесь
    /// остаются только координаты кадра.
    fn mclick(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// Пиксель, который hit-test относит к заданному ряду. Геометрию тест не
    /// удваивает: координаты берутся из того же попадания, что его рисует настоящий
    /// кадр, иначе проверка превратится в самоцитату.
    fn row_pixel(a: &App, row: usize, w: u16, h: u16) -> (u16, u16) {
        (0..w)
            .flat_map(|x| (0..h).map(move |y| (x, y)))
            .find(|&(x, y)| matches!(a.hit(x, y), Some(view::Hit::Row(r)) if r == row))
            .expect("у ряда обязан быть кликабельный пиксель")
    }

    /// У каждого шага лестницы есть имя — иначе отказ не сможет назвать, что именно
    /// человек нажал; и каждое окно обязано что-то печатать, попадать в подпись
    /// кадра и закрываться ударом, иначе оно станет тюрьмой посреди экрана.
    #[test]
    fn test_every_step_has_a_name_and_no_dialog_outlives_its_key() {
        for key in ['c', 's', 'm', 'p', 'f', 'h', 'x', 'e', 'v', 'o'] {
            assert!(
                view::step_name(key).is_some(),
                "ступень `{key}` осталась без имени"
            );
        }
        let plain = app().frame_sig(90, 30);
        let source = app();
        let menu = source.menu();
        for dialog in [
            Dialog::Confirm,
            Dialog::Refusal("длинный отказ, который футер не вмещает".into()),
            Dialog::Quit,
            Dialog::Keys,
            Dialog::Menu(menu),
        ] {
            let mut b = app();
            b.dialog = Some(dialog);
            assert!(
                !b.dialog_lines().is_empty(),
                "окно {:?} печатает пустоту",
                b.dialog
            );
            assert!(
                !b.dialog_title().is_empty(),
                "окно {:?} осталось без заголовка",
                b.dialog
            );
            assert_ne!(
                b.frame_sig(90, 30),
                plain,
                "окно не изменило подпись кадра — значит кадр его не рисует"
            );
            b.on_dialog_key(KeyCode::Esc);
            assert!(
                b.dialog.is_none(),
                "Esc обязан закрывать любое окно, осталось: {:?}",
                b.dialog
            );
        }
    }

    /// Лестница назад: Esc из окна ведёт к снятому курсору, Esc из дерева tmpfs —
    /// наверх, а наверху он не убивает программу, как раньше, и говорит об этом.
    #[test]
    fn test_esc_walks_the_ladder_back_and_never_quits() {
        let mut a = window_app();
        let back = a.snap.namespaces.domains.len().saturating_sub(1);
        a.win.as_mut().unwrap().back = back;
        a.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(a.win.is_none(), "первая ступень — закрыть окно");
        assert_eq!(a.sel, back, "курсор вернулся, откуда входили");
        a.set_plane(Plane::Cgroup);
        a.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            a.status.contains("q"),
            "наверху Esc обязан сказать, как выходить, а не выйти: {}",
            a.status
        );
    }

    /// `?` — карта клавиш: она обязана называть и цифры плоскостей, и буквы
    /// лестницы, иначе справка бесполезна ровно в тот момент, когда её просят.
    #[test]
    fn test_the_help_window_lists_planes_and_the_ladder() {
        let mut a = app();
        a.set_plane(Plane::Processes);
        let before = a.frame_sig(90, 30);
        a.on_key(KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(
            matches!(a.dialog, Some(Dialog::Keys)),
            "`?` открывает справку"
        );
        assert_ne!(a.frame_sig(90, 30), before, "справка — другой кадр");
        let body: String = a
            .dialog_lines()
            .iter()
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for needle in ["PgUp", "Esc", "y ", "u ", "c ", "правая кнопка"] {
            assert!(
                body.contains(needle),
                "справка не сказала про {needle:?}:\n{body}"
            );
        }
        let hint = Plane::Processes.steps_hint();
        assert!(
            body.contains(hint),
            "справка обязана перечислить ступени этой плоскости («{hint}»):\n{body}"
        );
        assert!(
            !body.contains(Plane::Cgroup.steps_hint()),
            "справка не обязана врать про ступени чужой плоскости:\n{body}"
        );
        a.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(a.dialog.is_none(), "справка читается и закрывается");
    }

    /// Подпись пути обязана соответствовать удару: «удаляем по пути» имеет право
    /// стоять только над рядом, по которому `c` действительно даёт unlink. Ряд
    /// filesystem'ы и ряд «где мы» называют место — обещать по ним удаление значит
    /// врать ровно так же, как молчать.
    #[test]
    fn test_detail_calls_the_path_by_what_c_actually_does() {
        let stable = du::Stable { dev: 5, ino: 7 };
        for at in [du::Place::Ours, du::Place::Through(4242)] {
            let b = du::Browser::new(at);
            let rows = [
                (
                    view::DuRow::Fs {
                        mountpoint: "/dev/shm".into(),
                    },
                    false,
                ),
                (
                    view::DuRow::Here {
                        path: "/dev/shm/sub".into(),
                    },
                    false,
                ),
                (view::DuRow::Up, false),
                (view::DuRow::Note("…".into()), false),
                (
                    view::DuRow::Dir {
                        inner: "/dev/shm/sub".into(),
                        floor: false,
                        stable,
                    },
                    true,
                ),
                (
                    view::DuRow::File {
                        inner: "/dev/shm/sub/x".into(),
                        stable,
                    },
                    true,
                ),
                (
                    view::DuRow::Leaf {
                        inner: "/dev/shm/link".into(),
                        kind: "символическая ссылка",
                        stable,
                    },
                    true,
                ),
            ];
            for (row, strikes) in rows {
                let body: String = view::du_detail(&b, &row)
                    .iter()
                    .map(|t| t.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !strikes {
                    assert!(
                        !body.contains("удаляем по пути"),
                        "{at:?}: ряд {row:?} обещает unlink, которого `c` по нему не даст:\n{body}"
                    );
                } else if at.carrier().is_some() {
                    assert!(
                        body.contains("удаляем по пути") && body.contains("/proc/4242/root"),
                        "{at:?}: ряд узла обязан назвать путь наружу, по которому пойдёт unlink:\n{body}"
                    );
                }
                if matches!(row, view::DuRow::Here { .. }) {
                    assert!(
                        body.contains("место, где мы"),
                        "{at:?}: ряд «где мы» обязан быть объяснён местом, а не «служебностью»:\n{body}"
                    );
                }
            }
        }
        // Служебный ряд чужого окна: `Enter` по нему обязан оставить человека на
        // списке и назвать сам ряд — «?» вместо имени ничего бы не объяснил.
        let mut a = window_app();
        a.set_tab(1);
        a.sel = 0;
        a.du_enter();
        assert!(
            a.status.contains("входить некуда") && a.du_shown().is_some_and(|b| b.on_fs_list()),
            "спуск по строке-предупреждению не уводит в дерево: {}",
            a.status
        );
        // Выше дерева — список filesystem'ов, а не выдуманный путь: «наверх: /»
        // отправляет искать корень не той filesystem'ы.
        a.du_shown_mut()
            .expect("обходчик на экране")
            .enter("/dev/shm");
        a.du_leave();
        assert!(
            a.status.contains("список filesystem'ов"),
            "подъём из корня дерева обязан назвать список, а не путь: {}",
            a.status
        );
    }

    /// Ничего не прочитано — не «0»: недоступная точка и PSS без значения
    /// остаются названными, иначе дыра выглядит как ноль.
    #[test]
    fn test_window_keeps_holes_visible_and_closes_over_a_dead_domain() {
        let mut a = window_app();
        a.set_tab(1);
        let body: String = row_lines(&a.grid(), 100).join("");
        // Вкладка tmpfs — браузер: список filesystem'ов домена снят через его
        // `/proc/<pid>/root` и здесь не читается. «Пустого» списка быть не может:
        // пустой без причины читается как «в RAM ничего нет».
        assert!(
            body.contains("tmpfs внутри домена"),
            "чужое дерево обязано быть названо чужим:\n{body}"
        );
        assert!(
            body.contains("не прочитан") || body.contains("EACCES"),
            "недоступный список обязан кричать, а не молчать:\n{body}"
        );
        assert!(
            a.du_rows().is_some() && a.selectable() >= 2,
            "ряды дерева и они же под курсором: {}",
            a.selectable()
        );
        a.set_tab(0);
        a.sel = 1;
        let detail = a
            .detail_lines()
            .iter()
            .map(|l| l.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            detail.contains("PSS не измерен"),
            "отсутствующий PSS назван, а не обнулён:\n{detail}"
        );

        // Домен умер: окно закрывается с причиной, а не висит с устаревшим снимком.
        let mut dead = window_app();
        dead.snap.namespaces.domains.clear();
        dead.refresh().expect("снимок обязан сняться");
        assert!(dead.win.is_none(), "мёртвый домен не держит окно");
        assert!(
            dead.status.contains("исчез"),
            "причина закрытия названа: {}",
            dead.status
        );
    }

    /// Живой домен перепробуется, а не выбрасывается: иначе окно мигало бы на
    /// каждом обновлении.
    #[test]
    fn test_window_survives_a_refresh_while_the_leader_lives() {
        let mut a = app();
        a.on_key(KeyCode::Char('4'), KeyModifiers::NONE);
        a.sel = 0;
        a.on_key(KeyCode::Char('e'), KeyModifiers::NONE);
        let leader = a.win.as_ref().expect("окно открыто").leader;
        let tab = a.win.as_ref().unwrap().tab;
        a.refresh().expect("снимок обязан сняться");
        match &a.win {
            Some(w) => {
                assert_eq!(w.leader, leader, "живой домен переживает обновление");
                assert_eq!(w.tab, tab, "вкладка не сбрасывается");
            }
            None => {
                // Допустимо, только если лидер действительно исчез между кадрами.
                assert!(
                    a.status.contains("исчез"),
                    "окно закрыто без причины: {}",
                    a.status
                );
            }
        }
    }
}
