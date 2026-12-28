# Анализ upstream-кода и документации ядра (7.3.10)

Дата: 2026-12-29. Код: `vendor/` (в `.gitignore`). Документы ядра: `research/kernel/`.

## Стянутый upstream (что анализировать и зачем)

| Каталог | Что даёт именно нам |
|---|---|
| `memgroups/` | Эталон «реестра»: tmpfs через `statvfs` (включая swap-out часть), RAM гостей ВМ через `RssFile`, zswap с долями на группу, `unaccounted`/`droppable` в футере. Python, один файл, GPL-3 |
| `pmemstat/` | Формула «effective RAM» (zRAM-aware `eTot/eUsed/eAvail`) и колонка `Oth = Tot − Avail − Tmp − ptotal`, разложенная на `OthK` (ядро) и `OthU` (остальное) — то есть гражданский статус неучтённого |
| `memtaskman/` | Раздел «RAM без владельцев»: держатели `/dev/shm/*` и `memfd:` собираются сканом `/proc/<pid>/maps` в пределах бюджета времени (`linux.py:470`); категории путей (`/SYSV`, `/dev/zero`, `(deleted)`) |
| `ghostmem/` | **Тот же стек, что у нас: Rust + eBPF (`src/bpf/ghostmem.bpf.c`)**. Сироты shm/memfd, стеки аллокаций, CUDA pinned, дистанция до OOM. Главный референс по архитектуре |
| `oled/` (`oracle/oled-tools`) | Сводка meminfo + top slab + health checks; `memstate` |
| `htop/`, `procps/` | Референсные парсеры `/proc` (detected memory, cgroup v2) |
| `bottom/`, `cadvisor/` | Готовые решения по отображению cgroup-памяти в TUI и по контейнерной агрегации |
| `smem/` | Классика PSS/USS-группировок |

Проверено: `procmemstats` из старых блогов **не существует** (`api.github.com/.../procmemstats` → 404).

## Документация ядра: что она предписывает нашему реестру

### 1. `fs/proc/meminfo.c` — авторитет по перекрытиям (главный вывод)

```
Cached = NR_FILE_PAGES − total_swapcache_pages − bufferram
```

`NR_FILE_PAGES` **включает shmem**, значит `Cached ⊇ Shmem` — складывать нельзя. Отсюда
единственно корректная «файловая» часть: `file_only = Cached − Shmem`. Именно поэтому на живой
машине `Cached=76.6 GiB`, `Shmem=74.5 GiB`, а настоящей файловой кэша — **2.2 GiB**.

Поля ядра 7.3, отсутствующие в старых утилитах и обязательные для нас: `GPUActive`,
`GPUReclaim`, `Balloon`, `Unaccepted`, `SecPageTables`, `ShadowCallStack`, `HardwareCorrupted`,
`Zswap`/`Zswapped` (пул сжатия — тоже RAM), `CmaTotal`/`CmaFree`.

### 2. `Documentation/filesystems/tmpfs.rst` — откуда берётся слепое пятно

- Весь tmpfs показывается как `Shmem` в meminfo и `Shared` в `free`; счётчики включают SysV shm.
- **Ядро всегда держит внутренний tmpfs-маунт, который не виден вообще**: он обслуживает
  shared anonymous mappings и SYSV shm, и существует независимо от `CONFIG_TMPFS`.
  → `statvfs` по `/proc/mounts` его принципиально не увидит; нужен отдельный учёт (`ipcs`, SysV).
- `size=` — потолок, а не резервация; `noswap` — опция; THP поддерживается.

### 3. `Documentation/admin-guide/cgroup-v2.rst` — почему cgroup и есть ответ про namespaces

- Прямая цитата: учитываются «page cache и anonymous memory», «dentries и inodes»,
  «TCP socket buffers» — «not completely water-tight», то есть покрытие честное, но не полное;
  наш `unaccounted` обязан это учитывать.
- `memory.current` существует **только на не-root cgroups** — на нашей системе у корня его нет,
  и это норма, а не ошибка (у нас 219 узлов с `memory.current`, корень — без).
- `memory.stat`: `anon`, `file` (**включает tmpfs и shared memory**), `shmem`, `kernel`
  (= kernel_stack + pagetables + percpu + vmalloc + slab), `sock`, `vmalloc`, `zswap`,
  `zswapped`, `file_mapped`, `swapcached` (**учитывается и в памяти, и в swap** — не двойной счёт!),
  `anon_thp`/`file_thp`/`shmem_thp`. Порядок записей не гарантирован — читать по ключам.
- Панель управления (этап 6) опирается на: `memory.max` (хард-лимит → OOM внутри cgroup),
  `memory.high` (троттлинг **без** OOM; `O_NONBLOCK` — не тратить CPU админа на reclaim),
  `memory.min`/`memory.low` (защита от reclaim), `memory.events` (счётчики OOM).

## Численная рекурсия на живой машине (128 GiB)

```
used (MemTotal−MemFree) = 126 715 192 KiB  = 120.8 GiB
модель (см. идентичность ниже) = 103 555 276 KiB = 98.8 GiB
unaccounted            =  23 159 916 KiB  =  22.1 GiB

AnonPages=10.0 GiB  Cached=76.9 GiB (внутри Shmem=74.5)  Slab=11.3 GiB
GPUActive=11 MiB  Balloon=0  CmaTotal=0  Unaccepted=0  Hugetlb=0  Zswap=0
```

Выводы, каждое число проверено прогоном:

1. Прежний `unaccounted` в 30 GiB был следствием **неверной модели**, а не тайной ядра: после
   корректного учёта (`Cached` целиком, `Shmem` из него не вычитать дважды) осталось 22.1 GiB.
2. **Шкала вранья `free` измерена:** `buff/cache` = 82.7 GiB, реально сбрасываемо = **8.2 GiB**
   (`file_only` 2.5 + `SReclaimable` 5.7), потому что 74.5 GiB из «кэша» — это `Shmem`,
   который не сбрасывается никогда. Завышение ~10×.
3. Остаток 22.1 GiB лежит **вне всех счётчиков** (ни free, ни page cache, ни anon, ни slab,
   ни kernel-структуры): кандидаты — vfio/driver pinned, резервы firmware. Его обязан показывать
   слой `unaccounted` с подсказкой по источникам (`/proc/vmallocinfo`, `/proc/slabinfo`, dmesg).
4. Кросс-проверка по LRU сходится: `Active(anon)+Inactive(anon)` = 86.5 GiB против
   `AnonPages + Shmem` = 84.5 GiB, расхождение ≈ `Unevictable` 1.9 GiB — модель не противоречит ядру.

## Ограничение доступа, выявленное на практике (важно для root/rootless)

Мы работаем внутри memory-cgroup с `limit 16 GiB` (видно по dmesg: `usage 22914888kB,
limit 16777216kB, failcnt 42745317`), при этом `/proc/meminfo` показывает **общесистемные**
значения. Отдельные авторитетные источники недоступны даже под «root» внутри контейнера:
`/proc/vmallocinfo` и `/proc/slabinfo` вернули пусто. Реестр обязан отличать
«измерение = 0» от «измерение недоступно» — иначе `unaccounted` будет молча съедать дыру.

## Идентичность, которую обязан удовлетворять реестр

`Cached` берётся целиком: по определению из `fs/proc/meminfo.c` он уже включает `Shmem`,
поэтому отдельное слагаемое `Shmem` добавлять **нельзя** (двойной счёт). Показывать `Shmem`
и `file_only = Cached − Shmem` нужно как разрез, а не как слагаемые суммы.

```
MemTotal − MemFree = AnonPages
                   + Cached                # файловый кэш + Shmem (см. meminfo.c)
                   + Buffers
                   + Slab + PageTables + SecPageTables + KernelStack + Percpu + VmallocUsed
                   + Hugetlb + Unaccepted + Zswap(пул)
                   + GPUActive + GPUReclaim + Balloon + HardwareCorrupted + Bounce
                   + unaccounted           # явная строка; driver/firmware pinned
```

Правила: `Mapped`, `Unevictable`, `Mlocked`, `Dirty`, `Writeback`, `FileHugePages`,
`AnonHugePages`, `ShmemHugePages` — **пересекающиеся срезы**, в сумму не входят (показывать
отдельным блоком «срезы»). `SwapCached` живёт в обоих мирах — не складывать с памятью.
`free`-подобный `buff/cache` не использовать нигде как меру «сбрасываемого».
