# 架构设计

本文描述 TelePorter 的模块边界、消息流向和功能落点。核心链路保持清晰，让 custom emoji、AI 摘要、诊断提醒、语音转写等功能有稳定的位置可以接入。

核心 domain 术语见 `domain-model.md`，普通消息抽象设计见 `message-abstraction.md`。

具体消息类型的取舍规则见 `rendering-rules.md`。OneBot 协议核心见 `onebot-protocol-core.md`，Telegram adapter 边界见 `telegram-adapter-boundary.md`，启动配置文件见 `configuration.md`。本文只描述 pipeline 边界和模块职责。

## 核心判断

* 暂不设计外部插件系统。当前需求还没有明确到需要稳定第三方扩展 ABI，过早插件化会把复杂度提前固化。
* 先做内部 pipeline。每个阶段输入输出明确，后续如果确实需要插件，可以把部分 processor 提升成插件接口。
* 区分三条线路：
  * `remote_to_telegram`：QQ/WeChat/OneBot 到 Telegram。
  * `telegram_to_remote`：Telegram 到 QQ/WeChat/OneBot。
  * `telegram_control`：Telegram 命令、按钮回调、管理动作、AI 查询入口。
* 不做 outbox 和重启恢复。顺序由进程内 per-source pipeline lane 保证。
* 绑定关系坚持一对一。一个 Telegram chat/topic 只映射一个 `remote_chat`，一个 `remote_chat` 只映射一个 Telegram chat/topic。
* 消息映射使用 `message_mapping`。一行表示一个远端消息 part 对应一条 Telegram message。
* 只支持远端消息拆成多条 Telegram 消息；不把一条 Telegram 消息拆成多条远端消息。

## 名词边界

### Endpoint

`endpoint` 表示一个远端 IM 登录连接，语义是：

```text
{im_type}:{login_user_id}
```

示例：

```text
qq:10001
wechat:wxid_self
```

它不是远端发言人的身份，而是“当前连接的是哪个 QQ/WeChat 账号”。同一个 QQ 用户 C 可以被多个 endpoint 看到。

### Remote Peer

`remote_peer` 表示平台级远端对象本体，例如 QQ 用户、微信群、QQ 群。身份是：

```text
(im_type, peer_type, remote_id)
```

头像 custom emoji 跟 `remote_peer` 绑定。这样同一个 QQ 用户在多个登录账号下看到的头像只需要维护一份。badge 只分配给有渲染面的 peer：user peer 恒有（sender 徽章，渲染时按消息 sender 查询）；group peer 的徽章只在管理会话的群头部渲染（`👥 [🙂 群名] sender:`，未绑定且 endpoint 无 archive 的群才走管理会话），所以只有存在 management-routed chat 的群才分配 slot——分配是需求驱动的（profile enrich 阶段对缺徽章的 management-routed 群懒触发 per-peer refresh，同一 surface 条件在 refresh 服务的 gate 再查一次）。已绑定/走 archive 的群不占密集池；将来 Telegram 支持任意 custom emoji 做 topic 图标时，archive 群获得渲染面，gate 应随之放宽。群失去 surface（如后来被 /link）后已分配的 slot 留着不回收——回收会破坏按位置认领的 DB↔set 一致性。

### Remote Chat

`remote_chat` 表示某个 endpoint 下的可发送/接收会话，引用一个 `remote_peer`。

它用于绑定、路由、消息映射和顺序投递。不同 endpoint 看到同一个用户或群时，可以有不同的 `remote_chat`，也可以有不同的 `display_name`。

`remote_chat_id` 只表示 `remote_chat.id` 数据库主键；逻辑身份使用 `RemoteChatKey { endpoint, peer_type, remote_id }`。

`RemoteChatKey` 只在代码里用于查找/upsert 会话，不作为数据库字段存储。`remote_peer` / `remote_chat` 默认不删除，也不软删除；解绑和删除 archive 只操作关系表。

### Telegram Target

Telegram 目标不统一叫 peer。Telegram API 和 grammers 里已有自己的 chat/peer 概念，代码里继续使用更贴近 Telegram 的命名：

* `tg_chat_id`
* `tg_msg_id`
* `tg_packed_type`
* `tg_topic_id`

只有需要重建 grammers `PackedChat` 的表或结构才携带 `tg_packed_type`。

## 目标模块

```text
src/
  app/                  # 启动、配置、任务编排、shutdown
    runtime.rs          # BridgeApp facade：装配三条 pipeline + 共享 lane manager + effects handler + control dispatcher
    bridge.rs           # BridgePipelineHub：adapter ingress 与 pipeline 之间的三类分发
    rule_policy.rs      # StoreBackedSenderRulePolicy / SenderRuleSnapshot：DB 规则快照（ArcSwap），免重启即时生效
    transport.rs        # 网络回调前的薄 driver：frame/update -> ingress -> BridgeApp
    config.rs           # 启动配置校验：store/http/管理会话
    config_services.rs  # services（profile/avatar/custom emoji）刷新配置
    config_telegram.rs  # Telegram client/media/管理会话配置
    test_support.rs     # 测试辅助：fake 依赖与装配 helper
    control.rs          # Telegram command/callback -> action model
    control_runner.rs   # control input -> response/ignored
    control_dispatcher.rs # control input -> Telegram control send request
    control_service.rs  # control service request -> response/button plan
    effects.rs          # PostPipelineEffectsHandler：notify/diagnostics 出口
    http.rs             # app 级 HTTP router 组合（/health、/status、/onebot/ws）
    logging.rs          # log/flexi_logger 初始化
    server.rs           # 启动装配：BridgeApp + HTTP router + OneBot registry
    startup.rs          # bootstrap：配置 + logging + store/migration + server parts
    supervisor.rs       # RuntimeSupervisor：监督任务 + 后台刷新编排 + shutdown
  delivery/             # per-source 串行 lane：DeliveryLaneManager / DeliveryLaneKey
    lane.rs
    onebot.rs
    telegram.rs
  background.rs           # BackgroundTasks：后台刷新任务（profile/avatar/custom emoji）
  adapters/
    telegram/           # grammers 接入边界、Telegram API 封装、下载/上传、custom emoji gateway
    onebot/             # WebSocket 接入、OneBot API 封装、协议解析
  domain/               # 平台无关的消息、会话、sender、媒体、投递结果模型
  store/                # 数据访问层，隐藏 SQLx 查询和表结构细节
    rule.rs             # remote_sender_rule 表的读写（/rule 命令的持久层）
  routing/              # direct_link / archive_topic 路由解析
  pipelines/
    remote_to_telegram.rs
    telegram_to_remote.rs
    remote_to_telegram_event.rs   # recall/delete 等事件 pipeline
    effects.rs                    # DeliveryReport/EventAction -> PipelineEffects
  render/
    telegram.rs         # domain message -> Telegram 发送计划
    onebot.rs           # domain message -> OneBot segments
  services/
    profile.rs          # remote_peer / remote_chat 资料刷新
    avatar.rs           # 远端头像下载、hash 和变化检测
    custom_emoji.rs     # custom emoji set/slot 管理
    hash.rs             # 确定性 FNV-1a64 hash（头像的原始字节 fallback / version-key 路径；感知 hash 见 avatar.rs）
    media.rs            # 媒体下载、转码、尺寸判断
    refresh.rs          # endpoint/peer profile + avatar + custom emoji 刷新 job
    rules.rs            # remote sender rename/filter/collapse 规则与策略
    transcode.rs        # 媒体转码（GIF/PNG 等）实现
    transcode_cache.rs  # 表情/贴纸转码结果的内容寻址磁盘缓存（进程内周期清扫，[transcode_cache] 配置）
    pending_self_send.rs # 抑制自发消息平台回显的内存态守卫（按远端消息 id）
    ssrf.rs             # SSRF 防护的 HTTP client 构建（IP 字面量 + Content-Length + 流式上限）
    timing.rs           # 按阶段耗时埋点（StageTimer，受 telemetry 配置控制）
```

`store` 是数据库边界。pipeline 不直接操作 SQLx row 或表结构，避免业务流程和数据库实现互相缠住。

`app::BridgeApp` 是应用 facade。它接收 adapter ingress 输出，内部固定三类调用顺序：

* `OneBotPipelineInput`：交给 `BridgePipelineHub`。`PostPipelineEffectsHandler`（notify/diagnostics）被注入为 pipeline 的 effects executor，**在 lane job 内**随 pipeline 一起运行——facade 自身不再事后执行效果（见 `docs/actor-runtime.md` §4.3）。
* `TelegramPipelineInput::Message/Ignored`：交给 `BridgePipelineHub`，效果同样由注入的 `PostPipelineEffectsHandler` 在 lane job 内运行。
* `TelegramPipelineInput::Control`：交给 `TelegramControlDispatcher`，不进入普通桥接 pipeline，也不写 `message_mapping`。

`BridgeApp` 和内部 hub/pipeline 都可以 clone，但这个 clone 只表示复制一层轻量 facade，方便放进 axum state 或 transport handler。真正共享的数据库连接池、lane manager、callback cache、OneBot endpoint registry 等仍然是内部共享句柄；clone 不会创建第二套独立运行时。

默认启动装配通过 `BridgeAppComponents` 收口：调用方提供 `SqliteStore`、管理会话 Telegram target、archive topic creator、Telegram sender、OneBot sender、control sender、notify sink 和 diagnostic sink；`BridgeApp::from_components(...)` 负责创建三条 pipeline、共享的 `DeliveryLaneManager`、post effects handler 和 Telegram control dispatcher。测试或特殊启动入口可以用 `from_components_with_lane_manager(...)` 注入同一套 lane manager，验证跨 pipeline 的保序行为；也可以用 `from_components_with_media_enrichers(...)` 注入 Telegram -> OneBot 的媒体下载/转码增强。

`BridgeConfigDocument` 是外部 TOML 配置文件的 DTO 层，负责把字符串地址、秒数、Telegram client 参数、日志滚动策略这类人类可写字段转换成内部配置。它不装配 app，也不打开数据库。

`BridgeRuntimeConfig` 是启动配置校验层，不负责读取文件或环境变量。它只承载 store/http/endpoint refresh/管理会话这类启动参数，并通过 `validate()` 产出 `ValidatedBridgeRuntimeConfig`。所有影响运行正确性的配置都应该在这里 fail fast，而不是让普通消息进入 pipeline 后才暴露。

当前启动校验规则：

* SQLite database URL 不能为空，且必须能被 SQLx SQLite 连接选项解析。
* SQLite max connections 和 busy timeout 必须大于 0。
* HTTP bind port 必须显式配置，不能使用 `0` 随机端口。需要随机端口的测试可以绕过 runtime config，直接用 `BridgeServerParts::from_components(...)`。
* OneBot bearer token 如果配置了就不能是空白字符串。
* OneBot API call timeout 必须大于 0。
* endpoint 头像刷新 limit、下载并发数、单头像最大 bytes 必须大于 0；请求启动间隔可以为 0。
* custom emoji 刷新默认关闭；启用后只有总 slot 数（`total_slots`）必填，limit 必须大于 0。`bot_username` 可选——缺省时回退 `[telegram.client].bot_username`，再缺省则在启动期用已连接 bot 的 `get_me` 自动解析；`sticker_emoji` 可选（默认 🙂，配置时必须是真正的 emoji，纯 ASCII 会被拒）；`set_title_prefix` 配置了则不能为空。
* Telegram client 必须配置 admin id、api id、api hash、bot token 和 session path；admin id 不能是 `0`，api id 必须大于 0，update queue limit 不能是 `0`。bot username 可选，用于过滤 `/command@BotName`，配置时可带前导 `@`，内部会规范化成纯 username。
* Telegram media 下载并发数必须大于 0；下载请求启动间隔可以为 0；单次下载字节上限（`max_download_bytes`，默认等于 OneBot 出站内联原文 cap，约 48 MiB）必须大于 0。该 cap 由出站 JSON 帧推导：`(帧 − 64 KiB 余量) × 3/4`，超过则启动失败（`MediaDownloadCapExceedsInlineRaw`）。常驻池 = `max(256 MiB, 2 × (cap+base64(cap)))`（`ONEBOT_ENDPOINT_BYTE_BUDGET` 是下限）；size-unknown 媒体按 `cap + base64(cap) ≈ cap×7/3` 预留，超过整池则 `MediaDownloadCapExceedsResidentBudget`。
* `message_mapping` 保留天数（`message_mapping_retention_days`）可选；如果配置了就必须大于 0（`0` 会被 `ZeroMessageMappingRetentionDays` 拒绝）。
* Telegram 管理会话必填；管理 chat id 不能是 `0`，topic id 如果配置了必须大于 0。

日志初始化集中在 `app::logging`。业务代码只依赖 `log` facade；`init_logging(LoggingConfig)` 负责把配置转换成 `flexi_logger` 的 stdout/file/rotation 行为。默认配置只写 stdout，文件日志需要显式打开。

`app::server` 是更靠近启动入口的装配层。`BridgeServerParts::from_runtime_config(...)` 接收已经校验过的 `ValidatedBridgeRuntimeConfig` 和 Telegram/OneBot 相关依赖，负责打开 SQLite、跑 migration，然后进入普通装配流程。`BridgeServerParts::from_components(...)` 则用于测试或已经自行创建 store 的启动入口；它会把 endpoint refresh 配置转换成 connect hook 使用的头像下载并发、速率和大小限制。如果配置启用了 custom emoji 且启动入口提供了 custom emoji publisher，同一个 connect hook 会在 profile refresh 和 avatar hash refresh 后继续刷新 custom emoji。

`BridgeServerParts::from_components(...)` 会创建同一个 `OneBotEndpointRegistry<OneBotEndpointClient>`，同时把它作为 Telegram -> OneBot 的 sender 交给 `BridgeApp`，并作为 `/onebot/ws` 的在线 endpoint registry 交给 HTTP state。这样启动入口不能意外创建两张 registry，导致 OneBot WebSocket 已连接但 Telegram 发送路径看不到 endpoint。`BridgeServerParts` 会保留 `BridgeHttpConfig`，并提供 `bind_listener()` / `serve_http(shutdown)` 这两个薄方法；信号处理、Telegram update loop 和 grammers runner shutdown 由 `src/main.rs` 统一编排，TLS、反向代理策略仍留给部署层。

`app::startup` 是可测试的 bootstrap helper。`bootstrap_bridge_server(LoadedBridgeConfig, BridgeBootstrapDependencies)` 的顺序固定为：初始化日志，打开 SQLite 并跑 migration，装配 `BridgeServerParts`。它不主动创建真实 Telegram client，也不绑定 socket、不处理信号、不启动 Telegram update loop；这些生命周期动作由真实 `main` 负责。测试里通过 `LoggerInitializer` 注入 fake logger，避免单元测试初始化全局 logger。

`telegram_effect_sinks_from_config(LoadedBridgeConfig, telegram_client)` 是启动入口用来连接配置和后置效果的薄 helper。它把同一个底层 Telegram 发送 client 包装成 `TelegramNotifySink`，并按 `[diagnostics]` 配置产出 `ConfiguredDiagnosticSink`；diagnostics 的 Telegram 提醒目标固定使用已校验的管理会话。这样 `bootstrap_bridge_server` 仍然只消费依赖，不主动创建真实 Telegram adapter，但真实 `main` 不需要手写 diagnostics 选择逻辑。

真实 `src/main.rs` 是运行时入口：默认读取 `config.toml`，也可以用第一个命令行参数指定配置文件；随后初始化 logging，连接 grammers MTProto bot session，创建 Telegram sender/control/media/topic creator，按配置创建 custom emoji publisher 和 Telegram control parser，构建 `BridgeServerParts`，并并发运行 HTTP server 和 `GrammersTelegramUpdatePump`。收到 Ctrl-C 或 SIGTERM 时，入口会广播 shutdown，让 HTTP server 和 update pump 停止；任一主循环异常退出时，也会广播 shutdown，并关闭 grammers sender runner。

`app::transport` 是真实网络回调前的一层薄 driver。它的职责是把 transport 收到的东西收口成“是否需要进入 BridgeApp”：

* `OneBotPayloadIngress`：接收 WebSocket 层筛出的 OneBot JSON text payload，先交给 `OneBotEndpointCore` 做 JSON 分类、echo response 匹配、pending call 唤醒，再交给 `OneBotPipelineIngress`。只有普通消息和事件会继续进入 `BridgeApp`；matched response、late response、unexpected request、unknown payload 都在这里短路为 ignored。
* `OneBotSocketIngress`：接收 transport 层抽象出的 `Text/Binary/Ping/Pong/Close/Ended` 消息。只有 `Text` 会继续交给 `OneBotPayloadIngress`；`Binary/Ping/Pong` 作为 ignored outcome 返回；`Close/Ended` 会触发 `handle_close`，drain pending API call。
* `TelegramUpdateTransport`：接收 Telegram adapter 已经整理好的 `TelegramIncomingUpdate`，交给 `TelegramPipelineIngress`。普通消息和 control input 进入 `BridgeApp`；service/empty message 等 ignored 输入在这里短路。
* `GrammersTelegramUpdatePump`：位于 `adapters::telegram`，接收 grammers `UpdateStream`，逐条调用 `GrammersTelegramUpdateMapper`，再把结果交给 `TelegramUpdateTransport`。单条 app 处理失败只记日志并继续。update state 的持久化是**门控**的：只在一条 update 完整 dispatch 之后（以及周期节流点）调用 `sync_update_state`；shutdown 分支**刻意不 sync**——它刚取消了 `stream.next()`，一个可能已应用 pts 但没进 buffer 的批次若此刻持久化会变成永久空洞（详见 `grammers.rs` 该分支注释）。

`app::transport` 自身不打开 socket、不调用 grammers、不实现 OneBot WebSocket。好处是未来真实 transport 只需要做网络 I/O 和 DTO 构造，不直接碰 endpoint core、normalizer、pipeline hub 或 control runner；代价是多了一层很薄的结果类型，需要测试 ignored 输入不会误入业务 pipeline。

OneBot 的 axum 接入层放在 `adapters/onebot/axum.rs`，只负责真实 HTTP/WebSocket 框架类型：

```text
GET /onebot/ws
  -> HeaderMap -> OneBotHandshakeHeaders
  -> axum ws Message -> OneBotSocketMessage
  -> OneBotTextFrameSink receiver -> ws text writer
```

`onebot_ws_handler` 不直接解析 OneBot JSON、不查 store、不发 Telegram。它只创建 `OneBotEndpointSession` 并把 frame 交给 `app::transport` 边界。`onebot_ws_router()` 提供默认 `/onebot/ws` route。

`app::http` 是 app 级 HTTP router 组合层：

```text
BridgeHttpConfig
  -> bind_addr
  -> OneBotEndpointAcceptor

bridge_http_router(onebot_state)
  -> GET /health
  -> GET /status
  -> GET /onebot/ws
```

`GET /status` 是只读探针，返回 `OverloadCounters` 的快照 JSON（字段：`event_channel_saturated`、`event_channel_closed`、`router_lane_saturated`、`router_dispatch_error`），用于观测各 demux/lane 通道的饱和与丢弃计数；它由独立的 `status_router` 子路由组合进 bridge router，自带 `Arc<OverloadCounters>` state。

`BridgeHttpConfig` 描述 HTTP bind 地址、OneBot bearer token、OneBot API call timeout，以及 `[http.onebot]` 下的 WS 帧/消息大小上限与媒体下载上限（`ws_max_message_bytes` / `ws_max_frame_bytes` / `media_max_download_bytes`）。它可以创建 `OneBotEndpointAcceptor`，也可以用外部传入的 `OneBotEndpointRegistry` 构造 `OneBotAxumState`。这个 registry 必须由启动入口显式传入，因为 Telegram -> OneBot 发送路径和 `/onebot/ws` 连接注册要共享同一份 registry。

`app::http` 只组合 axum `Router`，不读取配置文件，也不决定 TLS 或反向代理部署方式。`serve_bridge_http(listener, router, shutdown)` 只负责把外部传入的 `TcpListener`、router 和 shutdown future 交给 `axum::serve`；真实 `main` 用它绑定配置里的地址并接入 shutdown signal。这样 HTTP route 组合和运行时生命周期都可以单独测试，但配置策略不和 bridge 核心绑死。

SQLite 连接由 `SqliteStoreConfig` 收口，而不是让启动入口手写 PRAGMA。默认配置会开启外键、设置 busy timeout，并让文件数据库使用 WAL；`sqlite::memory:` 不强行切 WAL，避免测试库拿到和 SQLite 内存库不匹配的 journal mode。后续如果需要调连接数或锁等待时间，应该改配置对象，不在业务代码里散落 SQL 初始化语句。

OneBot WebSocket 握手先通过 `OneBotHandshakeConfig` 识别 endpoint，再进入连接装配：

```text
Authorization / X-Self-ID / User-Agent
  -> OneBotHandshakeIdentity { endpoint }
  -> OneBotEndpointParts::new(endpoint, sink, timeout)
```

这里的 endpoint 是远端登录账号，例如 `qq:10001` 或 `wechat:wxid_self`。握手层只做 header 验证和身份推断，不创建 socket、不注册 sender、不进入 pipeline；真实 WebSocket server 负责把框架 header 转成 `OneBotHandshakeHeaders`。

OneBot 侧的真实 WebSocket 装配使用 `OneBotEndpointParts` 保证同一条连接上的 inbound/outbound 共享一个 endpoint core：

```text
OneBotEndpointParts
  -> endpoint()  给 OneBotPayloadIngress 处理 incoming text payload
  -> ingress()   给 OneBotPayloadIngress 把 event 转成 pipeline input
  -> sender()    给 telegram_to_remote pipeline 发送 OneBot SendMsg
```

这样 API response 的 echo matching 和普通事件 ingress 不会因为装配时误用了两个 core 而分叉。真实 WebSocket sender half 由每条连接的 ConnectionActor 通过有界的 `OneBotTextFrameSink` 把待发送文本帧交给 writer task。receiver half 把具体 WebSocket crate 的 message 映射到 `OneBotSocketMessage` 后交给 `OneBotSocketIngress`。
`Ping` / `Pong` / `Close` 属于 WebSocket 控制帧，不是 OneBot payload。tungstenite 会在读写流程里自动排队 pong 和 close response，但真实 receiver loop 仍应把 `Close` 当作连接生命周期事件处理，并让 `OneBotSocketIngress` drain pending request。
实际装配时优先用 `OneBotEndpointAcceptor` 创建 `OneBotEndpointSession`。acceptor 先跑握手认证和 endpoint 识别；握手失败不会注册 sender。session 把 `OneBotEndpointParts`、`OneBotSocketIngress`、`OneBotEndpointRegistration` 和 lifecycle sink 收在一起：创建时注册 registry 并发 connected 管理提醒；收到 `Close` / `Ended` 时先 close endpoint core，再 unregister，只有当前连接成功 unregister 时才发 disconnected 管理提醒。只有测试或特殊场景才直接使用 `OneBotSocketIngress::from_endpoint_parts(parts, app)`，不要手动拼不同来源的 endpoint 和 ingress。

多 OneBot 连接通过 `OneBotEndpointRegistry` 汇总。`RemoteDeliveryTarget` 必须携带 `endpoint`，例如 `qq:10001`；registry 根据 endpoint 选择对应连接的 sender。这样一个 Telegram 端绑定到 `qq:10001` 的群时，不会误发到另一个 QQ 登录账号下的同 ID 群。如果绕过 `OneBotEndpointSession` 直接注册 sender，连接循环必须在 close 或 stream ended 后显式 unregister，避免断线 endpoint 继续留在发送路由里。

同一个 endpoint 重连时，新连接会覆盖 registry 里的 sender。每个 `OneBotEndpointRegistration` 带注册代号，旧连接 close 时只能注销自己；如果旧 socket 在重连重叠窗口里继续收到 text frame，`OneBotEndpointSession` 会把它判定为 stale，关闭旧 core 的 pending call 并阻止消息进入 pipeline。

`app::BridgePipelineHub` 是 adapter 和 pipeline 之间的分发层。它接收 `OneBotPipelineInput` / `TelegramPipelineInput`，把普通消息分发到对应方向的 pipeline，把远端事件分发到 event pipeline，把 Telegram command 输入解析成最薄的 plan，把 ignored 输入原样返回给上层。它不解析底层协议、不渲染消息、不二次执行 store command；真实 transport 通常应该接 `BridgeApp`，只有测试或更底层装配才直接使用 hub。

`app::PostPipelineEffectsHandler` 是 pipeline 后置效果处理层。pipeline runner 已经在 lane 内执行 `StoreCommand`，所以这个 handler 不再写数据库；它只消费 `notify_commands` 和 `diagnostics`：

* `NotifyCommand::Telegram` 通过 `TelegramNotifySink` 转成一条 `TelegramSendRequest::Text`，用于撤回提示、endpoint lifecycle 等管理提醒。
* diagnostics 被包装成 `PipelineDiagnosticRecord { direction, source, diagnostic }` 交给 `DiagnosticSink`。可以用 `LogDiagnosticSink` 写日志，也可以用 `TelegramDiagnosticNotifySink` 发管理提醒；需要多个出口时用 `DiagnosticSinkPair` 组合。
* handler 报告 notify/diagnostic sink 失败，但不回滚已经发送的桥接消息，也不修改 `message_mapping`。

store 使用 SQLite + SQLx，职责只包括：

* 执行 migration。
* upsert `remote_peer` / `remote_chat`。
* 保存和查询 `direct_link` / `endpoint_archive` / `archive_topic` 路由关系。
* 保存和查询 `message_mapping`。
* 执行 `StoreCommand`，例如保存 mapping、标记远端消息 recalled。

store 不决定 route priority。比如 direct link、archive、管理会话兜底之间怎么选，是 routing service 的策略；store 只提供精确读写。

routing service 的 `remote_to_telegram` 策略固定为：

* 先找 `direct_link`。这是用户显式绑定，优先级最高。
* 没有 direct link 时，找现有 `archive_topic`。route 顺带带出 `archive_topic.title`，供 Resolve 的标题懒同步比较（见 pipeline 一节），routing 之外不再读该行。
* 如果 endpoint 有 `endpoint_archive` 但当前 `remote_chat` 还没有 topic，返回 `CreateArchiveTopic`。Resolve 后续负责调用 Telegram 创建 topic，再写入 `archive_topic`。
* 如果 endpoint 没有 archive，则投递到配置里的 Telegram 管理会话。这样远端消息至少在 Telegram 侧可见，不会因为没绑定就静默丢掉。
* Telegram 管理会话是必填启动配置。缺失时应该启动失败，而不是让 `remote_to_telegram` 在运行期返回 no route。
* `telegram_to_remote`：先查 `direct_link`，再查 `archive_topic`，最后才允许 reply mapping 作为路由兜底。`direct_link` 是用户显式绑定，优先级最高。`endpoint_archive.tg_chat_id` 是 archive 根 forum group，不能被用户作为 direct link 绑定；archive 根 group 内的 topic 只通过 `archive_topic` 自动维护。

store 不消费 `NotifyCommand`，也不负责真正发 Telegram/OneBot 消息；这些仍属于 adapter/notification service。store 的 upsert 也遵循“不拿空资料覆盖已有资料”的规则：例如路由阶段只是确保 `remote_chat` 存在时，不能把后台刷新过的头像资料清空。

`adapters` 只负责接入和 API，不决定桥接策略。例如 Telegram adapter 可以提供 `send_message`、`edit_message`、`download_media`，但不决定一条 QQ 图片消息应该怎样展示。

`render` 只负责把 domain message 变成目标平台发送计划，不查数据库、不决定路由。

## Pipeline 总边界

普通桥接消息的 pipeline 固定分成四个大阶段：

```text
Ingest  ->  Resolve  ->  Render  ->  Deliver
```

一句话边界：

* `Ingest`：这是什么消息？
* `Resolve`：这条消息该不该、往哪、带什么上下文发？
* `Render`：具体发成目标平台什么消息？
* `Deliver`：串行发送并产出投递结果；随后由 pipeline runner 执行落库和失败通知。

更具体地说：

| 阶段 | 输入 | 输出 | 负责 | 不负责 |
| --- | --- | --- | --- | --- |
| `Ingest` | adapter 收到的平台原始事件 | `BridgeMessage` / `BridgeEvent` / control action | 判断事件类型，提取来源平台逻辑身份、会话、sender、reply/thread、内容块和原始 message id | 查绑定、查 mapping、填充数据库主键、决定目标平台怎么发 |
| `Resolve` | domain message/event + store/config/service | resolved delivery context 或 skip/failure | 去重、路由、reply mapping、profile upsert、sender 展示上下文、custom emoji 上下文、规则判断 | 改写普通内容、生成 Telegram/OneBot payload、下载/上传媒体、真正发送 |
| `Render` | domain message + resolved context | 目标平台 `RenderPlan` | 把普通消息渲染成目标平台发送计划，决定一条消息是否膨胀成多个 render item，记录有损降级信息 | 查数据库、决定是否投递、发送消息、写 mapping |
| `Deliver` | `RenderPlan` + resolved target | delivery report + effects | 按 render item 顺序发送，收集 receipt/diagnostics，生成 store/notify commands | 重新解释消息语义、做慢任务增强、自动重试队列 |

代码里可以把 `Resolve` 再拆成 `resolve_profile`、`dedupe`、`route`、`resolve_reply`、`prepare_view` 等小步骤；这些只是内部步骤，不再变成新的架构阶段。

`BridgeMessage` 只保存来源平台引用，例如 `RemoteChatKey + msg_id` 或 `TelegramChatRef + msg_id`。`remote_chat_id` 是数据库主键，必须在 `Resolve` 里查出或创建，不能由 `Ingest` 提前塞进消息模型。

`Render` 和 mapping 的交集只限于“拆分形状”：renderer 给每个待发送 item 一个本地 `item_id`，用于让 `Deliver` 把发送结果和计划项对回去。`message_mapping` 的真实字段由 `Deliver` 根据 source context、render item 和目标平台返回值生成 `StoreCommand::SaveMessageMapping`；最终写库由 pipeline runner 执行。renderer 不直接知道数据库 mapping。

## Pipeline Context

`BridgeMessage` 保持干净之后，需要一个专门的 pipeline context 承接运行时信息。这里采用统一 context 概念，并按阶段类型化，避免做成所有字段都是 `Option` 的大杂物袋。

```text
PipelineMessage<IngestedStage> {
  message: BridgeMessage,
  context: PipelineContext<IngestedStage>,
}

PipelineMessage<ResolvedStage> {
  message: BridgeMessage,
  context: PipelineContext<ResolvedStage>,
}

ResolveOutcome {
  Resolved(PipelineMessage<ResolvedStage>),
  Skipped(SkippedMessage),
}

RenderedMessage<TargetMessage> {
  resolved: PipelineMessage<ResolvedStage>,
  plan: RenderPlan<TargetMessage>,
}

PipelineEvent<IngestedStage> {
  event: BridgeEvent,
  context: PipelineContext<IngestedStage>,
}

PipelineEvent<EventResolvedStage> {
  event: BridgeEvent,
  context: PipelineContext<EventResolvedStage>,
}

EventResolveOutcome {
  Resolved(PipelineEvent<EventResolvedStage>),
  Skipped(SkippedEvent),
}
```

`PipelineContext<S>` 由两部分组成：

```text
PipelineContext<S> {
  common: CommonContext,
  stage: S,
}
```

`CommonContext` 放所有阶段都需要知道的运行时信息：

* `direction`：当前是 `remote_to_telegram` 还是 `telegram_to_remote`。方向不进入 `message_mapping`，但 pipeline 自己需要知道。
* `source`：来源平台消息引用，用于 diagnostics、去重和后续 helper。
* `diagnostics`：链路里积累的诊断事件，例如媒体失败、异步增强失败、路由缺失、发送失败。

`ResolvedStage` 放 Resolve 后才知道的信息：

* `remote_chat_id`：本地 `remote_chat.id`。
* `target`：目标平台投递地址，例如 Telegram chat/topic 或远端会话。
* `reply_to`：已经解析成目标平台可用的 reply 引用。
* `display`：sender name、custom emoji badge 等展示上下文。

`EventResolvedStage` 放事件 Resolve 后才知道的信息：

* `target`：被事件操作的已解析消息引用，例如远端消息或 Telegram 消息。
* `actions`：事件要执行的动作，例如标记 mapping recalled、向 Telegram 发撤回提示。

普通消息和事件共用 `PipelineContext<S>`，但不共用 Render 阶段。`BridgeMessage` 走 `Resolve -> Render -> Deliver`；`BridgeEvent` 走 `ResolveEvent -> Apply/Notify`。这样 recall/delete/reaction 不会被硬塞进普通消息渲染模型。

`DeliveryTarget` 可以派生目标侧 lane key：

```text
DeliveryTarget::Telegram { chat_id, topic_id }
  -> DeliveryLaneKey::Telegram { chat_id, topic_id }

DeliveryTarget::Remote { remote_chat_id, peer_type, remote_id }
  -> DeliveryLaneKey::Remote { remote_chat_id }
```

lane key 只表达串行化边界，不是业务会话模型，也不进入 `message_mapping`。当前 runner 实际使用 source lane，而不是 Resolve 后的 target lane：

* `remote_to_telegram` 使用 `DeliveryLaneKey::Remote { remote_chat_id }`，把同一个远端会话的 `Resolve -> Render -> Deliver -> StoreCommand` 串起来。
* `telegram_to_remote` 使用 `DeliveryLaneKey::Telegram { chat_id, topic_id }`，把同一个 Telegram chat/topic 的 `Resolve -> Render -> Deliver -> StoreCommand` 串起来。
* `remote_to_telegram_event` 同样使用远端 source lane，保证 recall 要等前序普通消息 mapping 落库后再解析。

这样做的原因是 `Resolve` 本身会查 duplicate、reply mapping、recall target mapping。若只把 `Deliver` 放进 lane，后一条消息可能在前一条 mapping 尚未写入时就完成 Resolve，导致 reply/recall 丢失上下文。

`ResolveOutcome` 表达 Resolve 的控制流：

* `Resolved`：继续进入 Render。
* `Skipped`：正常停止，不进入 Render/Deliver。

`SkipReason` 和 `diagnostics` 不同：

* `SkipReason` 是控制流原因，例如 duplicate、无路由、被过滤、不支持。
* `diagnostics` 是解释和观测信息，可以补充“哪个 route 缺失”“哪条规则过滤”等细节。

这样 duplicate、过滤这类正常停止不会被误当成异常；真正需要提醒管理员的情况由 diagnostics 决定。

`Deliver` 不直接把 adapter 返回值散落到各处，而是形成 delivery report：

```text
DeliveryReport {
  receipts: Vec<DeliveryReceipt>,
  diagnostics: Vec<PipelineDiagnostic>,
}
```

`DeliveryReceipt` 只表示“某个 render item 已经成功发出，并拿到了目标平台 message id”：

```text
DeliveryReceipt {
  item_id: RenderItemId,
  target: DeliveredMessageRef,
}
```

所以更准确的规则是：

* 单个 render item 发送失败时没有 receipt。
* 一条 source message 膨胀成多个 render item 时，可能前几个 item 有 receipt，后面的 item 失败。这是“部分成功”，不是“失败 item 有 receipt”。
* 如果目标平台返回超时或连接断开，无法确认是否发出，也没有 receipt，记 `DeliveryUnknown` diagnostics。
* 如果消息已经发出并拿到 receipt，但后续写 `message_mapping` 失败，这是 mapping/store 失败；receipt 仍然存在，同时记 `MappingStoreFailed` diagnostics。

mapping 写入由 `PipelineContext<ResolvedStage>` 提供 helper 生成 store 写入命令：

```text
sent_mapping_draft(receipt, content) -> Result<MessageMappingDraft, MappingDraftError>
mapping_draft_report(report, content_for) -> MappingDraftReport
```

这样 mapping 生成规则集中在 context 上：

* remote -> Telegram：`source remote_msg_id + render item_id + delivered tg_msg_id` 生成 mapping。
* Telegram -> remote：`source tg_msg_id + delivered remote_msg_id` 生成 mapping，`remote_part_id` 固定为 `0`。
* 没有 receipt 时不能生成 mapping draft，因为没有目标平台 message id 可以写入 `message_mapping`。
* receipt 必须和 resolved target 匹配；例如发到了另一个 Telegram chat 的 receipt 不能写到当前消息映射里。
* target 不匹配返回 `MappingDraftError::TargetMismatch`，方向不匹配返回 `MappingDraftError::DirectionMismatch`。这类错误属于 invariant violation，不是普通业务分支。

`MessageMappingDraft` 是内存里的 store 写入命令，不是新的持久化表。它的作用是把“来源消息 + render item + 目标平台消息 id”规整成 `message_mapping` 所需字段，并把这条规则集中在 context helper 上。

`MappingDraftReport` 是 Deliver 和 store 之间的批量提交草案：

```text
MappingDraftReport {
  drafts: Vec<MessageMappingDraft>,
  diagnostics: Vec<PipelineDiagnostic>,
}
```

它用于处理部分成功：

* 成功 item 的 receipt 变成 mapping draft。
* 失败 item 的 diagnostics 保留下来。
* target/direction invariant 错误会变成 `InvariantViolation` diagnostics，不静默忽略。

`MappingDraftReport` 仍然不是最终副作用执行单元。pipeline 最后会把消息投递结果或事件解析结果收敛成 `PipelineEffects`：

```text
PipelineEffects {
  direction,
  source,
  store_commands,
  notify_commands,
  diagnostics,
}

StoreCommand
  SaveMessageMapping(MessageMappingDraft)
  SaveMessageMappingIfAbsent(MessageMappingDraft)
  MarkRemoteMessageRecalled(RemoteResolvedMessageRef)

NotifyCommand
  Telegram(TelegramNotification)
```

`PipelineEffects` 是 app/store 边界，不是新的 pipeline 阶段。它的作用是把“要写数据库”和“要通知另一端/管理端”分开：

* 普通消息 Deliver 后：`DeliveryReport -> MappingDraftReport -> PipelineEffects`。
* 事件 Resolve 后：`EventAction -> PipelineEffects`。
* store 层只消费 `StoreCommand`，不直接理解 RenderPlan、DeliveryReport 或 EventAction。
* app notification/effects service 只消费 `NotifyCommand`，不直接操作 mapping 表。
* diagnostics 继续跟 source/direction 绑定，便于日志、管理员提醒和未来诊断查询。

这样做的好处是 SQLx/SQLite 细节不会反向污染 pipeline；recall 这类事件也不必伪装成普通消息。代价是多一个提交批次类型，app 层需要显式处理 notify commands 和 diagnostics。当前消息/事件 pipeline runner 已经在 source lane 内应用 store commands，`PostPipelineEffectsHandler` 不会二次执行它们。

`diagnostics` 是结构化诊断事件，不是 mapping，也不是 retry queue。它的作用是记录“为什么没正常同步 / 哪里发生了降级 / 哪个后续步骤失败”，供日志、管理员提醒、未来诊断中心使用。

在 pipeline 里的位置：

* `Ingest`：协议事件不完整、无法归类时可以记录 diagnostics。
* `Resolve`：路由缺失、重复消息、reply mapping 缺失、过滤命中等先决定 `ResolveOutcome`；需要观测或提醒时再记录 diagnostics。
* `Enrich`：需要调用平台 API 的慢增强或补充信息，例如 OneBot forward 展开、Telegram media 下载，失败时记录 `EnrichmentFailed` 或 `MediaFailed`，并保留可见 fallback。
* `Render`：有损降级、caption 截断、媒体无法表达等记录 render loss 或 diagnostics。
* `Deliver`：发送失败、未知投递状态记录 diagnostics；成功 receipt 生成 mapping draft。mapping 写入失败发生在 effects 执行时，继续追加 `MappingStoreFailed` diagnostics。

pipeline 在产出 outcome 前硬错误中止时（如 resolve 阶段的 store/routing/archive-topic 错误），app 层在 lane job 内合成一条 `PipelineFailed` diagnostic 走同一 effects 通道——消息未投递不再对 operator 静默。管理群通知侧对 `PipelineFailed` 按来源 chat 做 60 秒去重（SQLite 故障类风暴会按每条消息产生一条），日志侧全量保留。

事件 pipeline 的位置：

* `IngestEvent`：adapter 把 recall/delete/edit/reaction 归一化成 `BridgeEvent`。
* `ResolveEvent`：用 event target 查本地 mapping，决定 actions；查不到 mapping 时返回 `EventResolveOutcome::Skipped(NoMapping)`。
* `Apply/Notify`：执行 store 更新和必要的 Telegram/remote 提醒，不进入普通 Render。

`remote_to_telegram_event` 的 `MessageRecalled` 流程：

* 根据 `SourceMessageRef::Remote { chat, msg_id }` 确保 `remote_chat` 存在，并进入同一个远端 source lane。
* 在 lane 内查 `message_mapping(remote_chat_id, remote_msg_id)`；查不到时跳过并记录 diagnostics。
* 查到 mapping 后生成两个 action：`MarkRemoteMessageRecalled` 和 `NotifyTelegram`。
* store command 会把这条远端消息的所有 mapping part 标记为 `recalled`；Telegram 通知命令回复第一条 mapped Telegram message，正文类似 `Alice recalled this message`。
* 通知命令进入 `PipelineEffects.notify_commands`，由 `PostPipelineEffectsHandler` 统一执行；它不产生新的 `message_mapping`。

这个设计的核心取舍：

* 好处：脏信息有地方放，`BridgeMessage` 不被数据库 id、目标平台 id、失败记录污染。
* 好处：可以在 context 上提供 helper，例如 `remote_mapping_key()`，避免每个阶段手写同一段 source/mapping 解析。
* 好处：Deliver 到 store 的 mapping 草案由 helper 生成，避免每条 pipeline 自己拼字段。
* 好处：`Render` 可以要求 `PipelineContext<ResolvedStage>`，类型系统会阻止还没 Resolve 的消息误入 Render。
* 好处：失败记录先积累到 `diagnostics`，由 Deliver 或 diagnostics service 决定怎么通知/持久化，不需要塞进 `message_mapping`。
* 好处：最终副作用收敛到 `PipelineEffects`，app 层可以按类别执行 store、notify、diagnostics，不需要在 pipeline 里散落数据库和 adapter 调用。
* 代价：pipeline 类型会比“一个 message 传到底”多一些，阶段转换需要 `ctx.resolve(stage)` 这类 helper，测试也要覆盖 context helper。
* 代价：app 层多了一次 effects 执行分发；不过这个分发是显式的，比让 Deliver 直接写库和发通知更容易测试。
* 约束：context 只能放跨阶段运行时元数据，不能放原始平台 payload，不能成为功能插件随意写入的全局状态。

## 边界校正取舍

这些边界刻意防止几类职责泄漏：

| 调整 | 理由 | 好处 | 代价 |
| --- | --- | --- | --- |
| `BridgeMessage` 不携带 `remote_chat_id` | `remote_chat_id` 是 store 主键，Ingest 阶段不应该依赖数据库 | adapter normalize 可以纯函数化；Telegram/OneBot/Discord/WhatsApp 能共用消息模型 | Resolve 输出必须带 resolved context，后续阶段不能只靠原始 `BridgeMessage` |
| `SourceMessageRef` 和目标平台 resolved reply 分开 | 原平台消息引用和“目标平台可 reply 的消息 id”不是同一种东西 | reply mapping 集中在 Resolve，Render 不查数据库 | 类型更多，pipeline 需要显式传递已解析 reply |
| Telegram render media 不直接叫 `file_id` | `file_id` 暗示媒体已经上传或可复用，但 Render 只应该描述发送计划 | 下载、转码、上传、复用的职责留给 media service / adapter / Deliver | 需要一个 `TelegramMediaInput` 之类的中间类型 |
| `message_mapping.status` 不保留 `failed` | 没有目标消息 id 的失败不是“映射关系” | mapping 始终表示曾经存在过的跨平台消息对应；失败记录进入 diagnostics | 如果要迁移旧失败记录，需要单独设计 diagnostics 导入 |
| `PipelineEffects` 拆出 store/notify commands | pipeline 结束后既有落库，也有事件通知和 diagnostics，混在一起会让职责重新变脏 | store、adapter、diagnostics service 各消费自己的命令；事件不必走普通 Render | app 层需要多一步 effects executor |

## Remote To Telegram

```mermaid
flowchart LR
    A["OneBot event"] --> B["Ingest"]
    B --> C["Resolve"]
    C --> D["Render Telegram"]
    D --> E["Deliver"]
    E --> F["Pipeline Effects"]
    F --> G["Save Mapping"]
    F --> H["Notify Failure"]
```

阶段说明：

* `Ingest`：`adapters/onebot/protocol` 先解析 TelePorter 用到的 OneBot 子集，`adapters/onebot/normalize` 再把 OneBot `MessageEvent` / recall `NoticeEvent` 转成内部 domain message/event，保留 endpoint、远端会话身份、sender 快照、原始 message id、消息段和 reply 引用。
* `Resolve`：根据 `RemoteChatKey` 确保 `remote_peer` 和 `remote_chat` 存在；用 `(remote_chat_id, remote_msg_id)` 去重；按 direct link、endpoint archive、管理会话的顺序解析 Telegram 目标；如果 endpoint 配置了 archive 但当前 `remote_chat` 还没有 topic，则通过 `ArchiveTopicCreator` 创建 topic，写回 `archive_topic`（含标题列）后继续；命中既有 archive topic 时做标题懒同步——`archive_topic.title` 随 route 从 routing 的那次读带出（热路径不加第二次读），与 store 当前 display name 推出的期望标题（与创建路径共用同一 128 字符 clamp）不一致（含 NULL 的迁移前旧行）才调 `edit_archive_topic_title` 改名并写回列，同名改名的 `TOPIC_NOT_MODIFIED` 视为成功，名字未变时零 RPC；改名失败只记 WARN、消息照常投递，且对该（topic，期望标题）进入退避 TTL——永久性失败（如 manage_topics 权限被收）至多每 TTL 一次 RPC，TTL 过后重试，名字再次变化则立即重试；解析 reply 映射；准备 Telegram 端展示上下文，例如 sender display name、custom emoji 前缀、是否使用 fallback 文本。消息里的 sender 昵称作为本条消息快照使用，不强行覆盖平台资料名。
* `Resolve Diagnostics`：reply 的原消息如果没有 Telegram mapping，不阻断当前消息，只记录 `ReplyMappingMissing` diagnostics 并按无 reply 继续发送。
* `Media Input`：normalizer 把 OneBot segment 的媒体解析成 `MediaSource`：`base64://...` → `MediaSource::Bytes`（直接内联）；http(s) URL → `MediaSource::Url`；其余 → `MediaSource::PlatformFile{id}`（平台缓存 id）。随后 `OneBot Enrich` 阶段下载非 bytes 来源——`Url` 走 SSRF 防护的 HTTP GET（见 `avatar_block_private_hosts` / `ssrf_allowed_cidrs`），`PlatformFile` 走 `get_image`/`get_record`/`get_file`（再以该响应里的 url 作进一步 fallback）。下载失败时降级为可见 fallback 文本/占位符，不阻断消息。
* `OneBot Enrich`：OneBot `forward` 在 normalizer 阶段只保留 `source_id`，这里调用当前 endpoint 的 `get_forward_msg` 展开子消息，填入 `ForwardPart.items`；群聊 `at` 在 normalizer 阶段先保留 mention 语义和远端 ID，这里调用 `get_group_member_info` 把 `@id` 补成 `@群名片/昵称`。这些增强失败时记录 `EnrichmentFailed` diagnostics，并保留原始 fallback 继续发送。
* `Render Telegram`：生成 Telegram 发送计划。它可以包含一个或多个 render item，例如单文本、单媒体、album 或 fallback 文本。sender prefix、custom emoji entity、media caption、`RenderLoss` 都在这一阶段形成；它不查数据库、不发送消息。
* `Deliver`：在 source lane 内逐个发送 render item，成功 item 产生 `DeliveryReceipt`，失败 item 产生 diagnostics；后面的 item 仍可继续发送。
* `Pipeline Effects`：Deliver 汇总 `DeliveryReport` 后生成 `PipelineEffects`。成功 receipt 变成 `StoreCommand::SaveMessageMapping`，render loss / 发送失败 / 未知发送状态进入 diagnostics。
* `Save Mapping`：pipeline runner 执行 `StoreCommand` 后写入 `message_mapping`。普通消息使用 `remote_part_id = '0'`；远端一条消息产生多条 Telegram 消息时，render item id 被映射成 `0`、`1`、`2` 等 part id。写库失败不会回滚已经发送的 Telegram 消息，只追加 `MappingStoreFailed` diagnostics。
* `Notify Failure`：发送失败只做日志和必要的 Telegram 管理提醒，不进入自动重试队列。

归档 topic 自愈：发往归档 topic 的消息被 Telegram 以确定性 400 拒绝、且可归因于该 topic 已被删除时，`Deliver` 就地恢复，而不是让这个会话从此每条消息都失败。归因规则：R1）显式 `400 TOPIC_DELETED`；R2）reply-id 400 家族（`REPLY_MESSAGE_ID_INVALID`/`REPLY_TO_INVALID`/`MSG_ID_INVALID`）且最终尝试不带用户 reply、目标带 `topic_id`——topic id 与 reply 共用同一个请求字段，此时请求里唯一的 msg id 就是 topic id，拒绝只能指向 topic 本身；R3）带用户 reply 的消息先走既有的 strip-reply 重发（见 docs/rendering-rules.md），重发结果再按 R1/R2 判。`TOPIC_CLOSED` 明确不触发重建：topic 仍存在，重建会分叉归档历史，保持普通确定性失败。恢复流程（`delivery/topic_recovery.rs` 的 `ArchiveTopicRecoveryService`）：先查 `archive_topic` 确认该 `(tg_chat_id, topic_id)` 是本系统创建的归档 topic——这是守卫，管理会话里操作者自建的 topic 被删绝不触发重建；然后以与首次建 topic 完全相同的语义重建 forum topic（同一 `ArchiveTopicCreator`、同一标题来源：👥/👤 图标 + store 里的 display name、复用 `create_forum_topic` 既有的 flood/retry 策略），并把 `archive_topic` 行 upsert 指向新 topic（`ON CONFLICT(remote_chat_id) DO UPDATE` 覆盖死行，不 DELETE）。重建成功后：本次 deliver 中被归因于死 topic 的失败 item（含 album 里被拒的成员——只重发这些成员，已送达成员不重复）向新 topic 重发一次，reply 一律剥离（原 reply 指向已删 topic 内的消息）；同一 deliver 的后续 item 全部发往新 topic。每次 `deliver()` 至多一次恢复尝试（含 store 查询），钉死一次中毒投递能发出的 RPC 数量。重建成功记 `ArchiveTopicRecreated` diagnostic——operator-actionable，会推送到管理会话，刻意让操作者知道旧 topic 的历史已丢、归档在新 topic 续接。重建失败额外记一条 `DeliveryFailed` diagnostic 说明失败原因，`archive_topic` 行保留在死 topic 上，本条消息按现状失败，下一条消息自动重试恢复；`createForumTopic` 成功但行写回失败的窗口会在 Telegram 留下一个空孤儿 topic（无法用事务跨 Telegram RPC 消除）。恢复服务在 `RemoteToTelegramPipeline` 构造时注入；未注入恢复的 `TelegramDeliverer`（直接 `::new`）行为与无此能力时完全一致。

当前 `remote_to_telegram` runner 的边界是：先根据 source `RemoteChatKey` 确保 `remote_chat` 存在并得到 `remote_chat_id`，随后把 `Resolve -> Render -> Deliver -> StoreCommand` 整体作为同一个 source lane job 执行。这样同一远端会话内，后一条消息不会在前一条完成 reply/duplicate resolve、发送和 mapping effects 执行前开始处理。

custom emoji sender badge 的正式实现落在 `Resolve` 阶段的展示上下文和 `services/custom_emoji.rs`，不进入 OneBot adapter。当前 `services/custom_emoji` 承载三层逻辑：一层是 Telegram set 容量、slot 到 set/位置的换算、set name 生成、稳定 hash 起点和线性探测；一层是 `CustomEmojiRefreshService`，扫描已有 `remote_peer.avatar_hash` 的 peer，跳过 hash 未变化的 slot，复用旧 slot 替换过期头像，或为新 peer 分配空 slot——新 slot 分配在进程内分配锁下进行，且在锁下重读 slot 归属：同一 peer 的并发刷新（懒徽章触发无 in-flight 去重）只占用一个 slot，后到者见同 avatar_hash 已发布则报 Unchanged，见不同 hash 则在既有 slot 上原位替换，绝不分配第二个 slot（否则 `ON CONFLICT(remote_peer_id)` upsert 会把行静默搬走，留下可被下个 peer 认领的 DB 空洞和 Telegram set 中令 `set_slot_index` 永久错位的孤儿贴纸）；一层是 avatar asset 准备，把头像 bytes 中心裁剪、缩放并编码成固定尺寸 PNG。真正创建/替换 sticker 的 grammers 调用由 `adapters::telegram::GrammersCustomEmojiGateway` 实现，并通过 `CustomEmojiAssetPublisher` trait 隔离在服务层外。`remote_to_telegram` Resolve 只查询已经存在的 `custom_emoji_slot`，有 slot 时把 `custom_emoji_id` 写进 `DisplayContext.sender_badge`，没有 slot 时保持纯 sender name，不在主消息链路里临时创建 Telegram 资源。

## Telegram To Remote

```mermaid
flowchart LR
    A["Telegram update"] --> B["Control Guard"]
    B --> C["Ingest"]
    C --> D["Resolve"]
    D --> E["Render OneBot"]
    E --> F["Deliver"]
    F --> G["Pipeline Effects"]
    G --> H["Save Mapping"]
    G --> I["Reply Failure"]
```

阶段说明：

* `Control Guard`：先识别命令、callback、管理动作。命令不进入普通桥接 pipeline。
* `Ingest`：先把 Telegram/grammers 原始更新收敛成 `TelegramIncomingUpdate`，再由 `TelegramPipelineIngress` 转成内部 domain message，保留 `TelegramChatRef`、msg id、topic/reply 信息、文本、媒体和 sender。命令、callback、服务消息不进入普通桥接。
* `Resolve`：用 `(tg_chat_id, tg_msg_id)` 去重，并按顺序查找目标远端会话：
  * 当前 Telegram chat 是否有 `direct_link`。
  * forum topic 是否有 `archive_topic`。
  * reply 的 Telegram 消息是否有 `message_mapping` 映射，可作为兜底路由。
  * 找到 `remote_chat_id` 后，从 store 读出 `RemoteDeliveryTarget { endpoint, remote_chat_id, peer_type, remote_id }`，交给后续 OneBot renderer/deliverer。
* `Media Enrich`：Telegram -> OneBot 在 Render 前把 Telegram 平台媒体引用下载成 bytes。OneBot 发送只允许 `base64://...`，不直接发送 URL 或 Telegram file id；下载失败时记录 `MediaFailed` diagnostics，并把对应 part 替换成可见 fallback 文本。Telegram→OneBot 的媒体下载由 `GrammersTelegramSendClient` 实现的 `TelegramMediaClient` 完成：它解码 adapter 放入 `PlatformFile.id` 的 opaque `grammers-input-file-location:` handle，然后通过 MTProto 下载 bytes。
* `Render OneBot`：生成平台无关 domain parts 和目标 message_type。一条 Telegram message 只产生一条远端消息；Telegram 媒体 caption 会保存在 `MediaPart.caption`，但发送 OneBot 时**刻意不随行**（部分远端会把复合消息拆成第二条不可追踪的消息），caption 只进 `message_mapping.content` 预览列——见 docs/rendering-rules.md。
* `Deliver`：在 source Telegram lane 内发送到远端，成功 item 产生 `DeliveryReceipt`，失败 item 产生 diagnostics。OneBot adapter 内部先分成 endpoint core、pipeline ingress、endpoint client 和 sender builder：endpoint core 只处理 echo pending、payload 分类、超时和断线失败；pipeline ingress 只把 `EndpointIncoming::Event` 变成 pipeline input，response/request/unknown 不进入普通桥接；endpoint client 把 typed action 序列化成 wire JSON，经 `ConnectionCommand::Call` 邮箱交给 ConnectionActor（由其通过有界 `OneBotTextFrameSink` 写出）并等待 typed response；sender builder 只把 `OneBotRenderMessage` 转成 typed `SendMsg` action。真实 WebSocket transport 由 ConnectionActor 驱动 writer task，并把 incoming text 喂回 endpoint core。
* `Pipeline Effects`：Deliver 汇总 `DeliveryReport` 后生成 `PipelineEffects`。成功 receipt 变成 `StoreCommand::SaveMessageMapping`，发送失败/未知状态进入 diagnostics。
* `Save Mapping`：pipeline runner 执行 `StoreCommand` 后写入 `message_mapping`，`remote_part_id` 固定为 `0`。

remote -> Telegram 方向的真实 sender 也不直接嵌进 pipeline。`TelegramActionSender` 把 `TelegramRenderMessage` 转成 `TelegramSendRequest`，再交给 `GrammersTelegramSendClient`。这样 `Render` 不知道 grammers，`Deliver` 不知道上传下载细节，真实 adapter 只消费清晰的发送请求。grammers sender 直接支持外链媒体、bytes 上传、location、custom emoji entities、forum topic 创建和控制消息 inline buttons；平台私有 file id 仍需要在进入 sender 前转成 bytes 或可发送 URL。
* `Reply Failure`：发送失败时回复当前 Telegram 消息，提示无法发送。

当前 `telegram_to_remote` runner 使用 source Telegram lane：`tg_chat_id + tg_topic_id` 先确定，随后 `Resolve -> Render -> Deliver -> StoreCommand` 作为同一个 lane job 执行。这样同一 Telegram chat/topic 内，后一条消息不会在前一条完成路由、reply resolve、远端发送和 mapping effects 前开始处理。

合法配置下，archive 根 forum group 不会出现在 `direct_link`。典型流转是：endpoint 配 archive 后，远端会话自动进入 archive topic；用户对某个 `remote_chat` 感兴趣时，新建另一个 Telegram group 并 direct link 到这个 `remote_chat`；解绑 direct link 后，远端消息回到原 archive topic。

归档 topic 的标题跟随名字演化：标题在创建时定格，而名字学习发生在创建之后，所以下一条走该 topic 的消息在 Resolve 阶段把 topic 改名成当前 display name 推出的标题。首次接触的会话（如不在任何 roster 的微信公众号）第一条消息落在裸 id 标题的 topic 里，第二条起正名；名字未变时该同步是纯字符串比较，零 RPC。

Telegram 到远端这条线一般不做慢增强。因为主控方通常就是 Telegram 用户自己，延迟和顺序比展示增强更重要。

## Telegram Control

`telegram_control` 处理所有“不是普通消息桥接”的 Telegram 侧交互：

* `/link`、`/archive`、绑定和解绑。
* inline button callback。
* 连接状态和错误提醒。
* 未来 `@bot 帮我总结 10 点到现在的消息` 这类 AI action。
* 未来诊断查询，例如“为什么这条没同步？”。

`TelegramPipelineIngress` 把命令和按钮回调都输出为 `TelegramPipelineInput::Control(TelegramControlInput)`，但它们的形状不同：

* `Command(TelegramCommandInput)`：来自 `/link`、`/archive` 这类命令文本。
* `Callback(TelegramCallbackInput)`：来自 inline button callback data。

`BridgePipelineHub` 只保留最薄的 command plan 能力，用于分发层测试和边界验证。完整控制链路由 `TelegramControlRunner` 负责：command 先经过 `TelegramControlParser` 和 `TelegramControlPlanner`；callback 先通过 `TelegramControlCallbackCache` 把 token 还原成 typed callback；随后都交给 service 或直接生成 response。

planner 的输出包括：

* `Respond(TelegramControlResponse)`：可以直接回复或编辑的静态响应，例如 `/help`、未知命令。
* `Service(TelegramControlServiceRequest)`：需要查询 store、生成按钮或调用未来搜索/AI 服务的动态动作。
* `Ignored(TelegramControlIgnored)`：不是命令，或者 `/command@OtherBot` 明确发给其他 bot。

当前 action 包括：

* `Help`：`/start`、`/help`。
* `Status`：`/status`，展示当前在线 endpoint、archive 配置数量和已知 remote chat 数，作为轻量管理入口。
* `ArchiveList`：`/archive`，后续执行层列出 endpoint archive 状态并提供创建/删除按钮。
* `LinkList { keyword }`：`/link` 和 `/link <keyword>`，把关键词作为远端会话列表的过滤词。
* `RuleList { keyword }` / `OpenRuleForReply`：`/rule`（可带关键词）打开远端 sender 规则面板；对桥接消息回复 `/rule` 时直接解析该消息的 sender 并打开其面板（见 docs/rule-command.md）。
* `EmojiSets`：`/emoji`，列出 bot 名下的 custom-emoji sticker set，并提供逐个删除 / 全部清除按钮。
* `RefreshEndpoint { endpoint }`：`/refresh` 默认展示 endpoint 菜单，用户点按钮后手动触发某个在线 OneBot endpoint 的资料、头像 hash 和可选 custom emoji 刷新。`/refresh qq:10001` 作为快捷入口保留，但不是主要交互。
* `CancelRename`：`/cancel`，撤掉 `/rule` 改名流程武装的输入捕获。
* `Unknown { command, args }`：命令确实发给本 bot，但当前还没有 handler。这样上层可以统一回复“不支持”，也可以做诊断命令的灰度。

本桥接不提供全文搜索命令；如需消息查询，应作为新的 command/action（可能基于 AI/摘要）独立设计。

parser 支持 `/command@BotName`。如果配置了 bot username，发给其他 bot 的命令会变成 `Ignored(ForOtherBot)`；没有配置时只做命令结构解析，真实 Telegram adapter 接入后应该传入当前 bot username。

`TelegramControlService` 是动态执行层的第一块，但仍然只产出 response/button plan，不直接调用 Telegram I/O：

* `ShowStatus`：合并在线 endpoint 与 store 状态，展示当前连接、archive 数和 remote chat 总数；它是只读诊断入口，不改变路由或刷新资料。
* `ShowArchiveList`：从 store 读取已有 `remote_chat` / `endpoint_archive` 的 endpoint 状态，同时合并当前在线 endpoint；在线 endpoint 尽量显示 `get_login_info` 昵称。这样用户可以在 endpoint 刚连接、还没产生远端会话时先创建 archive。
* `ShowLinkList`：分页读取 `remote_chat`，保留 keyword 过滤语义，并标出已有 `direct_link`，生成 link create/delete/page typed callback。
* `ShowRefreshEndpointList`：从 `EndpointProfileRefreshRunner` 读取当前可刷新的在线 endpoint，并尽量通过 OneBot `get_login_info` 生成“昵称（endpoint）”按钮；查不到昵称时降级显示 endpoint。这样避免用户记忆 QQ/WeChat 登录账号；没有在线 endpoint 时只提示当前不可刷新。
* `RefreshEndpoint`：解析 endpoint 后调用 `EndpointProfileRefreshRunner`。真实 server 装配层用当前 OneBot registry 查找在线 endpoint，复用 `EndpointProfileRefreshJob` 顺序执行 profile refresh、avatar refresh 和可选 custom emoji refresh，然后把结果摘要回复到 Telegram。

typed callback 的执行也在 `TelegramControlService` 内完成：

* `ArchiveCreate` / `ArchiveDelete` 写入或删除 `endpoint_archive`。删除 archive 时先显式删除 `archive_topic`，再删 archive，和 `RESTRICT` 外键策略一致。
* `LinkCreate` / `LinkDelete` 写入或删除 `direct_link`。
* `LinkPage` 只重新生成对应页。
* `Cancel` 生成 edit 响应，文本为取消状态。

如果 callback token 已经过期或进程重启后丢失，`TelegramControlRunner` 会生成一个 edit 响应提示 control action expired。callback cache 是内存态，符合“不做重启恢复”的整体取舍。

control response 统一用 `TelegramControlResponse { target, mode, html, buttons }` 表达。Telegram adapter 侧的 `TelegramControlActionSender` 会用 `TelegramControlSendRequestBuilder` 把它转成 `TelegramControlSendRequest::Reply/Edit`，并把 typed callback button 换成短 token。`GrammersTelegramSendClient` 实现 `TelegramControlSendClient`，把这个 request 转成 grammers 的 send/edit 和 inline keyboard。

`TelegramControlCallbackCache` 把 typed callback 临时换成短 token，供 Telegram inline button callback data 使用。callback 为内存态、点击后消费一次，且本身是 typed 枚举。规划中：若要让重启后按钮仍可用，再把这层替换成持久化 callback store。

`TelegramControlDispatcher` 把 runner 和 sender 串起来，作为真实 transport 的最终 app 入口：输入是 `TelegramControlInput`，输出要么是已经交给 Telegram control sender 的 response，要么是 ignored。它不参与普通消息桥接，也不写 message mapping。

AI 不作为普通聊天机器人插入桥接流。更合适的模型是 command/action：先由 control pipeline 解析用户意图，再调用 message query service、diagnostics service 或 AI service。

## 顺序与慢任务

基础桥接必须保持源会话内顺序。每条 pipeline 在进入 Resolve 前先进入 source lane，lane 内执行 `Resolve -> Render -> Deliver -> StoreCommand`：

```text
remote chat A: msg1 -> msg2 -> recall msg1
telegram chat/topic B: msg1 -> reply msg1
```

不同 lane 可以并发，同一个 lane 内串行。

source lane key 由 source ref 和 ingress meta 派生：

```text
remote_to_telegram: DeliveryLaneKey::Remote { remote_chat_id }
remote_to_telegram_event: DeliveryLaneKey::Remote { remote_chat_id }
telegram_to_remote: DeliveryLaneKey::Telegram { chat_id, topic_id }
```

`DeliveryLaneManager` 是独立队列基础件，不理解 Telegram、OneBot、RenderPlan 或 mapping。虽然名字还叫 DeliveryLane，但 runner 里实际排队的是一整段 pipeline job。它主要做以下几件事：

* 同一个 `DeliveryLaneKey` 下的 job 按 enqueue 顺序执行。
* 不同 `DeliveryLaneKey` 可以并发执行。
* 单个 job 返回错误不影响同 lane 后续 job。
* shutdown 时拒绝新 job；已经开始执行的 job 允许自然结束，尚未开始的排队 job 直接丢弃。
* 每个 `DeliveryLaneKey` 的队列有界（默认 256）；满时 `enqueue` 经 `try_send` 返回 `DeliveryLaneError::LaneFull`，丢弃新 job 作为背压。
* 空闲 lane worker 在 `DEFAULT_IDLE_LANE_TTL`（默认 300s）空闲后自行回收 map 条目并退出，避免长期空置 lane 泄漏；并发 enqueue 抢占时由 `evict_if_idle` race guard 保证不丢 job。

默认 `BridgeApp::from_components(...)` 给三条 pipeline 注入同一个 `DeliveryLaneManager`。这点很重要：`remote_to_telegram` 普通消息和 `remote_to_telegram_event` 撤回事件都使用 `DeliveryLaneKey::Remote { remote_chat_id }`，只有共享 manager，撤回事件才会等同一远端会话的前序消息投递和 mapping 落库完成。

lane 使用每 lane 有界队列（默认容量 256，见 `DEFAULT_LANE_CAPACITY`）。队列满时 `enqueue` 通过 `try_send` 返回 `DeliveryLaneError::LaneFull`，丢弃新 job 而非无界增长，与“不做 outbox/重启恢复”立场一致：lane 层只在进程内做有界排队和背压，不做持久化。空闲 lane worker 在超时（默认 300s）后自行回收。

语音转写、AI 摘要、链接解释这类慢任务默认不阻塞主链路。推荐模式：

* 先发送原消息。
* 慢任务完成后，Telegram 侧用 reply 或 edit 补充结果。
* 只在用户明确配置“阻塞增强”时才等待慢任务完成再发送。

这类能力主要适合 `remote_to_telegram`，因为 Telegram 端更容易 edit/reply，用户体验也更可控。

## 映射边界

新模型默认不支持：

* 一个 Telegram chat 绑定多个远端会话。
* 一个远端会话绑定多个 Telegram chat。
* broadcast。

消息层不做严格一对一，但只放开一个方向：

* 远端一条消息可以映射成多条 Telegram 消息，例如多图消息渲染成 Telegram album。
* Telegram 一条消息只映射成一条远端消息，不做精确拆分。
* 多条 Telegram 消息都属于同一个 `remote_chat_id + remote_msg_id`，用 `remote_part_id` 区分。
* reply/recall 默认以 `remote_part_id = '0'` 作为主消息；需要处理全部 part 时，由业务显式取同一 `remote_msg_id` 下所有 `message_mapping`。

renderer 拿到完整 segment 列表，不是为了做到无损映射，而是为了避免“最后一个媒体类型覆盖前面内容”这种偶然策略。具体 case 见 `rendering-rules.md`，核心取舍包括：

* 选择一个主媒体作为目标消息。
* 把其它内容放入 caption 或文本说明。
* 提示“部分媒体未同步”。
* 单个纯 sticker 可以按 Telegram sticker 发；多 sticker 或 sticker 混文字时按图片/媒体消息处理。
* 远端 share/location 这类 JSON 卡片按语义原子处理；识别为 share/location 后，不为了兼容理论上的后续 segment 去拼出奇怪消息。

Telegram album 的 `grouped_id` 只能表示多条 Telegram message 属于同一个 album，不能作为 album 整体消息 ID 使用。本桥接不存 `grouped_id`，也不把 Telegram album 聚合成一条远端语义消息。

媒体上传失败时仍应产生可见 fallback，让 Telegram 侧知道远端确实来过一条消息。完全没有目标消息的失败进入 diagnostics，不写 `message_mapping`。

## 功能落点

### 资料刷新

`services/profile.rs` 负责把 OneBot `get_friend_list` / `get_group_list` / `get_group_member_list` 的结果写入资料缓存：

* 好友：`remote_peer.profile_name` 使用平台昵称，`remote_chat.display_name` 使用备注优先的显示名。
* 群：`remote_peer.profile_name` 和 `remote_chat.display_name` 使用群名。
* 群成员：只更新 `remote_peer` 的用户资料和头像 URL，不创建 `remote_chat`，也不引入群成员关系表。
* `avatar_url` 保存到 `remote_peer`，后续头像 hash/custom emoji 刷新基于这张表继续推进。
* 好友列表、群列表和单群成员列表是独立调用；其中一个失败时记录在 refresh report，其他资料仍继续写库。

这里刻意不引入 `remote_chat_member`。OneBot 消息事件本身会带 sender 快照，群名片这类局部显示名用于单条消息渲染即可；后台资料刷新主要服务于头像/custom emoji 和私聊/群聊的会话名缓存。群成员列表刷新只补足“这个 endpoint 能看到哪些用户头像”，不会把某人在某个群里的 card 写成平台资料名。

当前 profile refresh service 已经可独立测试，并通过 endpoint connect hook 接入 OneBot 连接生命周期。周期刷新任务（默认每 6 小时，`refresh_interval_minutes = 0` 关闭）和 Telegram `/refresh` 管理命令都复用同一个 job。它不进入普通消息 pipeline，避免远端发消息时顺手拉全量资料。

除了批量刷新，remote -> Telegram pipeline 还会在 Render 前串一个轻量的 `OneBotProfileLookupEnricher`。它只在 `remote_peer.avatar_url` 缺失时做单点反查：

* 群聊自身缺头像 URL：调用当前 endpoint 的 `get_group_info(no_cache = true)`，更新群的 `remote_peer` / `remote_chat`。
* 群消息 sender 缺头像 URL：调用当前 endpoint 的 `get_group_member_info(no_cache = true)`，只更新 sender 对应的 `remote_peer`。
* 私聊 sender 缺头像 URL：调用当前 endpoint 的 `get_stranger_info(no_cache = true)`，更新用户 `remote_peer`，并确保私聊 `remote_chat` 存在。

这层反查的作用类似 archive topic 的“缺了就补”：只补当前消息继续展示所需的资料入口，不做全量列表刷新。反查失败记录 `EnrichmentFailed` diagnostics，消息仍继续按 sender 快照渲染；反查成功会写入 `avatar_url`，并触发一个后台单 peer refresh。后台 refresh 会按同一个 peer 下载头像、更新 `avatar_hash`，如果配置了 custom emoji publisher，还会尝试刷新对应 slot。这个后台任务不阻塞当前消息投递，因此本条消息可能仍然没有头像 emoji，但后续消息能更快用上。

### 头像刷新

`services/avatar.rs` 负责把 `remote_peer.avatar_url` 指向的远端头像下载成 bytes，并更新 `remote_peer.avatar_hash`：

* 只扫描已有 `avatar_url` 的 `remote_peer`，不会自己调用 OneBot 资料接口。
* endpoint connect hook 触发时按 `im_type` 扫描候选，而不是只扫 `remote_chat` 关联的 peer。这样群成员列表只写 `remote_peer` 也能进入头像/custom emoji 刷新；代价是某个 QQ endpoint 连接时可能顺手刷新同平台其他 QQ endpoint 曾经发现过的 peer。
* hash 基于原始头像 bytes，而不是归一化后的 custom emoji 图片；这样可以先判断远端头像是否变化，再决定是否进入更重的图片处理。
* 写回 hash 时带当前 `avatar_url` 条件，避免下载过程中资料刷新把 URL 改掉后写入过期 hash。
* 单个头像下载失败进入 refresh report，批量刷新继续处理后续 peer；数据库写入失败仍直接返回错误。
* 默认 HTTP downloader 使用 `reqwest` + rustls，只接受 `http` / `https` URL，并按配置的最大头像 bytes 流式下载，超限时中断。
* 批量刷新带并发和速率控制：默认最多 4 个头像同时下载，默认每 100ms 启动一个新下载。并发度、启动间隔、单头像大小上限等都已暴露为 `[refresh]` 配置（`avatar_max_concurrent_downloads` / `avatar_request_interval_millis` / `avatar_max_bytes`，见 docs/configuration.md）。

当前 avatar refresh service 已经可独立测试，也有真实 HTTP downloader，并作为 endpoint connect 后台 job 的第二步运行；周期刷新任务和 `/refresh` 管理命令经统一 job 走同一入口。

### 资料刷新入口

`services/refresh.rs` 提供 `EndpointProfileRefreshJob`，把单个 endpoint 的资料刷新入口收口为：

```text
OneBot profile refresh -> endpoint-scoped avatar refresh -> optional custom emoji refresh
```

这个 job 先调用 `OneBotProfileRefreshService` 更新好友、群和群成员资料，再调用 `AvatarRefreshService::refresh_im_type_candidates(...)` 刷新当前 endpoint 所属 IM 平台的头像 hash。如果配置了 custom emoji publisher，它最后调用 `CustomEmojiRefreshService::refresh_im_type_candidates(...)`，确保 Telegram 资源刷新看到的是刚更新过的头像 hash。profile API 的单项失败、头像下载失败和 custom emoji 发布失败都会留在 report 中；数据库错误仍直接返回。

`EndpointProfileRefreshJob` 不直接发管理提醒。当前 `EndpointProfileRefreshConnectHook` 在 OneBot endpoint 注册成功后异步触发这个 job，不阻塞 WebSocket 消息链路；周期刷新任务和 Telegram `/refresh` 管理命令同样调用这个 job，而不是分别手动拼 profile service、avatar service 和 custom emoji service。

`RemotePeerRefreshJob` 是单 peer 版本的刷新入口，用于消息到达时的 reactive refresh。它不会调用 OneBot 资料接口，只读取已经写入的 `remote_peer.avatar_url`，然后执行：

```text
single peer avatar refresh -> optional single peer custom emoji refresh
```

真实启动装配用 `SpawnRemotePeerRefreshTrigger` 把这个 job 放到后台任务中，避免慢头像下载和 Telegram custom emoji API 影响普通消息顺序。

### Custom Emoji 头像

* profile refresh 定期刷新 `remote_peer.profile_name`、`remote_chat.display_name` 和 `remote_peer.avatar_url`，但不下载头像、不操作 Telegram。
* profile lookup enricher 在消息到达时补缺失的 `avatar_url`，然后触发后台单 peer refresh；主消息链路本身不下载头像、不操作 Telegram。
* avatar refresh service 根据 `remote_peer.avatar_url` 下载头像原始 bytes，计算 `remote_peer.avatar_hash`，判断头像是否真的变化。
* custom emoji manager 只处理 Telegram 侧资源：根据 `remote_peer.avatar_hash` 判断 slot 是否过期，分配或复用 slot，调用 `CustomEmojiPublisher` 创建/替换 custom emoji，并写入 `custom_emoji_set` / `custom_emoji_slot`。
* `AvatarCustomEmojiPublisher` 是业务服务和 Telegram adapter 之间的一层组合器：它根据 `remote_peer.avatar_url` 重新拉取头像 bytes，用 `CustomEmojiAvatarRenderer` 归一化成 PNG asset，再交给 Telegram adapter 实现的 `CustomEmojiAssetPublisher`。
* `TelegramCustomEmojiAssetPublisher` 位于 `adapters/telegram/custom_emoji.rs`，把“新 slot 发布”和“旧 sticker 替换”翻译成 `TelegramCustomEmojiGateway` 调用；真实 grammers gateway 也在这一层，不反向接触 slot 分配或 store。
* `remote_to_telegram` 在 `Resolve` 阶段准备 sender badge/display context；`Render` 阶段再把 avatar emoji 渲染到 Telegram 文本/entity 里。
* 如果配置关闭或 capability self-test 失败，则只显示普通 sender name，不加额外前缀。

这样拆的代价是多一个后台 job 编排：常见顺序会是 `profile refresh -> avatar refresh -> custom emoji refresh`。好处是 OneBot 资料接口、头像下载和 Telegram custom emoji quota/权限错误互不污染；其中任意一步失败，都不会影响普通消息转发。当前 job 已经支持可选 custom emoji refresh；启动配置默认只跑 profile + avatar，`[refresh.custom_emoji] enabled = true` 时真实 `main` 会用同一个 grammers client 创建 `GrammersCustomEmojiGateway`，再把 `AvatarCustomEmojiPublisher` 交给 endpoint connect hook。

### 屏蔽与改名

不做插件系统时，先做内部规则 service。当前代码里的落点是 `services/rules.rs`：

* `ResolvedMessagePolicy`：Resolve 之后、Enrich/Render 之前执行的策略接口。默认实现是 no-op，因此未配置规则时不改变现有桥接行为。
* `RemoteSenderRuleSet`：sender 规则集合，按 `RemotePeerKey` 匹配 sender，可选再限制到某个 `RemoteChatKey`。
* `RemoteSenderRule::rename(...)`：只改 `DisplayContext.sender_name`，不改消息事件里的 sender 快照，也不写 profile cache。
* `RemoteSenderRule::collapse(...)`：把 `DisplayContext.body_spoiler` 置为 true；Telegram renderer 保留 sender 前缀可见，把正文/caption 标成 spoiler，并把可支持的媒体（图片/视频/文件）模糊成点按显示；Voice/Sticker 不支持 spoiler 标记，保持原样。
* `RemoteSenderRule::filter(...)`：返回 `SkipReason::Filtered`，消息不进入 OneBot enrichment、Telegram render/deliver，也不写 `message_mapping`。

这些规则改为**运行时管理**：存 DB（`remote_sender_rule` 表），由 Telegram `/rule` 命令增删改，server 装配层从 DB 构建 `RemoteSenderRuleSet` 快照（`ArcSwap`）注入 remote -> Telegram pipeline，`/rule` 改动 rebuild 快照、免重启即时生效。sender 规则只在运行时管理，不存在启动配置项（见 docs/rule-command.md）。跳过/折叠属于 Resolve 后的 policy 边界，因为它会决定消息是否继续流转；最终 HTML/entity 拼接仍属于 `Render`。Telegram 端如果以后需要更复杂的折叠形态，应该先确认目标展示形态，再扩展 policy action，而不是把过滤逻辑塞进 renderer。

### 语音转写

语音消息先正常同步。转写任务异步执行，完成后在 Telegram 侧 reply 或 edit 补充文字。OneBot 到 Telegram 方向优先支持。

### 诊断提醒

发送失败、媒体下载失败、路由失败由 `diagnostics` 统一记录结构化事件，并按配置向管理员发送 Telegram 提醒。

Telegram -> 远端方向额外做用户可见反馈：如果当前消息没有显式 notify command，且 diagnostics 里出现 `RouteMissing`、`DeliveryFailed`、`DeliveryUnknown` 或 `MediaFailed`，`PostPipelineEffectsHandler` 会在原 Telegram 消息下 reply 一条简短失败提示。其中 `MediaFailed`（媒体下载失败）还会在 resolve 后短路投递：不向远端发占位文本、不写 mapping，只回 Telegram 提示——用户看到的是"没发出去+原因"，而不是对端收到一条 `[表情下载失败]`。`ReplyMappingMissing`、`RenderLoss` 这类有损降级只记录 diagnostics（消息本体已送达），不主动打扰用户。

当前只做管理提醒、日志和 Telegram 源消息失败 reply，不做查询 UI。规划中：若要查“为什么这条没同步”，再把 diagnostics store 接给 `telegram_control`。

当前代码提供三种最小 diagnostics 出口：

* `LogDiagnosticSink`：把 `PipelineDiagnosticRecord` 写入日志，只包含方向、源消息引用、diagnostic kind 和原因，不记录普通消息正文。
* `TelegramDiagnosticNotifySink`：直接从结构化 diagnostic 生成一条 Telegram 管理提醒。它不是从日志反查，也不写 `message_mapping`。
* `DiagnosticSinkPair`：把同一条 diagnostic 投递到两个 sink；第一个失败时仍继续投递第二个，避免日志失败挡住管理提醒或反过来。
* `ConfiguredDiagnosticSink`：根据 `DiagnosticsConfig { log, telegram_notify }` 选择 ignore、log、Telegram 或 log+Telegram 组合。配置文件默认 `log = true`、`telegram_notify = false`。
* `telegram_effect_sinks_from_config`：启动入口推荐使用的组装点，负责把配置里的 diagnostics 开关、管理会话和 Telegram client 汇成 `NotifyCommandSink` / `DiagnosticSink`。
* `OneBotLifecycleNotifySink`：把 OneBot endpoint connected/disconnected lifecycle 转成 Telegram 管理提醒。它只由当前 registration 的 session 触发 disconnected；被重连覆盖的旧连接不会额外报一次离线。

### AI 摘要

AI 摘要不进入桥接消息流。它应该是 `telegram_control` 的 action：

```text
@bot 总结 10 点到现在的消息
```

control pipeline 解析时间范围和目标会话，调用 message query service 取数据，再调用 AI service 生成摘要。
