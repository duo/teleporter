# OneBot Protocol Core

本文描述 TelePorter 的 OneBot v11 协议核心：它实现 TelePorter 实际使用的协议子集，而非完整 OneBot v11 全协议，并固定 adapter、pipeline 与 renderer 之间的边界。

OneBot 这一侧和 Telegram 不一样：Telegram 主链路会使用 grammers 提供的 MTProto 类型，而 OneBot v11 需要我们自己实现协议类型、请求响应匹配、事件解析和消息段原样保留策略。因此 `adapters/onebot/protocol` 应该按“小协议栈”对待，而不是随手写几个 JSON struct。

参考基准：

* WebSocket API 请求格式包含 `action`、`params` 和可选 `echo`；响应会返回 `status`、`retcode`、`data` 和原样返回的 `echo`。
* `send_msg`、`delete_msg`、`get_msg`、好友/群列表等属于公开 API。
* 消息内容可以是字符串或数组格式；TelePorter 内部优先使用数组格式，因为它能保留 OneBot segment 语义。
* 事件由 `post_type` 区分，普通消息、通知、元事件、请求事件分别有不同字段。

## 模块分层

```text
src/adapters/onebot/
  axum.rs          # /onebot/ws handler，axum header/frame -> transport model
  connection.rs     # 同一 endpoint core 的 ingress/client/sender 装配件
  endpoint.rs       # 入站帧分类(OneBotEndpointCore)、PendingCalls 单任务独占的在途调用表、ConnectionCommand 邮箱与 OneBotEndpointClient
  handshake.rs      # WebSocket 握手 header -> Endpoint 识别和认证
  sender.rs         # OneBotRenderMessage -> SendMsg action
  normalize.rs      # OneBot event -> BridgeMessage / BridgeEvent
  emoji.rs          # replace_wechat_emoji / qq_face_text，normalizer 文本替换
  enrich.rs         # remote -> Telegram enrichment：OneBotMessageEnricher、媒体下载、forward/群成员反查
  overload.rs       # OverloadCounters，/status 快照的过载计数
  pipeline.rs       # EndpointIncoming -> pipeline input 的薄边界
  protocol/
    action.rs      # typed API action 和 request builder
    payload.rs     # incoming JSON payload 分类
    response.rs    # API response envelope、retcode、typed data decode
    event.rs       # OneBot event raw model
    segment.rs     # OneBot message segment raw model
    serde_ext.rs   # string/number id 兼容反序列化
```

真实 transport 再接在 endpoint 外层：

```text
transport      # WebSocket 收发文本帧
endpoint       # pending echo、超时、断线、事件派发
pipeline ingress # 只让 event 进入 pipeline，response/request/unknown 进入 ignored/diagnostics
app transport driver # ignored 输入短路；message/event 交给 BridgeApp
normalizer     # OneBot event -> BridgeMessage / BridgeEvent
sender         # OneBotRenderPlan -> typed actions
```

`protocol` 不依赖 `domain`。它只表达 TelePorter 用到的 OneBot 子集，不知道 Telegram、mapping、route、custom emoji 或 pipeline。未用到的 API 不主动实现；未识别的事件和消息段最多保留 raw JSON，留给 diagnostics 或后续扩展。

## Handshake / Endpoint 识别

OneBot WebSocket 连接建立时，TelePorter 需要先知道“这条连接代表哪个远端登录账号”。这个识别不放进具体 WebSocket crate 里，而是抽成 `OneBotHandshakeConfig + OneBotHandshakeHeaders`：

```text
Authorization / X-Self-ID / User-Agent
  -> OneBotHandshakeConfig::identify_endpoint
  -> OneBotHandshakeIdentity { endpoint, user_agent }
```

握手识别规则：

* 如果配置了 bearer token，`Authorization` 必须等于 `Bearer {token}`。
* 如果没有配置 token，则不接受额外的 `Authorization` header，避免误以为某个上游认证已经生效。
* `X-Self-ID` 必须存在且非空，用作 `Endpoint.login_user_id`。ID 始终按字符串处理，兼容 WeChat。
* `User-Agent` 必须存在且非空，用来推断 `Endpoint.im_type`：
  * `WeChat...` -> `ImType::WeChat`
  * 其他值 -> `ImType::Qq`

`User-Agent` 以 `WeChat` 前缀识别 WeChat，其余（含 LLOneBot 及未知实现）归类为 QQ。

握手层只返回 endpoint identity，不创建 socket、不注册 sender、不进 pipeline。真实 WebSocket server 的职责是把框架里的 header 提取成 `OneBotHandshakeHeaders`，识别成功后再创建 `OneBotEndpointParts` 并注册到 `OneBotEndpointRegistry`。

## Action / Request

协议核心使用 typed action，而不是业务层手写 action 字符串：

```rust
pub trait ApiAction: Serialize {
    const ACTION: &'static str;
    type Response: DeserializeOwned;
}

ApiRequest<SendMsg>::new(echo, SendMsg { ... })
```

`ApiRequest<A>` 的职责：

* 保存 typed action params。
* 保存由 endpoint/client 生成的 echo。
* 序列化成 OneBot WebSocket API 请求：

```json
{
  "action": "send_msg",
  "params": { "...": "..." },
  "echo": "tp-1"
}
```

`echo` 不由业务代码手写，由 endpoint/client 统一生成单调递增的字符串，形如 `tp-1`、`tp-2`。OneBot 标准允许 echo 是任意 JSON 值，但 TelePorter 自己生成的 echo 固定为字符串，便于 HashMap pending request 匹配。

`ApiRequest::to_wire()` 使用借用式序列化，不要求每个 action 自己实现 `Clone`。无参数 action 序列化为 `params: {}`，避免真实 OneBot 实现对 `params: null` 兼容不一致。

当前 typed actions 覆盖 TelePorter 实际调用的 OneBot API 子集：

* `GetLoginInfo`
* `GetStrangerInfo`
* `GetGroupInfo`
* `GetGroupMemberInfo`
* `SendMsg`
* `DeleteMsg`（已建模，主链路当前无调用方——撤回经事件方向传播，不主动删远端消息）
* `GetMsg`（已建模，主链路当前无调用方）
* `GetForwardMsg`
* `GetImage`
* `GetRecord`
* `GetFile`
* `GetFriendList`
* `GetGroupList`
* `GetGroupMemberList`

其中 `GetFriendList` / `GetGroupList` / `GetGroupMemberList` 已用于 endpoint profile refresh：好友和群会同时写 `remote_peer` 与 `remote_chat`，群成员只写 `remote_peer`，用于头像和 custom emoji 资料缓存。群成员列表刷新会带 `no_cache = true`，尽量避免使用 OneBot 实现侧缓存的过期群名片/头像。

`GetLoginInfo` 当前用于 Telegram 控制菜单的人类可读展示：`/refresh` 列在线 endpoint 时，会尽量显示登录账号昵称和 endpoint；如果调用失败，只降级显示 endpoint，不影响刷新命令可用性。

`GetStrangerInfo` / `GetGroupInfo` / `GetGroupMemberInfo` 也用于 remote -> Telegram 消息链路里的单点资料反查：当当前消息涉及的群或 sender 在 `remote_peer` 里还没有 `avatar_url` 时，enricher 会通过当前 endpoint 调一次对应 API 并写回资料缓存。这里同样使用 `no_cache = true`，失败只产生 diagnostics，不阻塞消息投递；成功写入资料后会异步触发头像 hash/custom emoji 的单 peer refresh。

action 以手写 typed struct 表达，不引入 macro；只实现有调用方的 action，不为了“补全协议”而新增没有调用方的 action。

## Response

WebSocket API response 先解析成 envelope：

```rust
ApiResponseEnvelope {
    status,
    retcode,
    data,
    echo,
}
```

再由 typed request 解出对应返回类型。`get_file`/`get_image`/`get_record` 共用的 `FileInfo` 实际只消费 `base64`/`url`/`file` 三个字段：`file`/`file_name` 缺失或 null 容忍为空串，`file_size` 接受 string 或整数（其余形状归 `None`），不因一个没人消费或类型不同的字段丢掉整条媒体响应（NapCat 自己的 return schema 就把五个字段全标 optional）。

```rust
let data: SendMsgResponse = response.decode_for(&request)?;
```

decode 规则：

* echo 不匹配：返回 `EchoMismatch`，不能把响应交给错误的 pending request。
* `status = "ok"` 且 `retcode = 0`：尝试把 `data` decode 成 `A::Response`。
* `status = "async"`：视为非完成响应，不生成成功 receipt。
* `status = "failed"` 或 retcode 非 0：返回 `ActionFailed`，保留 retcode 和 data。
* data decode 失败：返回 `DataDecode`，这是协议适配错误或 OneBot 实现差异。

真实 endpoint 负责：

* echo -> pending oneshot map。
* 请求超时。
* 连接断开时让所有 pending request 失败。
* late response 没有 pending echo 时记 diagnostics/log，不再投递给业务。

当前协议核心把这些不依赖真实 WebSocket 的语义拆为以下部件：

* `OneBotEndpointCore::handle_text(text, &mut pending)` / `handle_payload(payload, &mut pending)`：无状态分类器，把 incoming JSON 分类为 event、matched response、late response、unexpected request 或 unknown payload；response 针对调用方传入的 `PendingCalls` 表解析。
* `OneBotEndpointClient::call(action)`：用共享 `next_echo` 计数器生成 `tp-N` echo、构造 wire frame，经 `ConnectionCommand::Call` 邮箱交给连接的 ConnectionActor 登记 pending 并写帧，再 await oneshot 响应，统一处理 timeout、endpoint closed、API failed 与 data decode error。
* `PendingCalls`：单任务（ConnectionActor）独占的在途调用表（普通 HashMap，无 Arc/Mutex），提供 register/resolve/cancel/close。
* 连接断开时由读循环调用 `PendingCalls::close(reason)` drain 所有在途调用，使等待方得到明确的 `EndpointClosed`。

`OneBotEndpointClient` 是一个可克隆的 transport-independent 调用句柄，不再持有任何 sink，而是持有连接 actor 的 `command_tx`（有界邮箱）：

```text
typed action -> 生成 echo + WireApiRequest JSON -> ConnectionCommand::Call 邮箱 -> ConnectionActor 写帧并登记 pending -> await typed response
```

出站写帧由 ConnectionActor 通过 `OneBotTextFrameSink` 完成（详见下文“默认装配”一节的有界 channel / 取消标志 / prune 语义），而资源（in-flight slot / byte permit）随 `call()` future drop 立即 RAII 释放。

endpoint 和 pipeline 之间还有一层很薄的 `OneBotPipelineIngress`：

```text
EndpointIncoming::Event(event)
  -> OneBotNormalizer
  -> IngestedMessage / IngestedEvent

EndpointIncoming::MatchedResponse / LateResponse / UnexpectedRequest / Unknown
  -> Ignored
```

这层不做路由、不查数据库、不发送消息。它的价值是把“真实 transport 收到的东西”和“桥接 pipeline 能消费的东西”明确隔开：API response 只用于 pending request 匹配，不能误进普通桥接；未知 payload 可以后续转成 diagnostics/log，但不会污染 `BridgeMessage`。

`OneBotEndpointParts` 是真实 WebSocket 装配时要用的共享连接部件：

```text
OneBotEndpointParts {
  endpoint_identity: Endpoint,
  endpoint: OneBotEndpointCore,            // 无状态分类器
  ingress: OneBotPipelineIngress,
  client: OneBotEndpointClient,            // 非泛型；持有 ConnectionCommand 邮箱（不是 sink 泛型）
}
```

它的关键约束是 inbound 和 outbound 必须共享同一个 `OneBotEndpointCore`：

* outbound `OneBotEndpointClient` 发送 API action 时，经 `ConnectionCommand::Call` 邮箱交给连接的 ConnectionActor，由该任务在其独占的 `PendingCalls` 表中登记 pending echo 并写帧。
* inbound WebSocket text payload 由同一任务用 `OneBotEndpointCore::handle_text` 分类，response 针对同一张 `PendingCalls` 表按 echo 唤醒 pending call。
* inbound event 再通过同一个 parts 创建的 ingress 进入 normalizer。

真实 WebSocket 层（`axum.rs`）由每条连接的 ConnectionActor 直接驱动：读循环取入站帧并分类、出站帧经 `OneBotTextFrameSink::enqueue` 交给 writer task；echo、pending、timeout、response decode 分别由 `OneBotEndpointClient` 与 `PendingCalls` 处理，SendMsg 构造由 action sender 处理。写帧统一经 `OneBotTextFrameSink`，没有独立的 sink trait/`send_text` 接口。

默认装配可以使用 `OneBotTextFrameSink`：

```text
OneBotTextFrameSink::channel()
  -> sink 给 OneBotEndpointSession / OneBotEndpointClient
  -> receiver 给 WebSocket writer task
```

它是一个**有界** text frame channel（容量 256）。当 ConnectionActor 处理 `ConnectionCommand::Call` 时若 `sink.enqueue` 失败（队列满 = 对端不读，或 writer task 已结束/socket 死亡），actor 采用“先写后登记”策略：直接以 `EndpointClosed { frame_handed_off: false }` 失败该调用（确未送达），并不登记 pending，从而不会遗留永不完成的 echo。每个排队帧携带一个 **caller 持有**的共享取消标志（`Arc<AtomicBool>`）：调用超时、连接关闭、或 `call()` future 被外部 drop（task abort / 上层 `select!` 放弃）时，caller 直接置位它（不经 mailbox，故 mailbox 饱和也不会丢失取消），writer 出队前检查并跳过已取消的帧，避免超时后晚发造成重复投递。`Cancel` 命令只做 pending 表的 best-effort 清理，late-send correctness 不依赖它抵达；`Cancel` 丢失（mailbox 满）时由 ConnectionActor 的活动驱动 time-gated prune 兜底回收残留 pending（每个 continuing demux 迭代后按 5s 时间门、依共享 cancel flag 扫描，不依赖会被持续 ready 的 command/inbound 饿死的 select 臂——见 actor-runtime.md §6.6）。出站另受 per-endpoint 跨代际 `EndpointBudgets{bytes, slots}` 约束：`bytes` 是由 pipeline 在下载前预留、跨 lane 约束 raw 字节常驻的端到端 resident reservation，`slots` 限所有 `call()` 的并发数（详见 actor-runtime.md §6.6）。

多 endpoint 发送由 `OneBotEndpointRegistry` 处理。`RemoteDeliveryTarget` 带有目标 `endpoint`，registry 根据这个 endpoint 找到当前连接注册的 `OneBotActionSender`：

```text
RemoteDeliveryTarget.endpoint -> OneBotEndpointRegistry -> OneBotActionSender
```

如果 endpoint 未连接，registry 返回 delivery failed diagnostic；不会把消息误发到另一个 QQ/WeChat 登录账号。

`register_client` / `register_parts` 会返回 `OneBotEndpointRegistration`。真实连接循环应该持有这个 registration，并在 WebSocket close 或 stream ended 后显式 `unregister()`。这样 endpoint 断开后，`telegram_to_remote` 会得到明确的 “endpoint not connected”，而不是继续向一条已经结束的连接写入。

endpoint 连接就绪时还会触发 `OneBotConnectHook`（如 `EndpointProfileRefreshConnectHook`），用刚拿到的 `OneBotEndpointClient` 在 on-connect 时刷新该 endpoint 的群/好友资料。

registration 内部带有本次注册的代号。它只能注销自己创建的那条 sender：如果同一个 endpoint 已经重连并覆盖注册，旧连接随后 close 时不会把新连接删掉。`OneBotEndpointSession` 处理 inbound frame 前也会检查 registration 是否仍然是当前连接；旧连接残留的 text frame 不进入 pipeline，旧 core 里的 pending API call 会被关闭为 `endpoint registration replaced`，避免重连重叠窗口里重复同步消息或留下悬空 request。需要人工强制踢掉某个 endpoint 时，才直接调用 registry 的 endpoint 级 `unregister(...)`。

`app::OneBotPayloadIngress` 把 endpoint 和 ingress 串起来，作为真实 WebSocket 回调的调用对象：

```text
text payload -> OneBotEndpointCore -> OneBotPipelineIngress -> BridgeApp
```

它只在 `OneBotPipelineInput::Message/Event` 时调用 `BridgeApp`；response、unexpected request 和 unknown payload 会返回 ignored outcome。真实 WebSocket 层在收到 `tungstenite::Message::Text` 时把 text payload 喂给这一层，并在连接关闭时调用 `handle_close` drain pending request（具体接线见下文 `axum.rs` 一节）。

`OneBotSocketIngress` 位于真实 WebSocket crate 和 `OneBotPayloadIngress` 之间：

```text
WebSocket Message -> OneBotSocketMessage -> OneBotSocketIngress -> OneBotPayloadIngress
```

它让核心逻辑不绑定具体 WebSocket crate（tokio-tungstenite 或 axum/ws）：

* `Text` 继续进入 `OneBotPayloadIngress`。
* `Binary` / `Ping` / `Pong` 作为 ignored outcome 返回，不进入 OneBot JSON parser。
* `Close` / stream ended 会调用 `handle_close`，drain pending API call。

tungstenite 在 `read` / `write` / `flush` 流程里会自动排队 pong 和 close response；真实 receiver loop 仍需要识别 close 或 stream 结束，更新连接生命周期并 drain pending request。

装配时优先用 `OneBotEndpointSession`，它把 parts、socket ingress、registry registration 和 lifecycle sink 收在同一个连接生命周期里：

```text
handshake endpoint + WebSocket sink + app + registry + lifecycle sink
  -> OneBotEndpointSession
  -> handle_message(Text/Binary/Ping/Pong/Close/Ended)
```

session 创建成功后会发 endpoint connected 管理提醒。收到 `Close` 或 `Ended` 时，会先让 `OneBotSocketIngress` drain pending API call，再 unregister registry 中的 sender；只有本 session 仍是当前 registration 并成功 unregister 时，才发 endpoint disconnected 管理提醒。这样真实 WebSocket loop 不需要记住两套 cleanup 逻辑，也不会在 endpoint 快速重连时被旧连接误报离线。

真实 handler 更推荐从 `OneBotEndpointAcceptor` 开始：

```text
OneBotHandshakeHeaders + OneBotTextFrameSink + app + registry + lifecycle sink
  -> OneBotEndpointAcceptor::accept
  -> OneBotEndpointSession
```

acceptor 负责先跑握手认证和 endpoint 识别；握手失败不会注册 sender，也不会发送 lifecycle 提醒。这样 HTTP/WebSocket 框架层只负责把 header、incoming frame 和 outgoing writer channel 接起来。

`adapters/onebot/axum.rs` 是真实 HTTP/WebSocket 边界：

```text
GET /onebot/ws
  -> onebot_ws_handler
  -> onebot_handshake_headers_from_header_map
  -> OneBotEndpointAcceptor
  -> run_onebot_websocket
```

它只做三类转换：

* `HeaderMap` -> `OneBotHandshakeHeaders`
* `axum::extract::ws::Message` -> `OneBotSocketMessage`
* `OneBotTextFrameSink` receiver -> axum WebSocket text writer

握手失败时不会 upgrade：Authorization 错误返回 `401 Unauthorized`，缺少 `X-Self-ID` / `User-Agent` 等身份字段返回 `400 Bad Request`。升级成功后，如果 receiver loop 读到 close frame，则 session 会 close endpoint core 并 unregister；如果 reader/writer 出错，也会用 session cleanup 收尾。

`onebot_ws_router()` 提供默认 `/onebot/ws` route。app 级组合使用 `app::bridge_http_router(onebot_state)`，当前会挂：

```text
GET /health
GET /status
GET /onebot/ws
```

`/status` 由 `status_router` 合并进来（`STATUS_PATH = "/status"`），返回 overload 计数的 JSON 快照。

`app::serve_bridge_http(listener, router, shutdown)` 可以把已经构建好的 router 跑起来，但监听地址和 shutdown future 仍由外部启动入口提供。

`BridgeHttpConfig` 是这层的轻量配置对象：包含 HTTP bind 地址、OneBot bearer token 和 OneBot API call timeout。它不会创建完整 app，也不会自己生成 registry；启动入口需要把同一个 `OneBotEndpointRegistry` 同时交给 app 的 OneBot sender 和 `BridgeHttpConfig::onebot_state(...)`，确保远端发送和 WebSocket 连接注册走同一张在线 endpoint 表。

如果调用方确实只需要处理已经装配好的消息流，可以直接用 `OneBotSocketIngress::from_endpoint_parts(parts, app)`；如果调用方已经自行筛出了 text payload，才直接使用 `OneBotPayloadIngress::from_endpoint_parts(parts, app)`。

## Segment

`MessageSegment` 原样保留 OneBot 消息段，不在 protocol 层提前转换成 `BridgeMessage`：

```text
Text
Face
MFace
Image
Record
Video
File
At
Rps
Dice
Shake
Poke
Anonymous
Reply
Json
Share
Contact
Location
Music
Forward
Node
Xml
Unknown
```

核心原则：

* `reply` 仍然是 OneBot segment；到 normalizer 阶段才变成 `BridgeMessage.reply_to`。
* `mface` 是 OneBot/QQ 的商城表情；normalizer 可以把它转成 `StickerPart`。
* `face` 是 QQ 内置表情；normalizer 转成可读 `/表情名`，未知 ID 保留 `/[Face{id}]`，并保留 `TextSemantic::Emoji`。
* `json` / `share` 可以在 normalizer 里映射成 `CardPart` 或 fallback。
* `rps`、`dice`、`shake`、`poke`、`anonymous`、`node`、`xml` 等 segment 保留成已知类型，并在 normalizer 给出可见 fallback，让它们不会静默消失。
* 未知 segment 必须保留 `type` 和 raw `data`，不能丢字段；到 normalizer 阶段再决定是否变成 `UnsupportedPart`。
* 已知 segment 的 `data` 形状不对时（字段类型不符等）整段降级为 Unknown，绝不因单个坏 segment 丢掉整条消息。`location` 的 `lat`/`lon` 接受 number 或数字字符串两种形状（OneBot v11 spec 的 location 示例本身就是字符串坐标，Go 系 peer 惯以字符串上报），字符串允许前后空白，非有限值（NaN/inf）按坏数据降级；出站序列化仍是 JSON number。

入站 `message` 字段以 segment 数组为准。peer 以 string 格式（CQ 码，go-cqhttp 的默认配置）上报时不解析 CQ 码：整条降级为单个 text segment，保留反转义后的原文，`[CQ:...]` 码原样可见、可诊断（指向 peer 的 post-format 配置）；`null` 视为空消息；其余形状降级为单个 malformed segment。NapCat 默认 array 格式，不受影响。

发送方向只使用 segment 数组，不使用 CQ 字符串。这样 renderer 可以明确生成 `reply + text + image` 这类组合，不需要再做字符串转义。

## Event

OneBot event 先解析为 protocol event：

```text
OneBotEvent
  Message(MessageEvent)
  MessageSent(MessageEvent)
  Notice(NoticeEvent)
  Meta(UnknownEvent)
  Request(UnknownEvent)
  Unknown(UnknownEvent)

NoticeEvent
  FriendRecall
  GroupRecall
  Unknown
```

强类型处理：

* 普通私聊/群聊消息。
* 自己发出的消息事件，如果具体 OneBot 实现会上报。
* 好友撤回和群撤回。

未知 event 不丢 raw JSON，进入 diagnostics/log。

## ID 兼容

OneBot v11 文档里很多 ID 标成 number，但 TelePorter 的远端 IM 不只有 QQ。WeChat 的用户、群、会话 ID 本来就不是数字；即使 QQ ID 看起来像数字，在桥接核心里也应该把它当作 opaque string。协议层统一把这些 ID 存成 `String`：

* `user_id`
* `group_id`
* `message_id`
* `target_id`
* `operator_id`

反序列化时接受 JSON number 或 string；序列化请求时也用 string。这样可以避免 i64/u64 边界、QQ/WeChat 差异和不同实现的格式差异污染 domain 层。

## 和 Domain 的边界

`protocol` 只回答“收到/要发送的 OneBot JSON 是什么”。它不回答“这条消息该同步到哪里”。

`normalizer` 负责：

* `MessageEvent` -> `BridgeMessage`
* `FriendRecallEvent` / `GroupRecallEvent` -> `BridgeEvent::MessageRecalled`
* `MessageSegment::Reply` -> `BridgeMessage.reply_to`
* `MessageSegment::MFace` -> `StickerPart`
* `MessageSegment::Image` / `Record` / `Video` / `File` -> `MediaPart`

当前已实现的 normalizer 子集：

* group/private message -> `IngestedMessage(RemoteToTelegram)`。
* 第一枚 `reply` segment -> `BridgeMessage.reply_to`；额外 reply segment 降级为 unsupported fallback。
* `text`、`face`、`mface`、`image`、`record`、`video`、`file`、`at`、`share`、`location` -> 对应的 domain part。WeChat 文本里的常见 bracket emoji 在 normalizer 内替换成 Unicode emoji；QQ 文本不做这类替换。`at` 在这里先保留 `TextSemantic::Mention` 和远端 ID，显示名由 enrichment 阶段补。
* media segment 解析成 `MediaSource`：`file` 字段里的 `base64://...` → `MediaSource::Bytes`；`url`（或本身就是 http(s) 的 `file`）→ `MediaSource::Url`；否则 `file` 作为平台缓存 id → `MediaSource::PlatformFile`。normalizer 自身不下载；下载发生在 remote -> Telegram pipeline 的 OneBot enrichment 阶段（`Url` 走 SSRF 防护的 HTTP GET，`PlatformFile` 走 `get_image`/`get_record`/`get_file`），失败时降级为可见 fallback。get_* 路径对 File/Video 校验完整性：NapCat 在仍从腾讯服务器缓存媒体时就会应答 get_file 并交出已落盘的半截字节，因此“未就绪”的响应与 video 缩略图代真身同走一个递增退避重试环（1.5/3/5/8/12s 爬坡后 12s 平推，总预算可配 `[http.onebot].media_not_ready_max_wait_secs`，默认 60s）。完整性判据分两层：**QQ 视频按 MP4 容器结构判**（`services::mp4::inspect_mp4`）——QQ 群视频经服务端转码后，get_file 交出的是转码变体，而 segment 声明尺寸/md5 描述的是发送者原件（现网实测变体可小到声明的 87% 也可大到 2.4 倍），声明尺寸对视频不构成完整性契约；结构完整（顶层 box 精确铺满 EOF、含 ftyp+moov+非空 mdat、全部 sample chunk 范围落在实存 mdat 内）即无视声明立即投递，结构不完整或不可判（fMP4、size=0 box 等）即视为未就绪继续等——双向均以结构为准，超过声明但结构残缺的部分变体同样不投。非 BMFF 视频与 **File 按声明尺寸判**（文件无转码，`file_size` 可信）：短于声明视为未就绪。未就绪的传输是进度感知的：字节数连续 4 跳不涨（回落同样计为不涨）即判定对端传输已停滞、提前放弃，仍在增长的才会等满预算——失败文案按判据区分（stalled vs still caching，结构判据的文案说明 MP4 残缺而不引用声明尺寸）；缩略图不做进度判断（封面本就不增长），等满预算后仍按原样交回（enrichment 降级为封面照片预览），而残缺/截断媒体返回错误并降级为下载失败占位符，绝不把半截当完整投递。Voice 因 get_record 返回转码音频（尺寸必然不符）排除在该门外，Image 因 CDN 变体尺寸不定同样排除。get_file 响应自带的 `file_size` 字段语义未定（变体终值？缓存现值？原件元数据？），当前仅以 debug 日志采集对照，不参与判定。
* `json` 中可识别的 `LocationShare` -> `LocationPart`。坐标接受 number 或数字字符串（允许前后空白），与 `location` segment 路径的解析语义一致；非有限值（"nan"/"inf"/溢出成 inf 的 "1e999" 等）不产出定位消息，整卡按不可识别 json 降级为 `UnsupportedPart`（原始 JSON 文本作为可见 fallback）。
* `json` 中可识别的分享卡片 -> `CardPart`；识别不了时降级为 `UnsupportedPart`，保留原始 JSON 文本作为可见 fallback。
* `forward` -> 带 `source_id` 的 `ForwardPart`。异步展开不放在纯 normalizer；remote -> Telegram pipeline 的 OneBot enrichment 阶段会用 `source_id` 调用 `GetForwardMsg`，成功后把子消息填入 `ForwardPart.items`，失败时保留可见 fallback 并记录 diagnostics。
* `at` 显示名增强 -> OneBot enrichment 阶段在群聊内调用 `GetGroupMemberInfo`，把 `@id` 替换成 `@群名片/昵称`。API 失败时保留 `@id`，不阻断消息。
* `contact` -> `ContactPart` 的可见推荐信息。
* `music` 有 URL/audio 时 -> `CardPart`；否则降级为可见音乐 fallback。
* `rps`、`dice`、`shake`、`poke`、`anonymous`、`node`、`xml` -> `UnsupportedPart` 或可见 fallback，不让这类消息静默消失。
* 未知 segment -> `UnsupportedPart`，保证 Telegram 端至少能看到“这里有一段不可映射内容”。
* friend/group recall -> `IngestedEvent(RemoteToTelegram, MessageRecalled)`。
* unknown notice/meta/request event -> ignored，不进入普通桥接 pipeline。

`sender` 才负责：

* `OneBotRenderMessage` -> `SendMsg`
* `RemoteDeliveryTarget.endpoint` -> 选择 OneBot endpoint 连接
* `RemoteDeliveryTarget.peer_type` -> `message_type + user_id/group_id`
* `ResolvedReply::Remote` -> leading `reply` segment

当前 `OneBotSendActionBuilder` 实现的发送转换：

* `reply_to` 总是插入第一枚 `reply` segment。
* text -> text segment。
* image/video/voice/file -> 对应 OneBot media segment。
* `MediaSource::Bytes` -> `base64://...`；`Url` 和 `PlatformFile` 不直接发送，必须先在进入 sender 前变成 bytes。
* sticker 按 image segment 发送，保留 summary/emoji id。
* location -> location segment。
* card/contact/forward/poll/unsupported -> 可见文本 fallback。

## 取舍

好处：

* request-response 类型关系清楚，业务层不会把 `get_group_list` 的响应错 decode 成 `send_msg`。
* echo 匹配集中在 endpoint/client，不散在业务代码里。
* segment 和 event 在 protocol 层尽量原样保留，方便适配 NapCat、Lagrange、go-cqhttp 等实现差异。
* normalize 和 renderer 可以独立测试，不需要真实 WebSocket。

坏处：

* 初期要写一些 serde 样板代码。
* 未知 event/segment 保 raw JSON，调用方需要明确处理 unsupported。
* 手写 action 比 macro 慢一点，但在形状稳定前更容易读和改。
