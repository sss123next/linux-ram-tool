> Язык: **русский** | [简体中文](README.zh-CN.md)

# linux-ram-tool

**Полный учёт оперативной памяти в Linux: баланс сходится, а не «должен бы».**

Статус: работает. 19 396 строк Rust, 275 тестов, шесть плоскостей в TUI, JSON для
скриптов, действия с подтверждением, три языка интерфейса.

## Установка

```sh
# Через nix (flake) — соберёт и добавит в profile
nix profile add github:sss123next/linux-ram-tool

# Или запустить без установки
nix run github:sss123next/linux-ram-tool
```

Root не нужен. Чего не хватит — названный отказ, а не молчаливый ноль.

## Быстрый старт

```console
$ linux-ram-tool              # TUI
$ linux-ram-tool --json       # снимок для скриптов
$ linux-ram-tool --act stop:4242             # dry-run: показать намерение
$ linux-ram-tool --act stop:4242 --apply     # исполнить
$ linux-ram-tool --refresh manual            # TUI без автообновления, только по r
```

## Зачем

Инструменты вроде `free` и `htop` врут не со зла — они показывают разрез вместо суммы:

| Что обычно видно | Что на самом деле |
|---|---|
| `free`: `buff/cache` = >70 % RAM | реально сбрасываемо <10 % — остальное `Shmem` (tmpfs, memfd), который не сбрасывается никогда |
| «unaccounted 30 GiB — тайна ядра» | неверная модель: считать надо всю `Cached` целиком, а не вычитать `Shmem` дважды |
| `0` там, где чтения не было | `?` вместо нуля, причина рядом |
| процессы = вся память | tmpfs, shmem, memfd держит ядро, а не PID; в cgroup с `cgroup.procs = 0` живут процессы без `/proc` |

Тождество, выведенное из `fs/proc/meminfo.c`, делает проверку возможной:

```
MemTotal − MemFree = AnonPages + Cached + Buffers
                   + Slab + PageTables + SecPageTables + KernelStack + Percpu + VmallocUsed
                   + Hugetlb + Unaccepted + Zswap + GPUActive + GPUReclaim
                   + Balloon + HardwareCorrupted + Bounce
                   + unaccounted
```

`Cached` уже включает `Shmem` — отдельным слагаемым его добавлять нельзя.
`Mapped`, `Dirty`, `Mlocked`, `Unevictable`, `*HugePages` — пересекающиеся срезы,
показываются отдельно.

## Возможности

### Баланс и реестр

Шесть независимых источников: процессы (`/proc` + `smaps_rollup` → PSS), cgroup
(`memory.current` / `memory.stat`), tmpfs/shmem/SysV, ядро (slab, page tables,
zswap, hugepages, Zspages/zram), PSI, namespaces. Итог — одна строка:
`used = посчитано + НЕ УЧТЕНО`. Второй член печатается числом, а не исчезает при
нуле. Отсутствие измерения («?») отделено от измеренного нуля.

### Процессы

Список сортируется по «держит» — `Pss + VmSwap` (что процесс реально занимает
плюс что уже выгружено в swap). Нечитаемые процессы (чужие, зомби) в порядок не
входят — они собраны в строку «не читаемо: N (rootless?)» с причиной, а не с
нулём PSS.

### Cgroup

Два вида: плоский список по убыванию «своего» (`own` — аддитивная мера, своя
память узла без детей) или дерево со свёртками. Ряд без `memory.current` —
не делегирован или корень — стоит не с нулём, а с причиной. «Слепые зоны»:
cgroup, чей путь в нашем namespace не читается или удалён, — память посчитана,
адресат потерян, помечен как `?`.

### Namespaces

Память процессов в чужих pid-namespace видна через `cgroup.procs` (там ядро
пишет нули вместо PID), а содержимое — через `/proc/<лидер>/mountinfo` и
`/proc/<лидер>/root/<путь>`. `e` открывает окно домена: его процессы и его
tmpfs; общий суперблок (один tmpfs в нескольких доменах) помечается `⧉` и
учитывается один раз.

### Действия

Dry-run по умолчанию. `d` переключает боевой режим. `c` → `y` — взвести и
исполнить. `u` снимает взведение, `z` откатывает обратимое. Любая посторонняя
клавиша снимает взведение — собранное «сейчас убью» не переживает случайное
нажатие.

Мягкие ступени (все — через `pidfd`, а не по номеру pid):
- процессы: `SIGSTOP`/`SIGCONT`, `madvise` (MADV_COLD), вытеснение (MADV_PAGEOUT)
- cgroup: freeze/thaw, `memory.high`, `memory.reclaim`, `cgroup.kill`

### Прочее

- Темы и язык: `t` / `l` (три палитры, три языка, `--json` не локализуется)
- Мышь: включена по умолчанию, ничего не исполняет — только выбирает, листает,
  открывает меню правой кнопкой. `--no-mouse` оставляет мышь терминалу.
- `--refresh СЕК` (10 с по умолчанию, `manual` — только по `r`)
- `--journal ФАЙЛ` — лог действий в JSONL
- Дерево tmpfs (в духе ncdu): `Enter` — войти в каталог, `c` → `y` — удалить,
  `Backspace` / `h` — наверх
- Возможности проверяются пробой, а не `euid`: право на `process_madvise`, на
  `cgroup.kill`, на `memory.high` проверяется попробовать

## Клавиши

| Клавиша | Действие |
|---|---|
| `1`–`6`, `Tab` | плоскости: баланс · процессы · cgroup · namespaces · tmpfs+shm · возможности |
| `j`/`k`, `↑`/`↓`, `g`/`G`, `Home`/`End` | навигация |
| `PgUp`/`PgDn` | страница |
| `?` | карта клавиш этой плоскости |
| `i` / `Enter` | подробности / войти (tmpfs) |
| `e` (namespaces) | окно домена (процессы + tmpfs внутри) |
| `Esc` | назад |
| `r` | обновить снимок |
| `d` | dry‑run ↔ боевой |
| `c` → `y` | взвести → исполнить |
| `u` / `z` | снять / откатить |
| `s`/`m`/`p` (процессы) | SIGSTOP / madvise / pageout |
| `f`/`h`/`x` (cgroup) | freeze / memory.high / reclaim |
| `v`/`o` (cgroup) | плоский ↔ дерево / свернуть |
| `t` / `l` | палитра / язык |
| `q`, `Ctrl+C` | выход |

## Тесты

```sh
nix develop --command cargo test    # 275 тестов, зелёный без root и без сети
cargo clippy --all-targets -D warnings
cargo fmt --check
```

## Документация

| Документ | О чём |
|---|---|
| [docs/PLAN.md](docs/PLAN.md) | архитектура, идентичность баланса, правила учёта, механика очистки |
| [research/upstream-analysis.md](research/upstream-analysis.md) | численные рекурсии на живом хосте и документация ядра |
| [research/kernel/](research/kernel/) | первоисточники: meminfo.c, cgroup-v2, tmpfs, psi, zswap |
| [po/README.md](po/README.md) | локализация: как долить перевод |

## Лицензия

GNU General Public License v3.0. См. [`LICENSE`](LICENSE).
