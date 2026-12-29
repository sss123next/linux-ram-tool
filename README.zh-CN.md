> 语言:**简体中文** | [Русский](README.md)

# linux-ram-tool

**用 Rust 编写的 Linux 内存全量记账:收支是对得上的,不是「应该对得上」。**

状态:**可用的程序**(2026 年 12 月)。`src/` 中共 19 350 行 Rust,其中
7 307 行是测试;274 个测试(lib 266 个 + 二进制 8 个),
`nix develop --command cargo build` 可以构建。TUI 里六个平面,给脚本用的
`--json`,执行动作的 `--act`,可调的轮询步长 (`--refresh`,到 `manual` —只按按钮刷新),
三种界面语言。

不藏私:这个程序**负责算清楚并提出建议,不负责替你动手**。任何动作都要先上膛
(`c` 打开确认窗口,`y` 执行)或 `--apply`,每一次拒绝都用文字说出理由,而不是沉默。有些东西它
原则上就不知道:别人 pid namespace 里的内存只能以该 cgroup 的 `memory.current`
形式看到——进程名被内核藏了(`cgroup.procs` 里填零);有些数据源即使在容器里以
root 身份读也是空的(`/proc/slabinfo`、`/proc/vmallocinfo`);测试机上 128 GiB 里有
22.1 GiB 落在所有计数器之外——收支表里就单独立一行 `未核算`,而不是抹进相邻几项里
当作「反正 somewhere 这儿」。凡是代码不做的事,要么写在这里,要么在
[docs/PLAN.md](docs/PLAN.md) 里标了出来。

## 为什么

显示「用了多少」的工具并不是存心说谎,它们给的是切片,不是总和。在 128 GiB 真机
(内核 7.3.10)上的实测,见
[research/upstream-analysis.md](research/upstream-analysis.md):

| 平时看到的 | 实测是什么 |
|---|---|
| `free`:`buff/cache` = **82.7 GiB** | 真正可回收的是 **8.2 GiB**(`file_only` 2.5 + `SReclaimable` 5.7):「缓存」里有 74.5 GiB 是 `Shmem`,永远不会被回收。高估约 10 倍 |
| 「30 GiB 无法解释——内核的秘密」 | 是模型算错了:把账算对(`Cached` 整体计入,`Shmem` 不要从中减两次)之后只剩 **22.1 GiB**,而且这 22.1 GiB 是点名的,没被藏起来 |
| 没读到数据的地方显示 `0` | `/proc/slabinfo` 和 `/proc/vmallocinfo` 即使在容器里以 root 也返回空 → 记账必须打印「不可读」,而不是 `0` |
| 进程等于全部内存 | tmpfs/shmem/memfd 由内核持有,不属于任何 PID;`cgroup.procs = 0` 的 cgroup 里住的进程在 `/proc` 里根本不存在 |
| 一个 cgroup 网格就是真相 | `/proc/meminfo` 显示的是全机数值,哪怕你身处限额 16 GiB 的 cgroup(`failcnt` 42 745 317) |

从 `fs/proc/meminfo.c` 推出的恒等式,是唯一让「校验」这件事成为可能的东西:

```
MemTotal − MemFree = AnonPages + Cached + Buffers
                   + Slab + PageTables + SecPageTables + KernelStack + Percpu + VmallocUsed
                   + Hugetlb + Unaccepted + Zswap + GPUActive + GPUReclaim
                   + Balloon + HardwareCorrupted + Bounce
                   + unaccounted
```

`Cached` 整体计入:按内核自己的定义它**已经包含** `Shmem`,所以不能把 `Shmem` 当独立
项再加一遍(重复计数),`file_only = Cached − Shmem` 只能作为切片展示,不是加数。
`Mapped`、`Dirty`、`Mlocked`、`Unevictable`、`*HugePages` 是互相重叠的切片:不进总和,
单独成块并标明「切片」。

## 功能

**账本与收支。** `已用 = 已核算 + 未核算`——第二项是数字,不是零时就不显示。
核对遍历账本所有行;差额是一行输出,不是沉默。「没测到」与「测到 0」是分开的:
缺失的 `memory.current` 带着原因——`Root`(按 cgroup-v2.rst 根上本就没有它)、
`NotDelegated`(父级没把 `memory` 写进 `cgroup.subtree_control`,孩子的内存记在父级账上)、
`Unreadable`(这才是真正的洞)。盲区里 `current` 位置上是 `?`,不是 `0`。

**六个平面。** 标签页就是平面:收支 · 进程 · cgroup · namespaces · tmpfs+shm · 能力。撑起总和
的是四个数据源——进程(`/proc` + `smaps_rollup` → PSS)、cgroup(`memory.current`/`memory.stat`
)、tmpfs/shmem/SysV shm,以及内核(slab、页表、zswap、hugepages)。PSI 与 `MemAvailable` 跟求和
无关:一个度量压力,一个是估算,它们各占独立的行。PSS 是**按可见性切的切片**,不能拿来构造收支的
第二项——这话就写在界面上,免得旁边那个数字看起来像加数。

**盲区点名。** 不可读与已删除的 cgroup、`cgroup.procs = 0`、volatile 挂载点、
「幽灵进程」(内存被持有,进程在 `/proc` 里不存在)——都参与计数,单列成块,并写明
原因。盲区内存已测量、已计入收支:丢的是名字,不是字节。

**进程:按它真正占住的内存排序。** 默认按「持有」排——RAM 里的份额 (`Pss`) 加上内核已换出到
swap 的部分 (`VmSwap`):两者都随进程一同消失。只按 PSS,被换出的进程会显得轻,可内存确实在它
手里;RSS 更不能用来排序——共享页被每个持有者各算一遍。两个加数的归一化方式不同 (`Pss` 把共享页
在持有者之间均分,`VmSwap` 不均分),所以「持有」是上界估计;它自成一列,数字就在旁边的加数里摊开。
不可读的进程没有可测的量:不参与排序——否则零会冒充「最轻的」,把别人的一 GiB 藏到列表中间——
而是单列一行,写明原因。

**cgroup:平铺列表与树。** 默认是平铺列表,按「自有」从大到小——它是唯一可加的度量,
回答的正是「谁占着内存」。不按 `current` 排序:它是跨层级的,排在前面的会是那些自己
什么也没占的父级;没法测量的行不是排到零上,而是带着原因退到队尾。`v` 是树:父先于子,
按 `depth` 缩进,折叠子树时留一行 `⋮ 已折叠 N——它们的「自有」在这里,内存没消失`;
在树之外 `o` 用文字拒绝,而不是沉默。`current` 不能跨层级相加,所以 `合计` 只按「自有」
算,且按**全部**行计算,包含被藏起来的;翻到末尾的画面是满的——`合计`、`?` 的原因和
排序说明不会藏在一串空行后面;视图状态与折叠都进入 `frame_sig`,画面不会各画各的。

**namespace 与进入内部。** 进程的内部编号取自 `NStgid`(从初始 pid namespace 起的
链条),挂载点取自 `/proc/<领导者>/mountinfo`,别人 tmpfs 里的内容通过
`/proc/<领导者>/root/<路径>` 读取。真正的 `setns` 是独立动作:`fork` → 对每个
namespace 逐个 `setns` → `chroot("/")` → `exec`,并配有保证「与 session 共存亡」的
祖先进程。这个平面的行按「持有」= 成员的 PSS + 该领域内 tmpfs 占用的 RAM 排序:
对它 `mountinfo` 里每个唯一的超级块做一次 `statvfs`,不遍历目录(遍历留给 `e`)。
一个 tmpfs 可以被多个领域看到 — 这样的格子标 `⧉`,而合计行里每个超级块只算一次:
实机上按行加总是 121 GiB,而唯一超级块只有 20 GiB。「持有」是下界(标「以上」),
当 tmpfs 没能全部读到;它也永远不是收支的一项 —— shmem 已经算在 PSS 里了。

**距 OOM 余量。** `MemAvailable` + 空闲 swap,`overcommit=2` 时按 `CommitLimit` 设
上限;PSI 只作第二信号,因为 PSI 度量的是压力,不是余量。测不出来时那一行打印
「无法测量」并明确加上 `并非「平静」`——在这里,沉默的「一切正常」被视为说谎。

**升级阶梯。** 软档位是可执行的:`SIGSTOP`/`SIGCONT`、`memory.high`、`madvise`
换出、reclaim、`cgroup.kill`、`kill`。打击的是任务而不是 pid 编号:`pidfd` 咬住任务
本身,所以编号不会「跑掉」,打击也不会落到接管该编号的新进程上。

**动作。** 默认 dry-run,命令行(`--act` 不带 `--apply`)和 TUI(`d` 切换,`c` 打开确认窗口,
`y` 执行,`u` 撤销,`z` 回滚可回滚的一步)都是。任何无关按键都会解除上膛。
返回码为 1 只发生在动作被点名拒绝时;`ESRCH`(「进程已不存在」)不算拒绝,因为期望
状态已经达到。日志用 `--journal 文件`(JSONL)。

**能力靠试探,不看 euid。** 「我们是 root」不是一份计划:对他人 `mm` 执行
`process_madvise`、对 cgroup 执行 `cgroup.kill`、写 `memory.high` 的权利,都是试着
做一遍才知道;没拿到的能力在界面里被点名,而不是伪装成一个按钮。

**配色与语言。** 三种调色板(`t` 或 `--theme`),三种语言(`l` 或 `--lang`);颜色由
懂这行含义的一方决定——色调出自 `view`,而不是旁边那个字符。

**这里没有的东西。** 不是守护进程:没有时间序列、没有图、没有告警——只有快照加
实时刷新,步长 10 秒(`--refresh 秒`)。画面静止时轮询每个间隔翻一倍——10→20→40→60
秒,到此为止:再往下数字就开始悄悄地落后,而悄悄落后的数字比刷新得少的界面更糟。
定时器不会比设定的步长更勤,`0` 不接受(没有停顿地扫 `/proc` 不是「更实时」,是烧
CPU);`--json` 和 `--act` 里根本没有步长——那里只拍一次,所以 `--refresh` 在那里用
文字拒绝,而不是默默不理。还有一个模式:`--refresh manual`——定时器根本没有,不按键就
一次 `/proc` 都不扫,数据只来自 `r`;模式在状态行上有署名,否则躺了一整轮的旧画面
和活画面无法区分。没有配置文件:只有参数和按键,`~/.config` 里什么都不读。第 5 档
(`oom_score_adj`)不做——没有活的 `oom_score_adj_min`,承诺就无法兑现;把进程迁移进
自己的子 cgroup(第 6 档)是有意不实现,尽管在委派出来的子树里这已经可行。动作不
碰盲区:那里根本没有 `cgroup.kill` 这个文件。

## 运行

```sh
# 构建:这里没有系统 cc,一切通过 nix。target 必须住在 /tmp——
# 唯一可写的 disk-backed 挂载点是 noexec(已在 flake.nix 里设定)
nix develop --command cargo build --release
$CARGO_TARGET_DIR/release/linux-ram-tool            # TUI,不要求 root
```

不需要 root:权限不够的东西会以「点名的拒绝」出现,而不是一个沉默的零。

```console
$ linux-ram-tool --json | jq '.balance'      # 机器可读快照(永不本地化)
$ linux-ram-tool --refresh 5                 # TUI:每 5 秒轮询一次(默认 10)
$ linux-ram-tool --refresh manual            # TUI:一次都不自动轮询,数据只来自 r
$ linux-ram-tool --no-mouse                  # 鼠标留给终端(默认是捕获)
$ linux-ram-tool --act stop:4242             # dry-run:先展示意图
$ linux-ram-tool --act stop:4242 --apply     # 真正执行同一件事
$ linux-ram-tool --act high:/sys/fs/cgroup/user.slice:512 --apply
```

拒绝长这样——带着原因的名字,返回码里也不掺假:

```console
$ linux-ram-tool --act stop:1
[dry-run] остановить (SIGSTOP) SIGSTOP 1 → отказ: pid 0/1 — init убивать нельзя
dry-run: ничего не изменено; повторите с --apply
```

## 操作

| 按键 | 动作 |
|---|---|
| `1`–`6`,`Tab` / `Shift+Tab` | 平面:收支 · 进程 · cgroup · namespaces · tmpfs+shm · 能力(在领域窗口里则切换它的标签页) |
| `j` / `k`、`Up` / `Down`、`g` / `G`、`Home` / `End` | 行间移动、到首、到尾 |
| `PgUp` / `PgDn` | 整页翻动(`Home` / `End` 是列表的边界,不是屏幕的) |
| `?` | 当前平面的按键表——居中的窗口,按任意键关闭 |
| `i` / `Enter` | 选中行的详细信息(在 tmpfs 树里 `Enter` 是进入) |
| `Enter` / `Backspace`(`h`)/ `e`(tmpfs) | tmpfs 树:进入目录 · 上一层 · 只重采这棵树 |
| `e`(namespaces) | 领域窗口:该领域的进程与它的寻址 |
| `Esc` | 沿阶梯退一步:树 → 窗口 → 列表;它不退出程序 |
| `r` | 刷新快照(`--refresh manual` 下是唯一途径) |
| `d` | dry-run ↔ 实战模式 |
| `c` → `y` | `c` 打开确认窗口,`y` 才执行;在窗口里 `c` 是被禁止的 |
| `u` | 撤销已上膛的动作 |
| `z` | 回滚最近一步可回滚的操作 |
| `s` / `m` / `p`(进程) | `SIGSTOP`/`SIGCONT`、chill(`madvise`)、换出页面 |
| `f` / `h` / `x`(cgroup) | `freeze`/`thaw`、`memory.high` 上限、reclaim |
| `v` / `o`(cgroup) | 平铺列表按「自有」(默认)↔ 树;`o` 折叠子树——且只在树里 |
| `t` / `l` | 调色板 / 界面语言 |
| `q`、`Ctrl+C` | 退出(两者都会把终端恢复原状);若有上膛之物,窗口会先问 |
| 鼠标 | 滚轮—移动行,单击—选中,双击—进入,右键—本行菜单;`--no-mouse` 把鼠标留给终端 |

**任何无关按键都会解除上膛**——已经攒好的「我现在要杀进程」不该在一次误触之后
还活着。在这张平面上毫无意义的字母会报出自己的名字以及它所属的那一行:`o` 在进程
里用话语拒绝而不是沉默,因为沉默与「做了没说」无法区分。

### 鼠标

鼠标默认开启,而且**什么都不执行**:点击选中一行、翻页、进入目录——仅此而已。
破坏性动作照旧需要 `c`,然后 `y`;右键打开本行菜单,其中活的条目与它的按键行为
完全一致,死条目则带上被拒绝的理由,点击它会把理由完整地说一遍 —— 被截断的理由
读起来像另一个理由。在窗口上滚轮移动的是窗口里的选项,而不是窗口后面的列表:
`›` 永远指着 `Enter` 会启动的那一项。`--no-mouse` 表示根本不捕获鼠标——终端把滚轮
和选字留给自己,程序留在键盘上。

### tmpfs 树

`Enter` 由 tmpfs 行打开一个 ncdu 式的遍历:节点按占用排序,文件显示长度,目录
显示条目数。第一行是「我们在这里」:它把当前目录和整个文件系统的占用并排写出
(对同一块内存的两个独立估计),并且什么都不删它——`c` 在这一行用话语拒绝,而不是
沉默。`Backspace` 或 `h` 往上一层,而树的上面是文件系统列表,不是凭空捏造的 `/`;
`e` 只重采这一棵树;`c` → `y` 删除节点(窗口确认,`y` 才真删)。

遍历器两个入口共用一个:平面 `tmpfs+shm` 的文件系统列表和领域窗口里的「域内的
tmpfs」标签页用的是同一套 `du::Browser`、`view::du_table` 和
`control::du_step`。区别只在路径:第二个入口把它投影到 `/proc/<pid>/root/...`,
并且行上标的「按此路径删除」正是 `c` 要走的那条路,而不是看起来更短的那条。

## 文档

| 文档 | 内容 |
|------|-------|
| [docs/PLAN.md](docs/PLAN.md) | 计划与逐项拆解:收支恒等式、记账规则(§2a)、namespaces ≠ cgroup(§2b)、盲区(§2c)、cgroup 行的顺序与折叠(§2e)、经 `/proc`「进入」namespace(§2f)、清理机制(§4)、升级阶梯 |
| [research/upstream-analysis.md](research/upstream-analysis.md) | 真机上的数值递归,以及内核文档对账本提出的要求 |
| [research/kernel/](research/kernel/) | 一手材料:`meminfo.c`、`cgroup-v2`(内存)、`tmpfs.rst`、`psi.rst`、`zswap.rst`、root-vs-sandbox 分析 |
| [po/README.md](po/README.md) | 如何补翻译,以及目录文件的测试在守什么 |
| [examples/pot-extract.rs](examples/pot-extract.rs) | 短语抽取器(用 `syn` 遍历 AST),同时提供 `--check` 校验 |

## 测试

```sh
CARGO_TARGET_DIR=/tmp/linux-ram-tool-target nix develop --command cargo test
```

**274 个测试,不需要 root、不需要网络也是绿的**(lib 266 个 + 二进制 8 个)——从带
` (deleted)` 后缀的 `/proc/<pid>/cgroup` 解析与树形折叠,到从翻译目录自己的文件头里
取出的复数公式。门禁还包括 `cargo clippy --all-targets -- -D warnings` 与
`cargo fmt --check`。活的 TUI 另外验:二进制在**自己的** tmux socket 里跑真实的
`/proc`,画面用 `capture-pane` 抓——那是任何单元测试都看不见内核的地方。

## 本地化

源语言是**俄语**,目录条目的键就是那句俄文原文:没翻译的短语原样打印,因此没做完
的目录在物理上不可能歪曲输出。`ru` / `en` / `zh`(中文一个复数形式,而不是三个),
模板里 187 条短语,覆盖率就印在切换按键旁边。`--json` 永不本地化;拒绝前缀 `отказ`
不翻译——读它的是 `main.rs`,它据此决定返回码。细节见 [po/README.md](po/README.md)。

## 许可

GNU General Public License v3.0。见 [`LICENSE`](LICENSE)。

## 研究材料

[`research/`](research/) 里放着 `kernel/`(从内核树里取出的材料:`meminfo.c`、
`cgroup-v2-memory.rst`、`tmpfs.rst`、`psi.rst`、`zswap.rst`、`meminfo` 字段表与
root-vs-sandbox 分析)和 `upstream-analysis.md`(真机上的数值递归)。
[`vendor/`](vendor/)(不在 VCS 里)是为分析而下载的 htop、bottom、cadvisor、
memgroups、ghostmem 源码。

## 致谢

- **смаке** 与 **трастпонт** ——提供算力
