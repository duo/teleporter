# BridgeMessage 抽象设计

本文推敲 TelePorter 重写后的消息抽象。它不是某个平台协议的复刻，也不是所有 IM 能力的完整并集，而是为了桥接产品需求定义的“现代 IM 普通消息语义层”。

## 设计目标

`BridgeMessage` 需要自然覆盖当前接入的平台，并为规划中的平台预留语义：

* Telegram（已接入）
* OneBot/QQ/WeChat（已接入）
* Discord（规划中）
* WhatsApp（规划中）

如果一个能力在这些 IM 中都有相近概念，它应该进入核心模型。如果只是某个平台的交互控件、业务 API 特性、临时扩展字段，它不应该污染普通消息模型。

## 非目标

以下内容不进入 `BridgeMessage`：

* 消息状态事件：edit、delete、recall、reaction。
* 平台交互组件：button、menu、Mini App、Discord components、WhatsApp interactive message。
* 平台原始 payload。
* 完整归档/审计所需的所有字段。

这些能力另建模型：

```text
普通消息内容 -> BridgeMessage
消息状态事件 -> BridgeEvent
平台交互组件 -> BridgeInteraction / control pipeline
原始调试数据 -> diagnostics/raw event
```

这样可以避免一个 `BridgeMessage` 既像消息，又像事件，又像 UI 动作。

## 核心判断

### Message Part 和 Text Mark 要分层

现代 IM 的消息内容大致有两层：

```text
MessagePart: 顺序内容块，例如文本片段、图片、文件、位置、卡片。
TextPart: 带样式和语义的文本片段，例如链接、@、粗体、自定义 emoji。
```

Telegram 的 entity 偏向第二层：它标注文本范围。OneBot segment 偏向第一层：它是顺序内容流。Discord 同时有 content、attachments、embeds、stickers。WhatsApp 有 text、media、location、contact、reaction、interactive 等消息类型。

因此核心模型不应该把一切都做成 entity，也不应该把一切都做成 segment，而是：

```text
BridgeMessage.parts: Vec<MessagePart>
MessagePart::Text(TextPart)
```

复杂文本用连续多个 `TextPart` 表达，而不是再包一层文本容器。这样模型更平，OneBot segment 和 Telegram entity 都能落进同一个顺序内容流。

### TextPart 不用 offset spans

Telegram 原生 entity 使用 UTF-16 offset。Rust 字符串是 UTF-8。Discord 渲染通常更接近 markdown。OneBot 的 `at` 和 `face` 是 segment。

如果 domain 层用 `text + spans(range)`，就会引入 offset 维护问题。因此 domain 层采用片段模型：

```text
TextPart {
  text: String,
  marks: Vec<TextMark>,
  semantic: Option<TextSemantic>,
}
```

渲染到 Telegram 时，再把连续 text parts 拼成文本并生成 UTF-16 entity。渲染到 Discord 时，可以生成 markdown 或 API allowed mentions。渲染到 OneBot 时，可以把 mention/emoji text part 还原成 segment。

这牺牲了任意重叠 entity 的表达能力，但换来更简单、稳定、可测试的模型。桥接不是富文本编辑器，这个取舍可以接受。

## 模型草案

### BridgeMessage

```text
BridgeMessage {
  source: SourceMessageRef,
  chat: SourceChat,
  sender: Sender,
  timestamp: Timestamp,
  reply_to: Option<SourceMessageRef>,
  thread: Option<ThreadRef>,
  parts: Vec<MessagePart>,
  flags: MessageFlags,
}
```

字段说明：

| 字段 | 说明 |
| --- | --- |
| `source` | 来源平台的消息引用，不等于映射表。用于去重和 diagnostics。 |
| `chat` | 来源平台的会话引用。只含平台逻辑身份，不含数据库主键。 |
| `sender` | 发送者快照。不是长期 profile。 |
| `timestamp` | 来源消息时间。 |
| `reply_to` | 回复目标。作为 metadata，不放入 parts。 |
| `thread` | topic/thread 信息。Telegram forum topic、Discord thread 都落这里。 |
| `parts` | 顺序内容块。 |
| `flags` | forwarded、ephemeral 等可选标记。 |

`SourceMessageRef` 和 `SourceChat` 刻意不携带 `remote_chat.id` 这类数据库主键。原因是 Ingest 只回答“这是什么消息”，不能依赖 store。`remote_chat_id`、目标 Telegram chat/topic、reply 的目标消息 id 等都属于 Resolve 之后的上下文。

好处：

* adapter normalize 可以纯粹测试，不需要数据库。
* 同一套 `BridgeMessage` 能自然容纳 Telegram、OneBot、Discord、WhatsApp。
* 去重、路由、reply mapping 的 store 依赖集中在 Resolve。

代价：

* Resolve 输出必须带 resolved context，后续阶段不能只靠 `BridgeMessage` 工作。
* 需要多一层从 `SourceMessageRef` 到本地 `remote_chat_id` / target message id 的查询。

这个代价由 pipeline context 承接：

```text
PipelineMessage<IngestedStage> = BridgeMessage + PipelineContext<IngestedStage>
PipelineMessage<ResolvedStage> = BridgeMessage + PipelineContext<ResolvedStage>
ResolveOutcome = Resolved(PipelineMessage<ResolvedStage>) | Skipped(SkippedMessage)
RenderedMessage = PipelineMessage<ResolvedStage> + RenderPlan
PipelineEvent<IngestedStage> = BridgeEvent + PipelineContext<IngestedStage>
PipelineEvent<EventResolvedStage> = BridgeEvent + PipelineContext<EventResolvedStage>
EventResolveOutcome = Resolved(PipelineEvent<EventResolvedStage>) | Skipped(SkippedEvent)
```

`BridgeMessage` 表达“消息是什么”；context 表达“这条消息在本次桥接链路里解析到了什么”。这样 diagnostics、resolved id、目标地址、reply mapping、display context 都有位置，但不会反向污染普通消息模型。

Resolve 阶段的“停止流转”用 `ResolveOutcome::Skipped` 表达，不用 diagnostics 充当控制流。diagnostics 只解释原因或给后续诊断中心使用。

事件也有独立的 resolve outcome。`BridgeEvent` 不进入普通 Render；recall/delete/reaction 这类事件解析成 actions 后进入 Apply/Notify。

### MessagePart

```text
MessagePart =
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

完整渲染（含降级）的核心 part：

```text
Text
Media
Sticker
Location
Card
Forward
Unsupported
```

`ContactPart` / `PollPart` 在 `src/domain/message.rs` 中定义，并在两侧 target 上渲染成可读的 fallback 文本（`src/render/telegram.rs` 的 `contact_fallback` / `poll_fallback`，以及 `src/render/onebot.rs`），目前没有原生 contact/poll 发送能力。它们独立成 part 是为了不让 WhatsApp contact、Telegram/Discord poll 只能塞进 `Unsupported`。`ForwardPart` 已用于 OneBot 合并转发：`source_id` 保存可调用 `get_forward_msg` 的平台 ID，`items` 保存 enrichment 展开后的子消息；Telegram 渲染时降级成可读文本摘要。

### TextPart

```text
TextPart {
  text: String,
  marks: Vec<TextMark>,
  semantic: Option<TextSemantic>,
}
```

`TextMark`：

```text
Bold
Italic
Underline
Strikethrough
Spoiler
Code
Pre { language }
Quote
```

`TextSemantic`：

```text
Link { url }
Mention { target }
Emoji { shortcode, platform_id }
CustomEmoji { platform_id }
BotCommand
Hashtag
Cashtag
PhoneNumber
Email
```

说明：

* `marks` 表示样式，可以多个。
* `semantic` 表示这个文本片段的语义身份，至多一个。
* QQ face 可以转成 `Emoji { shortcode, platform_id }`，显示文本是 `/微笑` 之类。
* Telegram custom emoji 可以转成 `CustomEmoji { platform_id }`。
* OneBot `at`、Discord mention、Telegram text mention 都落到 `Mention`。

### 为什么需要多个 TextPart

多个 `TextPart` 不是为了模拟 OneBot 多 segment，而是为了表达同一段文本里不同范围有不同样式或语义。

例子：

```text
"hi @Alice, see docs"
```

可以表示为：

```text
parts: [
  TextPart { text: "hi ", semantic: None },
  TextPart { text: "@Alice", semantic: Mention(user Alice) },
  TextPart { text: ", see ", semantic: None },
  TextPart { text: "docs", semantic: Link(url) },
]
```

`marks` 和 `semantic` 分开，是因为样式和语义不是同一类东西：

```text
TextPart {
  text: "docs",
  marks: [Bold],
  semantic: Link(url),
}
```

这表示“加粗的链接文字”。

### Telegram entity 的嵌套能力

Telegram entity 可以嵌套，但有限制：两个 entity 如果有共同字符，必须是一个完整包含另一个；bold/italic/underline/strikethrough/spoiler 可以互相包含，也可以包含多数其它 entity，但不能包含 pre/code；blockquote 不能嵌套；其它 entity 不能互相包含。

它能实现的效果类似：

```text
加粗的一整句里，某几个词又是斜体、链接、spoiler 或 custom emoji。
```

例如：

```text
Bold("hello " + Link("docs") + " world")
```

domain 层用连续 `TextPart` 后，会把复杂嵌套切平成连续文本片段：

```text
Bold("hello ")
Bold + Link("docs")
Bold(" world")
```

也就是说，我们保留最终显示效果需要的大部分信息，但不保留 Telegram 原始 entity 树形嵌套结构。这个取舍让渲染更容易，也避免在 domain 层维护 UTF-16 offset。

### MediaPart

```text
MediaPart {
  kind: MediaKind,
  source: MediaSource,
  filename: Option<String>,
  mime: Option<String>,
  caption: Vec<TextPart>,
  size: Option<u64>,
  duration_ms: Option<u64>,
  dimensions: Option<Dimensions>,
}
```

`MediaKind`：

```text
Image
Video
Voice
Audio
File
Animation
```

说明：

* Telegram photo/document/video/voice 都能落入 `MediaPart`。
* OneBot image/record/video/file 也能落入 `MediaPart`。
* `Animation` = 多帧动图（现状：OneBot enricher 把下载后嗅探为多帧 GIF 的 image 段
  Image→Animation 升格）。Telegram 侧渲染为带 `documentAttributeAnimated` 的 document
  （photo 会把动画压成单帧）；remote 出站仍是普通 image 段（QQ/微信原生播放 GIF 图片段）。
  单帧 GIF 有意不升格（自家 TG→微信贴纸路径就产出单帧透明 GIF）。
* Discord attachment 落入 `MediaPart`。
* WhatsApp media message 落入 `MediaPart`。
* caption 是媒体自己的 `Vec<TextPart>`，不是单独的顶层 Text part。

### StickerPart

```text
StickerPart {
  source: MediaSource,
  alt: Option<String>,
  mime: Option<String>,
  platform_id: Option<String>,
}
```

说明：

* OneBot `mface` 是 sticker。
* Telegram sticker 是 sticker。
* Discord sticker 是 sticker。
* WhatsApp sticker 是 sticker。
* 如果目标平台不支持 sticker，降级成图片或文件。

### LocationPart

```text
LocationPart {
  latitude: f64,
  longitude: f64,
  title: Option<String>,
  address: Option<String>,
}
```

### CardPart

```text
CardPart {
  url: Option<String>,
  title: String,
  description: Option<String>,
  source: Option<String>,
  image: Option<MediaSource>,
}
```

说明：

* `source` 是“via”出处标签（例如分享来源「小红书」），渲染成卡片 `via <source>` 行的链接文字；缺省时回退到标题。
* Telegram webpage preview 可以 normalize 为 `CardPart`，或保留为 `Text(Link)`，由 adapter 决定。
* Discord embed 映射到 `CardPart`，复杂 embed 字段会有损。
* OneBot share 和可识别 QQ JSON 卡片映射到 `CardPart`。
* WhatsApp link preview 可以映射到 `CardPart`，但发送能力受 API 限制。

### UnsupportedPart

```text
UnsupportedPart {
  label: String,
  fallback: Vec<TextPart>,
}
```

原则：

* 不放平台 raw payload。
* fallback 必须能给目标用户看懂“发生了什么”。
* 原始 payload 如需保留，放 diagnostics/raw event。

## BridgeEvent

普通消息之外的行为统一成事件：

```text
BridgeEvent =
  MessageCreated(BridgeMessage)
  MessageEdited { target, replacement }
  MessageDeleted { target }
  MessageRecalled { target, actor }
  ReactionUpdated { target, reactions }
```

`target` 是被操作的原平台消息引用，不是目标平台消息引用。例子：

```text
OneBot recall event:
  MessageRecalled {
    target = SourceMessageRef::Remote { chat = RemoteChatKey, msg_id },
    actor = Some(sender)
  }

Telegram delete/update event:
  MessageDeleted {
    target = SourceMessageRef::Telegram { chat = TelegramChatRef, msg_id }
  }
```

pipeline 收到事件后先 Resolve，再用 `message_mapping` 找另一侧已经投递出去的消息：

```text
Remote recall target -> resolve RemoteChatKey -> remote_chat_id -> message_mappings_by_remote_message(remote_chat_id, msg_id)
Telegram delete target -> message_mapping_by_telegram(tg_chat_id, tg_msg_id)
```

所以 recalled 的“是什么消息”由 `target` 表达；“另一侧有哪些对应消息”由 mapping store 反查。

当前实现的事件：

```text
MessageCreated
MessageRecalled
```

普通消息由 `remote_to_telegram` / `telegram_to_remote` pipeline 处理；远端撤回由 `remote_to_telegram_event` 处理。撤回事件不走 renderer：它在 ResolveEvent 阶段查 mapping，生成 `MarkRemoteMessageRecalled` 和 `NotifyTelegram` actions，再收敛成 `PipelineEffects`。

Telegram edit、Discord edit、WhatsApp reaction、Telegram reaction 都不要提前塞进 `BridgeMessage.parts`。

## 平台映射

### Telegram

可自然表达：

* text + entities -> 连续 `Text(TextPart)`
* custom emoji entity -> `TextSemantic::CustomEmoji`
* photo/video/voice/document + caption -> `MediaPart`
* sticker -> `StickerPart`
* geo/venue -> `LocationPart`
* webpage preview -> `CardPart` 或 `Text(Link)`
* reply -> `reply_to`
* forum topic -> `thread`
* media group -> 多个 `BridgeMessage` 或一个 message 多 `MediaPart`，由方向策略决定

降级：

* Telegram entity 的任意复杂重叠会被拆成连续 text parts，可能丢失少量嵌套表达。
* Telegram poll / dice 当前不被 ingest（直接丢弃）。
* inline keyboard / Mini App 不进 `BridgeMessage`。

### OneBot / QQ / WeChat

可自然表达：

* text -> `Text`
* face -> `TextSemantic::Emoji`
* at -> `TextSemantic::Mention`
* image -> `Media(Image)` 或 `Sticker`
* mface -> `Sticker`
* record -> `Media(Voice)`
* video -> `Media(Video)`
* file -> `Media(File)`
* share -> `Card`
* location -> `Location`
* reply -> `reply_to`
* forward -> `Forward` 或 fallback 文本
* 可识别 JSON share/location -> `Card` / `Location`

降级：

* 不可识别 JSON -> `UnsupportedPart`
* 平台魔法表情、戳一戳、窗口抖动等非普通消息内容 -> `BridgeEvent` 或 `UnsupportedPart`
* WeChat/QQ 不能支持的富文本样式会退化为纯文本。

### Discord（规划中）

可自然表达：

* content -> 连续 `Text(TextPart)`，mention/link/emoji 可变成 text semantic。
* attachments -> `MediaPart`
* stickers -> `StickerPart`
* embeds -> `CardPart`
* reply/message reference -> `reply_to`
* thread -> `thread`
* edited/deleted/reaction -> `BridgeEvent`

降级：

* components/buttons/select menu 不进 `BridgeMessage`。
* rich embed 的多 field、多 author/footer 结构压缩成 `CardPart`。
* Discord markdown 到 text parts 只保留我们支持的样式和链接语义。

### WhatsApp（规划中）

可自然表达：

* text -> `Text`
* image/video/audio/document + caption -> `MediaPart`
* sticker -> `StickerPart`
* location -> `LocationPart`
* contact -> `ContactPart`
* reaction -> `BridgeEvent`
* reply context -> `reply_to`

降级：

* interactive message、template message 不进普通消息模型。
* WhatsApp 没有完整 forward API 时，`ForwardPart` 渲染成普通消息。
* poll 映射到 `PollPart`，或在不支持时降级为 `UnsupportedPart`。

## 渲染原则

### Part 到目标平台

renderer 负责有损映射：

```text
BridgeMessage -> TelegramRenderPlan
BridgeMessage -> OneBotRenderPlan
BridgeMessage -> DiscordRenderPlan
BridgeMessage -> WhatsAppRenderPlan
```

每个 renderer 必须明确记录：

* 支持的 part。
* 降级策略。
* 是否可能把一条 `BridgeMessage` 拆成多条目标消息。
* 每个 render item 对应了哪些 source part，以及是否是主 item。

### 多消息拆分接口

renderer 不直接发送消息。它输出 `RenderPlan`，其中每个 item 表示一条即将发送的目标平台消息。

这里和 mapping 有交集，但边界不同：

* `Render` 决定一条 `BridgeMessage` 要膨胀成几条目标平台消息，并给每个 item 一个 `item_id`。
* `Render` 不知道 `remote_chat_id`、`remote_msg_id`、`tg_msg_id`，也不写 `message_mapping`。
* `Deliver` 发送成功后，拿 source context、`item_id` 和目标平台返回的 message id 生成 mapping draft。
* remote -> Telegram 方向里，pipeline runner 会把 `item_id` 存成 `message_mapping.remote_part_id`。这是 pipeline 的落库规则，不是 renderer 的数据库职责。

草案：

```text
RenderPlan<TargetMessage> {
  items: Vec<RenderItem<TargetMessage>>,
}

RenderItem<TargetMessage> {
  item_id: String,
  source_parts: Vec<PartRef>,
  target: TargetMessage,
  primary: bool,
  losses: Vec<RenderLoss>,
}

PartRef {
  index: usize,
}

RenderLoss {
  source_part: Option<PartRef>,
  reason: String,
  fallback: Option<Vec<TextPart>>,
}
```

Telegram renderer 的目标消息还会携带 `TelegramTextEntity`：

```text
TelegramRenderMessage {
  reply_to,
  target,
  content,
  entities: Vec<TelegramTextEntity>,
}

TelegramTextEntity
  offset_utf16
  length_utf16
  kind
```

`offset_utf16` / `length_utf16` 使用 Telegram 文本 entity 的 UTF-16 计数规则。custom emoji sender badge 会在内容开头放一个 emoji 占位字符，并给它加 `CustomEmoji { custom_emoji_id }` entity；如果 Resolve 没有提供 sender badge，则 renderer 不放任何额外符号。

目标平台媒体 payload 也不能过早写成“已经上传后的 id”。例如 Telegram renderer 可以输出 `TelegramMediaInput::Source(MediaSource)` 或 `ExistingTelegramFile { id }`，但不能假装所有 photo/document/voice 都已经有 Telegram `file_id`。上传、复用、下载和转码属于 media service / adapter / Deliver 附近的职责。

Deliver 阶段产出 `DeliveryReport`。成功发送的 item 进入 `receipts`，失败或未知状态进入 `diagnostics`：

```text
DeliveryReport {
  receipts: Vec<DeliveryReceipt>,
  diagnostics: Vec<PipelineDiagnostic>,
}
```

`DeliveryReceipt` 只表示一个 render item 已经拿到目标平台 message id：

```text
DeliveryReceipt {
  item_id: RenderItemId,
  target: DeliveredMessageRef,
}
```

mapping 写入由 context helper 生成 `MessageMappingDraft`，pipeline runner 执行 `StoreCommand`，不是 renderer 的职责，也不是 adapter 的职责。adapter 只告诉我们“这条 item 发成了目标平台哪条消息”。

没有 receipt 就不能写 mapping，因为缺少目标平台 message id。部分成功时，成功 item 的 receipt 正常生成 mapping draft，失败 item 只留下 diagnostics。

如果 receipt 和 resolved target 不匹配，或者方向不匹配，helper 返回 `MappingDraftError`。这类错误说明 pipeline 内部接线错了，应该作为 invariant violation 诊断，而不是静默忽略。

批量场景使用 `MappingDraftReport`：

```text
MappingDraftReport {
  drafts: Vec<MessageMappingDraft>,
  diagnostics: Vec<PipelineDiagnostic>,
}
```

它把部分成功表达清楚：成功 item 生成 draft，失败 item 保留 diagnostics，invariant violation 也作为 diagnostics 输出。

TelePorter 只对 remote -> Telegram 方向做拆分：

```text
BridgeMessage(remote_msg_id = R1)
  RenderItem item_id = "0" -> Telegram T10 -> remote_part_id = "0"
  RenderItem item_id = "1" -> Telegram T11 -> remote_part_id = "1"
```

（规划中）如果将来支持 Telegram -> remote 一条消息拆成多条远端消息，需要把 mapping 模型升级为双边 part，或者引入更通用的 source/delivery mapping。

### 文本合并

连续 `Text` part 可以在渲染时合并。不要在 normalize 阶段合并，因为中间可能夹着媒体或平台语义。

### 媒体 caption

`MediaPart.caption` 是媒体自带说明。目标平台不支持 caption 时：

* 可以单独发一条文本。
* 或追加到 fallback 文本。
* Telegram -> OneBot 选择**刻意丢弃**：caption 不上 OneBot wire（部分远端会把 `[image, text]` 复合消息拆成第二条无 msg_id 映射、不可追踪的消息），caption 只保留在 render `content`（`message_mapping` 预览列）——见 docs/rendering-rules.md。

### Album

`BridgeMessage.parts` 可以有多个 `Media(Image)`。渲染到 Telegram 时可以组成 album。渲染到 OneBot/WhatsApp 时可能拆成多条消息。是否拆分由 renderer 和 mapping 策略决定。

TelePorter 当前的 album 策略：

* remote -> Telegram 可以一条远端消息产生多条 Telegram 消息。
* Telegram -> remote 不把一条 Telegram message 拆成多条远端消息。

模型允许将来扩展，实现保持克制。

## 优势

* 能覆盖 Telegram / OneBot / Discord / WhatsApp 的普通消息主干。
* reply、thread、sender、event 和 content 分层清楚。
* OneBot 的 segment 流和 Telegram 的 entity 都能表达。
* 文本富语义不提前丢失，custom emoji / mention / link 都有位置。
* 不用平台 raw payload 污染 core。
* 支持未来 AI 摘要、过滤、改名、诊断对同一套语义工作。

## 代价

* 需要维护 normalize 和 renderer 两层转换。
* 连续 `TextPart` 不能完美表达所有重叠富文本。
* Discord embed、WhatsApp interactive、Telegram poll 等复杂结构会有损或暂不支持。
* 媒体 caption、album、多消息拆分会让 mapping 策略变复杂。
* 比“薄 domain model”更重，需要测试约束防止抽象膨胀。

### 为什么需要 normalize 和 renderer 两层

每个 adapter 只负责自己平台到 `BridgeMessage` 的 normalize：

```text
Telegram raw update -> BridgeMessage / BridgeEvent
OneBot raw event -> BridgeMessage / BridgeEvent
Discord raw event -> BridgeMessage / BridgeEvent
```

每个目标平台 renderer 只负责 `BridgeMessage` 到自己平台的发送计划：

```text
BridgeMessage -> TelegramRenderPlan
BridgeMessage -> OneBotRenderPlan
BridgeMessage -> DiscordRenderPlan
```

这样新增一个平台时，只需要新增：

```text
1 个 normalize
1 个 renderer
```

而不是维护所有平台两两互转：

```text
Telegram -> OneBot
OneBot -> Telegram
Telegram -> Discord
Discord -> Telegram
OneBot -> Discord
Discord -> OneBot
...
```

两层转换的代价是多写了一层模型和测试；收益是核心功能可以复用：过滤、改名、AI 摘要、diagnostics、mapping、顺序投递都围绕同一个 `BridgeMessage` 工作。

## 设计取舍

最终取舍是：

```text
核心模型服务普通消息桥接和阅读体验。
能映射成现代 IM 共通语义的能力进入 BridgeMessage。
不能映射的能力，要么进入 BridgeEvent / BridgeInteraction，要么降级为 UnsupportedPart。
```

我们不追求“无损跨平台消息 AST”。TelePorter 更需要的是稳定、可解释、可测试的桥接语义。

## 参考

* Telegram Bot API `Message` 支持 text entities、media、reply、reaction update、poll 等多类消息字段。
* OneBot v11 定义了 text、face、image、record、video、file、at、share、location、reply、forward、json 等消息段。
* Discord Message Object 包含 content、embeds、attachments、mentions、stickers、components 等字段。
* WhatsApp Business/Cloud API 常见消息类型包括 text、media、reaction、location、contacts、interactive。
* mautrix bridgev2 的 `ConvertedMessage` 使用“逻辑消息 + parts”的方向，是本设计的重要参考。
