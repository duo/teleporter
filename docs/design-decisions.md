# 关键技术决策与取舍

本文记录 TelePorter 的关键技术决策与取舍。它补充 `architecture.md` 和 `data-model.md`，回答「为什么这样设计」：并发模型怎么做、库选型怎么定、外键删除行为如何、测试怎么组织。

## 设计原则

* 以 domain model、pipeline、store、adapter 为核心边界,各层职责清晰、互不渗透。
* pipeline、路由、渲染、数据库、API 调用分层,不混在同一层。
* store 层返回 domain model,数据库/ORM 类型不流进业务流程。
* 顺序控制集中在 `DeliveryLane`,而非散落的 `DashMap<id, lock>` + `tokio::spawn`。

## Actor 模式取舍

采用“局部 actor”，不引入全局 actor 框架。

这里说的 actor 不是指一定引入 `actix`。更准确地说，是给某些“有状态、要串行处理、有生命周期”的对象一个独立 task 和 mailbox。

actor 化的对象（概念角色 → 当前实现符号，拓扑权威定义见 `actor-runtime.md`）：

* OneBot endpoint 连接（收发请求、生命周期状态）→ `ConnectionActor`（每连接读循环 + `OneBotEndpointCore` + 独占 `PendingCalls`）。
* Telegram update 来源 → `GrammersTelegramUpdatePump`（拉取 update 后非阻塞 dispatch 入 lane 池）。
* 投递 lane（按来源会话串行执行一整段 pipeline，保证同一来源内的去重、reply/recall mapping、投递和落库顺序）→ `DeliveryLaneManager`。

不 actor 化的对象：

* store。
* renderer。
* routing。
* domain service。

这些应该保持普通 async service 或纯函数，方便单元测试。

`DeliveryLaneManager` 用 `tokio::mpsc` 有界 mailbox 实现。lane key 按来源方向不同而不同：

```text
remote_to_telegram -> RemoteLaneKey { remote_chat_id }
remote_to_telegram_event -> RemoteLaneKey { remote_chat_id }
telegram_to_remote -> TelegramLaneKey { tg_chat_id, tg_topic_id }
pipeline -> lane_manager.enqueue(lane_key, job)
lane_manager -> per-source mpsc sender
lane task -> serial resolve -> render -> deliver/apply -> save mapping / report failure
```

这样比现在的锁更清楚：

* 顺序语义集中在一个地方。
* 不需要在业务函数里到处套 lock。
* 失败处理、关闭、背压都能统一管理。
* 测试可以直接验证 lane 的投递顺序。

不引入 `actix` 或专门 actor crate。这里需要的是明确的任务所有权和串行队列，不是完整 actor runtime。

actor 化的收益：

* 状态所有权清楚：endpoint 的连接、pending response、在线状态都归 endpoint actor 管。
* 顺序天然明确：同一个 mailbox 里按接收顺序处理。
* 背压明确：channel 满了就是压力信号，而不是无限 `spawn`。
* 关闭路径明确：给 actor 发 shutdown，actor 自己清资源。
* 更好测试：fake mailbox 里塞事件，观察输出 action。

不把所有东西都 actor 化，是因为 renderer、routing、store 查询本质上不是长期持有状态的任务。把它们也做成 actor 会制造很多消息类型和异步跳转，反而更难读。

lane 采用**有界** mailbox（`try_send`，满则 `LaneFull` 丢弃 + diagnostics），shutdown 走**有界 drain**（cancel + `TaskTracker` 排空）。以 `docs/actor-runtime.md` §6.3 / §4.6 为准。明确不做 outbox，也不做重启恢复——进程内积压属运行时压力，按溢出策略处理。

错误处理：

* 瞬时错误做**有界**重试后失败继续，绝不无限重试阻塞 lane：Telegram 发送只对确定的 pre-creation 错误（`INTERDC_CALL_ERROR`）做小次数重试；歧义错误（超时家族、传输层——消息可能已创建）不重试、按 `DeliveryUnknown` 上报，避免重复投递。
* 对端明确返回业务错误、参数错误、内容不支持：当前消息失败结束，记录日志/管理提醒，然后继续下一条。
* rate limit（FLOOD_WAIT）不作为 pipeline 错误，放在 adapter 内按上限睡满等待。

## 命名取舍

核心会话实体命名为 `remote_chat`：它不是 Telegram chat，也不是远端用户/群本体，而是某个 endpoint 下的一段可投递会话。在语义精确与简洁之间，`remote_chat` 比 `remote_conversation`（太长）更合适，又比 `remote_dialog`（与客户端会话列表项混淆）、`remote_thread`（与 forum topic 混淆）、`remote_target`（偏发送目标，表达不了绑定/显示名/消息映射）歧义更小。

命名约定：

* `remote_chat` / `RemoteChat`：endpoint 视角下可绑定、可投递、可保存消息映射的远端会话。
* `remote_peer`：平台级用户/群本体。
* `remote_chat_id`：`remote_chat.id` 这个数据库主键，不表示 `(qq, 123456)` 这样的逻辑身份。
* `RemoteChatKey`：逻辑身份 `{ endpoint, peer_type, remote_id }`，只在代码里用于查找/upsert `remote_chat`、构造 `RemoteLaneKey` 前的解析过程、测试 fixture；不作为数据库字段存储。
* `delivery_lane`：投递队列，不是业务会话模型。

## 数据库选型

SQLite 是默认存储，SQL 层采用 **SQLx**。关键目标是数据库访问必须收进 store 层，不能让 ORM entity 直接流进 pipeline。

SQLite 仍然适合 TelePorter：

* 单用户或小规模自托管。
* 部署简单。
* 消息映射、绑定、profile cache 都是轻量数据。
* WAL、foreign keys、busy timeout 配好后足够用。

SQLx 的优点：

* schema 和查询显式，适合我们现在认真设计数据模型。
* migration 是 SQL 文件，迁移逻辑更透明。
* store 层可以自己定义返回 domain model，不让 ORM entity 进 pipeline。
* 测试里可以直接起临时 SQLite 数据库跑 migration。

需要注意：

* SQLx compile-time query macro 需要数据库或离线元数据；store 层用普通 `query_as`，不开启 compile-time checked queries。
* SQLite 写事务要短，避免长时间持有写锁。
* `SqliteStoreConfig` 统一生成 `SqliteConnectOptions`：显式开启 foreign keys，设置 `busy_timeout`，文件库默认 WAL，内存库不强行覆盖 journal mode。
* `SqliteStore::connect(...)` 走默认配置；测试和特殊启动入口可以用 `connect_with_config(...)` 调整连接数、busy timeout 或 journal mode。
* migration 里要认真写 `ON DELETE` 行为，并用测试覆盖。

外键删除行为：

| 关系 | 删除行为 | 原因 |
| --- | --- | --- |
| `remote_peer -> remote_chat` | `ON DELETE RESTRICT` | 避免误删平台用户/群时连带清掉绑定和历史映射。 |
| `remote_chat -> direct_link` | `ON DELETE RESTRICT` | 解绑应该只删 `direct_link`，不是删除 `remote_chat` 后靠数据库级联。 |
| `endpoint_archive -> archive_topic` | `ON DELETE RESTRICT` | 删除 archive 时由 service 先显式删除 topics，再删 archive，删除路径明确可控。 |
| `remote_chat -> archive_topic` | `ON DELETE RESTRICT` | 避免删除远端会话时悄悄清掉 topic 映射。 |
| `remote_chat -> message_mapping` | `ON DELETE RESTRICT` | 消息映射是 reply、recall、诊断的基础，默认不应被路由删除顺手清掉。需要清历史时走显式 purge。 |

删除行为原则：

* 数据库外键默认用 `RESTRICT` 防误删。
* 解绑只删除 `direct_link`。
* 删除 archive 时，service 显式删除 `archive_topic`，再删除 `endpoint_archive`。
* `remote_chat` 和 `remote_peer` 默认不删除，也不软删除。它们是长期身份和会话缓存。
* 要物理删除历史时走显式 purge。

不做全文索引：不引入 `tantivy` / `tantivy-jieba` 的中文 keyword 搜索。Telegram 自身的消息搜索已经够用，AI 摘要/查询是另一条规划路线，不靠 keyword index 解决。

未采用的方案及原因：

* SeaORM：ORM entity 进入业务流程会模糊 store 与 pipeline 的边界；SQLx 的显式 SQL 和手写 mapping 边界更清楚。
* Diesel：类型安全强，但 async + SQLite 的日常开发成本更高。
* rusqlite：足够简单，但同步 API 在 async 应用里要额外管理 blocking 边界。

## Telegram 库选型

采用 MTProto-first，唯一的 Telegram 路径是 `grammers`。

桥接的核心是消息同步和媒体搬运。Bot API 在默认云端模式下有上传/下载限制，不适合作为基础消息链路的唯一依赖。Telegram 官方文档里，云端 Bot API `getFile` 仍有 20MB 下载限制；只有自建 Local Bot API Server 才能做到无大小限制下载和最高 2000MB 上传。这是选 MTProto 而非 HTTP Bot API 的根本原因。

这里需要区分两个概念：

* bot 身份：用 bot token 登录，发出的消息仍然是 bot。
* Bot API：Telegram 官方 HTTP Bot API。

`grammers` 用 bot token 登录 bot account，但底层走 MTProto/Telegram API，不是 HTTP Bot API，因此既保留 bot 身份又不受云端 Bot API 的大小限制。它承担全部 Telegram 能力：update、send/edit/reply、forum topic、inline keyboard、custom emoji entity、媒体上传下载、raw TL。custom emoji set 也走 grammers/MTProto（`services/custom_emoji.rs` + `GrammersCustomEmojiGateway`）。

业务层只依赖 `TelegramAdapter` trait，不直接依赖 grammers。不引入 `teloxide` 或 `tdlib`：前者绑死 HTTP Bot API，后者部署与绑定复杂度都偏高，对这个 bridge 不是合适的抽象。

参考：

* [Telegram Bot API: getFile](https://core.telegram.org/bots/api#getfile)
* [Telegram Bot API: Local Bot API Server](https://core.telegram.org/bots/api#using-a-local-bot-api-server)

## OneBot 接入选型

OneBot 协议模型自维护 serde struct。协议本身变化不大，自己维护可以更好处理 QQ/WeChat adapter 的差异。不追求完整实现 OneBot v11，只实现主链路会用到的子集。协议层权威定义见 `onebot-protocol-core.md`。

协议结构的设计要点：

* `Event` / `Response` / `Segment` 分开建模，常用字段用强类型结构，未知扩展字段用 `flatten` / `extra` 接住——OneBot v11 标准字段与 LLOneBot/WeChat 扩展字段分层。
* outbound 与 inbound 拆成两个独立类型：`ApiRequest`（出站请求）与 `IncomingPayload`（入站，分 `Event`/`Response`/`Request`/`Unknown`），不共用一个 enum。
* `echo` 由 endpoint client 在 `call()` 内部生成并注入 `ApiRequest::new(echo, params)`，调用方只提供 action 参数，不需要知道 echo 的存在：

```rust
let resp: SendMsgResponse = endpoint.call(SendMsg { /* params */ }).await?;
```

* response 按 action/expected response type 解码，而非靠 `#[serde(untagged)]` 自动匹配（字段相似时易误匹配）。
* ID 字段统一用 opaque `String`：QQ/WeChat 共用远端抽象时，remote id 本来就不该假定是数字。

WebSocket server 采用 `axum`：WebSocket、HTTP health/admin、诊断 API、未来的 Mini App 后端放在同一个服务里。`tokio-tungstenite` 更轻，但 handshake、routing、管理接口都要手写，只作为测试里的真实 WS client（dev-dependency）使用。

per-endpoint registry 与 pending-response 生命周期归 `EndpointActor` / `ConnectionActor` 管理：连接断开或超时时按 endpoint 清理 pending response，重连/重复连接/踢旧连接的状态机集中表达（详见 `actor-runtime.md` 与 `onebot-protocol-core.md`）。

选 `axum` 也为规划中的 Telegram Mini App 留出空间。这里的“诊断/API/管理入口”指的是：

* `/health`、`/metrics` 这类运行状态。
* 查询 endpoint 是否在线、pending API 数量、最近错误。
* 将来给 Telegram Mini App 或 Web 管理页面用的 HTTP API。

规划中的 Telegram Mini App（未实现）会进一步用到 HTTP 框架。Mini App 本质上是 Telegram 内打开的 Web 页面，需要提供前端静态资源、初始化数据校验、业务 API。Bot API 的 `WebAppInfo.url` 要求是 HTTPS URL；本地开发一般需要 tunnel 或反向代理暴露 HTTPS。Telegram 文档里 Mini App 可以从按钮、bot menu、direct link 等入口打开指定 URL。

届时 `axum` 能把这些都放在一个 server：

* `/onebot/ws`：OneBot reverse WebSocket。
* `/health`：健康检查。
* `/api/*`：诊断、管理、Mini App 后端 API。
* `/miniapp/*`：静态文件或前端入口。

## 日志库选型

采用 `log + flexi_logger`。

理由：

* `log` 是 Rust 生态里最常见的 logging facade，业务代码只需要用 `log::info!` / `warn!` / `error!`。
* `flexi_logger` 支持输出到 stderr/stdout、文件、重复输出到终端、按大小或时间滚动、清理旧日志，刚好覆盖 TelePorter 的需求。
* 比 `tracing` 简单，不需要引入 span/ subscriber 这些概念。
* 比 `log4rs` 轻，不需要一套 log4j/logback 风格的配置系统。
* 比 `env_logger` 更适合常驻服务，因为它自带文件输出和 rolling；`env_logger` 更适合 CLI 或测试。

配置示例（完整字段见 `configuration.md`）：

```toml
[logging]
level = "info"
stdout = true

[logging.file]
enabled = false
directory = "logs"
rotation = "daily" # daily | size
keep_files = 14
```

使用边界：

* 普通代码只用 `log` 宏。
* 初始化集中放在 `app/logging.rs`。
* 默认不记录消息正文、token、Authorization header。
* 用户可见的失败提醒不要从日志里反查，仍然由业务代码直接发 Telegram 管理提醒。

## 其它库取舍

错误处理用 `thiserror` 定义可匹配的错误类型（domain/store/adapter 全程），不引入 `anyhow`——明确的错误枚举比 top-level 聚合更利于在边界上分流处理。

已采用的依赖与理由：

| 库 | 用途与理由 |
| --- | --- |
| `tokio` / `tokio-util` | async runtime;`tokio-util` 的 `TaskTracker` 用于 lane/actor 的有界 drain shutdown。 |
| `thiserror` | 定义 domain/store/adapter 的可匹配错误类型。 |
| `log` | 统一 logging facade,业务代码只用 `log::info!` / `warn!` / `error!`。 |
| `flexi_logger` | logger implementation,负责 stdout/file/rotation/cleanup。 |
| `serde` / `serde_json` | OneBot 协议结构与配置的序列化;扩展字段用 `flatten` / raw JSON 接住。 |
| `toml` | 配置文件解析（`toml + serde` 手写加载,配置很薄,无需 `config` crate）。 |
| `sqlx` | SQLite store;显式 SQL + migration 文件,store 层返回 domain model。 |
| `reqwest` | 下载远端头像、媒体 URL;`rustls-tls` 比 `native-tls` 部署更一致。 |
| `axum` | OneBot reverse WebSocket + HTTP health/admin + 未来 Mini App 后端同一服务。 |
| `base64` | OneBot `base64://` 媒体需要。 |
| `image` | 头像归一化、尺寸判断、缩略图处理。 |
| `gif` / `rlottie` | 媒体转换(Lottie/.tgs → GIF 等),收在 `media` / `transcode` service,不让核心 pipeline 依赖。 |
| `flate2` | 解压 `.tgs`(gzip 过的 Lottie)。 |
| `mime_guess` | 按文件名猜 MIME(构造 spoiler 媒体的 raw TL types 时需要)。 |
| `ipnet` | SSRF allowlist 的 CIDR parse + family-strict `IpNet::contains`。 |
| `arc-swap` | sender-rule 内存快照的无锁原子替换;热路径按消息读、`/rule` 变更时整体换。 |
| `grammers-*` | 只在 Telegram adapter 内出现,业务层经 `TelegramAdapter` trait 隔离。上游已迁到 Codeberg 且基本不打 tag,依赖**钉死在 rev `927b186`**(TL layer 227,刻意 bump 以拿到 MTProto rich_message 等能力)。 |
| `tokio-tungstenite`(dev) | 仅作为测试里的真实 WebSocket client(OneBot `ConnectionActor` 端到端集成测试);运行时 WS 用 axum。 |

不引入的库：`tracing` 体系(只需 logging,不需要 span/subscriber)、`log4rs`(配置体系偏重)、`env_logger`(不负责文件滚动,更适合 CLI/测试)、`tantivy` / `tantivy-jieba`(不做 keyword 全文索引)、`tikv-jemallocator`(无需默认引入 allocator 复杂度)、`lazy_static`(标准库 `OnceLock` / `LazyLock` 已够用)、`dashmap`(actor 拥有状态后共享 map 多可用普通 `HashMap`)、`governor`(Telegram rate limit 收在 adapter 内,不暴露到 pipeline)。

## 测试策略

测试是主线，不是补丁。

### Domain / Render Tests

覆盖：

* `rendering-rules.md` 里的所有 remote -> Telegram case。
* `rendering-rules.md` 里的所有 Telegram -> remote case。
* sender display name 和 custom emoji fallback。
* Telegram UTF-16 entity offset helper。

### Store Tests

每个 store 用临时 SQLite：

* migration 能跑通。
* foreign key 生效。
* `remote_peer` / `remote_chat` upsert。
* `direct_link` / `endpoint_archive` / `archive_topic` 路由查询。
* `message_mapping` 唯一约束。
* `remote_part_id` 按数字语义排序。
* migration 的 `ON DELETE` 行为按表覆盖。

SQLx migration 参考：

* [`sqlx::migrate`](https://docs.rs/sqlx/latest/sqlx/migrate/index.html)

### Pipeline Tests

用 fake adapters：

* remote message Resolve：upsert `remote_chat`、去重、direct/archive/管理会话路由、reply mapping diagnostics。
* endpoint 有 archive 但 remote chat 没 topic 时，通过 fake `ArchiveTopicCreator` 创建 topic 并写回 store。
* remote message -> Telegram send plan -> fake send -> mapping saved。
* remote message -> Telegram album -> 多条 mapping，`remote_part_id` 为 `0`、`1`、`2`。
* Telegram Deliver：按 render item 顺序调用 fake sender，部分失败时保留成功 receipts，render loss 和发送失败进入 diagnostics。
* remote -> Telegram pipeline runner：串起 Resolve、Render、Deliver、StoreCommand；mapping 写入失败时追加 `MappingStoreFailed` diagnostics，不回滚已发送消息。
* remote -> Telegram pipeline runner：同一 Telegram target 下，第一条消息卡在发送中时，第二条消息不能开始发送；第一条完成后第二条再继续。
* duplicated remote message 被跳过。
* Telegram direct link -> OneBot send -> mapping saved。
* Telegram direct link 优先；archive 根 forum group 不能被 direct link 复用；没有 direct link 时，Telegram forum topic -> OneBot send。
* Telegram reply -> remote reply segment；没有 direct/topic route 时，可以用 reply mapping 作为远端路由兜底。
* Telegram route miss -> `SkipReason::NoRoute` + `RouteMissing` diagnostics。
* duplicated Telegram message 被跳过。

### Ordering Tests

专门测试 `DeliveryLane`：

* 同一个 `DeliveryLaneKey::Telegram { chat_id, topic_id }` 内严格按 enqueue 顺序处理。
* 同一个 `DeliveryLaneKey::Remote { remote_chat_id }` 内严格按 enqueue 顺序处理。
* 不同 lane 可以并发。
* 单条失败不会让 lane 永久卡死。
* remote -> Telegram 的 reply resolve 要等前一条消息 mapping 落库后再查。
* remote recall event 要等同一远端会话前序消息处理完成后再查 mapping。
* shutdown 拒绝新 job，允许当前执行中的 job 自然结束，直接丢弃尚未开始的排队 job。

### Adapter Contract Tests

不默认跑 live 网络。

* OneBot adapter 用本地 fake WebSocket client。
* Telegram adapter 的 live 测试放在 `ignored` 或单独 feature，需要 token 时手动跑。
* custom emoji 正式功能走 grammers/MTProto，并有 fake Telegram adapter 测试，不依赖 live Telegram。
