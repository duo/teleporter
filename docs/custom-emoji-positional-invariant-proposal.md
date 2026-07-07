# Custom Emoji 位置不变量：最小充分修复方案

> **v3.1 — 已吸收三轮对抗评审**（每轮 4 个分角度攻击者 + 1 个 xhigh 裁决者；codex 三轮独立复审）
> 基线：分支 `v2` = `4d90454`（生产在跑的代码；镜像构建于 2026-07-16）
> 线上 set 7 已于 2026-07-31 08:40 CST 修复，09:17:30 slot 1599 正常分配，200/200 ALIGNED。
>
> 不继承 `v2-fix` 的 `emoji_safety` 子系统（19,125 行），不采用 V10.1.2 / S1.2.2 的 durable
> sequencer 架构。
>
> **规模：~900–1100 生产行 + ~700–900 测试行，约为替代方案的 5–6%。**
> （v1/v2/v3 分别声称 300 / 480 / 550 行，三次都过于乐观；本版是经两路独立核算后的诚实数字。）
>
> **第三轮评审已判定 `stopReviewing`。** 后续不再做发散式文档评审；本版落地实现后，
> 做一次针对代码 / migration / 测试 / canary 结果的收口评审。

## 版本沿革（保留，因为每次都是同方向的错误）

| 版本 | 被推翻的核心论证 |
|---|---|
| v1 → v2 | 「一次崩溃只损失该 set 一个容量」**错**——allocator 是全局 dense min-gap，实际是全桥停摆 |
| v2 → v3 | 步骤 3 空集分支**死锁**；内存 seal 在生产接线下**每轮消亡**；删兜底会制造**永久死 slot**（不是"停止更新"） |
| v3 → v3.1 | 步骤 5 的位置再认领**不可达**（RPC 顺序）；seal 的 SQL **没按类别过滤**；`ReplaceBlocked` 作用域错配；同 peer 并发竞态会 seal 掉健康 set |

## 1. 已确立的事实（实测）

```
set 0..6 : remote 200 / db 200，逐位 ALIGNED，零孤儿
set 7    : （修复前）remote 200 / db 199，1 个孤儿 @ 物理 87，13 个 slot 错位
全库 1599 个 slot：custom_emoji_id 零重复
生产 total_slots = 20000；修复前受阻 peer（有头像无 slot）12,579 个
```

**关于 Telegram 去重**：最强证据是 sets 0..6 逐位对齐且 remote 恰好 200——1400 次连续
append 每次都让 set 增长**恰好 1**。若曾发生去重合并，远端就会比 DB 短。
（`avatar_hash` 是 9×8 灰度 dHash + 6 bit 汉明容差（`services/avatar.rs:319-344`），
而上传字节来自 `render_png`（`services/custom_emoji.rs:761-788`）；dHash 相同**不蕴含**
字节相同，所以「零重复 id」本身不构成证据。）

### 事故因果链（已验证）

旧二进制为 slot 1487 写入错误的 `custom_emoji_id` → 2026-07-21 17:59:37 `unique_position`
**正确地**发现不一致 → 兜底盲目 append 到当时末尾（物理 187），DB 仍写 `set_slot_index = 87`
→ **一次性指针错误升级为永久容量泄漏** → 12 次分配后远端满 200、DB 停在 199
→ 7-22 15:02 起 slot 1599 永远无法 append，9 天无人可见的告警。

## 2. 根本缺陷

```
custom_emoji_slot.set_slot_index == custom_emoji_id 在远端 sticker set 中的物理下标
```

写入时不建立、读取时不校验、破坏后不修复；唯一**发现**破坏的地方（`replace_existing`）
响应是让它**永久变得更糟**。代码注释自称 "a bounded, rare sticker leak"
（`custom_emoji.rs:450-453`）——两个形容词都不成立。

## 3. 孤儿与悬空指针的来源（覆盖表，v3 有多行错误，已修正）

| # | 来源 | 位置 | v3.1 覆盖 |
|---|---|---|---|
| L1 | **add/create** 成功、DB 写入前进程退出 | `services/custom_emoji.rs:443`→`:467` | 步骤 3 尾部截断 |
| L1' | **add/create** 成功、upsert 返回 `StoreError` | 同上 | 步骤 0 + 步骤 3 |
| L1r | **replace** 成功、DB 写入前退出/失败 | 同上（长度不变，**无尾部可截**） | 步骤 5 位置规则 |
| L2 | 空 receipt 守卫 | `:457-464`（在统一 publisher 之后，add/replace 都可能） | **add/create 分支** → 步骤 3；**replace 分支** → 步骤 5 |
| L3 | `STICKER_ALREADY_DELETED` 竞态 | `custom_emoji.rs:485-496` | 步骤 5 **仅保证 fail-closed**，不保证自愈 |
| L4 | 掉电丢 WAL 后缀（`sqlite.rs:69-78`） | 可丢**多条**已提交 slot 写 | **add/create → 步骤 3**（附 §5.3 canary）；**replace → 步骤 5** |
| **A** | **放大器：drift → 盲目 append** | `custom_emoji.rs:454-468` | 步骤 5 消除放大；生产实际形态（`Some(p != k)`）由步骤 5 的统一位置规则处理 |

L1 比 v1 描述的更频繁：`BackgroundTasks::spawn` 用 **biased** `select!`，shutdown token
一 cancel 就**立即**放弃任务（`background.rs:81-89`）。**每次关机都是一次机会。**

## 4. 方案

### 步骤 4（**最先构建**）：作用域拆分的阻断状态

⚠️ v3 把两个正交事实塞进一个 set 级列，是错的。裁决者在生产形态 fixture 上实测复现：
sets 0..7、slots 0..1549、set 7 sealed 时，v3 的查询返回 **1600**（跳过 50 个空位并立刻
触发 `createStickerSet`），单类别版本返回 **1550**。

**按作用域拆，不按枚举拆**：

```sql
-- migrations/0004_custom_emoji_blocks.sql  （必须是新文件；sqlx::migrate! 有校验和，
--                                            现有只到 0003，不得编辑 baseline）
ALTER TABLE custom_emoji_set  ADD COLUMN sealed_reason TEXT;          -- 仅 append 门
ALTER TABLE custom_emoji_set  ADD COLUMN sealed_at INTEGER;
ALTER TABLE custom_emoji_set  ADD COLUMN append_failure_count INTEGER NOT NULL DEFAULT 0;

ALTER TABLE custom_emoji_slot ADD COLUMN blocked_reason TEXT;         -- replace 侧，slot 级
ALTER TABLE custom_emoji_slot ADD COLUMN blocked_at INTEGER;

CREATE INDEX custom_emoji_slot_idx_emoji_id ON custom_emoji_slot (custom_emoji_id);
```

（步骤 6 的计数器也在这张表，合并进**同一个** migration，不要 0004 + 0005。
新增列必须同步 `StoredCustomEmojiSet`（`store/emoji.rs:8-12`）、SELECT 列表（`:249-255`）、
`row_to_custom_emoji_set`（`:310-318`）。）

**allocator** —— 单一类别后 `IS NOT NULL` 就正确了，并同时返回两个值以区分
「池真满」与「可用 set 都被 seal」：

```sql
WITH base_candidates(n) AS (
    SELECT 0 UNION ALL SELECT slot_number + 1 FROM custom_emoji_slot
),
candidates(n) AS (
    SELECT n FROM base_candidates
    UNION ALL
    SELECT (set_index + 1) * ? FROM custom_emoji_set WHERE sealed_reason IS NOT NULL
),
lowest_free AS (
    SELECT n FROM base_candidates c
    WHERE n >= 0 AND n < ?
      AND NOT EXISTS (SELECT 1 FROM custom_emoji_slot s WHERE s.slot_number = c.n)
    ORDER BY n LIMIT 1
),
lowest_usable AS (
    SELECT n FROM candidates c
    WHERE n >= 0 AND n < ?
      AND NOT EXISTS (SELECT 1 FROM custom_emoji_slot s WHERE s.slot_number = c.n)
      AND NOT EXISTS (SELECT 1 FROM custom_emoji_set p
                      WHERE p.set_index = c.n / ? AND p.sealed_reason IS NOT NULL)
    ORDER BY n LIMIT 1
)
SELECT (SELECT n FROM lowest_free) AS lowest_free,
       (SELECT n FROM lowest_usable) AS lowest_usable;
```

绑定顺序 `capacity, total_slots, total_slots, capacity`。判读：
`lowest_usable != NULL` 正常分配；`lowest_usable == NULL && lowest_free != NULL`
有空位但都被 append block；两者都 NULL 才是真的 pool full。

⚠️ **必须"加候选"而不是只过滤**——现有候选集只有 `{0} ∪ {occupied+1}`
（`store/emoji.rs:225-236`），单纯过滤会返回**空**而不是跳到下一个 set。

**`blocked_reason` 的执行语义（v3 完全没定义）**：在 `refresh_peer` 构造 publish 请求
**之前**检查（`services/custom_emoji.rs:433-443`）。这样一个坏指针不会拖住同 set 的
199 个健康 slot，也不会每轮白烧一次头像下载 + Lanczos3 + 上传。

**必须可逆 —— v3 引入了系统里第一个永久性、破坏容量的状态。**
v2 的内存 seal 重启自清；`sealed_reason` 只能被 `delete_custom_emoji_set`
（`store/emoji.rs:282-307`）清除，即一次销毁远端 set 和最多 200 行的 purge。
因此必须同时提供：

- `/emoji unseal <set>`：清空这两列，不碰 Telegram、不碰任何 slot 行；
- 在现有 `/emoji` 列表（`app/control_service.rs:963`）中露出 sealed / blocked 状态。

**两者都进发布约束**（见 §7）。带日志级信号、只有破坏性恢复路径的持久 seal 不可发布。

### 步骤 1：mutation 前校验远端布局（零额外 RPC）

`add_or_create_locked` 现在调 `sticker_set_exists()`——一次完整 `getStickerSet`，
`Ok(_) => Ok(true)`（`custom_emoji.rs:644`）**把 document 向量丢掉了**。改为返回向量：

```rust
// set 存在（append 路径）
remote.len() == set_slot_index  => 合法 append   // 唯一合法情形
_                               => LayoutDrift { expected, actual }

// set 不存在（create 路径）
set_slot_index == 0             => 合法 create
_                               => LayoutDrift
```

**没有 AtCapacity 分支**：`set_slot_index` 恒在 `[0,199]`（`:65`），`len()==200` 永不等于它。
真正的池耗尽由步骤 4 的 `lowest_free`/`lowest_usable` 区分。

⚠️ **`remote.len() < k` 是可达形态**（站外删除 sticker），步骤 1 会把它送进步骤 3。
必须显式定义：**`remote.len() < k` → seal（AppendBlocked），绝不截断**。
守卫写成 `remote.get(..k)` 和 `remote.len().saturating_sub(k)`，避免锁内 panic
（`remote[..k]` 会越界 panic，`remote.len() - k` 在 debug panic / release 回绕）。

**typed 错误字段一并在本步完成**：今天 `CustomEmojiPublishError { message, retry_after_secs }`
（`:620-642`）是扁平字符串，adapter→service 走 `error.to_string()`（`custom_emoji.rs:113-119`），
seal 驱动不起来。`LayoutDrift` 诞生于本步，承载它的字段同一次编辑写完。

**分类读取的判定规则**（步骤 5 之后误分类是终局性的）：

- 只有成功解码的 `StickerSet::Set` 可参与分类；
- missing-set 家族（`STICKERSET_INVALID`/`NOT_FOUND`/`MISSING`，`:923-927`）映射为
  **NotFound → create 分支**（create 路径依赖这个映射）；
- 其余任何错误，以及 `StickerSet::NotModified`（`:856-861`），一律返回**可重试**的
  gateway error，**绝不**判 LayoutDrift。缺了这条，一次网络抖动就会永久 seal 掉健康 set。

**锁与上传顺序：保持现状**（precheck 在 upload 之后、mutation 之前、锁内）。
把锁提到 upload 之上在位置安全性上等价，但会让 `/emoji` purge（`delete_set` 取同一把锁，
`:699`）被一次上传的 flood 预算阻塞，而 purge 是操作者的修复工具。

### 步骤 2：后置条件 = 前缀保持

新 sticker 的 set-internal id 事先不可知（`:348-350`），信任 `after[set_slot_index]`
会重新制造 `:430-433` 注释里点名的 sibling 错配。

```
require before.len() == set_slot_index
require after.len()  == before.len() + 1
require after[..before.len()] == before
新 id := after[before.len()]        // 按构造成立
```

create 路径：`after.len() == 1`，id 为 `after[0]`。逐次验证 TL 从未承诺的"尾插"假设
（`api.tl:2901` 无位置契约），并取代 `last_document_id`（`:394`）。

**不写"实测下标"**：断言通过时它必然等于 `placement.set_slot_index`；若允许不等，
`slot_number % 200 == set_slot_index` 就会破裂，而 `next_free` 与 `planner.locate()` 都依赖它。

### 步骤 3：尾部截断自愈

`stickers.removeStickerFromSet#f7760f51 sticker:InputDocument = messages.StickerSet`
在本项目 pin 的 grammers TL 里（`api.tl:2899`）。

**适用范围**：仅 **add/create** 路径的 finalize gap。replace 路径长度不变，无尾部可截，
由步骤 5 处理。

**守卫**（`k := set_slot_index`）：

1. **前缀相等**：`remote.get(..k) == Some(db_prefix_ids)`。蕴含"DB 恰好占 `0..k-1`"，
   且正确处理 `k == 0`；schema 没有 `set_slot_index >= 0` 的 CHECK，`{-1, 1}` 对 `k=2`
   也满足 COUNT+MAX，所以不能用 COUNT+MAX。
2. **全库零引用**：`remote[k..]` 的每个 id 在**整张 `custom_emoji_slot`** 中零引用。
   理由不只是"id 跨 set 非唯一"：`upsert_custom_emoji_slot` 的
   `ON CONFLICT(remote_peer_id) DO UPDATE SET set_id = excluded.set_id`
   （`store/emoji.rs:99-105`）会**把行搬到另一个 set**，而其 id 仍指向旧 set 里的 document。
3. **尾部 id 不得同时出现在 `remote[..k]`** —— `removeStickerFromSet` 只吃 `InputDocument`，
   无 occurrence 选择能力。
4. **尾部上限 4**：`remote.len().saturating_sub(k) > 4` → **不截断，直接 seal**。
   `removeStickerFromSet` 走 `invoke_with_flood_wait`（600s × 5，`:27,34`），而
   `request_interval` 节流是**按 peer** 的（`services/custom_emoji.rs:296-299`）。
   上限 4 让节流、部分失败契约、单独的 flood 上限全都不必要。
5. **`remote.len() < k` → seal**，绝不截断（见步骤 1）。

**每次 remove 的后置断言**：`short_name` 为目标 set，且 `after == before[..len-1]`；
首个不符即中止并 seal。

**没有空集分支。** `k == 0` 走 seal，不发 `deleteStickerSet`：(a) 截断在锁内运行，而
`add_or_create_locked` 明写调用者**必须已持有** `publish_lock`（`:342-345`），唯一的
`deleteStickerSet` 调用点在 `:699` 重新获取同一把非重入 `tokio::Mutex` → **永久死锁**；
(b) 它假设自删后短名可复用，本仓库从未验证；(c) 其失败按步骤 1 的规则会被**永远重试**。

### 步骤 5：`replace_existing` 快照优先重写 + 统一位置规则

⚠️ **v3 的位置再认领不可达 —— 这是 RPC 顺序 bug，且是文档内部矛盾。**
`replace_existing` 在 `:410-412` 用 `?` 解析旧 document，**早于**取锁（`:421`）和快照
（`:422`）。旧 id 悬空时这里直接失败，再认领的代码永远执行不到。

**重写为快照优先**（`:405-526` 整体重构，不是插入 25 行）：

```
upload（锁外）
  → publish_lock
  → getStickerSet，保留完整 Vec<tl::types::Document>
  → 按下面的位置规则选定 target
  → input_document_from_document(:846-853) 构造 InputDocument
  → replaceSticker
  → 后置断言
```

这从最热路径上**删掉** `messages.getCustomEmojiDocuments` 一次往返（净 RPC 收益）。

**前置改造**：`sticker_set_document_ids`（`:528-546`）在 `:545` 丢弃
`access_hash`/`file_reference`，`sticker_set_documents`（`:856-861`）丢弃携带
`short_name` 的嵌套 `set:StickerSet`。步骤 3 的 remove、步骤 3 的 `short_name` 断言、
步骤 5 的断言 (a) 都需要它们，必须返回更丰富的值。

**统一位置规则（替代 v3 的三条件，更短且覆盖更广）**：

```
target := before_ids[k]
仅当  k < before_ids.len()
 且   before_ids[k] 未被【本行以外】的任何 slot 行认领
     → 原位 replace
否则 → blocked_reason（slot 级）+ 告警，绝不盲目 append
```

因为 `UNIQUE(set_id, set_slot_index)`，`(set_id, k)` 处的行按构造就是本行，
所以"被别的行认领"恰好就是不安全的情形。

**这一条同时覆盖**：正常 in-place replace、L1r 认领、`unique_position` 返回 None 的
重复 id 情形、以及 `Some(p != k)` 的错位情形——**即生产 set 7 实际carried 的那种形态**
（v3 的判据只在 `None` 时触发，对真实漂移根本不生效）。安全性论证不再依赖 `unique_position`。

**⚠️ B5：同 peer 并发竞态必须同时修，否则 B1 会把它从"被掩盖"变成"活的且致命"。**
`:413-425` 的锁内重读只在 `None` 分支里，`Some(slot)` 分支跳过且不持锁
（`:407-409` 注释明说），`existing_custom_emoji_id` 取自 `:441` 的陈旧读取；
账号级 `Semaphore::new(1)`（`:875-887`）只串行化 publish、不串行化读取。
懒触发无 in-flight dedup（`refresh.rs:380-384`），bulk pass 是独立 spawn 的任务且自建
service 实例（`app/effects.rs:535`、`refresh.rs:480-491`）。

修法（约 15 行）：

1. **"`before_ids[k]` 被我自己的行认领" 是陈旧读取 → 重试，绝不是 block**
   （那个状态按定义已经是对的）；
2. 在复用路径上镜像分配路径的重读：调用 publisher **之前**重读
   `custom_emoji_slot_by_remote_peer_id`，若 `avatar_hash` 已匹配则返回 `Unchanged`。

**保留 in-place replace**（codex 已在第一轮撤回其硬禁用建议）。

**replace 后置三断言**：`stickers.replaceSticker#4696459a`（`api.tl:2908`）**没有
stickerset 参数**，set 由 document 服务端反推。返回的 `messages.stickerSet` 的嵌套
`set:StickerSet` 带 `short_name`（`api.tl:692-694`），故：

```
(a) set.short_name == request.sticker.set_name
(b) after.len() == before.len()
(c) after[i] == before[i]  for all i != k
```

（安全性的**来源**是上面的位置规则；这三条是针对 TOCTOU 的廉价探测器。）

### 步骤 3/5 共用：窄读端口（**不是**数据字段）

⚠️ v3 说 DB 事实作"约 20 行的数据字段"传入。**这在 replace 路径上不成立**：
`slot_placement` 对已有 slot 在 `:486-494` 就返回了，早于任何计算；`refresh_peer` 在
该分支把 `_alloc_guard` 绑成 `None`（`:410-411`）。所以 replace 路径**既没有快照也没有锁**。
而且候选 id 只在锁内 `:422` 之后才存在——事先无法携带。

**真正的问题是陈旧，不是成本**（一次 20k 行扫描放在头像下载 + Lanczos3 旁边是噪声）。

方案：在 `services` 定义、`SqliteStore` 实现、交给 gateway 的**两方法端口**：

```rust
trait CustomEmojiSlotClaims: Send + Sync {
    async fn set_prefix_ids(&self, set_id: i64, k: i64) -> Result<Vec<i64>, _>;
    async fn claimant_of(&self, custom_emoji_id: i64) -> Result<Option<i64>, _>;  // slot id
}
```

**这不是第 9 节驳回的"架构倒置"**：它是一个端口而不是 store handle，且 gateway 本来就
实现着 services 定义的 trait（`custom_emoji.rs:780`）。配合步骤 4 新建的
`custom_emoji_id` 索引，它把守卫 2 从 20k 行无索引扫描变成 **≤4 次索引查询**，
并**删掉** `db_prefix_ids` 请求字段。

⚠️ **同时删除 v3 §3 里"快照不必在锁内重读"那段论证——它在两条路径上都不成立。**
append 路径上 prefix **就是** `remote[..k]`（并发 replace 会改的正是这一段），
且 prefix 在取得账号级 publish gate（`:875-887`）之前就算好了；良性的
append/replace 重叠会让守卫 1 失败并 seal 掉一个健康 set，与步骤 3 的目的正好相反。

### 步骤 0：post-publish StoreError → 结构化失败（保持中止）

`refresh_peer` 返回 `Result<_, StoreError>`，`refresh_peers` 在 `:300` 用 `?` 传播——
**今天每个 store 错误已经会中止整轮**。步骤 0 只加可观测性，**不改变中止行为**。

`CustomEmojiRefreshFailure`（`:1036-1048`）增加 `store_unavailable: bool`，
在 `record_failure`（`:1004-1012`）提升到 report 级，abort 判断中与 `pool_exhausted`
同等对待。⚠️ **绝不能改成"继续本轮"**：bulk 路径（`:264-273`）每次迭代都是 replace，
而 `replaceSticker` 在 DB 写入之前就已删除旧 document，持久磁盘故障会让每轮最多
`limit`（500）个活 badge 悬空。

### 步骤 6：其余 typed 分类 + 计数器

- 按 RPC error **name** 分类，覆盖 `STICKERS_TOO_MUCH` 与 `STICKERPACK_STICKERS_TOO_MUCH`；
- 修 `failure_class()` 的裸子串 `"owner"`（`:956`）；
- 每 set 连续 append 失败计数器用步骤 4 的 `append_failure_count` 列
  （**不能**挂 per-pass `CustomEmojiRefreshReport`——懒 badge 路径每次新建
  `{ checked: 1, .. }`（`:331-334`），report 作用域计数**恒为 1**）。
  ⚠️ 清零规则：只有该 set 的 **append** 成功才清零；一次成功的 **replace** 不得清零。

**已知限制（记录，不修）**：`operator_alert()` 的三个消费点全是 `log::warn!`，不送达任何人。
项目已有 `[diagnostics] telegram_notify` 通道且生产已开启，接上去是后续项。

### 步骤 7：`/emoji verify` 只读对账

逐位比对远端有序 id 与 `SELECT set_slot_index, custom_emoji_id WHERE set_id=? ORDER BY
set_slot_index`，输出 ALIGNED/DRIFTED、错位位置、孤儿 id、缺失 id。

⚠️ **必须限定为「一次一个 set」**（`/emoji verify <set_index>`，或在现有列表里加按 set 的按钮）：

- 控制通道是单 FIFO 消费者（`app/runtime.rs:45-51,157,177`），10s drain grace（`main.rs:44`）；
  无界的逐 set `getStickerSet` 循环、每次带 600s × 5 的 flood 预算，会复现步骤 3 用
  「上限 4」刚刚掐掉的子系统独占风险；
- 一个漂移的 200-slot set 的输出会**超过 Telegram 4096 字符上限**，需要截断并注明。

⚠️ **需要新开 sticker-set 读接口**：gateway 只以 `CustomEmojiPublisher` +
`CustomEmojiSetDeleter` 到达 app（`main.rs:360-406`），没有任何读接口。

**完整向量比对只作诊断，不作 append 门禁。**

**已知限制**：verify 无法发现"下标正确但贴的是别人头像"的 slot。

## 5. 有意接受的风险

### 5.1 `synchronous=NORMAL`
掉电丢失的 **add/create** slot 写留下"远端有、无 DB 行引用"——步骤 3 自动治愈的形态。
**replace 侧的丢失由步骤 5 的位置规则处理。** 改 FULL 需要第二个连接池，不是"约 15 行"。

### 5.2 告警只到日志
见步骤 6。步骤 3+4+5 落地后失败是 set-local / slot-local 且可自愈的。

### 5.3 单 document 删除对历史消息的影响 —— **发布前需要一次 canary**

对 add/create 的 finalize gap，DB 从未 finalize，桥不可能用过那个 id：
`custom_emoji_slot.custom_emoji_id` 就是**渲染权威**（`render/telegram.rs:835-846` →
`adapters/telegram/sender.rs:1703-1714`），无行引用的 document 按构造不可能被未来渲染取到。

**但 L4 不同**：slot row 已 commit → renderer 已把 id 放进消息
（`pipelines/remote_to_telegram.rs:890`）→ 掉电丢 WAL 后缀 → 重启后 DB 行消失，
但历史消息已引用它 → 截断会删掉它。

**canary**：发一条带 custom emoji 的消息 → `removeStickerFromSet` 删掉该 document →
跨客户端 + 清缓存验证历史消息仍渲染。通过则接受；不通过则 L4 走 seal 而非截断。

> **结论（2026-08-01 记录）：PASS —— 删除 custom emoji 不影响已发消息的渲染。**
> 因此 **L4 保持走截断**，步骤 3 的自愈路径按本文原样实现，无需收窄为 seal。
>
> 证据来源是操作者既往的实测，于本日援引确认；**本 campaign 内未新跑一次 canary**，
> 故无新的执行记录（截图 / message link / 清缓存复验时间点）。若将来要重新审计这条判据，
> 需要重跑，而不是回来找记录。
>
> 这也与上一段的旁证一致：普通的 in-place replace 今天在生产上每个刷新周期都在销毁
> document，若删除会毁历史渲染，早该大面积暴露。

（**步骤 5 不需要扩展这个 canary**：普通的 in-place replace 今天在生产上每个刷新周期
都在销毁 document。）

### 5.4 seal 后的下一次分配是 `createStickerSet`
跳过一个 set 就意味着要创建下一个。`CUSTOM_EMOJI_ABORT_FLOOD_SECS = 300` 在账号级
throttle 时中止 pass 是既定的正确行为。

### 5.5 `purge_one` 的写序
先删远端再删 DB（`:~1358-1381`），崩溃会留下 badge-dead 的 peer。既有问题，非本方案引入。

### 5.6 步骤 5 无法自愈的残余
级联漂移（一次站外删除导致断点之后每个位置都持有邻居的 document）下，
`before_ids[k]` 会被别的行认领 → 走 slot 级 block。**这是有意接受的**：
block 在 `refresh_peer` 构造请求前生效，所以不会每轮白烧下载 + 渲染 + 上传。

## 6. 明确不做

durable request/intent/step 表、mutation sequencer / critical actor、
process-wide capability closure、observation ledger + `blocking_observation_revision`、
`ObservationScope` 值对象与 versioned matcher、硬禁用 ordinary replace、
逐连接 `synchronous=FULL`、给 PNG 注入 per-slot 熵、`/emoji verify` 附带修复动作。

**这个拒绝在三轮后依然成立。** 第三轮的全部漂移是：**一个窄读端口 + 一个 slot 列 +
一个索引 + 一个 `/emoji unseal` 动作 + 一次删掉往返的 RPC 重排**——方向与 19,125 行
那套完全相反，且步骤 5 的统一位置规则比 v3 的三条件**更小**。
任何人若以本轮修复为由重开 durable provenance，应被指出这个 delta。

## 7. 规模、构建顺序与发布约束

| 步骤 | 内容 | 生产行 |
|---|---|---:|
| 4 | 阻断状态 migration + 索引 + 双值 allocator + `unseal` + 列表露出 | ~145 |
| 1 | 布局门禁 + typed `LayoutDrift` 穿透 + 判定规则 + panic 安全 | ~165 |
| 2 | 前缀保持后置条件 | ~40 |
| 3 | 尾部截断（5 条守卫 + 后置断言）+ 窄读端口 | ~185 |
| 5 | `replace_existing` 快照优先重写 + 统一位置规则 + B5 竞态 + 后置三断言 | ~125 |
| 0 | StoreError 结构化（保持中止） | ~30 |
| 6 | 其余 typed 分类 + 计数器 | ~120 |
| 7 | `/emoji verify`（单 set）+ 读 seam | ~300 |
| | **生产合计** | **~1110** |
| | **测试** | **~700–900** |

约为 19,125 行的 **5–6%**。

### 构建顺序 ≠ 发布顺序

```
构建：4 → 1 → 2 → 3 → 5 → 0 → 6 → 7
```

步骤 4 必须**最先**：1 / 3 / 5 都要写 seal 或 slot block，没有存储位置就编译不过。

```
发布：步骤 1–2 不得在缺少 步骤 3、4、5 以及 seal 露出 + /emoji unseal 的情况下发布
      步骤 0 不得单独发布
      步骤 1 与 步骤 5 的 B5 修复必须同时发布
```

⚠️ **B1 与 B5 联锁**：今天同 peer 的陈旧 old-id 竞态被"锁前 RPC 先失败"掩盖着；
B1 重排后它变成活的，缺 B5 则致命。

⚠️ **步骤 5 是步骤 3 守卫的前置条件，不是低风险尾巴。** 它删掉的两处兜底是**唯一不持
`allocation_lock` 的 append**（`:407-411`），会把一个活着的、尚未落库的 document 追加到
**正是步骤 3 要删除的尾部区域**。而且步骤 5 现在是**所有 1599 个已 badge peer 都要走的
最热路径的重写**，必须承担本计划中**最重**的回归覆盖，而不是最轻。

## 8. 可测试性是设计约束，不是事后补救

现有 fake gateway（`custom_emoji.rs:1020-1101`）**整个替换** `publish_new`/`replace_existing`，
所以步骤 1/2/3/5 新增的一切都在那个 seam **之下**——按 v3 的写法，§8 的 9 个测试**只有 3 个
写得出来**。

**约束**：步骤 1/2/3/5 的每个决策必须是**纯函数**

```
(remote_ids, k, db_prefix, claimed, old_id) -> Plan
```

gateway 退化为「执行这个 Plan」。这样决策可单元测试，需要 DB 的判断留在 service / 读端口侧。

### 必须补的回归测试

- **注入一个孤儿，断言 allocator 仍能前进**
- replace 成功 / DB 失败 → 下次由统一位置规则修复
- **同 peer 并发 refresh（B5）→ 重试而非 block**
- `remote.len() < k` → seal 且不 panic
- 跨 set 同 id 的尾部（守卫 2）；尾部 id 同时在 prefix 中（守卫 3）；尾部 > 4 → seal
- sealed set 0 / 连续 sealed / sealed 是最后一个 set / `total_slots` 非 capacity 整数倍
- `lowest_free` vs `lowest_usable` 三种判读
- 同长度 id 漂移、`idx=199/len=200`、count 不变的去重、`NotModified`
- `/emoji unseal` 后分配恢复
- 单 document 删除的历史渲染 canary（§5.3）

## 9. 评审留痕

三轮独立评审（每轮 4 个分角度对抗 agent + 1 个 xhigh 裁决者），codex 三轮独立复审。
第三轮裁决 `stopReviewing: true`。

**codex 主动撤回的自身设计条款**：ordinary replace 硬禁用、`ObservationScope` +
versioned matcher、`blocking_observation_revision`、完整 durable request/intent/step、
MutationSequencer/critical actor、process-wide capability closure、逐连接 `synchronous=FULL`。

**裁决者驳回的过度声称**：「守卫是循环论证」（`custom_emoji_id` 就是渲染权威）、
「adapter 无 store 故需架构倒置」、全部 seal 穿线修法、`synchronous=FULL` 作 major、
per-slot PNG 熵、完整向量作 append 门禁、「告警到不了人」作 blocker、给 verify 加修复动作、
「步骤 5 在任何成本下不可实现」（真正障碍是 RPC 顺序）、「再认领会持久制造共享指针」
（认领后紧接的 replace 会铸造新 id）、「步骤 0 需要独立错误路径」（今天已经全部中止）。
