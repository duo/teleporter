# Telegram Adapter Boundary

本文描述 Telegram adapter 和核心 pipeline 的边界。这里不描述登录/session 文件等启动细节，也不把 grammers 类型直接泄漏进 domain；目标是把“Telegram 原始更新如何进入 pipeline”和“Telegram render plan 如何变成发送请求”这两条边界固定下来。

## 模块分层

```text
src/adapters/telegram/
  client.rs         # Telegram client config -> grammers Client + UpdateStream parts
  grammers.rs       # grammers update stream -> TelegramIncomingUpdate -> transport
  ingress.rs        # Telegram incoming update -> pipeline input
  sender.rs         # TelegramRenderMessage -> TelegramSendRequest
  custom_emoji.rs   # 头像 PNG 资产 -> Telegram custom emoji set 操作
```

真实接入时，grammers 层只做两类转换：

```text
grammers UpdateStream -> GrammersTelegramUpdatePump -> GrammersTelegramUpdateMapper -> TelegramIncomingUpdate -> TelegramUpdateTransport -> BridgeApp
TelegramSendRequest -> grammers send/upload/edit API
```

核心 pipeline 不直接依赖 grammers message、media、peer、file handle。这样 grammers 版本、MTProto 上传下载细节、Bot API 补丁能力都留在 adapter 内部。

`connect_telegram_client` 是真实 MTProto session 的入口：它用配置里的 `session_path/api_id` 打开 grammers SQLite session 和 `SenderPool`，启动 runner，确认 bot 授权，不存在授权时用 `bot_token + api_hash` 登录。它返回 `Client + UpdatesLike receiver + runner handle + session: Arc<SqliteSession>`（session 是 grammers 缓存 peer 的同一个句柄，供 sender 通过 `Session::peer_ref` 读回 channel 真实 `access_hash`，避免 CHANNEL_INVALID），调用方再用 `into_runtime_parts(...)` 得到 `UpdateStream`。这一层只负责 grammers 生命周期，不装配 store、pipeline 或 HTTP。

`GrammersTelegramUpdateMapper` 是真实 MTProto update 进入 DTO 的边界：它做 admin sender 过滤、outgoing 过滤、命令/回调分流、forum topic / 普通 reply 拆分，以及媒体 file location 的 opaque handle 生成。它输出 `TelegramIncomingUpdate` 或 ignored reason，不直接调用 app。

`GrammersTelegramUpdatePump` 是真实 update loop 的薄装配层：它从 grammers `UpdateStream` 取 update，调用 mapper，然后把 DTO 交给 `TelegramUpdateTransport`。mapper ignored、ingress ignored、app handled 三类结果分开统计；单条 app 处理失败只记录日志并继续消费后续 update。更新流自身断开（stream error 路径）时，pump 同步 update state 后返回错误；收到启动层 shutdown future 时，pump 刻意**不**同步 update state，直接返回统计信息——shutdown arm 取消了 `stream.next()`，可能已对一批尚未进入 buffer 的 update 应用了 pts，此时持久化会把这批 update 变成永久跳过；不持久化只换来一次有界、且被 store 去重的重放（stream-error 路径仍同步，因为 `next()` 只会在 buffer 为空时的 invoke 上失败，其 state 不覆盖未分发的 update）。

`TelegramUpdateTransport` 是 `TelegramPipelineIngress` 外面的一层薄 driver：service/empty message 等 ignored 输入在这里短路，普通消息和 control input 才进入 `BridgeApp`。真实 grammers update handler 不应该直接调用 pipeline hub 或 control runner。

## Ingress

`TelegramPipelineIngress` 输入 `TelegramIncomingUpdate`，输出：

* `Message { IngestedMessage, TelegramIngressMeta }`：普通桥接消息，进入 `telegram_to_remote` pipeline。
* `Control(TelegramControlInput)`：命令、callback、管理动作，交给 app 层 `telegram_control`，不进普通桥接。
* `Ignored(Service)`：入群、改标题等服务消息，不桥接。
* `Ignored(EmptyMessage)`：没有普通内容的消息。

`TelegramControlInput` 分成三类：

* `Command(TelegramCommandInput)`：保留 `chat_id`、`packed_type`、`message_id`、`topic_id`、`reply_to_message_id`（对桥接消息回复 `/rule` 时用来定位 sender 面板，独立命令为 `None`）和命令文本。
* `Callback(TelegramCallbackInput)`：保留 `chat_id`、`packed_type`、`message_id` 和 callback `data`；`topic_id` 字段存在但在 callback 路径上恒为 `None`（Telegram callback query / MTProto `updateBotCallbackQuery` 不携带 forum topic，回复定位只依赖 `message_id`）。callback query 在 demux 处即刻 ack（`setBotCallbackAnswer` 空应答，spawn 后台任务发出、不内联 await），含未授权/解析失败等 ignored 分支也 ack 以清掉客户端 spinner；ack 失败仅 WARN，不影响控制动作本身。
* `RenameSubmit(TelegramRenameSubmitInput)`：`/rule` 改名流程武装后，admin 的下一条纯文本在 grammers ingress 被捕获合成的输入（名字不进转发链路），携带 pending-rename cache 里已解析好的目标 sender。

`TelegramIncomingMessage` 保留 Telegram 侧进入路由所需的上下文：

* `chat: TelegramIncomingChat { chat_id, packed_type }`
* `message_id`
* `topic_id`
* `sender`
* `timestamp`
* `reply_to_message_id`
* `forwarded`
* `parts`

其中 `chat.packed_type` 只用于 `direct_link` 反向路由；`topic_id` 只表示 Telegram forum topic，用于 archive topic 路由；普通回复只进入 `reply_to_message_id`；`forwarded` 标记该消息是否为转发，喂给 `MessageFlags.forwarded`（load-bearing，不可省略）。`BridgeMessage` 里只保存 `TelegramChatRef + msg_id` 这种来源引用，不提前查数据库。

## Incoming Part

`TelegramIncomingPart` 是 grammers 类型进入 domain 前的轻量 DTO：

* `Text`
* `Photo`
* `Document`
* `Voice`
* `Video`
* `Sticker`
* `Location`
* `Contact`
* `Unsupported`

它不是完整的 Telegram 抽象，只是普通桥接需要的输入形状。当前限制：Telegram entity、album、poll、web page 等能力尚未映射，按产品需求增量补齐，不为了“完整”而提前铺满。

当前转换策略：

| Telegram incoming | BridgeMessage part |
| --- | --- |
| text | `MessagePart::Text` |
| photo | `MediaKind::Image` + `MediaSource::PlatformFile` |
| image document / 原图 | `MediaKind::Image` + `MediaSource::PlatformFile`，保留 filename/mime/size |
| document | `MediaKind::File` + filename/mime/size |
| voice | `MediaKind::Voice` + filename/mime/size/duration |
| video | `MediaKind::Video` + filename/mime/size/duration/dimensions |
| sticker | `StickerPart` |
| location / venue | `LocationPart` |
| contact | `ContactPart` |
| unsupported | `UnsupportedPart` with visible fallback |

这里的 `MediaSource::PlatformFile` 不是 Bot API `file_id`。真实 grammers 接入时，`GrammersTelegramUpdateMapper` 会把 `Downloadable::to_raw_input_location()` 序列化成带 `grammers-input-file-location:` 前缀的 opaque handle，再放入 `PlatformFile.id`。这样 domain 和 renderer 仍然不依赖 grammers 类型；Telegram -> OneBot 的 media enricher 用同一个 grammers client 解码 handle 并下载 bytes。

## Sender

`TelegramActionSender` 实现 `TelegramSender`，内部把 `TelegramRenderMessage` 转成 `TelegramSendRequest`，再交给 `TelegramSendClient`。

`TelegramSendRequest` 覆盖 renderer 会产生的目标：

* text/html
* photo/document/voice/video/sticker
* location

request 里保留：

* `TelegramDeliveryTarget { chat_id, topic_id }`
* optional `reply_to`
* text/caption entities
* media input

`GrammersTelegramSendClient` 是当前真实 grammers sender，实现 `TelegramSendClient` 和 `TelegramMediaClient`。它把 Bot API dialog id 形式的 `chat_id` 转成 grammers `PeerRef`，把 `topic_id` 或 reply message id 映射成 `reply_to`，把 custom emoji entity 转成 MTProto `MessageEntityCustomEmoji`。发送失败映射成 `TelegramDeliveryError`，媒体下载失败映射成 `TelegramMediaClientError`；adapter 不直接写 `message_mapping`。

grammers sender 只直接处理已经可被 Telegram 发送的媒体源：外链图片/文档、内存 bytes 上传和 location。平台私有引用如果没有在进入 sender 前变成 bytes 或可发送 URL，会返回 delivery diagnostic。remote -> Telegram 默认链路里，normalizer 把 OneBot 媒体解析成 `MediaSource`（`base64://` → `Bytes`、http(s) → `Url`、其余 → `PlatformFile`），其中 `Url`/`PlatformFile` 由 OneBot enrichment 阶段下载成 bytes 后才进入 sender（见 `architecture.md` 的 `Media Input`/`OneBot Enrich`）。

`GrammersTelegramSendClient` 同时实现 `ArchiveTopicCreator`。remote -> Telegram 解析到 endpoint archive 但缺少 topic 时，pipeline 只发出 `CreateArchiveTopicRequest`；adapter 用当前 grammers 的 `messages.createForumTopic` 创建 topic，并从返回的 service message 里提取新 topic message id。topic 标题来自 `title_hint`，空标题降级为 `remote chat {id}`，并截断到 Telegram topic title 的安全长度。store 仍由 pipeline effects 负责写入，adapter 不直接保存 `archive_topic`。投递期发现归档 topic 已在 Telegram 被删除时，delivery 层的自愈服务（`ArchiveTopicRecoveryService`）复用同一个 creator 重建 topic——见 docs/architecture.md 的归档 topic 自愈段。

## Control Sender

control 响应不复用普通桥接的 `TelegramSendRequest`。`TelegramControlSendRequestBuilder` 把 `TelegramControlResponse` 转成 `TelegramControlSendRequest`：

* `Reply { target, html, buttons }`
* `Edit { target, html, buttons }`

其中 `buttons` 已经把 typed `TelegramControlCallback` 通过 `TelegramControlCallbackCache` 换成短 callback token。`GrammersTelegramSendClient` 同时实现 `TelegramControlSendClient`，把这个 request 映射成 reply/edit message 和 inline keyboard；callback update 到达时再用 token 从 cache 取回 typed callback。

`TelegramControlActionSender` 和普通 `TelegramActionSender` 对齐：它只负责把 response build 成 request，然后交给 `TelegramControlSendClient`。真实 grammers 接入时只实现 `send_control_request`，不需要理解 control parser、store 或 callback 执行业务。

## Custom Emoji Asset Publisher

custom emoji 的业务链路分成三层：

```text
services::CustomEmojiRefreshService
  -> services::AvatarCustomEmojiPublisher
  -> adapters::telegram::TelegramCustomEmojiAssetPublisher
  -> grammers gateway
```

各层职责：

* `CustomEmojiRefreshService`：决定哪个 `remote_peer` 需要刷新、使用哪个 slot、是否复用旧 `custom_emoji_id`。
* `AvatarCustomEmojiPublisher`：下载头像 URL，把图片归一化成 100x100 PNG。
* `TelegramCustomEmojiAssetPublisher`：把服务层的 slot 和 PNG 资产翻译成 Telegram adapter 动作。
* grammers gateway：真正调用 MTProto，创建 set、上传资源、新增或替换 custom emoji sticker。

`TelegramCustomEmojiAssetPublisher` 只区分两种动作：

* `publish_custom_emoji_sticker`：这个 slot 第一次发布，没有旧 `custom_emoji_id`。
* `replace_custom_emoji_sticker`：这个 slot 已经存在，头像 hash 变了，需要用旧 `custom_emoji_id` 定位旧 document 并替换资源。

它不会直接写 `custom_emoji_slot`。只有 gateway 返回新的 `custom_emoji_id` 之后，服务层才更新 store。这样可以保证数据库里的 slot 始终指向已经被 Telegram 接受的资源。

当前 `TelegramCustomEmojiGateway` 仍是 grammers 前的一层 trait。原因是 Telegram custom emoji set 的 MTProto 调用涉及 set 创建、上传文件、input document、sticker set item、替换旧 sticker 等细节；这些细节应该集中在真实 gateway 里，不能反向污染 slot 规划、头像刷新或 pipeline resolve。

MTProto 的替换接口需要旧 `InputDocument`，而不是 Bot API 风格 `file_id`。schema 只保存 `custom_emoji_id`；真实 gateway 通过 `messages.getCustomEmojiDocuments` 重新取回 fresh `InputDocument` 后再调用 replace。这样可以避免 `file_reference` 过期或 file_id 编码不兼容的问题。

`Cargo.toml` 把 grammers（client/session/tl-types）pin 到 Codeberg master `927b186`（TL LAYER 227），以拿到 MTProto rich-messages 接口。
