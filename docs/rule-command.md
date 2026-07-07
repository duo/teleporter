# `/rule` — 运行时发送者规则管理

`/rule` 在运行时（无需重启）增删改「远端发送者规则」（remote sender rules）。规则存于 **DB**，由 **Telegram 交互命令**管理,只作用于 **remote → Telegram** 方向。

## 1. 规则模型

一条规则匹配一个**远端发送者**（发送者恒为 user：群消息的发送者是群成员，私聊对端也是 user），施加最多三种**相互独立**的效果：

| 效果 | 作用 |
|---|---|
| **filter** | 整条丢弃（不渲染、不写 mapping） |
| **collapse** | 正文/caption 标成 Telegram spoiler，photo/document/video 媒体也带 spoiler flag（点开才显）；voice/sticker 无该能力照常发；sender 头部仍可见 |
| **rename** | 覆盖显示名；原名作为 Telegram spoiler 跟在后面（点开才显）：`新名 (原名):`（整个 `(原名)` 一起被遮，括号点开后把原名与新名清晰区隔） |

三者**可叠加**（如 collapse + rename）。**filter 在应用时优先**：开了 filter 整条丢弃，另两者 moot（仍可设置）。

规则**永远全局**（对所有聊天生效），**只认发送者**，无 per-chat 范围。每个发送者**一行**记录。

发送者 key 简化为 `(im_type, remote_id)`，`peer_type` 恒为 `User`（冗余，不存）。

## 2. 存储

### 2.1 表 `remote_sender_rule`（每发送者一行）

```sql
-- 见 migrations/0001_baseline_schema.sql：代理键 id + (im_type, remote_id) 唯一索引承担逻辑主键。
CREATE TABLE remote_sender_rule (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  im_type      TEXT NOT NULL,
  remote_id    TEXT NOT NULL,
  filter       INTEGER NOT NULL DEFAULT 0,   -- bool
  collapse     INTEGER NOT NULL DEFAULT 0,   -- bool
  rename_name  TEXT,                          -- NULL = 未改名
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL
);
CREATE UNIQUE INDEX remote_sender_rule_unq_sender ON remote_sender_rule (im_type, remote_id);
```

无 config seed、无 config 共存：`[[rules.remote_sender]]` 配置项移除，规则只在 DB。

### 2.2 `message_mapping` 加一列 `remote_sender_id TEXT`

写 mapping 时填入消息发送者 id：remote→tg resolver 从 `sender.identity` 取 `remote_id` 存进 `ResolvedStage`，mapping draft 再从 stage 读（`sent_mapping_draft` 手里只有 `ResolvedStage`、没有 message，详见 §7）。`im_type` 从 mapping 的 chat → endpoint 取，`peer_type` 恒 User。用于：回复一条桥接消息时，反查出**发送者**（含群成员）→ 直接开 ta 的面板。老 mapping 无此列 → 回复时退回搜索列表。

### 2.3 新增 store 方法

- `upsert_remote_sender_rule(im_type, remote_id, filter, collapse, rename_name)` — `ON CONFLICT(im_type,remote_id) DO UPDATE`。无外键到 `remote_peer`（可管理未缓存过的发送者）。
- `remote_sender_rule(im_type, remote_id) -> Option<StoredSenderRule>`、`clear_remote_sender_rule(...)`、`list_remote_sender_rules()`。
- `search_remote_peers(keyword, limit, offset) -> {items, total}` — 镜像 `list_remote_chats_for_link`，同样的 LIKE 转义。
- `remote_chat_by_id(remote_chat_id) -> Option<RemoteChatKey>` — 回复私聊消息时由 chat 反推发送者。

## 3. 热路径策略

`StoreBackedSenderRulePolicy { snapshot: Arc<ArcSwap<RemoteSenderRuleSet>> }`，实现 `ResolvedMessagePolicy`：每条消息只读内存快照（零 DB）。每次规则变更：DB 提交 → `rebuild_from(store)` 重载全表 → `ArcSwap::store`（提交后排序；在途渲染最多读到旧快照一拍，可接受）。

替换 `server.rs` 里 `Arc::new(RemoteSenderRuleSet::new(config...))`；句柄同时交给控制服务用于变更后 rebuild。

底层 `RemoteSenderRuleSet` 的应用语义保持**叠加**（filter 命中即 Skip；否则 collapse 置 `body_spoiler`、rename 置 `sender_name` + `renamed_from`）。

## 4. 交互

### 4.1 入口

| 触发 | 解析 | 结果 |
|---|---|---|
| `/rule` | — | LIST 第 0 页 |
| `/rule <关键词>` | — | LIST 第 0 页，关键词过滤（`<关键词>` 一律当搜索词） |
| `/rule`（回复桥接消息） | `reply_to` → `message_mapping_by_telegram` → `remote_sender_id`（群成员也行；老 mapping 无列时私聊由 chat 反推发送者） | 直接开该发送者 PANEL（`from_list=false`，无 `< Back`） |
| `/rule`（回复无法解析） | 无 mapping，或群成员老 mapping 无 `remote_sender_id` | 退回 LIST 第 0 页，顶部加一行提示说明为何落到列表（非死胡同；列表自带 Cancel/搜索） |

### 4.2 屏幕

**LIST**（镜像 `/link`：分页 + 关键词 + Cancel）
```
Rules: "张"
[ 🚫 👤 张三 (wxid_abc) ]        ← 行首 marker = 已设规则(🚫filter 🙈collapse ✏️rename，可叠加)
[ 🙈✏️ 李四 (wxid_def) ]
[     王五 (wxid_ghi) ]
   [< Prev]   [Cancel]   [Next >]
```

**PANEL**（一个发送者；状态每次现读 DB。callback token 单次消耗，但每次操作都 Edit 重渲染、发回带新 token 的按钮，所以正常单击流不断链；只有对同一条**旧**按钮快速重复点击时第二下会撞上「Control action expired」——无害，重开即可）
```
Rule for 👤 张三 (wxid_abc) @ wechat
Current: 🙈 Collapse + ✏️ "客服小张"
[ 🚫 Filter:   off ]            ← 独立 toggle
[ 🙈 Collapse: on  ]            ← 独立 toggle
[ ✏️ Rename: "客服小张" ]  [ ✕ ]  ← 点名=改/设；✕=只清 rename（仅已设时显示）
[ 🗑 Clear all ]                ← 清空该发送者全部规则（仅有规则时显示）
   [< Back]            [Close]   ← Back 仅从列表进来时；Close 同时清掉挂起的改名
```

**RENAME 提示**（点 Rename → **把面板这条消息原地 Edit 成输入提示**，唯一按钮是 Cancel；不再用 ForceReply）
```
✏️ Renaming 张三 (wxid_abc)
Current: "客服小张"        ← 仅当已设名字时显示
Send the new display name (max 128 chars), or tap Cancel / send /cancel to abort.
                                   [ Cancel ]
```

### 4.3 改名捕获（面板绑定，原地编辑）

- 点 `✏️ Rename` → 给 **该 admin 聊天** 挂一个 `PendingRename{ sender, panel_message_id, page, keyword, from_list }`（30 分钟 TTL），并把**面板消息原地 Edit 成上面的输入提示**（带 Cancel 按钮）。挂起里存了面板的 msg-id 与渲染上下文,以便捕获后把面板原地还原。
- **下一条 admin 纯文本消息**（同 chat）→ 当作名字：写库 + rebuild 快照 + **把面板原地 Edit 回去、直接显示新名**（无单独「Renamed」消息，全程一条消息）。名字过长/为空 → 面板原地还原、顶部加一行 `⚠️ …unchanged`,规则不变。
- **出口**：输入名字 / 点 `Cancel`（原地还原面板 + evict 挂起；自包含，`/cancel` 之后仍可用）/ `/cancel`（evict 挂起 + 回一条确认）/ 点面板 `Close` / 30 分钟超时。
- **斜杠命令逃生**：挂起期间若发的是 `/xxx` 命令 → 当命令执行并取消挂起，**不当名字**。
- **按 chat 键控（非 chat+topic）**：callback query 不带 topic,无法让「挂起」与「捕获」按 topic 对齐（强行按 topic 键控会在 forum 里 miss → 更糟:把名字 relay 出去）。可接受的边角:forum 管理群里,在某 topic 挂起的改名会被该 chat **任意 topic** 的下一条 admin 文本消费;仍隐私安全（文本被消费、绝不转发）且可恢复（Cancel）。
- **隐私护栏（正确性，非 UX）**：捕获在 **grammers 入口层、消息进桥之前**完成,绝不能把名字转发到对端。
- **为什么不用 ForceReply**：ForceReply 的 markup 持久挂在消息上,各客户端「已用/已关」状态本地不同步 → 多设备下手机端每次进会话反复弹输入框、点 ✕ 无效（已知客户端坑）。原地 Edit 面板既无此坑,又不刷屏、还能改完自动刷回。

### 4.4 状态转移

`R`=新回复消息 · `E`=原地编辑（面板消息）

| From | Event | 效果 | Render | To |
|---|---|---|---|---|
| — | `/rule [kw]` | — | R | LIST |
| — | `/rule` reply→发送者 | 解析 sender | R | PANEL(from_list=false) |
| — | `/rule` reply 无解 | 反查无 sender | R(LIST + 顶部提示) | LIST |
| LIST | `RulePage{p,kw}` | — | E | LIST |
| LIST | `RuleOpen{sender,...}` | 读规则 | E | PANEL(from_list=true) |
| LIST | `Cancel` | — | E(`<del>`) | terminal |
| PANEL | `RuleToggle{Filter}` | flip filter + rebuild | E | PANEL |
| PANEL | `RuleToggle{Collapse}` | flip collapse + rebuild | E | PANEL |
| PANEL | `RuleRenamePrompt` | 挂 PendingRename(含 panel msg-id+上下文) | E(面板→输入提示) | RENAME |
| PANEL | `RuleClearName` | rename_name=NULL + rebuild | E | PANEL |
| PANEL | `RuleClearAll` | delete 行 + rebuild | E | PANEL(none) |
| PANEL | `< Back` | — | E | LIST |
| PANEL | `Close` | evict 挂起 | E(`<del>`) | terminal |
| RENAME | admin 纯文本 | upsert rename + rebuild | E(提示→面板,显示新名) | PANEL |
| RENAME | `RuleRenameCancel`(Cancel 按钮) | evict 挂起 | E(提示→面板) | PANEL |
| RENAME | `/cancel` | drop 挂起 | R(`<del>`) | (提示仍在,Cancel 按钮可还原) |
| RENAME | `/其它命令` | drop 挂起 + 执行命令 | — | — |
| RENAME | 超时后再发 | take→None,不劫持 | 正常流程 | — |
| ANY | token 过期(30min) | — | E(`Control action expired`) | terminal（现有 runner None 分支） |

PANEL 的 toggle/clear 回调携带 `from_list`，再渲染时原样回传——所以从 reply 进来的面板（`from_list=false`）反复 toggle 也始终只有 `Close`、不会冒出 `< Back`。

### 4.5 边界

- **token 过期/消耗**：callback token **单次消耗**（`control_runner` 对所有 callback `take`；过期复用其 None 分支回「Control action expired」）。每次操作都 Edit 重渲染、发回带新 token 的按钮，所以正常单击不断链；唯一边角是对同一条旧按钮快速重复点击——第二下 token 已被取走 → 过期提示，无害，重开面板即可。
- **陈旧面板**：`Current:` 与 toggle 现读 DB，每点自纠。
- **双击 toggle**：单击后旧按钮即失效、新按钮已是当前态；正常操作翻两次回原态、无害。仅「连点同一条旧按钮」会撞过期提示（见上）。
- **无 mapping / 无花名册行**：PANEL 身份来自 callback key，规则表无外键，照样可管。
- **每屏有出口**：LIST→Cancel；PANEL→Close(+Back)；RENAME→`Cancel` 按钮/`/cancel`/命令/Close/超时；过期点→terminal。无死胡同。

## 5. 渲染：`新名 (原名):`（原名为 spoiler）

- `DisplayContext.renamed_from: Option<String>`（default None）。rename 命中时 `sender_name=Some(新)` + `renamed_from=Some(原)`。
- `render/telegram.rs::push_sender_header` 两个分支（有/无 badge）：在 name 后、结尾 `:` 前，当 `renamed_from==Some(orig)` 时追加**一个空格 + `(原名)`**，对 `(原名)` 段（含括号）加 Spoiler entity（非加粗）——括号一并被遮、点开后把原名与新名区隔。offset/length 用 `utf16_len`（CJK 多单元；括号各占 1 单元）。
- 仅在 rename 生效时出现。头像 custom-emoji 徽章不受影响，与原名 spoiler 形成双重标识。

## 6. 改动清单

- 迁移：`remote_sender_rule` 表 + `message_mapping.remote_sender_id` 列。
- store：`rule.rs`（CRUD）、`peer.rs`（`search_remote_peers`、`remote_chat_by_id`）、`mapping.rs`（写读 sender id）。
- domain：`DisplayContext.renamed_from`。
- services：`StoreBackedSenderRulePolicy`（ArcSwap）；`RemoteSenderRuleSet` 应用语义保持叠加。
- render：`push_sender_header` spoiler 原名。
- control：`/rule` 解析、`TelegramControlRequest::Rule`、callback 变体（`RulePage/RuleOpen/RuleToggle/RuleRenamePrompt/RuleRenameCancel/RuleClearName/RuleClearAll/RuleClose`）、`control_service` 的 LIST/PANEL 处理、改名走**面板原地 Edit 输入提示**（无 ForceReply）、`PendingRename` 缓存（按 chat,存面板 msg-id+上下文）、grammers 入口拦截。
- 移除 config `[[rules.remote_sender]]`。
- pipeline：写 mapping 带 sender id；回复反查发送者。
- 测试 + 本文档。

## 7. 设计要点

以下记录几个非显然的实现决策与其理由（按符号名定位，不给行号）。

- **sender id 在 resolver 抓取,不在 draft 处**：`sent_mapping_draft` 持有的是 `PipelineContext<ResolvedStage>`,手里只有 `common.source` + `stage`,**没有 message**。所以 `message_mapping.remote_sender_id` 的来源是 resolver:remote→tg resolver 从 `sender.identity == Remote(key)` 取 `key.remote_id`(群消息即群成员),存进 `ResolvedStage.remote_sender_id`,draft 再从 `self.stage` 读。`SourceMessageRef::Remote{chat,..}` 的 `chat` 是**会话**不是发送者——群消息里二者不同,故必须单独抓 sender。tg→remote 方向填 `None`。

- **reply→发送者的读路径**：`TelegramCommandInput.reply_to_message_id`(command 分支复用 relay 分支的 `reply_to_message_id_from_reply_header`)→ `RuleList{keyword, reply_to_message_id}` → planner(keyword 优先;无 kw + 有 reply → `OpenRuleForReply`;否则 `ShowRuleList`)→ `control_service::resolve_sender_from_reply`:`message_mapping_by_telegram` 有 `remote_sender_id` 用之(im_type 由 `remote_chat_by_id` 的 endpoint 取);无该列的旧行私聊 `peer_type == User` 时由 chat 反推发送者,群消息则 `None`。命中开 `rule_panel(from_list=false)`,未命中退回 `rule_list(notice=…)`。reply 入口是**纯 service 路径**(`OpenRuleForReply`,Reply mode 新消息),不引入新 callback 变体——只把 `from_list` threaded 进已有的 `RuleToggle`/`RuleClearName`/`RuleClearAll` callback,再渲染原样回传,使 reply 面板始终只有 `Close`。

- **未解析回退 = LIST + 提示(非 error+terminal)**：reply 反查不到发送者时退回 LIST 第 0 页并在顶部加一行提示(`rule_list` 的 `notice` 形参,仅此路径传非空)。选 LIST 而非「回执错误 + terminal」,是为了与 §4.5「每屏有出口、无死胡同」一致——列表自带 Cancel/搜索。

- **改名走面板原地 Edit,不用 ForceReply**：ForceReply 的 markup 持久挂在消息上,各客户端「已用/已关」状态本地不同步,会导致手机端反复弹输入框、点 ✕ 无效。改名因此用面板这条消息**原地 Edit 成输入提示**(唯一 `Cancel` 按钮 = `RuleRenameCancel` callback);`PendingRename` 额外存 `panel_message_id + page + keyword + from_list`(经 `RenameSubmit` 带回),捕获后 `submit_rename` 按 `panel_message_id` 把面板 Edit 回去直接显示新名(无单独确认消息),过长/空则原地还原 + `⚠️ unchanged`。详见 §4.3。

- **改名捕获无 TOCTOU**：捕获在 grammers 入口层用 `take`(消费)并把 sender 一起带进 `RenameSubmit`(而非 peek-at-ingress + take-at-runner),不存在读后被改的窗口。TTL 过期后 `take → None`,文本走正常 relay(§4.4 文档化的可接受行为);空白消息(如无 caption 的媒体)不消费挂起、照常 relay。`main.rs` 建**一份** `PendingRenameCache`,clone 进 mapper、再经 `BridgeServerDependencies` → `BridgeAppComponents` 进控制服务——两端共享同一缓存。

- **`PendingRenameCache` 按 chat 键控(非 chat+topic)**：callback query 不带 topic,若按 `(chat_id, topic_id)` 键控,在 forum topic 里 arm = `(chat, None)` ≠ capture = `(chat, Some(topic))` → miss → **把名字 relay 给对端**(隐私 bug)。故按 chat 键控;可接受的边角(同 chat 任意 topic 的下一条 admin 文本消费挂起)见 §4.3,仍隐私安全(文本被消费、绝不转发)且可恢复(Cancel)。

- **热路径快照展开**：callback 把 sender 拆成 `im_type: ImType` + `remote_id: String`(均 Hash),不携带 `RemotePeerKey`;面板名字现读 `store.remote_peer_by_key`(无花名册行回退到 raw id);toggle 翻转后若三效果全空则 `clear_remote_sender_rule` 删行,否则 `upsert`,再 `rebuild_sender_rule_snapshot`;`stored_to_rules` 把独立 flag 展开成叠加规则。生产装配(`from_runtime_config`)与控制服务共享同一 `Arc<ArcSwap>`,`/rule` 改动免重启即刻生效。

- **部署注意(去 config rules)**：config `[[rules.remote_sender]]` 已移除,规则只在 DB。`deny_unknown_fields` 下线上 config.toml 若仍有 `[rules]` / `[[rules.remote_sender]]` 会启动解析失败——升级镜像前先把规则迁进 DB(用 `/rule`)并删掉该段。
