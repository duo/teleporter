# 数据模型与表结构设计

本文整理核心数据模型的命名、表结构和迁移方向。

## 设计原则

* 绑定关系只支持一对一：
  * 一个 `direct_link` 绑定一个 Telegram chat 和一个 `remote_chat`。
  * 一个 archive topic 对应一个 `remote_chat`。
* 不做 broadcast。
* 消息映射不强制一对一：一条远端消息可以产生一条或多条 Telegram 消息。
* 一条 Telegram 消息不会被拆成多条远端消息；媒体 caption 保存在 `MediaPart.caption`，但 Telegram -> OneBot 发送时**刻意不随行**（部分远端会把复合消息拆成第二条不可追踪的消息），caption 只进 `message_mapping.content` 预览列——见 docs/rendering-rules.md 的说明。
* 一条远端消息产生多条 Telegram 消息时，用本地 `remote_part_id` 区分每个映射 part。
* 不做 outbox 表和重启恢复。
* 顺序处理用进程内 per-source pipeline lane 保证。
* Telegram 侧继续用 `tg_chat_id` / `tg_msg_id` 命名；只有需要重建 `PackedChat` 的表才存 `tg_packed_type`。
* QQ/WeChat 侧：
  * `remote_peer` 表示平台级远端对象本体，例如用户或群，不带 endpoint 登录态。
  * `remote_chat` 表示某个 endpoint 下可发送/接收的会话，引用 `remote_peer`。

## 核心实体

### `remote_peer`

远端 IM 平台上的可寻址对象，用来统一存用户和群的基础资料。

身份：

```text
(im_type, peer_type, remote_id)
```

示例：

```text
(qq, user, 123456)
(qq, group, 123456)
(wechat, user, wxid_xxx)
(wechat, group, xxx@chatroom)
```

字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | integer | 本地主键 |
| `im_type` | text | `qq` / `wechat` |
| `peer_type` | text | `user` / `group` |
| `remote_id` | text | QQ 号、wxid、group_id 等远端原始 ID |
| `profile_name` | text nullable | 平台级资料名缓存，例如用户昵称或群名；不保证等于某个登录账号看到的备注名 |
| `avatar_url` | text nullable | 远端头像 URL |
| `avatar_hash` | text nullable | 远端头像原始 bytes 的 hash，用于判断头像是否变化 |
| `avatar_checked_at` | integer nullable | 头像/emoji 刷新轮转游标。头像扫描按最旧优先（`ORDER BY COALESCE(avatar_checked_at, 0)`），custom-emoji 扫描按最新优先（`... DESC`）——emoji pass 跑在头像 pass 之后，优先处理刚刷过 hash 的 peer |
| `created_at` | integer | 创建时间 |
| `updated_at` | integer | 最近一次 upsert 时间。消息路径的 upsert（不带资料字段）也会无条件刷新它，所以它不等于"资料/头像最近一次成功刷新时间" |

约束：

```text
unique(im_type, peer_type, remote_id)
```

同一个 QQ/WeChat 用户可能被不同登录账号看到不同备注名，所以 `remote_peer.profile_name` 只作为平台资料缓存和兜底显示。具体会话名放在 `remote_chat.display_name`，消息正文里的发言人显示名优先使用事件里的 sender 快照。

`avatar_hash` 是带 scheme 前缀的指纹，按头像来源分三种：`dhash:<hex>`（QQ 感知哈希，按 Hamming 距离比较）、`url:<path>`（WeChat 内容寻址，只取 URL 的 path 部分以避免 scheme/CDN 镜像漂移误判）、以及 `fnv1a64:<hex>`（原始 bytes 兜底）。它只用于本地变更检测，不是安全校验，也不表示 Telegram custom emoji 图片内容的 hash。头像 URL 变化和头像 bytes 变化都由后台头像刷新服务处理。

群成员列表刷新只写 `remote_peer`，不创建 `remote_chat`，也不引入 `remote_chat_member`。因此 endpoint connect hook 后续的头像 hash 和 custom emoji 刷新按 `im_type` 扫描候选，而不是只扫当前 endpoint 下已有 `remote_chat` 的 peer；这保持头像资源的平台级语义，也避免为了“谁在某个群里出现过”单独加关系表。

### `remote_chat`

某个 endpoint 下的远端会话，是发送消息、查绑定、归档 topic 的核心外键。

不同登录账号看到同一个远端对象时，会产生不同的 `remote_chat`，但可以指向同一个 `remote_peer`。例如两个 QQ 登录号都能看到用户 C，它们对应两个会话记录，但头像 slot 仍只跟 `remote_peer(qq, user, C)` 绑定。

字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | integer | 本地主键 |
| `endpoint` | text | 远端 IM 登录连接，例如 `qq:10001` |
| `remote_peer_id` | integer | 外键，指向 `remote_peer.id` |
| `display_name` | text nullable | endpoint 视角下的会话名，例如好友备注、群名 |
| `created_at` | integer | 创建时间 |
| `updated_at` | integer | 更新时间 |

约束：

```text
unique(endpoint, remote_peer_id)
```

`remote_chat` 不再单独存 `chat_type` / `target_id`。发送到 OneBot 时根据关联的 `remote_peer.peer_type` 和 `remote_peer.remote_id` 得到目标：

* `peer_type = user` -> private message，目标 ID 是 `remote_peer.remote_id`。
* `peer_type = group` -> group message，目标 ID 是 `remote_peer.remote_id`。

命名约定：

* `remote_chat_id` 只表示 `remote_chat.id` 数据库主键。
* `RemoteChatKey` 表示逻辑身份：`{ endpoint, peer_type, remote_id }`。
* `RemoteChatKey` 只用于代码查找/upsert，不作为数据库字段存储。
* `remote_peer` / `remote_chat` 默认不删除，也不软删除；解绑和删除 archive 只操作关系表。

### `direct_link`

一个 Telegram chat 和一个 `remote_chat` 的直接绑定。

字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | integer | 本地主键 |
| `tg_packed_type` | integer | grammers `PackedType`，用于重建 `PackedChat` |
| `tg_chat_id` | integer | Telegram chat id |
| `remote_chat_id` | integer | 外键，指向 `remote_chat.id` |
| `created_at` | integer | 创建时间 |
| `updated_at` | integer | 更新时间 |

约束：

```text
unique(tg_packed_type, tg_chat_id)
unique(remote_chat_id)
```

`tg_packed_type` 不是业务上的 chat type。它用于区分 `User`、`Chat`、`Megagroup`、`Broadcast`、`Gigagroup` 等 grammers packed chat 类型。

`direct_link.tg_chat_id` 不能等于任何 `endpoint_archive.tg_chat_id`。archive 根 forum group 是归档容器，不允许用户手动绑定到某个 `remote_chat`；archive group 内的 topic 关系只由 `archive_topic` 自动维护。store 层会拒绝这类写入，control/link service 也应该在用户操作时给出明确错误。

### `endpoint_archive`

一个 endpoint 对应一个 Telegram forum group。该 endpoint 下的多个 `remote_chat` 会进入这个 forum group 下不同 topic。

字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | integer | 本地主键 |
| `endpoint` | text | 远端 IM 登录连接 |
| `tg_chat_id` | integer | Telegram forum group chat id |
| `created_at` | integer | 创建时间 |
| `updated_at` | integer | 更新时间 |

约束：

```text
unique(endpoint)
unique(tg_chat_id)
```

这里不存 `tg_packed_type`，因为 archive 目标必须是 Telegram forum megagroup，发送时固定使用 `PackedType::Megagroup`。

`endpoint_archive.tg_chat_id` 不能复用已经存在的 `direct_link.tg_chat_id`。如果用户希望把某个 archive topic 单独同步到一个独立 Telegram group，应新建另一个 Telegram group，并给对应 `remote_chat` 建 `direct_link`；不要把 archive 根 group 本身作为 direct link 目标。

### `archive_topic`

archive forum 下一个 topic 和一个 `remote_chat` 的对应关系。

字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | integer | 本地主键 |
| `archive_id` | integer | 外键，指向 `endpoint_archive.id` |
| `tg_topic_id` | integer | Telegram forum topic id |
| `remote_chat_id` | integer | 外键，指向 `remote_chat.id` |
| `title` | text nullable | 活 topic 当前在 Telegram 上携带的标题，创建/重建/改名成功时记录。`NULL` = 行早于迁移 0003（真实标题未知）= 待同步 |
| `created_at` | integer | 创建时间 |
| `updated_at` | integer | 更新时间 |

约束：

```text
unique(remote_chat_id)
unique(archive_id, tg_topic_id)
```

`title` 服务归档 topic 的懒改名：topic 标题创建即定格，而名字学习（profile enrich）发生在创建之后，所以 resolve 在既有 topic 路由上把 `title` 与当前 display name 推出的期望标题做纯字符串比较——不一致（含 `NULL`）才发一次 `editForumTopic`，成功后写回本列；名字未变时零 RPC。写入与比较的都是有效标题（创建/改名共用一处 128 字符 clamp），超长名不会反复触发改名。改名失败只记日志，消息照常投递、本列不更新；同一（topic，期望标题）在退避 TTL 内不再发 RPC，TTL 过后（或名字再次变化时立即）重试。

### `message_mapping`

远端消息 part 和 Telegram message 的映射记录。

这张表刻意不存 `direction`。一行表示某个 `remote_msg_id + remote_part_id` 对应某条真实 Telegram message。普通消息的 `remote_part_id` 固定为 `0`；一条远端多图消息渲染成 Telegram album 时，同一个 `remote_msg_id` 下会产生多个 `remote_part_id`。

`remote_part_id` 不是 renderer 的数据库字段。renderer 只产生本地 `render_item_id`；发送成功后，`Deliver` 根据 source context、`render_item_id` 和 Telegram 返回的 message id 生成 mapping draft，pipeline runner 再写入这张表。remote -> Telegram 方向直接把 `render_item_id` 存成 `remote_part_id`。

字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | integer | 本地主键 |
| `remote_chat_id` | integer | 外键，指向 `remote_chat.id` |
| `remote_msg_id` | text | 远端消息 ID |
| `remote_part_id` | text | 本地 part 标识，普通消息固定为 `0` |
| `remote_sender_id` | text nullable | 远端发言人 ID。只有 remote -> Telegram 方向写入，用于 `/rule` 回复定位到具体发言人（群成员 id 不同于群 chat）；未记录发言人的旧行为 `NULL`，回退到按 chat 推导。 |
| `tg_chat_id` | integer | Telegram chat id |
| `tg_msg_id` | integer | Telegram message id |
| `content` | text | 预览/诊断文本，不保证完整还原原消息 |
| `status` | integer | 映射状态，`sent = 0`，`recalled = 1` |
| `created_at` | integer | 创建时间 |
| `updated_at` | integer | 更新时间 |

约束：

```text
unique(remote_chat_id, remote_msg_id, remote_part_id)
unique(tg_chat_id, tg_msg_id)
```

`message_mapping` 不存 `tg_packed_type`。需要发送 Telegram 消息时走 `direct_link` 或 `endpoint_archive` 路由；查消息映射时 `tg_chat_id + tg_msg_id` 已足够。

`message_mapping` 不承担失败记录职责。发送失败且没有目标消息 id 时写 diagnostics；已经成功发出的消息后来被远端撤回时，才把对应 mapping 标记为 `recalled`。这样 mapping 始终表示“曾经存在过的跨平台消息对应关系”。

Telegram album 的 `grouped_id` 不进入表结构。它只能表示多条 Telegram message 属于同一个 album，不能作为 album 整体消息 ID 使用。对 remote -> Telegram 来说，`remote_chat_id + remote_msg_id` 已经能表达“这些 Telegram 消息来自同一条远端消息”；对 Telegram -> remote 来说，不聚合 album。

reply/recall 规则：

* Telegram 用户回复 album 中任意一张图时，用被回复的 `tg_msg_id` 查到对应 `remote_msg_id`，发回远端时回复这条远端消息。
* 远端撤回一条多 part 消息时，用 `remote_chat_id + remote_msg_id` 查出所有 Telegram 消息。保留原消息，只向其中一个 Telegram 消息发送撤回提示。
* 如果需要选择主消息，使用 `remote_part_id = '0'` 作为默认目标。
* 查询同一远端消息的多个 part 时，`remote_part_id` 按数字语义排序；普通消息固定为 `0`。

### `custom_emoji_set`

bot 管理的 Telegram custom emoji set。

字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | integer | 本地主键 |
| `set_index` | integer | 池化编号 |
| `set_name` | text | Telegram set name |
| `created_at` | integer | 创建时间 |
| `updated_at` | integer | 更新时间 |

约束：

```text
unique(set_index)
unique(set_name)
```

命名规则：

```text
teleporter_ce_<set_index>_by_<bot_username>
```

### `custom_emoji_slot`

一个 `remote_peer` 对应一个 custom emoji slot。

字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | integer | 本地主键 |
| `slot_number` | integer | 全局 slot 序号 |
| `remote_peer_id` | integer | 外键，指向 `remote_peer.id` |
| `set_id` | integer | 外键，指向 `custom_emoji_set.id` |
| `set_slot_index` | integer | set 内位置 |
| `avatar_hash` | text | 这个 slot 当前对应的 `remote_peer.avatar_hash` |
| `custom_emoji_id` | text | 发送 `custom_emoji` entity 时使用 |
| `created_at` | integer | 创建时间 |
| `updated_at` | integer | 更新时间 |

约束：

```text
unique(slot_number)
unique(remote_peer_id)
unique(set_id, set_slot_index)
```

> 注意：`custom_emoji_id` **不是**唯一的。两个不同 remote peer 可以合法地映射到同一个 custom emoji document——内容相同的头像会渲染成字节相同的 PNG，Telegram 把它们 dedup 成同一个 sticker document。如果在 `custom_emoji_id` 上建 unique 索引，这种情况会以 `UNIQUE constraint failed` 被拒绝，破坏任何含重复头像的群的 refresh，所以 schema 刻意不在 `custom_emoji_id` 上建 unique 索引。

`custom_emoji_id` 是 Telegram custom emoji 的稳定显示身份。`Render` 阶段用它生成 Telegram `custom_emoji` entity；头像更新时，Telegram adapter gateway 也可以用 `set_name + custom_emoji_id` 从 sticker set 里重新定位旧 document，再执行替换。这里不存 Bot API 风格的 `file_id`，避免把 MTProto/grammers 不能直接消费的编码塞进业务表。

`avatar_hash` 用来判断 slot 是否过期：如果 `remote_peer.avatar_hash` 已更新，而 `custom_emoji_slot.avatar_hash` 仍是旧值，custom emoji refresh service 会复用同一个 slot 替换 Telegram 资源，并把 slot 的 `avatar_hash` 更新为新值。

store 层暴露 typed API，而不是让 custom emoji 管理器手写 SQL：

* `upsert_custom_emoji_set(set_index, set_name)`：创建或更新 Telegram set 池记录。
* `upsert_custom_emoji_slot(CustomEmojiSlotAssignment)`：把一个 `remote_peer` 绑定到稳定 slot，并保存当前 `avatar_hash` / `custom_emoji_id`。
* `custom_emoji_slot_by_remote_peer(...)` / `custom_emoji_slot_by_slot_number(...)`：供 Resolve 阶段查 sender badge，或供 slot 分配器检查占用。

### `remote_sender_rule`

`/rule` 命令的运行时存储：按发言人保存全局路由规则，可运行时增删改、无需重启（取代启动期配置）。发言人始终是用户（群本身不“发言”，发言的是成员），所以按 `(im_type, remote_id)` 唯一定位，`peer_type` 隐含为 `user`。store 层在 `src/store/rule.rs`。

字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `id` | integer | 本地主键 |
| `im_type` | text | `qq` / `wechat` |
| `remote_id` | text | 发言人远端原始 ID |
| `filter` | integer | 是否丢弃该发言人的消息（`0` / `1`） |
| `collapse` | integer | 是否把正文折叠成 spoiler（`0` / `1`） |
| `rename_name` | text nullable | 覆盖显示的发言人名；为空表示不改名 |
| `created_at` | integer | 创建时间 |
| `updated_at` | integer | 更新时间 |

约束：

```text
unique(im_type, remote_id)
```

三个效果（filter / collapse / rename）相互独立；apply 时 `filter` 优先。规则行只在发言人有任意非默认效果时存在；清空后删除。

## SQLite SQL 草案

可执行 schema 是基线 `migrations/0001_baseline_schema.sql` 加其后的增量迁移（`/rule` 的 `remote_sender_rule` 表和 `message_mapping.remote_sender_id` 列都已 squash 进基线）。下面的草案只为了阅读和讨论而手工镜像迁移后的最终结构，可能滞后于迁移文件——以 `migrations/` 为准。

```sql
CREATE TABLE remote_peer (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    im_type TEXT NOT NULL,   -- 合法值由 app 层 ImType enum 校验，不加 DB CHECK（加平台如 discord 免迁移）
    peer_type TEXT NOT NULL, -- 同上，由 PeerType enum 校验
    remote_id TEXT NOT NULL,
    profile_name TEXT,
    avatar_url TEXT,
    avatar_hash TEXT,
    -- 头像/emoji 刷新轮转游标；扫描用 ORDER BY COALESCE(avatar_checked_at, 0)
    avatar_checked_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX remote_peer_unq_peer
    ON remote_peer (im_type, peer_type, remote_id);

CREATE TABLE remote_chat (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    endpoint TEXT NOT NULL,
    remote_peer_id INTEGER NOT NULL,
    display_name TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (remote_peer_id) REFERENCES remote_peer (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX remote_chat_unq_endpoint_peer
    ON remote_chat (endpoint, remote_peer_id);

-- 0002: 群徽章 surface 查询(remote_peer_has_management_routed_chat)按 peer id 进入。
-- 0002 同时 DROP 了两个从无消费者的死索引 remote_peer_idx_updated_at(热路径纯写放大)
-- 与 remote_chat_idx_display_name(前置通配 LIKE 用不上 b-tree)。
CREATE INDEX remote_chat_idx_remote_peer
    ON remote_chat (remote_peer_id);

CREATE TABLE direct_link (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    tg_packed_type INTEGER NOT NULL,
    tg_chat_id INTEGER NOT NULL,
    remote_chat_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (remote_chat_id) REFERENCES remote_chat (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX direct_link_unq_tg_chat
    ON direct_link (tg_packed_type, tg_chat_id);

CREATE UNIQUE INDEX direct_link_unq_remote_chat
    ON direct_link (remote_chat_id);

CREATE TABLE endpoint_archive (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    endpoint TEXT NOT NULL,
    tg_chat_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX endpoint_archive_unq_endpoint
    ON endpoint_archive (endpoint);

CREATE UNIQUE INDEX endpoint_archive_unq_tg_chat
    ON endpoint_archive (tg_chat_id);

CREATE TABLE archive_topic (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    archive_id INTEGER NOT NULL,
    tg_topic_id INTEGER NOT NULL,
    remote_chat_id INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    -- 0003: 活 topic 当前携带的标题,供懒改名比较(NULL = 行早于 0003,待下条消息同步)。
    title TEXT,
    FOREIGN KEY (archive_id) REFERENCES endpoint_archive (id) ON DELETE RESTRICT,
    FOREIGN KEY (remote_chat_id) REFERENCES remote_chat (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX archive_topic_unq_remote_chat
    ON archive_topic (remote_chat_id);

CREATE UNIQUE INDEX archive_topic_unq_topic
    ON archive_topic (archive_id, tg_topic_id);

CREATE TABLE message_mapping (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    remote_chat_id INTEGER NOT NULL,
    remote_msg_id TEXT NOT NULL,
    remote_part_id TEXT NOT NULL,
    remote_sender_id TEXT, -- 仅 remote -> Telegram 方向写入；记录发言人以便 /rule 回复定位
    tg_chat_id INTEGER NOT NULL,
    tg_msg_id INTEGER NOT NULL,
    content TEXT NOT NULL,
    status INTEGER NOT NULL, -- 0=sent / 1=recalled，由 MessageStatus enum 校验，不加 DB CHECK
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (remote_chat_id) REFERENCES remote_chat (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX message_mapping_unq_remote_part
    ON message_mapping (remote_chat_id, remote_msg_id, remote_part_id);

CREATE UNIQUE INDEX message_mapping_unq_tg_msg
    ON message_mapping (tg_chat_id, tg_msg_id);

CREATE INDEX message_mapping_idx_remote_message
    ON message_mapping (remote_chat_id, remote_msg_id);

-- 支持基于年龄的保留清理（DELETE ... WHERE created_at < ?）
CREATE INDEX message_mapping_idx_created_at
    ON message_mapping (created_at);

CREATE TABLE custom_emoji_set (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    set_index INTEGER NOT NULL,
    set_name TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX custom_emoji_set_unq_index
    ON custom_emoji_set (set_index);

CREATE UNIQUE INDEX custom_emoji_set_unq_name
    ON custom_emoji_set (set_name);

CREATE TABLE custom_emoji_slot (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    slot_number INTEGER NOT NULL,
    remote_peer_id INTEGER NOT NULL,
    set_id INTEGER NOT NULL,
    set_slot_index INTEGER NOT NULL,
    avatar_hash TEXT NOT NULL,
    custom_emoji_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (remote_peer_id) REFERENCES remote_peer (id) ON DELETE RESTRICT,
    FOREIGN KEY (set_id) REFERENCES custom_emoji_set (id) ON DELETE RESTRICT
);

CREATE UNIQUE INDEX custom_emoji_slot_unq_slot_number
    ON custom_emoji_slot (slot_number);

CREATE UNIQUE INDEX custom_emoji_slot_unq_peer
    ON custom_emoji_slot (remote_peer_id);

CREATE UNIQUE INDEX custom_emoji_slot_unq_set_slot
    ON custom_emoji_slot (set_id, set_slot_index);
-- 注意：custom_emoji_id 上没有 UNIQUE 索引 —— 内容相同的头像会 dedup 成同一个
-- Telegram document，多个 peer 共享同一个 custom_emoji_id 是合法的。
```

`remote_sender_rule`（`/rule` 命令的运行时规则存储）也在基线 schema 里（`message_mapping.remote_sender_id` 列见上面的 `message_mapping` 草案）：

```sql
CREATE TABLE remote_sender_rule (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    im_type TEXT NOT NULL,   -- 由 app 层 ImType enum 校验，不加 DB CHECK
    remote_id TEXT NOT NULL,
    filter INTEGER NOT NULL DEFAULT 0,
    collapse INTEGER NOT NULL DEFAULT 0,
    rename_name TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX remote_sender_rule_unq_sender
    ON remote_sender_rule (im_type, remote_id);
```
