# Domain Model

本文记录 domain 层的当前结构。消息抽象的目标模型以 `message-abstraction.md` 为准。

domain 层按 `BridgeMessage` / `BridgeEvent` 组织：

```text
普通消息内容 -> BridgeMessage
消息状态事件 -> BridgeEvent
平台交互组件 -> BridgeInteraction / control pipeline
```

## 稳定术语

### `ImType`

`ImType` 表示远端 IM 平台类型，对应数据库里的 `im_type`。

示例：

```text
qq
wechat
```

当前只支持 `qq`、`wechat`（由应用层 `ImType` enum 校验，**数据库不设 CHECK**——见 `migrations/0001_baseline_schema.sql`：刻意如此，将来加平台（如 `discord`）只是新增一个 enum variant，无需重建表的迁移）；`discord`、`whatsapp` 是将来可能扩展，尚未实现。它回答的是“这是哪个 IM 平台”。

### `PeerType`

`PeerType` 表示远端对象类型，对应数据库里的 `peer_type`，取值为：

```text
user
group
```

（规划中）接入 Discord 等平台时可能新增 `channel` 之类的 variant。

### `Endpoint`

`Endpoint` 表示一个远端 IM 登录连接：

```text
{im_type}:{login_user_id}
```

例如：

```text
qq:10001
wechat:wxid_self
```

它不是消息发送者，也不是目标群，而是“我们当前接入的是哪个登录账号”。

### `RemotePeerKey`

`RemotePeerKey` 是平台级远端对象身份：

```text
{ im_type, peer_type, remote_id }
```

头像、custom emoji slot、平台资料缓存优先跟 `RemotePeerKey` 绑定。

### `RemoteChatKey`

`RemoteChatKey` 是 endpoint 视角下的可投递会话：

```text
{ endpoint, peer_type, remote_id }
```

它用于路由、绑定、消息映射和 delivery lane。两个 QQ 登录号看到同一个 QQ 用户时，会有两个 `RemoteChatKey`，但它们可以导出同一个 `RemotePeerKey`。

## BridgeMessage 方向

domain 层围绕这个方向组织：

```text
BridgeMessage
  source: SourceMessageRef
  chat: SourceChat
  sender
  timestamp
  reply_to: Option<SourceMessageRef>
  thread
  parts: Vec<MessagePart>
  flags
```

`BridgeMessage` 里的 `source` / `chat` 只表示来源平台逻辑身份，不携带 `remote_chat.id` 这类数据库主键。数据库主键和目标平台 reply id 在 Resolve 阶段进入 resolved context。

```text
PipelineMessage<IngestedStage>
  message: BridgeMessage
  context: PipelineContext<IngestedStage>

PipelineMessage<ResolvedStage>
  message: BridgeMessage
  context: PipelineContext<ResolvedStage>

ResolveOutcome
  Resolved(PipelineMessage<ResolvedStage>)
  Skipped(SkippedMessage)

RenderedMessage<TargetMessage>
  resolved: PipelineMessage<ResolvedStage>
  plan: RenderPlan<TargetMessage>

PipelineEvent<IngestedStage>
  event: BridgeEvent
  context: PipelineContext<IngestedStage>

PipelineEvent<EventResolvedStage>
  event: BridgeEvent
  context: PipelineContext<EventResolvedStage>

EventResolveOutcome
  Resolved(PipelineEvent<EventResolvedStage>)
  Skipped(SkippedEvent)
```

`PipelineContext<S>` 是 pipeline 的运行时工作台。公共信息放在 `CommonContext`，阶段特有信息放在 `S`，例如 `ResolvedStage` 承接 resolved id、目标、reply mapping 和 display context。它可以有 helper，但不能变成随便塞字段的全局状态。

`ResolveOutcome` 是 Resolve 的分叉结果。`SkipReason` 表示控制流停止原因；`diagnostics` 只负责解释和观测，不负责决定是否继续流转。

`EventResolveOutcome` 是事件 Resolve 的分叉结果。事件不进入普通 Render；它解析成 `EventAction` 后进入 Apply/Notify。

```text
DeliveryTarget
  Telegram(TelegramDeliveryTarget)
  Remote(RemoteDeliveryTarget)

DeliveryLaneKey
  Telegram { chat_id, topic_id }
  Remote { remote_chat_id }
```

`DeliveryTarget` 是投递目标，`DeliveryLaneKey` 是顺序投递边界。lane key 由 target 派生，不手写字符串。

`RemoteDeliveryTarget` 是 Resolve 后才能知道的远端投递目标：

```text
RemoteDeliveryTarget
  endpoint
  remote_chat_id
  peer_type
  remote_id
```

`endpoint` 表示要走哪一个远端登录连接，例如 `qq:10001`；`remote_chat_id` 用于 lane、mapping 和本地关联；`peer_type + remote_id` 用于 OneBot/远端 adapter 真正发送消息，例如决定 private/group message 和目标 ID。

Deliver 成功后使用：

```text
DeliveryReport
  receipts: Vec<DeliveryReceipt>
  diagnostics: Vec<PipelineDiagnostic>

DeliveryReceipt
  item_id: RenderItemId
  target: DeliveredMessageRef

MessageMappingDraft
  remote_chat_id
  remote_msg_id
  remote_part_id
  remote_sender_id
  tg_chat_id
  tg_msg_id
  content
  status

MappingDraftError
  TargetMismatch
  DirectionMismatch

MappingDraftReport
  drafts: Vec<MessageMappingDraft>
  diagnostics: Vec<PipelineDiagnostic>

PipelineEffects
  direction
  source
  store_commands: Vec<StoreCommand>
  notify_commands: Vec<NotifyCommand>
  diagnostics: Vec<PipelineDiagnostic>
```

`PipelineDiagnosticKind` 覆盖路由缺失、重复、有损渲染、reply mapping 缺失、撤回 mapping 缺失（`RecallMappingMissing`，与 reply 场景分开统计）、媒体失败、异步增强失败、投递失败/未知、mapping 写入失败、invariant violation 和 pipeline 硬失败（`PipelineFailed`：pipeline 在产出 outcome 前硬错误中止、消息未投递，由 app 层在 Err 路径合成）。异步增强失败目前用于 OneBot forward 展开这类“原消息仍可 fallback 发送，但附加信息拿不到”的情况。

`DeliveryReceipt` 是单个 render item 的成功发送事实。`MessageMappingDraft` 是准备交给 store 的写入命令。失败没有目标消息 id 时不生成 draft，只进 diagnostics。receipt 和 resolved target 不匹配、或方向不匹配时返回 `MappingDraftError`，这代表 pipeline invariant 被破坏。

一条 source message 如果膨胀成多个 render item，`DeliveryReport` 可能同时包含 receipts 和 diagnostics：这表示部分 item 成功、部分 item 失败。

`MappingDraftReport` 是 Deliver 和 store 之间的批量提交草案。成功 item 进入 `drafts`；失败、未知状态和 invariant violation 留在 `diagnostics`。

`PipelineEffects` 是 pipeline 交给 app 层的最终副作用批次。普通消息从 `MappingDraftReport` 生成 effects；事件从 `EventAction` 生成 effects。它把副作用拆成三类：

* `StoreCommand`：写 `message_mapping`，或把远端消息标记为 recalled。
* `NotifyCommand`：发送事件提示，例如 Telegram 里的撤回提示。
* `diagnostics`：记录链路问题、降级和 invariant violation。

这样 store 层不需要理解 render/delivery 细节，notification service 也不需要理解数据库表。

当前 pipeline runner 会在 source lane 内执行 `StoreCommand`，保证 mapping 写入、reply/recall 解析和后续消息保序。`PostPipelineEffectsHandler` 只处理 `NotifyCommand` 和 `diagnostics`，不会二次执行 store command。diagnostics 在 app 层会包装成 `PipelineDiagnosticRecord { direction, source, diagnostic }`，方便未来接日志、管理提醒或 diagnostics store。

```text
MessagePart
  Text(TextPart)
  Media(MediaPart)
  Sticker(StickerPart)
  Location(LocationPart)
  Card(CardPart)
  Contact(ContactPart)
  Forward(ForwardPart)
  Poll(PollPart)
  Unsupported(UnsupportedPart)
```

详细表达能力、降级策略和 IM 能力矩阵见 `message-abstraction.md`。
