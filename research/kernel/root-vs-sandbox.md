# Root, namespaces и что из рычагов действительно существует

Сверка с `~/git/kernel` (**7.3.11**, `5e357b17c0c27`) — версия дерева совпадает с живым
`uname -r` (`7.3.11`), поэтому документация и исходник ниже описывают ровно то ядро, на
котором мы запускаемся. Все «измерено» ниже сняты живьём на этом хосте.

## 1. Мы работаем изнутри ограниченного namespace — и это меняет вывод

Замеры текущей оболочки:

| что | значение | как проверено |
|---|---|---|
| `id -u` / `id -Gn` | `0` / `root nogroup` | `id` |
| `uid_map` | `0 1000 1` | `/proc/self/uid_map` |
| `CapEff` | `000001ffffffffff` (37 способностей) | `/proc/self/status` |
| `NoNewPrivs` | `1` | `/proc/self/status` |
| наш cgroup | `0::/` — корень **своего** cgroup namespace | `/proc/self/cgroup` |
| монт. `/proc` | `rw,nosuid,nodev,noexec` | `/proc/mounts` |
| `/sys/fs/cgroup` | `ro,...,nsdelegate,memory_recursiveprot,memory_hugetlb_accounting` | `findmnt` |
| записываемый заглоток | `/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/tool-sandbox` (`rw`) | `findmnt -t cgroup2` |

`uid_map 0 1000 1` означает, что наш «root» — это наружный uid 1000, и все способности
действуют **только внутри нашего user namespace**. Ядро и спрашивает не «root ли ты», а
«есть ли у тебя способность в нужном namespace»:

```c
/* kernel/ptrace.c:286-291 */
static bool ptrace_has_cap(struct user_namespace *ns, unsigned int mode)
{
        if (mode & PTRACE_MODE_NOAUDIT)
                return ns_capable_noaudit(ns, CAP_SYS_PTRACE);
        return ns_capable(ns, CAP_SYS_PTRACE);
}
```

Отсюда правило для интерфейса: **`root` — не булев флаг, а пару «способность × namespace»
надо пробовать на месте**. Инструмент обязан различать три состояния, а не два:

1. `rootless` — обычный пользователь;
2. `root-in-userns` — то, где мы сейчас: uid 0, способности есть, но только над своими
   процессами и своим cgroup-поддеревом;
3. `real root` — init user namespace: видны чужие namespaces, `/proc/kpage*`, debugfs,
   глобальные `vm.*`.

Рендерить «root ⇒ всё можно» — значит врать во втором состоянии, что мы и делали.

## 2. Данные, которые я раньше трактовал неверно

### 2a. `NsBlind::Denied` был навешан на зомби

Живой замер (от нашего «root»): из 39 процессов 32 не отдали `readlink /proc/PID/ns/*`,
и **все** они в состоянии `Z`. У зомби в каталоге `ns` остаются только две ссылки:

```
$ ls -la /proc/18611/ns
lrwxrwxrwx 1 root root 0 ... pid  -> pid:[4026534323]
lrwxrwxrwx 1 root root 0 ... user -> user:[4026534322]
# остальные 8 типов: rc=1
$ head -1 /proc/18611/smaps_rollup
head: невозможно открыть '...': Нет такого процесса        /* ESRCH */
```

Порядок смерти в ядре это объясняет буквально:

```c
/* kernel/exit.c */
974:            exit_mm();                  /* mm уже не будет: smaps → ESRCH */
984:            exit_files(tsk);
986:            exit_nsproxy_namespaces(tsk); /* nsproxy отпущен: ns → ENOENT */
```

А коды ошибок nsfs **различимы**, вопреки моему прошлому выводу:

```c
/* fs/proc/namespaces.c */
53:     if (!task) return ERR_PTR(-EACCES);          /* задача исчезла внутри вызова */
63:     if (!ptrace_may_access(task, PTRACE_MODE_READ_FSCREDS)) ... error = -EACCES;
121/137/170:                                     /* namespace у задачи уже отпущен → -ENOENT */
```

То есть `EACCES`/`EPERM` = **права** (или гонка внутри вызова), `ENOENT` = процесс жив
на столько, что каталог виден, но **этот namespace уже освобождён**. Наш код выводил
причину по признаку «существует ли `/proc/PID`» — для зомби он существует, отсюда
ложное «нет доступа» на 30 с лишним процессов. Память при этом у зомби **уже освобождена**
(`exit_mm()` отработал), так что «не измерено» рядом с ним — ложная тревога: это честный
ноль, а не дыра.

### 2b. 998 нулей в `cgroup.procs` — это `pid_vnr`, а неour баг

```c
/* kernel/cgroup/cgroup.c:5460 */
seq_printf(s, "%d\n", task_pid_vnr(v));
```

`pid_vnr` возвращает 0, если pid невидим в нашем pid namespace. Мы правы, показывая их
отдельным счётом (`invisible_in_cgroups`), но подписывать их «процессы» нельзя — это
**неадресуемые** записи.

### 2c. `kernel` в `memory.stat` пересекается со `slab`, а не добавляется

Полный легальный алфавит `memory.stat` — таблица `memory_stats[]`
(`mm/memcontrol.c:1598-1655+`), где `{ "kernel", MEMCG_KMEM }` (:1607). `memory.current` —
это вообще другой счётчик:

```c
/* mm/memcontrol.c:4729-4735 */
return (u64)page_counter_read(&memcg->memory) * PAGE_SIZE;
```

Арифметика живого cgroup (`…/tool-sandbox`):

```
anon 2 089 873 408 + file 9 175 425 024 + slab 5 687 636 984 = 16 952 935 416
memory.current                                               = 16 970 063 872
kernel 5 701 926 912  −  slab 5 687 636 984                  =     14 289 928
kernel_stack+pagetables+sec_pagetables+percpu+vmalloc        =     13 053_952
```

`kernel` ⊃ `slab`: прибавить строку `kernel` к сумме, где уже лежит `slab`, означало бы
двойной счёт в **5.7 GiB** на этом хосте. Инкремент сверх slab — всего ~14 MiB, и он уже
внутри `memory.current`. Вывод: `kernel` показывать можно, суммировать со `slab` нельзя.

### 2d. hugetlb — единственный незакрытый риск двойного счёта

`Hugetlb` у нас входит в `BALANCE_FIELDS` как **слагаемое** `MemTotal − MemFree`. При
пуле, зарезервированном на загрузке, страницы вынуты из-под управления buddy и в
`MemTotal` не входят — тогда слагаемое верно. При резервировании в рантайме страницы
уходят из `MemFree`, то есть уже сидят в `MemTotal − MemFree` — тогда это двойной счёт.
Разрешить экспериментом «`nr_hugepages` N → посмотреть на `MemTotal`/`MemFree`» здесь
нельзя: `/proc/sys/vm/nr_hugepages` у нас **только на чтение**. Это тест уровня
`real root`, помечен как открытый риск.

Смежное: `memory.stat` показывает строку `hugetlb` только при монтировании с
`memory_hugetlb_accounting` (`Documentation/admin-guide/cgroup-v2.rst:1810-1813`) — у нас
этот опцион есть, строка есть (`hugetlb 0`), а hugetlb-контроллер в поддереве не
подключён (`nr_subsys_hugetlb 0`).

## 3. Что открывается настоящему root (и чего здесь нет)

Проверено живьём в этой оболочке:

| интерфейс | здесь | настоящий root | зачем нам |
|---|---|---|---|
| `readlink /proc/PID/ns/*` | только свои (`ptrace_may_access`, `fs/proc/namespaces.c:63`) | все живые | домены изоляции без слепых зон |
| `/proc/PID/smaps_rollup` | только свои | все живые | PSS без `unmeasured` |
| `/proc/kpagecount`/`kpageflags`/**`kpagecgroup`** | нет (`nobody:nogroup`, `-r--------`; `fs/proc/page.c:285` — `S_IRUSR`) | да | **обратная карта страница → memcg**: единственный способ атрибутировать байты, которых нет ни в одном `smaps` |
| `/proc/PID/pagemap` с PFN | PFN обнулён без `CAP_SYS_ADMIN` | да | то же, с точностью до процесса |
| `/proc/slabinfo` | **отсутствует** вовсе | да | кто именно в ядре съел `Slab` (у нас 10.1 GiB) |
| `/proc/vmallocinfo` | `-r-------- nobody` | да | резервы драйверов |
| debugfs: `page_owner`, `dma_buf/bufinfo`, `zswap` | не примонтирован | да | стек-трейсы аллокатора, GPU/dma-buf (наш извечный unaccounted) |
| `/proc/sys/vm/*` (`drop_caches`, `compact_memory`, `nr_hugepages`) | только чтение | запись | глобальные рычаги |
| `/sys/fs/cgroup/**` | `ro`, кроме одного заглотка | всё | `memory.high`, `memory.reclaim`, `cgroup.kill` |

## 4. Что доступно и здесь — а мы не используем

Самое обидное: **поверхность управления у нас под рукой**, и прошлый вывод
«cgroup read-only, мягкие ступени не проверить живьём» был неверен. В
`…/user@1000.service/tool-sandbox` (rw, `cgroup.subtree_control` = `cpuset cpu io memory
pids`, дети создаваемы):

```
memory.high      -rw-r--r--   memory.reclaim   --w-------   cgroup.kill   --w-------
memory.low       -rw-r--r--   cgroup.freeze    -rw-r--r--   cgroup.procs  -rw-r--r--
```

Рычаги, которые работают и в `rootless` против своих процессов:

1. **`process_madvise` на чужом `mm`.** Разрешённый набор строго ограничен:

   ```c
   /* mm/madvise.c:1584-1596 */
   static bool process_madvise_remote_valid(int behavior)
   {
           switch (behavior) {
           case MADV_COLD: case MADV_PAGEOUT: case MADV_WILLNEED: case MADV_COLLAPSE:
                   return true;
           default: return false;      /* MADV_DONTNEED на чужой памяти — нельзя */
           }
   }
   /* mm/madvise.c:2134-2135 — гейт прав: PTRACE_MODE_READ_FSCREDS */
   /* mm/madvise.c:2160-2163 — второй гейт, и решает он: */
   if (mm != current->mm && !capable(CAP_SYS_NICE)) {
           ret = -EPERM;
   ```

   Это **мягкая ступень до убийства**: вытолкнуть холодное/выгрузить страницы конкретного
   процесса, не убивая его. Именно то, чего не хватало в лестнице очистки.

   **Пункт работает только из начального user namespace — проверено живьём (§6).**
   Право считается через `capable()`, а не `ns_capable()`: `cap_capable_helper`
   (`security/commoncap.c:68-88`) идёт от целевого namespace вверх и отдаёт `-EPERM`,
   не доходя до нашего. Вложенный root с полным `CapEff = 0x0000_01ff_ffff_ffff` и
   `uid_map = 0 1000 1` получает EPERM на COLD и PAGEOUT одинаково. У сигнала другой
   текст: `kernel/signal.c:3649-3693` считает право `ns_capable()` **по целевому**
   namespace — поэтому сигналы у нас проходят, а мягкая ступень нет. Это разделение и
   лежат в матрице прав отдельными полями (`pidfd_signal`, `madvise_remote`).
2. **`process_mrelease`** (`mm/oom_kill.c:1195`) — освободить память уже помеченного
   процесса, не дожидаясь планировщика. Логичное завершение ступени «убили».
3. **`pidfd_open` + `pidfd_send_signal`** — удар без гонки PID (PID reuse между
   «посмотрели» и «убили» для нас принципиален: dry-run и два нажатия arm теряют смысл,
   если под удар встаёт чужой процесс).
4. **`/proc/PID/fd` с суффиксом ` (deleted)`** и `map_files` (`fs/proc/base.c:2369`,
   `:3291` — `S_IRUSR|S_IXUSR`) — shmem/tmpfs, который держат **уже удалённые** файлы. У
   нас `Shmem 8.1 GiB`, и часть этого — файлы, которых «нет».
5. **`/proc/PID/root`** — доступ к tmpfs чужого mount namespace без `setns` (то, на чём
   должен строиться план «удалить файл в tmpfs внутри namespace»).
6. `cgroup.kill` (`kernel/cgroup/cgroup.c:5663`, docs:1051) — атомарное убийство
   **всего** домена разом; `cgroup.freeze` (:4305, docs:1025) — остановить, не убивая;
   `memory.reclaim` (docs:1432) — плановое вытеснение из конкретного cgroup.

## 5. Незакрытые вопросы

- hugetlb: слагаемое или пересечение (нужна запись в `nr_hugepages`).
- `memory.swap.current` по cgroup мы не читаем — для «запаса до OOM» это второе
  измерение (`memsw`), сейчас в модели отсутствует.
- Незнакомые поля будущего ядра: парсер `memory.stat` обязан сообщать о незнакомых
  ключах, а не молча их терять (см. §2c — известный алфавит берём из `memory_stats[]`).

## 6. `process_madvise` живьём: что измерено, а не вычитано

Зонда (`/tmp/pm_probe.c`, тот же путь, что и наш код: `pidfd_open` → `iovec` →
`syscall(440)`), запущенная отсюда, из песочницы. Ядро — 7.x, `x86-64`.

| Вызов на чужой `mm` (свой ребёнок) | Ответ |
|---|---|
| `MADV_COLD` | `EPERM` |
| `MADV_PAGEOUT` | `EPERM` |
| `MADV_COLD` через `kill-путь` (`pidfd_send_signal`) | доставка есть |

А на **своём** `mm` через pidfd (`pidfd_self`) — `ok`, обработан весь диапазон. То есть
номер вызова, поведение, формат `iovec` и `flags = 0` верны: отказывает исключительно
гейт `capable(CAP_SYS_NICE)` (§4 п.1). Вывод для нас: мягкая ступень в `rootless`
существует только против **собственного** адресного пространства, и врать про
«работает против своих процессов» мы не будем.

Ловушки, которые зонда вскрыла и которые не читались напрямую:

1. **errno после частичного успеха — мусор.** `vector_madvise` (`mm/madvise.c:2042`)
   заканчивается так:

   ```c
   ret = (total_len - iov_iter_count(iter)) ? : ret;
   ```

   При частичной обработке возвращается **число пройденных байт** (успех, `>= 0`), а
   `errno` остаётся от предыдущего системного вызова. Единственный честный способ
   узнать, почему встал именно следующий адрес, — повторить его **одним** `iovec`:
   один iovec либо проходит целиком, либо падает с настоящей ошибкой.
2. **Одна невозможная строка `maps` отбивает ВЕСЬ пакет.** `import_iovec` проверяет
   все адреса разом через `access_ok`, а `[vsyscall]` (`0xffffffffff600000`) лежит выше
   пользовательского предела — получаем `EFAULT` на весь вызов, и настоящая причина
   (права) не видна вовсе. Отсюда фильтр `kernel_mapping()`: `[vsyscall]`, `[vdso]`,
   `[vvar]`, `[vvar_vclock]`, `[uprobes]`, `[security-inventory]` — страницы ядра, а не
   RAM процесса.
3. **Границы строго постраничные.** `iov` разводится по VMA-диапазону; кривая граница
   даёт `EINVAL` всему вызову (проверено на невыровненной куче — 22). Из `maps` границы
   приходят выровненными, инвариант закреплён тестом.
4. **Соседние VMA не склеивать.** Обход `madvise_walk_vmas` идёт по VMA и обрывается на
   первой дыре (`-ENOMEM`); диапазон через границу (стек + примыкающий `vdso`) топит
   весь пакет вместе со здоровой кучей. Дальность пакета задаёт `UIO_MAXIOV = 1024`
   (`include/uapi/linux/uio.h:46`), а не склейка.
5. **`pidfd_open` смотрит в наш pid namespace** (`find_vpid`, `kernel/pid.c`), то есть
   pid из `/proc` подходит как есть; а `MADV_PAGEOUT` без свопа не выгружает ничего —
   он убирает страницу из активного списка, и ответ «обработано N байт» не означает
   «освобождено N байт».

