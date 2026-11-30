# 纹理桶延迟回收的显存账目：实现语义技术报告

> 对象：`etagere` 0.3.0 的 `BucketedAtlasAllocator`（shelf packing + bucket 延迟回收）
> 基线提交：`2a17899`（`Version 0.3.0`），工具链 `rustc 1.100.0`
> 本文所有数字均由仓库内新增的 `examples/ledger_trace.rs` 实测得到，未修改 `src/` 任何一行。

---

## 0. 结论摘要

1. **账目的最小单位是“桶的整块 slab”，不是图块。** 分配时按 `请求宽(含对齐) × shelf 高度` 计入
   `allocated_space`；释放时只递减桶的 `refcount`，**只有 `refcount` 归零才把整桶已消费宽度 × 当前 shelf 高度一次性退回**
   （`src/bucketed.rs:319-334`、`:489-510`）。
2. **同一桶内的交错释放没有任何逐图块记录。** 桶内只有一个 `refcount`、一个只增不减的游标 `free_space`、
   一个累计计数 `item_count` 和一个 8 位 `generation`（`src/bucketed.rs:44-58`）。
   “哪个小图块、哪块面积”必须由调用方自己用 `AllocId → Rectangle` 记账。
3. 任意时刻，单个桶的面积恒等分解为
   `slab = 存活(L) + 延迟不可回收(D) + 桶尾可再分配(T)`；
   整个 atlas 另有 `结构性残留(S)` 和 `未分配区域(U)`。
   `allocated_space = Σ(L+D)`，`free_space() = ΣT + S + U`。
4. 交错释放的归类规则是**事件驱动**的：`refcount` 未归零 → 该图块面积从 L 移入 D（费用不变）；
   `refcount` 归零 → 整个桶的 L+D 一次性退为 T（或顶层 shelf 被弹出后并入 U）。
5. `T` 不是“任意形状的连续空间”：它受 `桶宽`、`shelf 高度`、`item_count < 4095` 三重形状约束；
   `S`（列除法余数、桶除法余数、对齐余数、桶/架数量硬上限）在任何合法请求下都不可分配；
   列尾剩余高度属于 `U`：只要剩余高度不小于该配置的最小请求高度（默认 1 px、对齐时为其对齐值），
   就能被请求消费；对齐配置下那部分可能不可用，见 4.2。

---

## 1. 可追溯性基线

### 1.1 复现方式

```sh
# 17 个场景的完整记账轨迹（stdout 即本文引用到的全部数字）
cargo run --example ledger_trace

# 同上，但打开库内不变量检查（check()：shelf 高度求和、is_empty 与 allocated_space 一致等）
cargo run --example ledger_trace --features checks

# 原有测试套件（25 个 lib 测试 + 1 个 doc 测试）不受影响
cargo test
```

### 1.2 产物

| 文件 | 作用 |
| --- | --- |
| `examples/ledger_trace.rs` | 只读公共 API 的场景构造与外部账本重建；每段都带 `assert!`，失败即说明语义与本文描述不符 |
| `src/bucketed.rs` | 被分析对象，行号引用均指向该文件（除注明 `src/lib.rs` 外） |

### 1.3 观测口径

- **texel 面积**：本 API 中 1 个纹理像素 = 1 个 texel，面积直接与 `Rectangle::area()` 同量纲；
  `vertical_shelves` 只交换内部坐标轴，返回矩形再交换回来，面积不变，故下文的宽/高公式在内部坐标系成立。
- **live**：调用方自己仍认为存活的图块面积之和。
- **deferred**：`allocated_space - live`，即“已计费、图块已死、但因同桶还有存活图块而无法回收”的面积。
- **charged**：`allocated_space()` 的返回值。

---

## 2. 数据结构与生命周期

### 2.1 三层结构

```
BucketedAtlasAllocator
 ├─ shelves: Vec<Shelf>        // 一行（水平置位）或一列（vertical_shelves）
 │    x, y, height, bucket_width, first_bucket
 └─ buckets: Vec<Bucket>       // 每条 shelf 内按 x 递增切出的固定宽条带，链成单向表
      x, free_space, next, shelf,
      refcount: u16,           // 存活图块数；归零即整桶可回收
      item_count: u16,         // 只增不减的累计分配次数（用于 id 唯一性 + 4095 上限）
      generation: Wrapping<u8> // 桶被“回收进空闲链再复用”时 +1
```

关键事实（均可从 `src/bucketed.rs:341-355` 与 `:386-402` 读出并经轨迹验证）：

- **桶链是反序的**：新建 shelf 时从 `x=0` 向右依次 push，`next` 指向前一个，因此
  `first_bucket` 是**最右边**的桶，分配扫描从右往左。轨迹 [1] 中 `a,b,c,d` 全部落在 `x=128` 的桶（`bucket=1`），
  `e,f` 才落在 `x=0` 的桶（`bucket=0`），就是这一顺序的直接证据。
- **桶内是只增游标**：`min_x = bucket.x + bucket_width - free_space`（`:311`），分配宽度只减 `free_space`。
  释放**从不**回写 `free_space`，只有整桶归零才重置为 `bucket_width`（`:503-507`）。
- **桶有三种状态**：
  1. in use（`refcount > 0`）；
  2. armed/空但在 shelf 上（`refcount == 0`，`free_space == bucket_width`，坐标保留）；
     只要 `item_count < 4095` 且桶宽/高度合适，就能被复用（计数耗尽时见 7.6）；
  3. 在全局空闲链 `first_unallocated_bucket` 上（shelf 被弹出后回收，复用时 `generation += 1`，`:349`）。

### 2.2 `AllocId` 的 32 位布局

`src/bucketed.rs:7-13`、`:323-327`：

| 位段 | 宽度 | 含义 |
| --- | --- | --- |
| `0..12` | 12 | bucket 槽位下标 |
| `12..24` | 12 | `item_count`（桶内第几次分配） |
| `24..32` | 8 | `generation`（桶对象第几代） |

`deallocate` 只校验 `generation`（`:495-496`）和 `refcount > 0`（`:498`）；**没有** item 级校验，
也不包含 atlas 身份。这两点决定了第 7 节中的若干边界行为。

---

## 3. 记账原语

### 3.1 分配：按 slab 计费

`alloc_from_bucket`（`:305-339`）：

```
w        = 对齐后的请求宽度（内部坐标系）
h_shelf  = shelf.height（由 shelf_height() 对齐，见下）
charge   = w × h_shelf                        // = 返回矩形的 area()
bucket.free_space -= w
bucket.refcount  += 1
bucket.item_count += 1                        // 即使之后释放也不回退
allocated_space  += charge
```

`shelf_height()`（`:694-708`）按请求高度选择 8/16/32/64 的取整粒度（0–31 用 8，32–127 用 16，128–511 用 32，其余 64），
把高度向上取整到该粒度的倍数；`add_shelf` 再取 `min(可用高度)`（`:374`）。因此**计费高度可以大于请求高度**：

| 请求 | 返回矩形 | 请求面积 | 计费面积 |
| --- | --- | --- | --- |
| 32×20 | 32×24 | 640 | **768** |

（轨迹 [3]。同一 shelf 上所有图块共享该高度，这也是为什么“同一行的小图块”天然按 slab 归类。）

### 3.2 释放：只有整桶归零才退费

`deallocate_from_bucket`（`:489-510`）：

```
assert generation == bucket.generation
assert refcount > 0
refcount -= 1
if refcount == 0 {
    allocated_space -= (bucket_width - free_space) × shelf.height   // 退回“已消费宽度 × 当前高度”
    free_space = bucket_width                                       // 游标归零
}
return refcount == 0 && bucket.shelf == shelves.len() - 1           // 是否在顶层 shelf
```

要点：

- 退费公式按**当前** `shelf.height`，与分配时的计费高度一致——除非该 shelf 在此期间被 `coalesce_shelves` 改高；
  而 coalesce 只接受 `shelf_is_empty` 的连续 shelf（`:423-458`），所以不会对仍计费的桶产生高度漂移。
  但对**之后**的新分配，合并后的更高 shelf 会放大计费，见 6.3 与轨迹 [4]。
- 退费金额 = 已消费宽度 × 高度，等于该桶内所有图块计费之和（每块计费 `w_i × h`，因此恒等于 `Σw_i × h`；
  对齐只改变各 `w_i` 的取值，不破坏等式）。
- `refcount` 不区分“哪些图块”，因此**无法从分配器反查某个 `AllocId` 是否仍存活**——只要桶内还有别人活着，
  重复释放同一个 id 也只会继续递减（见 7.1 与轨迹 [7]）。

### 3.3 顶层回收与 coalesce

- `cleanup_shelves`（`:512-551`）从**最顶层** shelf 开始扫描；只有该 shelf 上**所有**桶 `refcount == 0`
  才弹出，弹出时把桶挂回空闲链（`generation` 在复用那一刻 +1），并 `available_height += shelf.height`
  （或跨列时回退 `current_column`）。**非顶层空 shelf 不会被回收**（轨迹 [9]）。
- `coalesce_shelves`（`:423-475`）只在 `can_add_shelf == false` 时作为兜底：最多合并
  **3 条**同列、全空、桶宽足够的连续 shelf（`for i in 1..3`，`:437`），把首条加高到总高、其余压成 `height = 0`，
  并返回首条 shelf 的 `first_bucket`——**直接从该桶分配，不经过 4095 上限检查**（见 7.5 与轨迹 [10]）。
  压缩后的空 shelf 仍留在 `shelves` 里占位，等其上方清空后才可能级联回收。

---

## 4. 面积分类：存活 / 延迟 / 可再分配 / 结构性残留

### 4.1 单桶分解（核心恒等式）

对任一仍在 `shelves` 上的桶 b，记

```
R_b = bucket_width × shelf_height         // slab 预留面积（几何上归桶所有）
C_b = (bucket_width - free_space) × h     // 已计费面积        = 桶内计费前缀
L_b = Σ 存活图块的 rectangle.area()        // 存活面积（≤ C_b）
T_b = free_space × h                       // 桶尾：连续、可再分配
D_b = C_b - L_b                            // 延迟不可回收的“洞”
```

恒等式：

```
R_b = C_b + T_b = L_b + D_b + T_b
```

- `L_b`：**存活纹素面积**。
- `D_b`：**暂时不可复用的面积**——图块已由调用方释放，但同桶尚有存活图块，桶无法回收；
  这些洞位于“已消费前缀”内部，**在桶归零前永不重新分配**（轨迹 [2]：释放首块后新图块落在 `x=192`，而不是 `x=128`）。
- `T_b`：**可再次分配的连续空间**——桶尾，形状为 `free_space × h`，能被后续请求直接消费。

### 4.2 全图分解

把 atlas 总面积 `A = width × height`（内部坐标系）展开：

```
A = Σ_b (L_b + D_b + T_b)  +  S  +  U
```

- `S`：**结构性残留**——几何上存在、但任何合法请求都够不到的像素。来源：
  1. 列除法余数：`width - num_columns × column_width`（`with_options`，`:101-102`）；
  2. 桶除法余数：`column_width − (column_width / num_buckets) × num_buckets`（`add_shelf`，`:376`）；
  3. 对齐余数：`(column_width / num_buckets) % alignment.width`——`:377` 把桶宽向下取整到对齐倍数，
     余下的窄条无法容纳任何满足对齐的请求；列宽不足一个对齐单位时整列失效（`:102`）；
  4. 硬上限：`buckets.len() == MAX_BIN_COUNT` 或 `shelves.len() == MAX_SHELF_COUNT` 时无法再建 shelf（`:227-229`），
     剩余面积不可达（极端规模下才会出现）。
  注意**列尾剩余高度不算 `S`**：`add_shelf` 会取 `shelf_height(h).min(available_height)`（`:374`），
  所以只剩 6 px 高时仍可建一条 6 高的 shelf 并被 `1×6` 之类的请求使用（轨迹 [11] 中 `150×6` 成功）。

- `U`：**未分配区域**——列内剩余高度 + 尚未启用的整列。剩余高度 ≥ 最小请求高度时可被消费
  （默认对齐下就是 1 px；对齐 16 时不足 16 px 的残余实际上也等于 `S`）。

**关键：`S` 不是 atlas 的固有属性，而是“每个 shelf 创建时那次请求的形状”的函数。**
`add_shelf` 用 `num_buckets(width, shelf_height(h))` 决定桶数，而 `num_buckets` 只依赖
`column_width / max(w, 取整后的 h)`（`:374-376`、`:477-484`），因此同一条 shelf 在不同首个请求下
会得到不同 `bucket_width`，桶除法余数随之变化。例如 150 宽：
`1×1`、`8×8` 的 `max(w, h') = 8`，得 `150/8=18 → 4` 个 37 宽桶（每行余 2 px）；
`37×8` 的 `max(w, h') = 37`，得 `150/37=4 → 1` 个 150 宽桶（无余数，但只有 1 个桶）；
`10×10` 的 `max(w, h') = 16`，得 `150/16=9 → 2` 个 75 宽桶。
实测（轨迹 [17]）：

| 150×150 的首个请求 | shelf 高度 | 首个请求本身计费 | 之后 1×1 填满后的 `free_space()` |
| --- | --- | --- | --- |
| 1×1 | 8 | 8 | 300 |
| 8×8 | 8 | 64 | 300（layout 同 1×1） |
| 10×10 | 16 | 160 | 268 |
| 37×8 | 8 | 296 | 284 |
| 32×32 | 32 | 1024 | 236 |
| 64×64 | 64 | 4096 | 172 |

1×1 与 8×8 两种种子得到同一条 4×37 布局，所以 1×1 填满后都剩 300；10×10、37×8、32×32、64×64
种子生成了不同桶宽/高度的 shelf，同样的 1×1 填充后剩余面积各不相同。
结论：**同一个 atlas、同一组后续请求，只因为历史上用过不同尺寸的图块，可服务面积就会变化**——
账目建模必须记录 shelf 的创建历史，不能只按 atlas 尺寸和列数推算。
下面的饱和表因此统一采用“先发 1×1 创 shelf、再由 1×1 填满”的基线口径。

因此公共 API 的两个数字是“全集减已计费”的口径：

```
allocated_space = Σ(L_b + D_b)            // 包含延迟回收，不包含 T
free_space()    = A - allocated_space     // = ΣT_b + S + U（见 :300-303）
```

`grow()` 会带来额外的几何变化（`grow` 本身不改变已计费面积，`allocated + free` 仍等于新面积，实测 300×256 下
`8192 + 68608 = 76800`）：单列时沿每条 shelf 追加 `(新宽 − column_width) / bucket_width` 个新桶（`:156-195`），
除法余数无处安放；多列时 `num_columns = width / column_width`（`:198`），`width % column_width` 同理残留，
且新高度只加进 `available_height`（`:152`），需要后续分配才会被使用。

关键区别：`free_space()` 中的 `ΣT_b` 是**桶尾**（可被后续请求直接消费），`U` 可以靠新建 shelf 消费，
而 `S` 永远消费不到。要测出 `S`，必须用**该配置允许的最小请求**反复分配直到失败
（默认对齐 1 时是 1×1；对齐 16 时最小就是 16×16，因为 `adjust_size` 会把任何非零请求向上取整）。
轨迹 [16] 的实测结果：

| 场景 | 饱和方式 | 饱和后 `free_space()` | 构成 |
| --- | --- | --- | --- |
| 150×150，默认对齐 | 1×1（2812 块） | 300 | 桶除法 150−4×37=2 → 18 行 ×2×8 + 末行 2×6 |
| 1000×64，3 列 | 1×1（7992 块） | 64 | 列除法 1000−3×333 → 每行 1 px × 64 |
| 100×100，对齐 16 | 16×16（36 块） | 784 | 列宽被截为 96：右侧 4 px × 100 + 底部 96×4 |
| 101×16 | 1×1（200 块） | 16 | 桶除法 101−2×50 → 每行 1 px × 16 |
| 256×256 | 1×1（8192 块） | 0 | 无余数（4 个 64 宽桶） |
| 1000×1000 | 1×1（125000 块） | 0 | 无余数（8 个 125 宽桶） |

表格里的数字都以“首个请求是 1×1（或对齐时的 16×16）”为前提。同一个 150×150，
若首个请求是 37×8，它的布局是 1 个 150 宽桶、`S = 0`；而 1×1 基线布局是 4 个 37 宽桶、`S = 300`。
`S` 由布局决定，布局由建 shelf 的首个请求决定（轨迹 [17]）。

“用大图块饱和后剩下的面积”不等于 `S`，因为它可能被别的形状用掉。轨迹 [11] 的对照：

| 场景 | 饱和后 `free_space()` | 换形状后能否用完 |
| --- | --- | --- |
| 1000×64、3 列、每列 333×64 填满 | 64 | 不能：`1000×8` 失败，这 64 是每行 1 px 的列余数 |
| 100×100、对齐 16、16×16 填满 36 块 | 784 | 不能：对齐后最小请求就是 16×16，4 px 级残渣全部不可达 |
| 150×150、37×8 填满 72 块 | 1188 | **能**：`150×6` 加 36 条 `1×8` 后 `free_space() = 0` |
| 101×16、10×10 填满 10 块 | 16 | 不能：桶除法余数 1 px × 16 |

150×150 那一行说明：这条布局的 `S` 实际是 0，37×8 饱和后剩的 1188 只是“当前请求形状够不到”的
桶尾和空 shelf；而轨迹 [16] 里用 1×1 创出的另一条布局（4×37 桶）才留下 300 的桶除法余数。
**同尺寸的 atlas、同样从空开始，只因为建 shelf 的首个请求不同，`S` 就可能是 0 或 300。**

### 4.3 交错释放下的实例（轨迹 [1]）

256×256、32×32 图块，shelf 高 32，两个桶各宽 128：

| 步骤 | 操作 | `allocated_space` | live | deferred | `free_space()` |
| --- | --- | --- | --- | --- | --- |
| 0 | 分配 a,b,c,d（桶 1）与 e,f（桶 0） | 6144 | 6144 | 0 | 59392 |
| 1 | 释放 b,d（桶 1，rc 4→2）、e（桶 0，rc 2→1） | 6144 | 3072 | **3072** | 59392 |
| 2 | 释放 f（桶 0 归零，退 `128×32`） | 4096 | 2048 | 2048 | 61440 |
| 3 | 释放 c（桶 1，rc 2→1） | 4096 | 1024 | **3072** | 61440 |
| 4 | 释放 a（桶 1 归零，退 `128×32`；顶层弹出） | 0 | 0 | 0 | 65536 |

第 1、3 步的费用完全不变——这就是“交错释放的延迟回收”在账面上的唯一表现：
**面积从 L 平移到 D，`allocated_space` 不动**。第 2、4 步是一次性的桶级退款，退款额与“哪些图块先释放”无关，
只与“归零那一刻桶内已消费宽度”有关。

---

## 5. 同一桶内交错释放的小图块，究竟是谁在跟踪？

### 5.1 分配器实际跟踪的状态（全量）

| 状态 | 粒度 | 是否随单块释放变化 |
| --- | --- | --- |
| `bucket.refcount` | 桶 | 每次释放 -1 |
| `bucket.free_space` | 桶（游标） | **不变**（只在分配时 `-w`，整桶归零时重置） |
| `bucket.item_count` | 桶（累计） | **不变** |
| `bucket.generation` | 桶（纪元） | 仅在桶被空闲链复用那一刻 +1 |
| `shelves[i].height/x/y` | shelf | coalesce / 弹出时变化 |
| `allocated_space` | 全局 | 仅分配、整桶归零时变化 |

**没有**：每个 `AllocId` 的偏移、存活位图、空槽链、尺寸表。因此实现层面无法回答
“a 和 c 之间空出多少”“这个 id 现在还活不活”。它只保证三件事：
① 桶尾游标单调向前；② 桶整体归零后游标归零；③ 桶对象被空闲链复用时才 `generation += 1`。
`item_count` 在任何情况下都不回退。

### 5.2 调用方必须自建的账本

要把交错释放“跟踪清楚”，调用方需要按 `AllocId` 维护：

```
map: AllocId -> { rectangle / (bucket, offset, width), state: Live | Released, epoch: generation }
```

并可据此实现与分配器逐字节对齐的外部重建（轨迹 [12] 的 `Reconciler`，`examples/ledger_trace.rs:628-696`）：

0. 前提：`Reconciler` 读取的是 `rectangle.min.x/max.x`，因此适用于水平 shelf（`vertical_shelves = false`）；
   垂直 shelf 时需要把第 2–4 步换成 y 轴、并把 `height` 换成 `width`。
1. 以 `(bucket 槽位, generation)` 为键维护一个“纪元”；
2. 某纪元的第一个图块到来时，记 `origin = rect.min.x`、`height = rect.height()`、`consumed = 0`；
3. 后续图块必须满足 `rect.min.x == origin + consumed`（只增游标），然后 `consumed = max(consumed, rect.max.x - origin)`；
   实测在 4000 步随机交错负载中该等式**从未失败**（`on_alloc` 中的 `assert_eq!`）；
4. 释放时从该纪元的存活集合删除；集合空 → `consumed = 0`（桶归零、游标归零）；
5. `charged = Σ consumed × height`、`deferred = Σ(consumed − Σ live 宽度) × height`。

验证结果（轨迹 [12]，4000 步混合分配/释放，12 种尺寸）：

```
charged = allocated_space = 54720
deferred = 35072
live = 19648
free_space() = 10816
全部释放后：charged = 0, allocated_space = 0, empty = true    // 增量式核对无漂移
```

也就是说，**在正常路径上，延迟回收的账目是完全可以被外部精确重建的**；
重建所需的全部信息就是 `AllocId` 的 `(bucket, generation)` + 返回的矩形。

### 5.3 交错释放的归类规则（事件表）

设某桶当前 `(L, D, T)`，事件发生时：

| 事件 | L | D | T | `allocated_space` | 说明 |
| --- | --- | --- | --- | --- | --- |
| 分配（落在桶尾） | `+w·h` | — | `-w·h` | `+w·h` | 计费前缀变长 |
| 释放在 `refcount > 0` 时 | `-w·h` | `+w·h` | — | 0 | **死区入 D，费用不动** |
| 释放在 `refcount → 0` 时 | `-L_b` | `-D_b` | `+C_b` | `-C_b` | 整桶 L+D 一次性退成桶尾 T（`R_b` 本身不变；T 从 `R_b−C_b` 变为 `R_b`） |
| 顶层 shelf 弹出 | — | — | `-R_b` | 0 | 桶回空闲链（gen+1），面积并入 U |
| coalesce 空 shelf | — | — | — | 0 | 几何重排；之后在该 shelf 上分配的图块按合并后高度计费（见 6.3） |

交错释放“怎样归类”的关键判断只有一条：**以归零前后为界**。
归零前的释放只改 `L/D` 的切分（`D` 是“桶内已消费宽度中已死的那部分”）；
归零那一刻，整个桶的 `L+D` 合并为可再分配的 `T`，不区分哪个洞先出现、哪个图块后释放。

---

## 6. “可再次分配的连续空间”及其形状约束

### 6.1 三个资格条件

一次分配要在某个桶上成功，必须同时满足（`:231-263`、`:245`）：

1. `shelf.height ≥ h`（合并 shelf 时 `h ≤ 合并高度`）；
2. `shelf.bucket_width ≥ w`（请求宽度已对齐）；
3. `bucket.free_space ≥ w` **且** `bucket.item_count < 4095`。

所以在资格条件 3 成立时，`T_b` 才是“可再分配空间”。需要区分两种缺口：

- **桶尾不足**（`free_space < w`）：这是 `T_b` 的正常形状约束，桶本身仍可接纳更窄的请求；
- **计数耗尽**（`item_count == 4095`）：即使 `free_space` 很大，该桶对**任何**请求都不再可用。

`item_count` 是**累计分配次数**而非存活数，同一个桶被反复“分配→释放”也能触碰上限：
轨迹 [6] 的 churn 用例（4096×1024、桶宽 4096）里常驻只有 1 个图块，但累计 4095 次分配后
桶的 `free_space = 1`（正好还能放一个 1 px 宽的请求），`allocated_space = 4193280`、`free_space() = 1024`，
然而 1×1024 与 4096×1024 都返回 `None`——拒绝原因只能是计数耗尽。
该判定位于 `allocate` 的桶扫描条件（`:245`），**不在** `alloc_from_bucket` 内，
因此 `coalesce_shelves` 直接调用 `alloc_from_bucket`（`:277-279`）时会绕过它，详见 7.5。

### 6.2 空桶与空 shelf

- 空桶（`refcount == 0`，仍在 shelf 上）整块 `R_b` 都是可再分配的，形状上限是 `bucket_width × shelf.height`；
- 空 shelf 若不满足请求高度，可尝试与**最多 2 条**相邻空 shelf 合并（总计 3 条，`:437`），
  但必须同列、桶宽足够；超过 3 条或跨列则不能合并——即使总面积足够：

轨迹 [5]：256×256、7 条 32 高 shelf，保留必须的顶层一条、清空下方 6 条（48 个 32×32）后，
`free_space() = 57344`，但 `128×128`（需要 4 条合并）返回 `None`，`96×96`（3 条）成功。

### 6.3 coalesce 导致的 slab 抬升

coalesce 只加高首条 shelf，`bucket_width` 保持不变（注释见 `:422`）。该 shelf 上**此后**的分配都按新的、更高的 slab 计费：

轨迹 [4]：两条 32 高 shelf 被合并成 64 高。

- `64×64` 图块：计费 `64×64 = 4096`；
- 随后 `32×32` 图块：计费 `32×64 = 2048`（若在普通 32 高 shelf 上只需 1024）。

即 `L_b` 的增长速度与桶的“历史几何”有关，而不是请求面积本身。外部重建账本必须把 shelf 高度变化
也纳入模型（`Reconciler::on_alloc` 中 `epoch.height` 更新，并在存活期间断言高度不变——合并只发生在空 shelf 上，所以成立）。

### 6.4 不可再分配 ≠ 未计费

- `D_b`：已计费、不可再分配（桶内洞）；
- `S`：未计费、不可再分配（结构性残留）；
- 空桶/空 shelf：未计费、**按形状**可再分配；
- 顶层之外的已空 shelf：面积未退给 `available_height`，但桶级可复用（轨迹 [9]：空掉底层后 `allocated_space = 8192` 而 `free_space() = 57344`，
  下一次 32×32 仍落回底层 `y=0`）。

---

## 7. 语义边界与实测失效模式

以下均为 0.3.0 的可复现行为。**标注“调用方违约”的项需要调用方传入错误 id；**
标注“实现内部”的项在正常调用下也会出现，建议在自己的显存预算里显式扣除。
“实现内部”指行为来自实现选择而非文档承诺，不等于上游认定的 bug；
本文只记录实测语义，供账目建模时对齐。

| # | 现象 | 分类 | 证据 |
| --- | --- | --- | --- |
| 7.1 | 重复释放同一 id：只校验 generation 与 `refcount > 0`，第二个 id 会继续递减 rc，导致桶在有存活图块时被退款 | 调用方违约（`deallocate` 契约） | 轨迹 [7]：a 释放两次、再释放 c 后 `allocated_space = 0`，而 anchor 仍活；后续 128 宽分配与 anchor 重叠 |
| 7.2 | 跨 atlas 误用 id：`AllocId` 不含 atlas 身份，两家同尺寸 allocator 的 id 完全相同 | 调用方违约 | 轨迹 [15]：把 owner 的 id 交给 other 释放，`other.allocated_space = 0`，随后 48×32 与存活图块重叠 |
| 7.3 | 8 位 generation：同一个桶被空闲链复用 256 次后 id 完全复用 | 实现内部（长时间复用的进程可达） | 轨迹 [8]：reuse 0 与 reuse 256 的 id 都是 `0x00001000` |
| 7.4 | 非顶层空 shelf 上的桶保持 armed、**不晋升 generation**：同桶被再次使用时旧句柄与新图块共享 `(bucket, generation)` | 实现内部 | 轨迹 [13]：底层清空、顶层存活 → 新 32×32 落回 `x=128`，`bucket` 与 `gen` 均相同；旧句柄释放后 64×32 与存活图块重叠 |
| 7.5 | `coalesce_shelves` 直接返回 `first_bucket` 并调用 `alloc_from_bucket`，**绕过** `item_count < 4095` 检查；`item_count` 越界后 id 的 12 位 item 字段回绕 | 实现内部 | 轨迹 [10]：4095 上限后合并分配，`id = 0x00000000`，item 字段 = 0；轨迹 [14]：第二次合并分配得到 `0x1000`，与第一代 `first[0].id` 相同，用旧句柄释放会退掉一个存活图块并造成重叠 |
| 7.6 | `item_count` 只增不减（注释 `:52-55` 明说只用于 id 唯一性，却被当作容量上限），空桶也可能因累计 4095 次分配而失去资格 | 实现内部（shelf 被弹出、桶回空闲链后重置可解除；shelf 存活期间不可解除） | 轨迹 [6] churn 用例：常驻 1 块，累计 4095 次后 1×1024 与 4096×1024 均失败 |
| 7.7 | `free_space()` 把结构性残留、被 cap 的桶尾都算作 free | 实现内部（口径问题） | 轨迹 [5]、[6]、[11] |
| 7.8 | coalesce 只合并最多 3 条 shelf，`free_space()` 足够但大请求失败 | 实现内部（算法上限） | 轨迹 [5] |
| 7.9 | `free_space()` 用 `i32` 计算 `width × height`；构造只断言 `< u16::MAX`，46341×46341 在 debug 下乘法溢出 panic（release 下实测返回 `-2147479015`） | 实现内部 | `:301-302`；`with_options` 断言见 `:92-93`；实测 `cargo run --release` |

> 说明：7.1/7.2 属于调用方违反 `deallocate` 契约（`AllocId` 只在产生它的分配器内有意义）；
> 7.4、7.5、7.6 在**完全合法**的调用序列下即可触发，其中 7.5 的 id 回绕会进而放大 7.1 类型的后果
> （旧句柄误释放新图块）。若把该分配器用于长期驻留的 glyph 图集，建议：
> 每个桶的累计分配量主动控制在 4095 以下（例如按“桶宽 / 平均图块宽”估算后强制换桶），
> 并且在应用层用 `(id, 回收纪元)` 或自建句柄表做二次校验。

---

## 8. 对使用方的账目建议

1. **显存预算按 `allocated_space` 做，不要按 `live` 做。** 延迟回收意味着“应用已释放”与“GPU 可复用”之间存在
   `ΣD_b` 的滞后；轨迹 [12] 的稳态值是 `deferred/live ≈ 1.79`（35072 / 19648）。
2. **不要把 `free_space()` 当作“还能放下多大矩形”。** 它只保证“`allocated_space` 之外的总面积”，
   其中包含不可达残留和被 cap 的桶尾；可分配性必须按 (桶宽, shelf 高度, item_count) 三元组判断。
3. **交错释放的追踪责任在调用方。** 维护 `AllocId → 矩形`，且每个 id 只释放一次；如需预测退款，
   按桶聚合，用“桶归零”作为退款事件，而不是逐图块。
4. **对齐与列数会结构性吃掉面积。** `alignment` 既取整请求尺寸（计费变大），又截断列宽（可用宽变小）；
   `num_columns` 的除法余数、桶宽除法余数同样无法回收。容量规划时按轨迹 [16] 的“最小合法请求饱和”法先测出自己的 `S`，
   再从可用面积里扣除（见 4.2 表）。
5. **打开 `checks` feature 做开发期自检**：它校验 `Σ shelf.height + available_height` 是 `height` 的整数倍
   以及 `is_empty() == (allocated_space == 0)`（`:590-607`）；本报告全部场景在该 feature 下同样通过。

---

## 附录 A：17 个场景索引（`examples/ledger_trace.rs`）

| 编号 | 函数 | 主题 | 行号 |
| --- | --- | --- | --- |
| [1] | `trace_interleaved` | 同 shelf 两桶内交错释放的 L/D/T 分解 | 86 |
| [2] | `trace_append_cursor` | 桶内游标只增、洞不回收；整桶归零后重开 | 127 |
| [3] | `trace_slab_slack` | 按 slab 计费（32×20 → 32×24） | 188 |
| [4] | `trace_coalesce_inflation` | 合并 shelf 后 slab 高度翻倍 | 210 |
| [5] | `trace_free_space_overstates` | 3-shelf 合并上限 vs `free_space()` | 249 |
| [6] | `trace_item_cap` | 4095 上限、对照组、churn 饱和 | 284 |
| [7] | `trace_duplicate_release` | 重复释放导致有存活图块时退款 | 365 |
| [8] | `trace_generation_wrap` | 8 位 generation 回绕 | 415 |
| [9] | `trace_top_shelf_gc` | 仅顶层 shelf 可回收 | 430 |
| [10] | `trace_coalesce_bypasses_cap` | coalesce 绕过 cap、item 字段回绕 | 476 |
| [11] | `trace_structural_loss` | 列/桶/对齐/高度余数 | 521 |
| [12] | `trace_reconciliation` | 外部账本 4000 步重建 | 696 |
| [13] | `trace_stale_handle` | 非顶层空桶原地重置、旧句柄误释放 | 776 |
| [14] | `trace_wrapped_id_collision` | item 字段回绕后 id 与旧句柄碰撞 | 833 |
| [15] | `trace_cross_atlas_handle` | `AllocId` 无 atlas 身份 | 891 |
| [16] | `trace_true_residue` | 最小合法请求饱和后的真实残留 | 925 |
| [17] | `trace_layout_dependence` | 残留随“建 shelf 的请求形状”变化 | 981 |

## 附录 B：核心代码位置

| 主题 | 位置 |
| --- | --- |
| 位段 / cap 常量 | `src/bucketed.rs:7-17` |
| `Bucket` 字段语义 | `src/bucketed.rs:44-58` |
| 构造、列宽与对齐截断 | `src/bucketed.rs:91-118` |
| 分配主流程、桶选择与资格条件 | `src/bucketed.rs:207-282`、`:245` |
| slab 计费、id 组装 | `src/bucketed.rs:305-339` |
| 桶复用 / generation + 1 | `src/bucketed.rs:341-355` |
| shelf 建立、桶链反序、桶宽取整 | `src/bucketed.rs:357-413` |
| coalesce（最多 3 条、直接返回首桶） | `src/bucketed.rs:423-475` |
| 释放、整桶退款、顶层判定 | `src/bucketed.rs:489-510` |
| 顶层级联回收、桶回空闲链 | `src/bucketed.rs:512-551` |
| `shelf_height` 取整 | `src/bucketed.rs:694-708` |
| `AllocId` 序列化布局 | `src/lib.rs:146-173` |
| 与非桶分配器的对比（逐 item 追踪） | `src/lib.rs:26-32`、`src/allocator.rs:394-455` |

## 附录 C：术语

| 术语 | 含义 |
| --- | --- |
| slab | 一个桶在一条 shelf 上预留的 `bucket_width × shelf.height` 区域，计费与退款都以它为单位 |
| slab 计费 | `allocated_space` 的增加额 = 对齐后宽度 × shelf 高度，而非请求面积 |
| 已消费前缀 (consumed) | 桶内从 `bucket.x` 起、连续分配出去的部分；游标只增，永不回填 |
| 延迟回收 (deferred) | 前缀内已死但同桶仍有存活者，因而不可复用的面积 `D_b` |
| 结构性残留 (S) | 列除法、桶除法、对齐截断留下的、任何合法请求都够不到的像素 |
| 纪元 (epoch) | 桶从“首次分配”到“归零”之间的一段生命周期，由 `(bucket, generation)` 标识 |
