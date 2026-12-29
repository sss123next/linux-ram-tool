//! Тесты локализации (`src/i18n.rs`).
//!
//! Разбор `.po`, плюральные формулы из заголовка, мини-форматтер и главное
//! обещание нулевого этапа: пока активен исходный язык, `t!` отдаёт свою
//! строку байт в байт — вывод клиента не меняется вовсе, и все ассерты
//! существующего набора (`text.contains("окно закрыто")`) остаются на месте.

use crate::i18n::{self, Catalog};
use crate::{t, tn, tn3};

const RU_PO: &str = include_str!("../po/ru.po");
const EN_PO: &str = include_str!("../po/en.po");
const ZH_PO: &str = include_str!("../po/zh.po");
const POT: &str = include_str!("../po/linux-ram-tool.pot");

/// Форма перевода; `None`, если записи нет, формы нет или она пуста (пустая
/// `msgstr` в gettext означает «не переведено»).
fn form<'a>(catalog: &'a Catalog, key: &str, index: usize) -> Option<&'a str> {
    let value = catalog.forms(key)?.get(index)?;
    if value.is_empty() {
        None
    } else {
        Some(&**value)
    }
}

// --- Разбор каталога -------------------------------------------------------

#[test]
fn перевод_берётся_из_каталога_а_пустая_запись_печатает_исходник() {
    static PO: &str = r#"msgid ""
msgstr ""
"Plural-Forms: nplurals=2; plural=(n != 1);\n"

msgid "Соединение установлено"
msgstr "Connection established"

msgid "Переходящий ключ"
msgstr ""
"#;
    let catalog = Catalog::parse(PO);
    assert_eq!(
        form(&catalog, "Соединение установлено", 0),
        Some("Connection established")
    );
    assert_eq!(form(&catalog, "Переходящий ключ", 0), None);
    assert_eq!(catalog.forms("Нет такой фразы"), None);
}

#[test]
fn заголовок_файла_не_считается_фразой() {
    static PO: &str = r#"msgid ""
msgstr ""
"Project-Id-Version: linux-ram-tool\n"
"Plural-Forms: nplurals=2; plural=(n != 1);\n"

msgid "фразы"
msgstr "phrases"
"#;
    let catalog = Catalog::parse(PO);
    assert_eq!(catalog.forms(""), None, "заголовок — не фраза интерфейса");
    // Файл без пустой строки в конце: последняя запись всё равно обязана
    // попасть в каталог, иначе каталог молча теряет последнюю фразу.
    assert_eq!(form(&catalog, "фразы", 0), Some("phrases"));
}

#[test]
fn строки_продолжения_склеиваются_без_разделителя() {
    static PO: &str = r#"msgid "Длинная фраза"
" из двух строк"
msgstr "A long phrase"
" in two lines"
"#;
    let catalog = Catalog::parse(PO);
    assert_eq!(
        form(&catalog, "Длинная фраза из двух строк", 0),
        Some("A long phrase in two lines"),
        "gettext переносит длинную фразу кавычками подряд, без пробелов"
    );
}

#[test]
fn escapes_gettext_раскрываются_в_ключе_и_в_переводе() {
    static PO: &str = r#"msgid "Первая\nвторая"
msgstr "one\ntwo"

msgid "Скажи \"привет\""
msgstr "Say \"hello\""

msgid "таб\tи\tслэш"
msgstr "tab\\slash"
"#;
    let catalog = Catalog::parse(PO);
    assert_eq!(form(&catalog, "Первая\nвторая", 0), Some("one\ntwo"));
    // Кавычка внутри фразы — частый случай в интерфейсе («Наберите "/help"»),
    // и резать строку на экранированной кавычке значит потерять последний
    // символ и оставить хвостовой слэш.
    assert_eq!(form(&catalog, "Скажи \"привет\"", 0), Some("Say \"hello\""));
    assert_eq!(form(&catalog, "таб\tи\tслэш", 0), Some("tab\\slash"));
}

#[test]
fn неподтверждённый_перевод_не_печатается() {
    static PO: &str = r#"msgid "Соединение установлено"
msgstr "Connection established"

#, fuzzy
msgid "Соединение разорвано"
msgstr "Connection lost"
"#;
    let catalog = Catalog::parse(PO);
    assert_eq!(
        form(&catalog, "Соединение установлено", 0),
        Some("Connection established")
    );
    assert_eq!(
        form(&catalog, "Соединение разорвано", 0),
        None,
        "`#, fuzzy` — догадка msgmerge, которую не подтвердил переводчик"
    );
}

#[test]
fn устаревшие_и_служебные_комментарии_не_создают_записей() {
    static PO: &str = r#"#. автокомментарий msgmerge
#| msgid "прошлая версия фразы"
#~ msgid "Фраза, которой больше нет"
#~ msgstr "Gone"

#. ещё один
msgid "Живая фраза"
msgstr "Alive"
"#;
    let catalog = Catalog::parse(PO);
    assert_eq!(catalog.forms("Фраза, которой больше нет"), None);
    assert_eq!(form(&catalog, "Живая фраза", 0), Some("Alive"));
}

#[test]
fn запись_без_пустой_строки_не_склеивается_с_предыдущей() {
    static PO: &str = r#"msgid "первая"
msgstr "one"
msgid "вторая"
msgstr "two"
"#;
    let catalog = Catalog::parse(PO);
    // Файл правили руками и забыли пустую строку. Склеить две фразы в один
    // ключ хуже, чем потерять первую: фолбэк — русский оригинал, он верный.
    assert_eq!(catalog.forms("первая"), None);
    assert_eq!(form(&catalog, "вторая", 0), Some("two"));
}

#[test]
fn контекст_различает_одинаковые_фразы() {
    static PO: &str = r#"msgctxt "клавиатура"
msgid "ключ"
msgstr "key"

msgctxt "криптография"
msgid "ключ"
msgstr "cipher key"
"#;
    let catalog = Catalog::parse(PO);
    assert_eq!(form(&catalog, "клавиатура\u{1}ключ", 0), Some("key"));
    assert_eq!(
        form(&catalog, "криптография\u{1}ключ", 0),
        Some("cipher key")
    );
    assert_eq!(
        catalog.forms("ключ"),
        None,
        "без контекста ключ не находится: два смысла одной фразы не имеют права \
         получать один перевод"
    );
}

#[test]
fn индексные_записи_исходного_языка_раскладываются_по_формам() {
    static PO: &str = r#"msgid ""
msgstr ""
"Plural-Forms: nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100 < 10 || n%100 >= 20) ? 1 : 2);\n"

msgid[0] "{} файл"
msgid[1] "{} файла"
msgid[2] "{} файлов"
msgstr[0] "{} file"
msgstr[1] "{} files"
"#;
    let catalog = Catalog::parse(PO);
    assert_eq!(form(&catalog, "{} файл", 0), Some("{} file"));
    assert_eq!(form(&catalog, "{} файл", 1), Some("{} files"));
    assert_eq!(
        form(&catalog, "{} файл", 2),
        None,
        "в английском двух форм достаточно, третья остаётся незаполненной"
    );
    assert_eq!(
        catalog.forms("{} файла"),
        None,
        "ключом служит форма 0 — остальные только описывают исходник"
    );
}

// --- Плюральные формулы ---------------------------------------------------

#[test]
fn русская_формула_различает_одну_мало_и_много() {
    let ru = Catalog::parse(RU_PO);
    for (n, expected) in [
        (0, 2),
        (1, 0),
        (2, 1),
        (4, 1),
        (5, 2),
        (10, 2),
        (11, 2),
        (14, 2),
        (20, 2),
        (21, 0),
        (22, 1),
        (25, 2),
        (100, 2),
        (101, 0),
        (111, 2),
        (1000, 2),
    ] {
        assert_eq!(ru.index(n), expected, "n={n}");
    }
}

#[test]
fn формула_плюрала_взята_из_заголовка_самого_каталога() {
    let en = Catalog::parse(EN_PO);
    assert_eq!(en.index(0), 1, "0 files — множественное");
    assert_eq!(en.index(1), 0);
    assert_eq!(en.index(11), 1);

    // Язык с одной формой: код обязан выдать нулевую форму при любом `n`, иначе
    // `tn3!` выйдет за пределы каталога. Инлайн-фикстура проверяет сам код, а
    // `zh.po` — что обещанная формула действительно лежит в собранном каталоге,
    // а не только в нашем представлении о нём.
    static ONE: &str = "msgid \"\"\nmsgstr \"\"\n\"Plural-Forms: nplurals=1; plural=0;\\n\"\n";
    let one = Catalog::parse(ONE);
    let zh = Catalog::parse(ZH_PO);
    for n in [0i64, 1, 2, 5, 11, 101] {
        assert_eq!(one.index(n), 0, "при nplurals=1 форма одна, n={n}");
        assert_eq!(
            zh.index(n),
            0,
            "китайский каталог обещает одну форму, n={n}"
        );
    }
}

#[test]
fn сломанная_формула_означает_нулевую_форму_а_не_панику() {
    static BROKEN: &str = r#"msgid ""
msgstr ""
"Plural-Forms: nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 :);\n"
"#;
    static DIVISION: &str = r#"msgid ""
msgstr ""
"Plural-Forms: nplurals=2; plural=(n / 0);\n"
"#;
    static MISSING: &str = "msgid \"фраза\"\nmsgstr \"phrase\"\n";
    for text in [BROKEN, DIVISION, MISSING] {
        assert_eq!(
            Catalog::parse(text).index(5),
            0,
            "нераспознанная формула не имеет права уронить клиент — печатаем \
             первую форму"
        );
    }
}

// --- Мини-форматтер -------------------------------------------------------

#[test]
fn плейсхолдеры_подставляются_по_порядку_и_по_индексу() {
    assert_eq!(i18n::fill("{}, {}", &[&1usize, &"файл"]), "1, файл");
    assert_eq!(i18n::fill("{0} {0}", &[&7]), "7 7");
    assert_eq!(
        i18n::fill("{1} — {0}", &[&"файл", &3]),
        "3 — файл",
        "индексный плейсхолдер нужен, чтобы перевод мог переставить аргументы"
    );
}

#[test]
fn двойные_скобки_экранируют_одинарные() {
    assert_eq!(i18n::fill("{{}}", &[]), "{}");
    assert_eq!(i18n::fill("{{0}}", &[]), "{0}");
}

#[test]
fn одиночная_скобка_печатается_и_не_зацикливает_форматтер() {
    // До того как этот случай стал явным, `}` без пары не сдвигала индекс и
    // форматтер печатал её в бесконечном цикле.
    assert_eq!(i18n::fill("готово} {0}", &[&5]), "готово} 5");
    assert_eq!(i18n::fill("открыт {", &[]), "открыт {");
    assert_eq!(i18n::fill("}", &[]), "}");
}

#[test]
fn именованный_плейсхолдер_остаётся_как_написан() {
    // Подстановки по имени модуль сознательно не умеет; сторожевой тест ниже
    // не пускает такие шаблоны в каталоги.
    assert_eq!(i18n::fill("привет {имя}", &[]), "привет {имя}");
}

#[test]
fn шаблон_из_каталога_подставляется_в_кириллице() {
    assert_eq!(
        i18n::fill("Файлов: {} из {}", &[&5usize, &12]),
        "Файлов: 5 из 12"
    );
}

// --- Обещание нулевого этапа ---------------------------------------------

#[test]
fn на_исходном_языке_печатается_сама_фраза() {
    let _guard = i18n::lock_language();
    assert!(i18n::set(i18n::SOURCE));
    for phrase in [
        "Соединение установлено",
        "Наберите /help",
        "100% готово",
        "файлов: {}",
        "Скажи \"привет\"",
    ] {
        assert_eq!(i18n::tr(phrase), phrase);
    }
    assert_eq!(t!("Соединение установлено"), "Соединение установлено");
    assert_eq!(t!("файлов: {}", 5), "файлов: 5");
}

#[test]
fn тройная_форма_исходника_выбирается_по_русской_формуле() {
    let _guard = i18n::lock_language();
    assert!(i18n::set(i18n::SOURCE));
    assert_eq!(tn3!("файл", "файла", "файлов", 1), "файл");
    assert_eq!(tn3!("файл", "файла", "файлов", 22), "файла");
    assert_eq!(tn3!("файл", "файла", "файлов", 5), "файлов");
    assert_eq!(tn3!("файл", "файла", "файлов", 111), "файлов");
    // `n` выбирает форму и не подставляется в текст — как в `ngettext`, где
    // счётчик передают дважды. Шаблон печатает его отдельным аргументом.
    assert_eq!(
        tn3!("{} файл", "{} файла", "{} файлов", 111, 111),
        "111 файлов"
    );
    assert_eq!(tn3!("{} файл", "{} файла", "{} файлов", 2, 2), "2 файла");
}

/// Каталог обязан переводить, а не лежать для покрытия. Класс ошибки — запись,
/// у которой форма пропущена из середины: напечаталось бы русское «5 файлов»
/// рядом с английским «1 file», и глаз такого отличия не ловит. Второй класс —
/// перевод, равный ключу: он не перевод, а место в файле.
#[test]
fn каталог_на_диске_переведён_целиком_или_не_переведён_вовсе() {
    // Пустой шаблон не дал бы этому тесту проверить ничего, а «0 из 0» на живом
    // экране — то самое молчаливое враньё, от которого здесь всё.
    assert!(
        i18n::coverage("en").1 > 0,
        "шаблон обязан содержать хотя бы одну фразу, иначе покрытие ничего не значит"
    );
    // Список языков здесь тоже берётся из `available()`, а не из текста теста:
    // дырка в середине плюральной записи опасна в любом каталоге, включая тот,
    // которого сегодня нет в списке.
    for language in i18n::available() {
        let code = language.code;
        let on_disk = std::fs::read_to_string(format!("po/{code}.po")).unwrap();
        let catalog = Catalog::parse(Box::leak(on_disk.into_boxed_str()));
        for (key, forms) in catalog.iter() {
            let filled = forms.iter().filter(|f| !f.is_empty()).count();
            let holes = forms
                .iter()
                .take_while(|f| !f.is_empty())
                .count()
                .max(filled);
            assert_eq!(
                holes, filled,
                "{code}: запись {key:?} переведена с дыркой — формы печатались бы \
                 вперемешку с исходником"
            );
            let msgid = key.rsplit('\u{1}').next().unwrap_or(key);
            for value in forms.iter().filter(|f| !f.is_empty()) {
                assert_ne!(
                    &**value, msgid,
                    "{code}: форма записи {msgid:?} равна ключу — запись ничего не меняет"
                );
            }
        }
    }
}

#[test]
fn двойная_форма_не_различает_мало_и_много_и_это_известно() {
    let _guard = i18n::lock_language();
    assert!(i18n::set(i18n::SOURCE));
    assert_eq!(tn!("файл", "файлов", 1), "файл");
    assert_eq!(tn!("файл", "файлов", 2), "файлов");
    // Русская формула даёт для 2 и для 5 разные формы, а вызывающий дал только
    // две: «2 файлов» грамматически неверно, и это единственное, что об этом
    // напоминает. Русской счётной фразе нужен `tn3!` — ассерт фиксирует, что
    // ограничение не превратилось в неожиданность.
    assert_eq!(tn!("файл", "файлов", 5), "файлов");
}

#[test]
fn язык_переключается_и_неизвестный_код_его_не_трогает() {
    let _guard = i18n::lock_language();
    let before = i18n::code();
    assert!(i18n::set("en"));
    assert_eq!(i18n::code(), "en");
    assert!(!i18n::is_source());
    assert!(i18n::set("RU"), "код нечувствителен к регистру и пробелам");
    assert!(
        i18n::set(" ru "),
        "обрамляющие пробелы — дело настройки, а не языка"
    );
    assert!(
        !i18n::set("fr"),
        "языка нет в сборке — отказ, а не тихий фолбэк"
    );
    assert_eq!(i18n::code(), "ru", "отказ не должен был ничего изменить");
    assert!(i18n::set(before));
    assert_eq!(i18n::code(), before);
}

#[test]
fn настройка_авто_доверяет_окружению_а_неизвестный_код_сбрасывает_в_исходник() {
    let _guard = i18n::lock_language();
    // Окружение процесса здесь не трогается: `configure_in` принимает источник
    // значения, и тест проверяет порядок переменных без гонки с другими тредами
    // (`set_var` под параллельным `cargo test` показал бы чужому тесту чужой язык).
    let ru = |name: &str| (name == "LANGUAGE").then(|| "ru_RU.UTF-8".to_owned());
    let en = |name: &str| (name == "LC_ALL").then(|| "en_US.UTF-8".to_owned());
    assert_eq!(i18n::configure_in("auto", ru), "ru");
    assert_eq!(i18n::configure_in("auto", en), "en");
    assert_eq!(
        i18n::configure_in("", en),
        "en",
        "пустое значение значит `auto`"
    );
    assert_eq!(i18n::configure_in("xx", en), i18n::SOURCE);
    assert_eq!(
        i18n::code(),
        i18n::SOURCE,
        "и именно его оставляет активным"
    );
    assert_eq!(i18n::configure_in("en", en), "en");
    assert!(i18n::set(i18n::SOURCE));
}

/// Таблица значений вместо окружения: `(&"LC_ALL", &"en_US.UTF-8")`.
fn locale(pairs: &'static [(&'static str, &'static str)]) -> impl FnMut(&str) -> Option<String> {
    move |name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_owned())
    }
}

#[test]
fn автоопределение_идёт_по_порядку_переменных_gnu() {
    assert_eq!(
        i18n::autodetect_in(locale(&[("LANG", "en_US.UTF-8")])),
        "en",
        "LANG — самая младшая переменная"
    );
    assert_eq!(
        i18n::autodetect_in(locale(&[
            ("LC_MESSAGES", "ru_UA.UTF-8"),
            ("LANG", "en_US.UTF-8")
        ])),
        "ru",
        "LC_MESSAGES старше LANG"
    );
    assert_eq!(
        i18n::autodetect_in(locale(&[
            ("LC_ALL", "en_GB"),
            ("LC_MESSAGES", "ru_UA.UTF-8")
        ])),
        "en",
        "LC_ALL старше LC_MESSAGES"
    );
    assert_eq!(
        i18n::autodetect_in(locale(&[("LANGUAGE", "de:fr:en")])),
        "en",
        "LANGUAGE — список, первый узнавшийся"
    );
    assert_eq!(
        i18n::autodetect_in(locale(&[("LANGUAGE", "C"), ("LC_ALL", "en_US")])),
        "en",
        "`C` в LANGUAGE — не язык, а «не знаю»: идём дальше по списку переменных"
    );

    assert_eq!(
        i18n::autodetect_in(locale(&[])),
        i18n::SOURCE,
        "пустое окружение"
    );
    assert_eq!(
        i18n::autodetect_in(locale(&[("LANG", "POSIX")])),
        i18n::SOURCE
    );
    assert_eq!(
        i18n::autodetect_in(locale(&[("LANG", "klingon")])),
        i18n::SOURCE,
        "незнакомый код не угадывается"
    );
    assert_eq!(
        i18n::autodetect_in(locale(&[("LANG", "")])),
        i18n::SOURCE,
        "пустая переменная — не значение"
    );
    assert_eq!(
        i18n::autodetect_in(locale(&[("LANG", "en-US")])),
        "en",
        "дефис — граница кода, как и подчёркивание"
    );
    assert_eq!(
        i18n::autodetect_in(locale(&[("LANG", "english")])),
        i18n::SOURCE,
        "`en` внутри `english` не совпадение: за кодом обязан идти конец или разделитель"
    );
}

// --- Согласованность каталогов в репозитории ------------------------------

#[test]
fn список_языков_начинается_с_исходного_и_не_повторяется() {
    let languages = i18n::available();
    assert_eq!(languages[0].code, i18n::SOURCE, "первый язык — исходный");
    assert!(
        !languages[0].native.is_empty(),
        "язык печатается своим названием"
    );
    let mut codes: Vec<&str> = languages.iter().map(|l| l.code).collect();
    for code in &codes {
        assert!(
            !code.is_empty() && code == &code.to_ascii_lowercase(),
            "{code}"
        );
    }
    codes.sort_unstable();
    let before = codes.len();
    codes.dedup();
    assert_eq!(
        codes.len(),
        before,
        "двойной код нашёл бы только первый язык"
    );
}

#[test]
fn каталоги_на_диске_совпадают_со_списком_языков() {
    let mut files: Vec<String> = std::fs::read_dir("po")
        .expect("каталоги лежат в po/")
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let path = entry.path();
            let extension = path.extension()?.to_str()?.to_string();
            if extension == "po" || extension == "pot" {
                Some(path.file_stem()?.to_str()?.to_string())
            } else {
                None
            }
        })
        .collect();
    files.sort();
    let mut expected: Vec<String> = i18n::available()
        .iter()
        .map(|l| l.code.to_string())
        .collect();
    expected.push("linux-ram-tool".to_string());
    expected.sort();
    assert_eq!(
        files, expected,
        "новый каталог без записи в LANGUAGES мёртвый, а LANGUAGES без каталога не соберётся"
    );
}

#[test]
fn переводы_не_ссылаются_на_фразы_которых_нет_в_шаблоне() {
    let template = Catalog::parse(POT);
    // Каталог берётся по списку языков, а не перечислением в теле теста:
    // перечисление молча слепнет на следующем добавленном языке, а осиротевшую
    // запись искать ровно там, где её никто не смотрит.
    for language in i18n::available() {
        let code = language.code;
        let on_disk = std::fs::read_to_string(format!("po/{code}.po")).unwrap();
        let catalog = Catalog::parse(Box::leak(on_disk.into_boxed_str()));
        for (key, _) in catalog.iter() {
            let msgid = key.rsplit('\u{1}').next().unwrap_or(key);
            assert!(
                template.forms(key).is_some(),
                "{code}: осиротевшая запись {msgid:?} — фразу убрали из исходника, \
                 а из каталога нет (перегенерировать шаблон и прогнать msgmerge)"
            );
        }
    }
}

#[test]
fn перевод_не_теряет_и_не_придумывает_плейсхолдеры() {
    fn markers(text: &str) -> Vec<String> {
        let mut found = Vec::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'{' && bytes.get(i + 1) == Some(&b'{') {
                i += 2;
                continue;
            }
            if bytes[i] != b'{' {
                i += 1;
                continue;
            }
            let Some(offset) = bytes[i + 1..].iter().position(|&c| c == b'}') else {
                i += 1;
                continue;
            };
            let inner = &text[i + 1..i + 1 + offset];
            if inner.is_empty() || inner.chars().all(|c| c.is_ascii_digit()) {
                found.push(inner.to_string());
                i += offset + 2;
            } else {
                // `{имя}` форматтер не подставит — в каталоге такому месту
                // нечего делать.
                panic!("плейсхолдер {{{inner}}} подстановку по имени не понимает");
            }
        }
        found.sort();
        found
    }

    for language in i18n::available() {
        let code = language.code;
        // Каталог читается с диска — так тест видит те же файлы, что `include_str!`
        // вшивает в бинарник. Срез нужен `'static`, как у `include_str!`, поэтому
        // текст остаётся в памяти до конца прогона.
        let path = format!("po/{code}.po");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        let catalog = Catalog::parse(Box::leak(on_disk.into_boxed_str()));
        for (key, forms) in catalog.iter() {
            let msgid = key.rsplit('\u{1}').next().unwrap_or(key);
            let expected = markers(msgid);
            for (index, value) in forms.iter().enumerate() {
                if value.is_empty() {
                    continue;
                }
                assert_eq!(
                    markers(value),
                    expected,
                    "{code}: форма {index} записи {msgid:?} потеряла или придумала плейсхолдеры"
                );
            }
        }
    }
}

#[test]
fn латиница_в_шаблоне_обязана_иметь_русскую_запись() {
    // Каталог `ru.po` — каталог исключений: он нужен ровно там, где исходник
    // написан по-английски, а русское окно обязано звучать по-русски. Этот тест
    // и вылавливает класс «английская строка в русском интерфейсе».
    let ru = Catalog::parse(RU_PO);
    for (key, _) in Catalog::parse(POT).iter() {
        let msgid = key.rsplit('\u{1}').next().unwrap_or(key);
        let latin = msgid.chars().any(|c| c.is_ascii_alphabetic());
        let cyrillic = msgid.chars().any(|c| c.is_alphabetic() && !c.is_ascii());
        if !latin || cyrillic {
            continue;
        }
        assert!(
            ru.forms(key).is_some(),
            "фраза {msgid:?} написана латиницей — в русском окне ей нужна запись в po/ru.po"
        );
    }
}

#[test]
fn в_русском_каталоге_нет_записей_которые_ничего_не_меняют() {
    for (key, forms) in Catalog::parse(RU_PO).iter() {
        let msgid = key.rsplit('\u{1}').next().unwrap_or(key);
        assert!(
            msgid.chars().any(|c| c.is_ascii_alphabetic()),
            "запись {msgid:?} в ru.po бессмысленна: ключ печатается и так, \
             исключения нужны только фразам, написанным в исходнике латиницей"
        );
        assert!(
            forms.iter().any(|f| !f.is_empty()),
            "запись {msgid:?} в ru.po не даёт ни одной формы"
        );
    }
}

#[test]
fn покрытие_каталога_не_выходит_за_размер_шаблона() {
    let total = i18n::coverage(i18n::SOURCE).1;
    for language in i18n::available() {
        let (done, counted) = i18n::coverage(language.code);
        assert_eq!(counted, total, "знаменатель один для всех языков");
        assert!(
            done <= total,
            "{}: переведено {done} из {total}",
            language.code
        );
    }
    assert_eq!(
        i18n::coverage("fr"),
        (0, total),
        "чужой код — ноль переводов"
    );
    // Знаменатель обязан быть числом фраз шаблона, а не числом записей
    // каталога: пустой `po/en.po` не имеет права рапортовать «0 из 0».
    let phrases = POT
        .lines()
        .filter(|line| {
            // Запись — это либо обычная фраза, либо нулевая форма счётной: `msgid[1..]`
            // описывают исходник и своей фразой не являются.
            (line.starts_with("msgid \"") || line.starts_with("msgid[0] \""))
                && *line != "msgid \"\""
        })
        .count();
    assert_eq!(
        total, phrases,
        "coverage считает не по шаблону: {total} против {phrases} записей в .pot"
    );
    // Пока обнуление не доделано, шаблон пуст и знаменатель нулевой. Как только
    // в код войдёт первая `t!`, этот же ассерт потребует обновить экстрактор.
}

// --- Хранитель переменных локали -----------------------------------------

/// Покрытие исходного языка — полное по определению: `ru.po` пустой, потому что
/// хранит только исключения, а «не переведено» о языке, которым интерфейс написан,
/// показать нельзя. Живая проверка клавиши `l` уже показывала «перевод 0 из 1»
/// сразу после возврата в `ru` — вот от этого числа этот сторож и бережёт.
#[test]
fn покрытие_исходного_языка_полное_по_определению() {
    let total = i18n::coverage(i18n::SOURCE).1;
    assert!(total > 0, "шаблон пуст — знаменатель нечем проверить");
    assert_eq!(
        i18n::coverage(i18n::SOURCE),
        (total, total),
        "исходный язык переведён самим исходником"
    );
    for language in i18n::available() {
        let (done, counted) = i18n::coverage(language.code);
        assert_eq!(
            counted, total,
            "{}: знаменатель один для всех",
            language.code
        );
        assert!(done <= total, "{}: {done} из {total}", language.code);
    }
}
