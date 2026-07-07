# 消息渲染规则

本文记录 renderer 行为。目标是把“遇到某类消息怎么取舍”写成可测试规则。

## 总原则

* renderer 只做目标平台发送计划，不查数据库、不决定路由、不写 mapping。
* renderer 可以把一条 `BridgeMessage` 膨胀成多个 render item；每个 item 只有本地 `item_id`，不是数据库字段。
* reply 是消息 metadata，不是普通内容 segment。
* `message_mapping` 只记录成功发出的目标消息。完全没有目标消息时，只记录 diagnostics。
* 如果媒体上传或转换失败，但还能发出可见 fallback 文本，就应该发 fallback，让 Telegram 侧知道远端来过一条消息。
* `content` 是预览/诊断文本，不是完整消息存档。
* `status` 取值为 `sent`、`recalled`。发送失败但没有目标消息 id 时进入 diagnostics，不写 `message_mapping`。

## Remote To Telegram

远端到 Telegram 方向优先改善阅读体验。它允许一条远端消息产生多条 Telegram 消息。renderer 负责产生多个 render item；`Deliver` 发送成功后把 item id 规整成 mapping draft，pipeline runner 再写入 `message_mapping.remote_part_id`。

### 通用展示

* sender 展示在正文或 caption 前面。
* custom emoji slot 已存在时，正文或 caption 以一个 emoji 占位字符开头，并附带 Telegram `custom_emoji` entity；不可用或未分配 slot 时只显示 sender name，不加额外降级符号。
* group member 昵称优先使用消息事件里的 sender 快照。
* 内部 sender rule 可以在 Render 前改写 `DisplayContext.sender_name`，例如把某个远端 sender 在 Telegram 侧显示成自定义名称；renderer 只消费改写后的 display context，不直接查规则。
* 内部 sender rule 可以在 Render 前把 `DisplayContext.body_spoiler` 置为 true；renderer 保留 sender 前缀可见，把正文或 caption 标成 Telegram spoiler entity，并把 photo/document/video 媒体也设为 spoiler 让对方需点开才显示；album 成员同样生效（发送层为此对成员做 `messages.uploadMedia` 预注册，见「图片和 album」段）；voice 和 sticker 不带 spoiler flag，照常发送。
* 内部 sender rule 也可以在 Render 前过滤消息；被过滤的消息不会进入 renderer，也不会写 message mapping。
* reply segment 先从内容里剥离，Resolve 阶段通过本地 `message_mapping` 找 Telegram `reply_to`，Render 只使用已经解析好的目标平台 reply id。
* 一条消息膨胀成多个 Telegram render item 时，`reply_to` 只挂在第一个 item 上，避免 album/多媒体里每一条都重复 reply。
* 如果本地能找到 reply 映射但 Telegram 以确定性 400 拒绝该 reply id（`REPLY_MESSAGE_ID_INVALID`/`REPLY_TO_INVALID`/`MSG_ID_INVALID`，通常是被回复的消息已删除），deliverer 剥掉 reply 重发一次（单条与 album 都覆盖；album 只重发被拒的成员），并记 `ReplyMappingMissing` diagnostic——不为了 reply 丢整条消息。歧义错误（超时/传输层）不触发重发，避免重复投递。剥离 reply 后仍以同一 400 家族被拒、且目标是本系统的归档 topic 时，该拒绝归因于 topic 本身被删除（topic id 与 reply 共用同一个请求字段），deliverer 会重建归档 topic 并再重发一次——见 docs/architecture.md 的归档 topic 自愈段；此时先记的 `ReplyMappingMissing` 保留，与 `ArchiveTopicRecreated` 同时出现。
* Resolve 阶段还会校验 reply 映射所在的 chat 与投递目标一致：`/link` 换过路由后，旧 chat 里的映射不再拿来当 reply（Telegram reply 只带 msg_id，跨 chat 引用会指向无关消息），降级为不带 reply 并记 diagnostic。
* 输出长度上限在 Render 阶段强制：文本超过 4096 UTF-16 单元拆成多条消息（sender 头与 reply 只在第一条），媒体 caption 超过 1024 时正文整体前置为独立文本消息。拆分按 UTF-16 计数、不切开代理对、优先在窗口后半段的换行/空白断开，entity（spoiler/badge 等）按块钳位重排。拆分产生的纯空白 chunk 直接丢弃——Telegram 会以 MESSAGE_EMPTY 拒绝纯空白消息，而该空白即使留在前一条尾部也会被展示时 trim，零损失；整条内容全空白的超长输入不过滤，与未超长的全空白消息走同一失败路径。

### 文本类

| 远端内容 | Telegram 行为 |
| --- | --- |
| text | 发送文本消息 |
| face | QQ face 转成 `/表情名` 或 `/[Face{id}]` 文本，并保留 emoji semantic |
| at | 转成可读显示名文本 |
| forward | 展平成文本摘要 |
| rps/dice/shake/poke/anonymous/node/xml | 至少发可见 fallback，不静默丢弃 |
| contact/music | 能表达成 contact/card 时使用语义 part，否则 fallback |

### 图片和 album

| 远端内容 | Telegram 行为 | mapping |
| --- | --- | --- |
| 单图片 | 发送 photo；如果有文本，放 caption | `remote_part_id = 0` |
| 多图片 | 发送 Telegram album | 每个返回的 `tg_msg_id` 一行 mapping，`remote_part_id = 0, 1, 2...` |
| 图片成员携 WEBP/WEBM **字节** | 不入 album：发送层会把这类字节改道成 set-less sticker document，与 photo album 不相容，所以 Render 分组时该成员打断 album run，按源顺序单独发送；被打断后不足 2 张的 run 退化为普通单图。只嗅探字节，URL 成员（即使指向 `.webp`）照常入组 | 每个成功 item 照常一行 mapping |
| 多帧 GIF 图片 | enricher 下载后嗅探为多帧 GIF 的 image 段升格为 `Animation`（强制 `.gif` 文件名，photo 的尺寸/比例超限判定不再适用，也不记 RenderLoss——photo 会把动画压成单帧，改道是保真不是损失）；发送为带 `documentAttributeAnimated` + `image/gif` MIME 的 raw TL document（spoiler 照常生效），Telegram 渲染为自动播放的 GIF。Animation 不入 album，与视频同语义打断 run。单帧 GIF 有意不升格（自家 TG→微信贴纸路径就产出单帧透明 GIF），照常走 photo | 照常一行 mapping |
| 图片 + 文本 | 单图片用 caption；多图片时文本放第一张 caption。正文超过 caption 上限（1024 UTF-16）时，正文（带 sender 头与 reply）前置为独立文本消息，图片随后不带 caption、album 分组不受影响；非首张图片自身的超长 caption 移到整个媒体串之后 | 同一 `remote_msg_id` 下连续 part |
| 图片上传失败 | 该 item 记 `DeliveryFailed` diagnostic（操作员经 diagnostics 通道可见），Telegram 侧不发占位文本 | 失败 item 不写 mapping；同消息其余 item 的成功 receipt 照常写 |

Telegram album 的 `grouped_id` 不作为业务字段保存。对 remote -> Telegram 来说，同一个 `remote_chat_id + remote_msg_id` 下的多条 mapping 已经表达“这些 Telegram 消息来自同一条远端消息”。

发送层的 album 机制（`send_album` / `sendMultiMedia`）：每个成员先经 `messages.uploadMedia` 向目标 peer 预注册，以已注册的 `InputMedia::Photo` 进入 grammers `send_album`。预注册的目的是保住成员的 spoiler 标记（如 `/rule` collapse）：grammers 的成员重写循环会把未注册成员重建并硬编码 `spoiler: false`，而已注册的 `InputMedia::Photo` 原样放行（Cargo.toml 的 grammers pin 注释要求 bump 时复查这一行为）。chunk 的 flood/INTERDC retry 从 Clone 的注册产物无 RPC 重建，不产生孤儿 media 注册。批次严格按源顺序落屏：嗅探为 sticker 容器字节的成员先 flush 待发 chunk、在原位单独发送（嗅探判据与 Render 分组同源：`services::transcode::is_webp`/`is_webm`）；解析失败的成员只记 per-member 诊断、不发送，也不打断两侧成员合并成段（它没有可见输出，裂段只会碎化相册）；连续可入组成员按 10 个一段裂段，余量（含单成员段）仍经 send_album/sendMultiMedia 发出。返回结果与请求按 position 1:1 对齐，receipt/mapping/strip-reply 契约不变。预注册失败（含网络错误）是确定性单成员失败（`failed to register Telegram album photo: ...`）；新鲜 file_reference 有效期以小时计，远超有界 retry 窗口，若 Telegram 仍在窗口内使其过期，`sendMultiMedia` 报确定性 400，每成员一条 `DeliveryFailed`，无重复投递、无重注册逻辑。

renderer 覆盖文本、图片/多图、媒体 caption、sticker、卡片、转发/poll/unsupported fallback。带 url 的卡片渲染成链接卡片：用 formatting entity 排版标题/描述/`via {source}` 超链接，并启用 web-page preview 让链接展开。没有 url 的卡片，以及 forward、poll、unsupported，渲染成可见 fallback 文本并记录 `RenderLoss`，不在 Render 阶段假装成更复杂的平台能力。

### 表情和 sticker

| 远端内容 | Telegram 行为 |
| --- | --- |
| 单个 sticker / market face | 渲染成原生 Telegram sticker；sticker 不能带 caption，sender 以 inline button label 显示 |
| 单个 sticker + 文本 | 仍渲染成原生 Telegram sticker，sender 以 inline button label 显示，随行文本被丢弃（记 `RenderLoss`） |
| 多个 sticker | 按图片处理（不组 album），文本放第一张 caption；超过 caption 上限时正文前置为独立文本消息，非首张的超长 alt 截断并记 `RenderLoss` |
| sticker + 图片/媒体（如 QQ `[image, mface]`） | 媒体项照常渲染，sticker 以图片项追加在后（alt 进 caption），不丢弃；alt 超过 caption 上限（1024 UTF-16）时截断为 1023 单位 + `…` 并记 `RenderLoss`（完整 alt 进 fallback）——alt 是 peer 控制的 wire 数据，超限原样发送会被 Telegram 以 MEDIA_CAPTION_TOO_LONG 整条拒绝 |

这样做是为了避免“只 pop 最后一个 sticker、丢掉其它内容”：sticker 与其它媒体并存时各自渲染，不互相吞掉。

sticker 的 sender inline button 文本恒为纯文本——inline 按钮文本不支持 message entity，sender 徽章与群徽章都刻意不在按钮面渲染。

### 语音、视频、文件

| 远端内容 | Telegram 行为 |
| --- | --- |
| record/voice | 转成 OGG 后发送为 Telegram voice；转换失败时原字节仍按 voice 发送并记 diagnostic（不降级 document——客户端可能无法播放，但失败可诊断） |
| video | 发送 video；失败时降级为 document 或 fallback 文本 |
| file | 发送 document |

（规划中，未实现）语音转写设计为不阻塞主链路：先发原消息，转写结果再通过 reply 或 edit 补充。当前没有转写流程。

### share 和 location

| 远端内容 | Telegram 行为 |
| --- | --- |
| share | 识别为链接卡片时发送文本并启用 link preview |
| location | 发送 venue/location |
| json share/location | 识别后按语义原子处理 |

share/location 这类 JSON 卡片不为了兼容理论上的后续 segment 拼出奇怪消息。实际协议里它们通常是单 segment；reply 已经作为 metadata 先处理。

OneBot forward 在 normalizer 阶段先表达成带 `source_id` 的 `ForwardPart`。remote -> Telegram pipeline 的 OneBot enrichment 阶段会调用 `get_forward_msg` 展开子消息；Telegram renderer 仍把它渲染成可见文本摘要，并记录 `RenderLoss`，因为 Telegram 没有等价的合并转发普通消息模型。

QQ face 名称替换和 WeChat bracket emoji 替换在 OneBot normalizer 内完成。它们只改善 remote -> Telegram 的阅读体验，不参与路由、去重或 message mapping。

OneBot 群聊 `at` 在 normalizer 内先表示成 `TextSemantic::Mention`。remote -> Telegram 的 OneBot enrichment 会在 Render 前调用 `get_group_member_info` 查群名片或昵称；成功时显示 `@群名片/昵称`，失败时保留 `@id`。

### recall

远端撤回不删除 Telegram 原消息。

* 取 `remote_chat_id + remote_msg_id` 下的第一条 mapping（按 `remote_part_id` 数字排序即 part 0）。
* 把这条远端消息的所有 mapping 标记为 `status = recalled`。
* 向这条 Telegram 消息 reply 一条撤回提示。
* 如果没有任何 mapping，记一条 diagnostic 后跳过，不发送任何提示。

## Telegram To Remote

Telegram 到远端方向优先稳定和顺序。一条 Telegram message 只产生一条远端消息，不做精确拆分。

### 通用行为

* Telegram command、callback、管理动作先由 `telegram_control` 拦截，不进入普通桥接。
* reply 时按被回复的 `tg_chat_id + tg_msg_id` 查 `message_mapping`，找到后在 OneBot segments 前插入 reply segment。
* 如果被回复的是 Telegram album 里任意一张图，查到的仍然是同一条远端 `remote_msg_id`，远端侧回复那条原始消息。

### 文本和 link preview

| Telegram 内容 | OneBot 行为 |
| --- | --- |
| 纯文本 | 发送 text segment |
| webpage preview | 发送 message text，不把 preview 当媒体 |

### 媒体

| Telegram 内容 | OneBot 行为 |
| --- | --- |
| photo | 发送 image segment；caption **刻意不随行**（见下） |
| image document / 原图 | 发送 image segment，保留文件名、mime、size 等 metadata |
| document | 根据类型发送 file/image/video/record；caption **刻意不随行**（见下） |
| voice | 转成 record segment；`.oga` 文件名修正为 `.ogg` 以便远端识别 |
| sticker | 转成图片/GIF；不支持时按文件 |
| geo/venue -> QQ | 转成 QQ LocationShare JSON |
| geo/venue -> WeChat | 转成 OneBot location segment |

媒体 caption 在 tg -> remote 方向**刻意丢弃**（`src/adapters/onebot/sender.rs` 的 `media_to_segments`）：部分远端（尤其 WeChat）会把 `[image, text]` 复合消息拆成两条独立消息发出，第二条（caption）没有自己的 msg_id 映射、无法追踪与撤回。caption 仍保留在 render `content` 里进 message_mapping 的预览列，所以 `/rule` 回复解析、日志排查都能看到它——只是不上 OneBot wire。

Telegram album 不聚合。每条 Telegram message 独立进入 pipeline，分别发送到远端并写一条 mapping。

## Store 查询约定

renderer 不直接查 store，但 pipeline 需要这些查询能力：

```text
message_mapping_by_telegram(tg_chat_id, tg_msg_id)
message_mappings_by_remote_message(remote_chat_id, remote_msg_id)
save_message_mapping(MessageMappingDraft)  // 字段: remote_chat_id, remote_msg_id, remote_part_id, remote_sender_id, tg_chat_id, tg_msg_id, content, status
mark_remote_message_recalled(RemoteResolvedMessageRef)  // remote_chat_id, remote_msg_id
```

（落库统一经由 StoreCommand::SaveMessageMapping / SaveMessageMappingIfAbsent / MarkRemoteMessageRecalled 走 apply_store_command。Telegram->remote 用 SaveMessageMapping（UPSERT）；remote->Telegram 用 SaveMessageMappingIfAbsent，避免 self-echo 竞态覆盖 relay 方向写下的权威 mapping。当前没有 exists_remote_message / exists_tg_message 这类去重查询：Telegram->remote 去重用 message_mapping_by_telegram 命中即跳过。）

`message_mappings_by_remote_message` 返回值需要按 `remote_part_id` 的数字语义排序；如果遇到非数字 part id，再退回字典序。
