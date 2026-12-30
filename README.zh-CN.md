> 语言:**简体中文** | [Русский](README.md)

# linux-ram-tool

**用 Rust 编写的 Linux 内存全量记账:收支是对得上的,不是「应该对得上」。**

状态:可用。19 826 行 Rust,276 个测试,TUI 六个平面,JSON 给脚本,动作需确认,
三种界面语言。

## 安装

```sh
# 通过 nix (flake) — 编译并加入 profile
nix profile add github:sss123next/linux-ram-tool

# 或者直接运行
nix run github:sss123next/linux-ram-tool
```

不需要 root。权限不够的东西会以「点名的拒绝」出现,而不是沉默的零。

## 快速开始

```console
$ linux-ram-tool              # TUI
$ linux-ram-tool --json       # 机器可读快照
$ linux-ram-tool --act stop:4242             # dry-run:先展示意图
$ linux-ram-tool --act stop:4242 --apply     # 真正执行
$ linux-ram-tool --refresh manual            # 不自动轮询,数据只来自 r
```

## 为什么

`free` 和 `htop` 不是存心说谎,它们给的是切片,不是总和:

| 平时看到的 | 实际上 |
|---|---|
| `free`: `buff/cache` >70 % RAM | 真正可回收 <10 % — 其余是 `Shmem`(tmpfs、memfd),永不回收 |
| 「30 GiB 无法解释——内核的秘密」 | 模型错了:`Cached` 已含 `Shmem`,不应减两次 |
| 没读到数据的地方显示 `0` | 显示 `?` 和原因,不是零 |
| 进程等于全部内存 | tmpfs/shmem/memfd 由内核持有,不属于 PID |

内核恒等式 (`fs/proc/meminfo.c`):

```
MemTotal − MemFree = AnonPages + Cached + Buffers
                   + Slab + PageTables + SecPageTables + KernelStack + Percpu + VmallocUsed
                   + Hugetlb + Unaccepted + Zswap + GPUActive + GPUReclaim
                   + Balloon + HardwareCorrupted + Bounce
                   + unaccounted
```

`Cached` 已含 `Shmem` — 不可重复计入。`Mapped`、`Dirty`、`Mlocked` 等是
重叠切片,单独展示。

## 功能

### 收支与账本

六个独立数据源:进程 (`/proc` + `smaps_rollup` → PSS)、cgroup
(`memory.current`/`memory.stat`)、tmpfs/shmem/SysV、内核 (slab、页表、
zswap、hugepages、Zspages/zram)、PSI、namespaces。结果是一行:
`已用 = 已核算 + 未核算`。「没测到」(?)与「测到 0」严格区分。

### 进程

默认按「持有」排序: `Pss + VmSwap` (真实占用 + 已换出部分)。不可读进程
(他人、僵尸)不参与排序 — 集中到一行「不可读: N」并写明原因。

### Cgroup

两种视图:平铺列表按「自有」降序 (`own` — 可加性度量, 节点自身内存不含子节点)
或树视图可折叠。无 `memory.current` 的节点 (未委派或根)显示原因而非零。
「盲区」: cgroup 路径在本 namespace 不可读或已删除 — 内存已计入, 地址丢失,
标记为 `?`。

### Namespaces

他人 pid namespace 中的进程通过 `cgroup.procs` (内核写零代替 PID) 可见,
内容通过 `/proc/<leader>/mountinfo` 和 `/proc/<leader>/root/<path>` 读取。
`e` 打开领域窗口: 该领域的进程及其 tmpfs; 共享超级块 (一个 tmpfs 被多个
领域看到) 标记 `⧉` 并只计一次。

### 动作

默认 dry-run。`d` 切换实战模式。`c` → `y` — 上膛并执行。`u` 撤销, `z` 回滚。
任何无关按键解除上膛。软档位:
- 进程: `SIGSTOP`/`SIGCONT`、`madvise` (MADV_COLD)、换出 (MADV_PAGEOUT)
- cgroup: freeze/thaw、`memory.high`、`memory.reclaim`、`cgroup.kill`

### 其他

- 主题与语言: `t` / `l` (三套配色、三种语言, `--json` 永不本地化)
- 鼠标: 默认启用, 不执行动作 — 只选择、翻页、右键菜单。`--no-mouse` 留给终端
- `--refresh 秒` (默认 10, `manual` — 仅 `r` 刷新)
- `--journal 文件` — JSONL 动作日志
- tmpfs 树遍历上限 (仅 TUI): `--du-budget 节点数` — 总共绕多少节点 (默认 200000),
  `--du-depth 深度` — 最多深入几层 (12), `--du-per-dir 每目录条目` — 单个目录列出
  多少条后截断 (2000)。删除走浏览同一预算
- tmpfs 树 (类 ncdu): `Enter` 进入目录, `c` → `y` 删除, `Backspace` / `h` 返回
- 能力靠试探而非 `euid`: `process_madvise`、`cgroup.kill`、`memory.high` 等
  实际尝试确认

## 按键

| 按键 | 动作 |
|---|---|
| `1`–`6`, `Tab` | 平面:收支 · 进程 · cgroup · namespaces · tmpfs+shm · 能力 |
| `j`/`k`, `↑`/`↓`, `g`/`G`, `Home`/`End` | 导航 |
| `PgUp`/`PgDn` | 翻页 |
| `?` | 当前平面按键表 |
| `i` / `Enter` | 详情 / 进入 (tmpfs) |
| `e` (namespaces) | 领域窗口 (进程 + 内部 tmpfs) |
| `Esc` | 返回 |
| `r` | 刷新快照 |
| `d` | dry-run ↔ 实战 |
| `c` → `y` | 上膛 → 执行 |
| `u` / `z` | 撤销 / 回滚 |
| `s`/`m`/`p` (进程) | SIGSTOP / madvise / pageout |
| `f`/`h`/`x` (cgroup) | freeze / memory.high / reclaim |
| `v`/`o` (cgroup) | 平铺 ↔ 树 / 折叠 |
| `t` / `l` | 配色 / 语言 |
| `q`, `Ctrl+C` | 退出 |

## 测试

```sh
nix develop --command cargo test    # 276 测试, 无需 root 和网络
cargo clippy --all-targets -D warnings
cargo fmt --check
```

## 文档

| 文档 | 内容 |
|---|---|
| [docs/PLAN.md](docs/PLAN.md) | 架构、收支恒等式、记账规则、清理机制 |
| [research/upstream-analysis.md](research/upstream-analysis.md) | 真机数值验证与内核文档 |
| [research/kernel/](research/kernel/) | 一手材料: meminfo.c、cgroup-v2、tmpfs、psi、zswap |
| [po/README.md](po/README.md) | 本地化: 如何补充翻译 |

## 许可

GNU General Public License v3.0。见 [`LICENSE`](LICENSE)。
