# Actor 运行时设计

本文是 TelePorter 并发基座的**权威当前态设计契约**：一套 **framework-free 的结构化并发 + selective-actor 拓扑**。它构造性消除了 C1 媒体死锁与一组并发缺陷，同时**不破坏**现有的类型态 pipeline（`Ingest→Resolve→Render→Deliver`）、`PipelineEffects`、store 与 sender 抽象。下述拓扑、不变式与机制描述的就是线上运行的并发基座。

配套阅读：整体模块边界见 `architecture.md`；pipeline 阶段语义见 `message-abstraction.md`。本文只描述"任务、所有权、消息、生命周期"这一层。

## 1. 背景：这套拓扑要守住什么

### 1.1 必须避免的死锁形态

并发基座存在的根本理由，是杜绝下面这种"读 socket 帧"与"跑完整条 pipeline（含回程 API 往返）"被焊成**一条同步 await 链压在 OneBot 读循环上**的形态：

```text
axum 读循环 ── await ─→ session.handle_message
                          └─ handle_text ── await ─→ app.handle_onebot_input
                                                       └─ pipeline.process ── enqueue + ticket.recv().await
                                                                                └─ lane job: get_image ── await 响应
```

在那种形态里 `get_image` 的响应只能由 **同一个读循环** 解复用，而读循环此刻正卡在 `ticket.recv()` 上等 pipeline 跑完 → **死锁**，直到 30s 调用超时、媒体被丢弃，QQ/微信媒体桥接随之失效（这就是编号 C1 的并发缺陷）。Telegram 那侧（`grammers.rs` 内联 `dispatch_update().await`）有同样的串行化，但**不死锁**——grammers 的 `Client` 自己多路复用 MTProto，demux 循环不归桥持有。

本设计的核心保证由此而来：**读 socket 帧（demux）与跑 pipeline 必须是两套任务、用 channel 连，且 demux 永不在一次下游 hand-off 上阻塞**——读循环只解析帧（事件经 channel 立即转出、响应就地 resolve pending），从不内联跑 bridge、从不内联调 API，结构上不可能形成上面的死锁环（§6.1）。

### 1.2 本设计强制的并发不变式（编号供代码引用）

这些编号是 `src/app/runtime.rs`、`adapters/onebot/ws_integration_tests.rs`、`adapters/onebot/sender.rs` 等处代码注释与测试引用的规范图例。

| 编号 | 约束 | 不变式 / 机制 |
|---|---|---|
| C1 | 入站媒体下载不得死锁连接 | demux 循环独立于下游 → 构造性消除（§5、§6） |
| H2 | 单条畸形帧不得拆掉整条连接 | ConnectionActor 对坏帧记日志续读，不杀循环（§4.1） |
| H3 | 投递超时/断开不得误报为 Failed | 失效语义区分 Failed/Unknown（§6.4） |
| M-perf | lane 须可回收、panic 不得永久毒化 | ChatActor 监督：panic 重启、idle 回收（§4.3、§7） |
| M-perf | channel 须有界 | 有界 mailbox + 明确溢出策略（§6.3） |
| M | 优雅关停不得丢分支 | Supervisor 用 `CancellationToken` + `TaskTracker` 统一收口（§7） |
| — | Telegram→远端方向也保留跨会话并发 | Telegram demux 经 Router 入池对称化（§4.5） |

### 1.3 设计边界（不做的事）

- **不引入 actor 框架**（actix/ractor/kameo）。用 `tokio` + `tokio-util`（`CancellationToken`/`TaskTracker`）手写 typed-handle actor，保持依赖精简。
- **不把纯逻辑 actor 化**：`Resolve/Render/Deliver` 阶段、`SqliteStore`、各 sender/renderer 始终是 plain typed async，不套 mailbox。actor 只承载并发/所有权/生命周期骨架。
- **不做 outbox / 重启恢复**：进程内积压属运行时压力问题，溢出按 §6.3 处理；失效按 §6.4 快速失败 + diagnostics，不重发、不持久化。
- **不改 DB schema、不改 pipeline 阶段语义、不改 `PipelineEffects` 类型三分**。

## 2. 核心原则

1. **Selective actor**：只有"拥有状态 + 自有任务 + 生命周期"的单元才是 actor。
2. **类型态 pipeline 作为函数式内核**：actor 的 job 体内**直接 await** 现有 `PipelineMessage<Stage>` 流水线，编译期阶段安全**完整保留**，绝不退化成运行时 `enum Message` 大杂烩。
3. **typed handle，不要 god-enum**：mailbox 携带域类型（`IngestedMessage`/`BridgeEvent`/`ApiCall`）+ `oneshot` 回复（Alice Ryhl "Actors with Tokio" 范式）。
4. **demux 循环永不阻塞下游**（§6.1 核心不变式）：这是无死锁的结构性保证，比"用了 actor"本身更根本。
5. **有界 mailbox + 显式溢出/失效**：除"绝不能阻塞的 demux 内部 hand-off"外，全部有界并有明确背压策略（§6.3）；失效快速失败 + diagnostics（§6.4）。
6. **Supervisor 拥有生命周期**：spawn、监督、重启、统一 shutdown 集中一处。

## 3. Actor 拓扑总览

```mermaid
flowchart LR
    subgraph CONN[ConnectionActor（每 OneBot 连接）]
      direction TB
      RL[读半区 demux 循环<br/>独占 pending] -->|api 响应| RES[resolve pending<br/>O(1)·无序·就地]
      RL -->|event 帧 try_send| EVQ[(虚拟通道 B<br/>event·有界·有序)]
      MB[[mailbox: Call 请求]] --> RL
    end
    EVQ --> RT[Router·每连接·有序<br/>解析 lane key]
    TG[Telegram demux<br/>grammers UpdateStream<br/>run_until_shutdown] --> TRT[Router·有序]
    RT --> POOL
    TRT --> POOL
    POOL[(ChatActor 池<br/>全局·每会话 key<br/>有界 mailbox / 串行 / panic 重启 / idle 回收)]
    POOL -->|telegram_to_remote: call| MB
    POOL -->|remote_to_telegram: send| GTG[grammers Client<br/>自带多路复用]
    SUP[[RuntimeSupervisor<br/>CancellationToken + TaskTracker]] -. spawn/监督/shutdown .-> CONN & TG & POOL
```

**ConnectionActor 把一条物理 socket 呈现为两条虚拟通道**（§4.1）：虚拟通道 A = api 请求/响应（无序、`echo` 匹配、O(1) resolve）；虚拟通道 B = event（有序、进 pipeline）。出站 `call` 经 mailbox 进入 ConnectionActor，由它 register pending（独占状态）+ 写帧——因此 **pending 无需锁**（§6.2）。

| Actor / 单元 | 数量 | 拥有的状态 | 输入 | 是否 actor |
|---|---|---|---|---|
| `ConnectionActor` | 每 OneBot 连接 | 读半区 + endpoint core + **pending（独占）** | socket 帧 + mailbox(Call) | 是 |
| `WriterActor`（`OneBotTextFrameSink` 写任务） | 每 OneBot 连接 | 写半区 | 待发帧 channel | 是 |
| `Router`（每连接 `spawn_onebot_inbound_router` / Telegram demux 下游） | 每来源（每连接 / Telegram） | 无（仅顺序） | event/update 通道 | 是（轻量·有序） |
| `ChatActor` = `DeliveryLaneManager` 的会话 worker | 每会话 key（全局池） | 该会话的串行处理位 | 携带 typed 输入的 lane job | 是（受监督） |
| `EndpointRegistry` | 全局单例 | endpoint→ConnectionHandle 映射 | 注册/注销/查询 | read-mostly 并发 map（非 actor，§9） |
| `RuntimeSupervisor` | 全局单例 | 子任务 tracker + 取消令牌 | 生命周期事件 | 是 |
| Resolve/Render/Deliver、store、sender、renderer | — | — | — | **否，保持 plain async** |

## 4. 各 Actor 规格

### 4.1 ConnectionActor（OneBot，C1 关键）

**职责**：拥有一条 OneBot WebSocket 的读半区、echo 分类、与 **pending 调用表（独占）**。落地形态 = `axum.rs` 的每连接读循环 + `OneBotEndpointCore`（帧解析/echo 分类）+ 独占的 `PendingCalls`。循环 `select` 两个来源、**任何分支都不阻塞下游**：

```text
loop select:
  frame = read.next():                    # 物理 socket → 两条虚拟通道
    Text→Response → pending.resolve(echo)        # 通道 A：独占状态，O(1)，无 await
    Text→Event    → event_tx.try_send(RawEvent)  # 通道 B：满则丢 + diagnostics（§6.3），绝不 await
    畸形/未知      → 记 diagnostics，continue       # H2：不拆连接
    Close/Ended/Err → 退出 → teardown
  msg = mailbox.recv():                   # 出站 call（来自 ChatActor）
    Call{wire, reply} → pending.register(echo, reply) + writer_tx.try_send(wire)   # 满则 reply 快速失败，绝不 await
```

**关键性质**：
- 循环内**绝不** await pipeline、DB、或任何可能回头依赖本循环的下游 → C1 构造性消除。
- pending 的 register 端（Call 分支）与 resolve 端（frame 分支）都在**同一个 actor 任务**里 → **无需 `Mutex`**（§6.2）。
- 坏帧 `continue`（H2 修复）。
- `EndpointCallError`（Timeout/`ResponseChannelClosed`/`Closed`）语义保留，供 §6.4 区分 Failed/Unknown。

### 4.2 WriterActor

落地形态 = `OneBotTextFrameSink::channel()` + 一个写任务（channel 容量 `ONEBOT_WRITER_CHANNEL_CAPACITY` = 256，见 `connection.rs`）：drain 待发帧 channel → `sink.send`。与 ConnectionActor 同生共死。

### 4.3 ChatActor = `delivery/lane.rs::DeliveryLaneManager`

每个会话 key 一个 worker（"ChatActor" 是其角色名，实体即 `DeliveryLaneManager`）：
- mailbox：投递 `BoxedLaneJob`（`Pin<Box<dyn Future<Output = ()>>>`）。每个 boxed 闭包捕获该会话的 typed 输入（入站消息 `IngestedMessage` 或撤回事件 `BridgeEvent`）+ 其类型态 pipeline——这就是 mailbox 的契约。
- 循环：逐条 await 现有类型态 pipeline（`Resolve→Render→Deliver→StoreCommand`），**串行** → 同会话保序。
- **effects 在 actor 内跑**：job 末尾执行 `PostPipelineEffectsHandler`（notify/diagnostics）。ChatActor 是"该会话的串行工作单元"，effects 在 job 内执行天然让它们也按会话有序（会话 actor 干完它会话的全部活）。执行点在 ChatActor 内（不在 app facade），故 dispatch 可以 **enqueue 后立即返回、不 await 结果** → 跨会话并发由池天然提供。
- **监督**：§7（panic 重启、idle TTL 回收、有界 mailbox）。

`DeliveryLaneKey`（`Remote{remote_chat_id}` / `Telegram{chat_id,topic_id}`）继续作为池 key，两个方向共用同一全局池——保证 `remote_to_telegram` 普通消息与 `remote_to_telegram_event` 撤回事件落同一个 `Remote{remote_chat_id}` actor，撤回仍排在前序消息 mapping 落库之后。

### 4.4 Router（每来源·有序）

把 demux 出来的原始事件解析成会话 key 并投递到 ChatActor 池。**单独成段的原因**：key 解析要 await DB（`source_lane_key`：确保 `remote_chat` 存在、拿 `remote_chat_id`），**不能放进 ConnectionActor 的 demux 循环**（解析期间无法 demux 响应）。Router 是独立任务，吸收这次 DB await。

- 每来源**单任务、有序**消费 → 同来源内 key 路由有序 → 同会话入队有序。
- key 解析快（本地 SQLite 带索引 upsert，无 socket 往返），不构成瓶颈；慢的 pipeline 在 ChatActor 并发跑。
- `get_or_spawn(key)`：命中取 handle，否则向 Supervisor 申请新建 ChatActor。

### 4.5 Telegram demux（`GrammersTelegramUpdatePump`）

Telegram 侧的 demux 即 `GrammersTelegramUpdatePump::run_until_shutdown`（`grammers.rs`）：循环 `UpdateStream.next()` → 映射为输入 → 经 `dispatch_telegram_input`（`app/runtime.rs`）**非阻塞**入队到共享 lane 池，使各会话 pipeline 并发推进。grammers 的 `Client` 自带 MTProto 多路复用，故 Telegram **不存在 C1 死锁**——这里的并发来自"映射后立即非阻塞 dispatch、不在 pump 上 await pipeline"。control 输入不进 ChatActor，也**不在泵上内联执行**（`/emoji purge-all`、`/refresh` 是分钟级 RPC 循环，内联会冻结全部 Telegram 入站）：dispatch 把它入队到一条惰性建立的**串行控制 lane**（单消费者 FIFO，全体 BridgeApp clone 共享），由该 lane 逐条交给 `TelegramControlDispatcher` 执行——控制间相对顺序与旧内联路径一致，慢控制只延后后续控制、不影响消息流。callback-query 的 ack 经 `CallbackAckScheduler::schedule`（**同步 fn**，内部 spawn 到 `BackgroundTasks`）在泵上调度——同步签名使「demux 内联 await ack」在类型上不可写（§6.1）。

### 4.6 RuntimeSupervisor

替换 `main.rs` 的 `broadcast::channel(1)` + `tokio::select!`：持有 `CancellationToken` + `TaskTracker`；spawn/跟踪所有 actor；shutdown 时 `token.cancel()` → 各 actor 在 select 分支收尾 → `tracker.wait().await` 排空。**修掉 `select!` 丢分支 bug**（现状任一分支先完成会取消另一分支，可能漏跑 `sync_update_state` 或切断 axum drain）。

## 5. 端到端消息流

### 5.1 OneBot 入站（媒体，C1 场景）
```text
ConnectionActor demux 到 event → event_tx.try_send → 立即回去读下一帧
Router 解析 remote_chat_id → ChatActor(Remote{id}).mailbox.send(Inbound)
ChatActor: Resolve → Enrich(get_image) ── call ──▶ ConnectionActor.mailbox ──┐
                                                                             ▼
ConnectionActor 读到该 echo 的 Response → pending.resolve → call 返回 bytes  ← 循环空闲，及时 demux ✓
ChatActor: Render → Deliver(Telegram) → Store → effects → 完成
```
不同 `remote_chat` 落不同 ChatActor → 并发；会话 A 等 `get_image` 时会话 B 照常推进。

### 5.2 Telegram 入站
```text
Telegram demux (pump.next()) → control? → 串行控制 lane（单消费者 FIFO）→ TelegramControlDispatcher（不进池）
                              → message → Router(tg_chat/topic) → ChatActor(Telegram{...})
ChatActor: Resolve(路由到 endpoint) → MediaEnrich(grammers 下载) → Render(OneBot) → Deliver(call) → Store → effects
```

### 5.3 OneBot 出站（`telegram_to_remote` 的 Deliver）
```text
ChatActor.job → OneBotSender(=EndpointRegistry).resolve(endpoint) → ConnectionHandle
   → ConnectionHandle.call(SendMsg)：把 Call{wire, reply oneshot} 发到 ConnectionActor.mailbox（可阻塞=出站背压）
   → ConnectionActor 取 Call：pending.register + writer_tx.try_send
   → await reply（由 ConnectionActor 读循环收到响应时 resolve）
```
**出站经 ConnectionActor mailbox**（不直接碰 pending）→ pending 由单一任务独占 → 无锁（§6.2）。

## 6. 并发不变式、背压与失效

### 6.1 核心不变式：demux 循环永不阻塞在下游 hand-off 上

> **actor 模型不会自动消除死锁**：A 等 B 的回复、B 又（经背压）等 A，照样死锁。本设计靠下面这条结构性不变式保证无死锁：
>
> **ConnectionActor / Telegram demux 的 demux 循环，对响应一律就地 resolve（O(1)、无 await）；对事件只 `try_send`、对出站写只 `try_send`，绝不 `await` 一个可能回头依赖自己的有界发送。**

唯一的真实死锁环是：`ChatActor 等 call 回复 → 读循环阻塞在满的 event_tx → Router 阻塞在满的 ChatActor mailbox → ChatActor 等那个 call 回复`。`try_send`（满则丢，不 await）从结构上切断它。**这条不变式与"出站走不走 mailbox"无关**——出站走 mailbox 是为了 pending 无锁（§6.2），不是为了防环。

> **澄清（on-loop 事件 normalize 的刻意取舍）**：上面"对响应一律就地 resolve（O(1)、无 await）"只针对**响应**——pending 表按 echo 唤醒，确为 O(1) 且**不在 demux 上解码 base64**（`get_image` 等响应里的大块 base64 由 lane job 内的调用方解码）。**事件**则在 demux 上多做一步：typed 反序列化 + `normalize_event`（含内联 `base64://` 解码）后才 `try_send` 给 Router。这是一段**有界的 on-loop CPU**：其大小上界来自入站 `WS_MAX_MESSAGE_BYTES`/`WS_MAX_FRAME_BYTES`（base64 decode 的输入不超过单条 message）。**注意**：`transcode::decode_image_within_limits` 的像素/RGBA 预算只约束随后"把字节当作图片解码"的步骤，**不**约束 normalizer 当场做的 base64 decode 本身，也**不**适用于任意 file/video 字节——base64 decode 的内存上界仅来自入站 message 上限。这段处理**是 CPU、不是 await，绝不成环**，故不违反本不变式。把事件 normalize/base64 移出 demux 属**可选优化**，当前**刻意不做**：① 收益有限——单连接上事件与响应字节共用一条 TCP 流、一个读游标，大事件的 head-of-line 本就是协议物理约束（§6.5），移走 CPU 也消不掉读序列化；② 入站事件实践中以 `url` 引用媒体而非内联 base64，大事件罕见；③ 而代价是重构 §6.1 这条最关键、被对抗性审查过的路径（改 `event_tx` 载荷类型 + 把 normalizer 移到 Router）。真要无损低延迟见 §6.5 的双物理连接扩展点；降低入站上限则会误伤合法的大 `get_image` 响应，故亦不采用。**扩展点**：若日后实测大 base64 入站事件并不罕见、这段应用层附加 HOL 成为瓶颈，可把事件 normalize/base64 下沉到 Router 以消除之。

### 6.2 为什么 pending 无需锁
pending 的 register 端（出站 `call`）与 resolve 端（读到响应）若分属不同任务 ⇒ 共享 ⇒ 必须 `Mutex`（现状 `endpoint.rs` 即如此）。本设计让出站 `call` **经 mailbox** 交给 ConnectionActor，于是 register 与 resolve 都在**同一个 actor 任务**内顺序发生 → pending 是该 actor 的独占状态 → **无锁**。代价：`writer_tx` 满时该 call 快速失败——但 per-connection writer 只在 socket 写不动（连接濒死）时才满，此时快速失败反而正确。出站 call 的资源预算（bytes/slots）、被放弃 call 的 cancelled pending 回收，以及 writer 代际 fence，见 **§6.6**。

> 仍有两张 **read-mostly 查找表**保持并发 map：`endpoint→ConnectionHandle`（EndpointRegistry）、`laneKey→ChatActor handle`（池索引）。这是 idiomatic 的只读查找，不是 actor 要消灭的那种蔓延的可变共享。不过度宣称"全无锁"。

### 6.3 背压：阻塞式背压在 demux 之外到处都有

```text
socket ─①try_send─▶ event_tx(有界) ─②try_send─▶ lane.mailbox(有界) ─③job 内 await─▶ pipeline / 出站 mailbox ─▶ 下游
```
**双阀门设计**：入站链路上有**两个独立的非阻塞丢弃阀门**，都是 `try_send`、满则**丢弃 + diagnostics**，绝不 await——这是无死锁的结构性保证（避免任何 await 把 demux 拖回 §6.1 的环）：
- **① demux 处 `event_tx.try_send`**：**仅当 Router 自身慢**（如 `source_lane_key` 的 DB upsert 慢）才填满。
- **② Router→lane `try_send`**：**source lane 饱和时就地在此丢**（`LaneFull`）。**lane 饱和不回填 `event_tx`**——两阀门相互独立。

- **真正的阻塞式背压**只在 lane job 内的出站 ③（ChatActor 阻塞在满的 ConnectionActor mailbox）。它跑在 lane job 任务、**不是 demux 循环**，阻塞它不成环。
- 末端丢弃**不是常态**：正常 burst 被各级 bounded buffer + 出站背压吸收；只有全链路持续饱和才触发两阀门丢弃。
- **丢弃的 diagnostics**：两个非阻塞丢弃点都计入 server 级的 `OverloadCounters`（`adapters/onebot/overload.rs`，经 `OneBotAxumState` 以 `Arc` 共享给每条连接的 event forwarder + Router），区分 `event_channel_saturated` / `event_channel_closed`（①）与 ② 的两类原因——`router_lane_saturated`（lane 邮箱满 = 容量背压）与 `router_dispatch_error`（store/resolve 等真实失败）；二者由 `BridgeTransportApp::classify_onebot_dispatch_drop` 按 `DeliveryLaneError::LaneFull` 区分（不混为一类）。每次丢弃的 `log::warn!` 带上对应计数器的运行总数并注明原因，并提供 `snapshot()` 经只读 `/status` HTTP 端点以 JSON 暴露——让运维能扫描生产过载、把常态背压与持续的静默失败区分开。
- **事件路径的无损背压在单连接上根本做不到**：事件与响应字节交织在一条 TCP 流、共用一个读游标，慢读事件必同时饿死响应（head-of-line）。这是协议物理约束，不是设计取舍。真要无损见 §6.5。
- 可选细化：① 用 `send_timeout(小值)` 代替纯 `try_send`，短暂阻塞吸收突发、超时才丢；响应 demux 延迟被限制在该小值内（远小于 call 超时）。
- **出站侧的资源背压（§6.6）**：每个 endpoint 另有跨代际共享的 `bytes`（**下载前端到端 resident reservation**，由 pipeline 在 lane job 任务上、下载前 acquire——非 demux）与 `slots`（in-flight call 数）两道预算，约束并发出站的 raw 媒体常驻字节与调用数量。详见 §6.6。

### 6.4 失效语义：断开 ≠ 饱和

下游**断开是快速失败**（不堆积、不触发 §6.3 的末端丢弃）；只有下游**活着但持续慢 + 高入站**才会走到末端丢弃。OneBot 连接断开 → ConnectionActor teardown：`endpoint.close()` 把**所有 pending 立即以 `Closed` 失败**（不等 30s）、从 registry 注销、WriterActor 停止。各场景：

| 场景 | 行为 | 堆积/丢弃 |
|---|---|---|
| remote→tg，在途 `get_image` 时对端断开 | pending 立即 `Closed` → enrich 快速失败 → 消息带 **fallback 文本**照常桥到 Telegram | 否 |
| tg→remote，发送前对端已离线 | `EndpointRegistry.resolve`→None → 立即 **`DeliveryFailed`**（确未送达）→ Telegram 原消息回"对端离线" | 否 |
| tg→remote，发送中对端断开 | pending 立即 `Closed { frame_handed_off: true }` → 写出去了但不知结果 = **`DeliveryUnknown`**（H3）→ diagnostics，**不重发** | 否 |
| 已在 pipeline 的在途事件 | 跑完（出站 Telegram 不受 OneBot 断开影响；回程 enrich 快速失败→降级） | 否 |
| 重连 | 新 ConnectionActor 覆盖 registry handle；旧连接 stale 帧被拒；ChatActor 全局、不随连接生灭、靠 idle-TTL 回收 | 无 churn |

**关键**：断开 → ChatActor job 秒失败 → mailbox 不堆 → 不触发饱和。用户/管理员收到明确失败 diagnostics 或 Telegram 回执，消息不凭空消失。H3 在此关键：发送中断开必须报 `DeliveryUnknown` 而非误导用户重发。

**实现**（`adapters/onebot/sender.rs`）：`OneBotActionSender` 按失败相位把 `EndpointClientError` 映射为 `DeliveryFailed` 还是 `DeliveryUnknown`——发送前拒绝（`Serialize`/`Send`）、远端显式拒绝（`Api`）、以及帧从未交给 writer 的 `Closed { frame_handed_off: false }`（队列满/writer 已死/teardown 时仍在邮箱）→ **`DeliveryFailed`**（确未送达）；已交给 writer 之后的 `Timeout`/`ResponseChannelClosed`/`Closed { frame_handed_off: true }` → **`DeliveryUnknown`**（不能断言未送达，禁止盲目重发）。

### 6.5 无损事件背压的唯一正解：两条物理连接（扩展点，暂不做）
要让"慢读事件流"不饿死响应流，唯一办法是**两个读游标 = 两条物理 TCP 流**。OneBot v11 标准支持把反向 WS 拆成 `/api` 与 `/event`（靠 `X-Self-ID` 关联同一 endpoint）。代价：双握手 + endpoint 关联复杂度。**当前用单 universal 连接 + 两虚拟通道**（清晰、够用，末端丢弃符合 no-outbox），把"升级到两物理连接"作为 ConnectionActor 边界后的扩展点——真有持续过载需无损时再上。

### 6.6 出站资源预算与 pending 回收

每个 endpoint 在 registry 持有一组**跨重连代际共享**的资源预算 `EndpointBudgets{bytes, slots}`（`endpoint.rs`），以 endpoint 身份为键、以 **weak handle** 存于 registry map（`connection.rs`）：有存活 holder（当前/旧代际 client 或在途 call）时 `budgets_for` upgrade 复用同一池，全部 drop 后条目 dangling、下次 mint 时 prune——故一个 flapping 连接无法 mint 新池绕过上限，map 也不会被轮换身份（如伪造 `X-Self-ID`）撑爆。

- **bytes 预算（下限 `ONEBOT_ENDPOINT_BYTE_BUDGET` = 256 MiB，抬出站帧时为 `max(256 MiB, 2 × 单笔常驻)`）= 下载前端到端 resident reservation**：由 **pipeline**（`telegram_to_remote` 的 `ResidentReservation`）在 **enrich/下载之前**预留、贯穿 enrich→render→deliver，约束 **raw 媒体字节 + base64** 跨 lane 的常驻。机制 **reserve-then-true-up**：
  - **baseline（下载前，gate）**：已知 size 媒体按精确 size 预留；**未知 size 媒体（sticker、部分 photo）按 enricher 的 `inline_media_download_cap()`（= `max_download_bytes`）预留**——故**所有**内联媒体都在下载前对 endpoint budget gate。预留是**阻塞**的（`GrowMode::Block`），这就是把 raw 字节按 endpoint 而非 lane 数约束的闸门；`max_concurrent_downloads` 限流器现位于此闸门**下游**。
  - **true-up（下载后）**：按实际 `Bytes` 把保守的未知 size over-reservation **shrink**（`OwnedSemaphorePermit::split` 归还池子，tiny sticker 不再整 job 占着 cap）。enricher 把转码**最终输出**也 cap 在同一 `max_download_bytes`：GIF 走 `read_to_cap` 流式收集 ffmpeg（独立子进程）stdout，PNG 走 `CappedWriter`——项目持有的输出 buffer 永不增长超过 cap。**注意**：这约束的是会进入 render/deliver 的**最终输出**（over-cap 即拒、降级回未转码源），而非 PNG 编码的全过程 resident——`png` crate 会先在内部 `Vec` materialize 完整压缩 IDAT 再写到 `CappedWriter`，那块内部压缩 buffer 与 decode 出的 RGBA 位图一样，是受 decode 预算约束的 per-lane 瞬态（见诚实残留），不受 `max_download_bytes` 约束。因为最终输出 ≤ cap，未知 size 媒体的 enriched 产物永不超过 baseline——true-up 只在**已知 size hint 少报实际下载量**时才需要 grow；此时 bytes 已 resident，故该 grow 是**best-effort 非阻塞**（`GrowMode::BestEffort`，`try_acquire`，拿不到就接受有界瞬时超额，绝不在产物已 resident 后再等预算——budget 是近似背压、非硬上限）。
  - render 改 `mem::take` 不再 clone raw，故 raw+base64 即主常驻峰值；`sender.rs` 不再单独取 byte permit（避免与 pipeline 预留双计/自死锁）。
  - **超大消息（baseline > capacity）**：远高于 64 MiB wire-frame cap、本就 undeliverable，**下载前**即拒、不 acquire/不下载；并经正常 effects 路径作为 **`DeliveryFailed` diagnostic**（回 Telegram 源消息可见失败）暴露，而非静默 pipeline error。
  - **诚实残留**：转码时 download bytes 与**最终输出** bytes 同时 resident（每 lane 一次、各 ≤ `max_download_bytes`、单次转码内，最终输出由上述 write 边界 cap 约束）。PNG 路径还有两块**不受 `max_download_bytes` 约束、只由 decode 预算（`MAX_DECODE_RGBA_BYTES` = 128 MiB）/ 输入规模间接约束**的 per-lane 瞬态：① decode 出的 **RGBA 中间位图**（解码→重编码必然 resident，上界 = decode 预算 128 MiB，是 PNG 路径峰值的主项；小贴纸则很小）；② `png` crate 在写出前于内部 `Vec` materialize 的**完整压缩 IDAT**（上界 ≈ 位图规模，故同受 decode 预算间接约束）。故不能声称 PNG 编码全过程 resident ≤ `max_download_bytes`，能保证的是 over-cap 产物不进 render/deliver。GIF 路径无此问题：ffmpeg 在独立子进程编码，我方仅 `read_to_cap` 收集其 stdout，故我方进程内的收集输出确受 cap 约束。再加 call() 内 request+wire 的瞬时双 base64，以上同属 endpoint byte budget 之外、各自有界的瞬态；已知 size hint 少报触发的 best-effort grow 会瞬时超额预算 delta（Telegram size 实务上精确，故近乎不触发）。跨下载持有预留本就是预期背压，单条 hung download 由 `[telegram.media].download_timeout_secs`（默认 45s，单次下载的整段 wall-clock deadline，配置后按 ≥1s 收底）兜底。
- **slots 预算（`ONEBOT_ENDPOINT_MAX_IN_FLIGHT_CALLS` = 256）**：`OneBotEndpointClient::call()` 顶部按同一 absolute deadline 取 1 槽、RAII 持到 call 结束——**覆盖所有 call 路径**（不止 `send_msg`），bytes 预算限不住的"并发调用数量"由此独立约束。overload（槽满）= 在自身 timeout 内失败为 **definite 非投递**。
- **pending 回收**：caller 放弃 call（timeout / 外部 drop）时 `CancelOnDrop` 置共享 cancel flag 并 best-effort `try_send(Cancel)`；slot permit 随 future drop **立即** RAII 释放，故**资源**回收不依赖 Cancel 送达。若 `Cancel` 因 mailbox 满丢失，ConnectionActor 用 **time-gated、活动驱动的 prune** 回收残留 pending 表项：每个 continuing demux 迭代后调用 `prune_pending_if_due`（时间门 `PENDING_PRUNE_INTERVAL` = 5s），由**循环自身活动**驱动，**不**依赖 biased-last 的 `prune_tick` select 臂（后者仅作 idle 唤醒，会被持续 ready 的 command/inbound 饿死）。故 cancelled pending 在一个 interval 内必被回收，**与负载无关**。
- **writer 代际 fence**：`run_ws_writer` 两层 `biased select!`——dequeue 与 send 都与 retire 竞争；retire 后绝不**开始**写被取代的旧 socket，仅已越过提交点的 mid-send 收尾（→ `DeliveryUnknown`）。

## 7. 监督与生命周期

- **ChatActor（`delivery/lane.rs`）**：每会话 key 一个 worker。`DeliveryLaneManager` 持有**自己的** `TaskTracker`（**不**并入 `RuntimeSupervisor` 的 tracker），由运行时拥有者在 `supervisor.shutdown()` 之后**显式** `lanes.shutdown()` + 有界 `lanes.drain()` 排空在途 job（见 `main.rs`，§4.6：HTTP/pump 先停止入队，再排空 lane）。两者只共享同一关停语义、tracker 各自独立——嵌入式/测试入口（`bootstrap_bridge_server` 返回的 `BridgeServerParts`）须自行保证这一 drain 顺序。
  - **有界 mailbox**：`mpsc::channel(256)` + `try_send`，满则 `LaneFull` 丢弃（§6.3）。
  - **panic 用 `catch_unwind` 就地存活**：job 结果丢失 → `ResultDropped`，lane 不被毒化且仍可被 idle 回收——避免"worker 死后该 key 再不被 enqueue → 闭合条目永久残留"的泄漏（而非"杀 worker + 下次 `is_closed` 重建"）。
  - **idle-TTL 自回收**（默认 300s）：`timeout(idle_ttl, recv())` 超时 → `evict_if_idle` 在锁内以 `strong_count == 1`（无在途 sender clone）`&& capacity == max_capacity`（buffer 空）确认真正空闲再 `lanes.remove`；"回收 vs 复用"竞态的输家在 `sender_for` 见 entry 已删则新建 worker，**不丢 job**。`shutdown()` 在同一把锁内设标志后清空、`sender_for` 锁内重查标志，杜绝 enqueue-vs-shutdown 把已清条目复活。
- **ConnectionActor/WriterActor**：随连接生灭；断开 → teardown → `EndpointRegistry` 注销 → drain pending（`EndpointClosed`）→ 发 disconnected 管理提醒（沿用现 `OneBotLifecycleNotifySink`，仅当前注册者触发，重连覆盖的旧连接不重复报）。
- **shutdown**：`CancellationToken.cancel()` → 各 actor select 分支收尾 → `TaskTracker.wait()`。HTTP server、后台刷新经 `RuntimeSupervisor` 统一收口；delivery lanes 由拥有者在其后**单独** drain；grammers 的 `SenderPoolRunner` 不在 supervisor 名下——它由 grammers 自行驱动，`main.rs` 在 lane drain **之后**手动 `runner.shutdown().await`（发送路径要用到它，必须最后停）。整体取代 `main.rs` 旧的 select! 拼装。

## 8. 后台任务

后台刷新 `EndpointProfileRefreshConnectHook`（`effects.rs`）与 `SpawnRemotePeerRefreshTrigger`（`refresh.rs`）是 fire-and-forget 的幂等刷新，**不强约束为串行 actor**——保持 spawn 语义、仅纳入监督树。

机制：叶子模块 `background.rs` 的 `BackgroundTasks`（`CancellationToken` + `TaskTracker`，`Clone + Default`，`app`/`services` 皆可依赖、无分层倒置）。`spawn()` 把任务纳入 tracker 并与关停 token `biased` 竞速：正常完成**不触发**关停（区别于 `supervise()` 的 `drop_guard`——后台刷新每次连接/enrich 都会完成，不能因此关停全局），关停时在途刷新在下个 await 点被**丢弃**、不拖住 drain（刷新逐语句借还单连接、无事务，半途丢弃留下幂等可重跑的部分状态）。`RuntimeSupervisor::background_tasks()` 返回共享其 token+tracker 的句柄，故 `supervisor.shutdown()` 一并 drain。两处刷新经 `with_background_tasks()` 注入；ConnectionActor teardown 的 disconnect 通知、connect 通知的 Telegram 往返也经此 spawn 离开 demux 任务（§4.1/§6.1）。

## 9. 概念角色 ↔ 真实符号

本文用 ConnectionActor / Router / ChatActor / WriterActor 等概念角色名描述拓扑；下表给出它们与代码里真实符号的对应，以及各纯逻辑抽象保持 plain async 的边界。

| 概念角色 | 真实符号 | 说明 |
|---|---|---|
| 类型态 pipeline | `PipelineMessage<Stage>`、`ResolveOutcome`、`PipelineEffects`、`StoreCommand`/`NotifyCommand` | 在 ChatActor job 内被直接 await，编译期阶段安全完整保留 |
| 纯逻辑层 | `SqliteStore`、`RoutingService`、各 `TelegramSender`/`OneBotSender`/renderer | plain async，不 actor 化 |
| ChatActor 池 | `delivery/lane.rs::DeliveryLaneManager`（受监督、有界 mailbox、idle 可回收、effects 入 job） | 每会话 key 一个 worker，对外 key 不变 |
| ConnectionActor | `axum.rs` 每连接读循环 + `OneBotEndpointCore`（帧解析/echo）+ 独占 `PendingCalls`（无锁） | demux 与处理解耦、出站走 mailbox（两虚拟通道，§4.1） |
| 入站编排 | `app::transport::OneBotPayloadIngress`（`dispatch_text` 非阻塞 dispatch）+ 每连接 `spawn_onebot_inbound_router` | 读循环只分类帧，Router 解析 lane key 后非阻塞入池 |
| effects 执行点 | `PostPipelineEffectsHandler` 在 ChatActor job 末尾运行 | 类型/职责不变，执行位置在会话 actor 内（§4.3） |
| Telegram demux | `GrammersTelegramUpdatePump::run_until_shutdown` + `dispatch_telegram_input`（非阻塞入池） | 映射 update 后立即非阻塞 dispatch，跨会话并发（§4.5） |
| EndpointRegistry | `OneBotEndpointRegistry`（read-mostly 并发 map） | 由 Supervisor 在 connect/disconnect 更新 |
| RuntimeSupervisor | `CancellationToken` + `TaskTracker`（`tokio-util`） | 统一优雅关停（§7） |

`architecture.md` 的 `app::transport` 与"顺序与慢任务"两节引用本文为并发基座权威描述。

## 10. 落地状态

§1–9 描述的拓扑与不变式就是线上运行的并发基座；真相来源以代码为准。

## 11. 测试策略

- **C1 死锁回归**：fake sink 模拟"事件触发 pipeline 的 API 调用 → 超时前喂入对应 echo 响应 → 断言调用成功返回"，并断言**两个不同会话能并发推进**（A 阻塞在未回的 call 时 B 仍完成）。
- **保序**：同会话连发多条 + reply/recall，断言按序、mapping 先于 recall 落库。
- **失效语义**（§6.4）：断开时在途 call 立即 `Closed`、发送前离线 `DeliveryFailed`、发送中断开 `DeliveryUnknown`。
- **背压/溢出**：ChatActor 故意慢 → 断言背压传播、`event_tx` 满时丢弃 + diagnostics、demux 不阻塞（响应仍及时 resolve）。
- **监督**：ChatActor panic 后 `catch_unwind` 就地存活、idle 回收、shutdown drain。
- **端到端**：真实 axum WebSocket + tungstenite 客户端套件（`adapters/onebot/ws_integration_tests.rs`）覆盖三臂装配本体——入站事件 read-loop→app、出站 call→响应 demux（§6.1）、shutdown 关连接（§4.6）。
- 全量回归既有 lib 测试。

## 12. 关键设计决策与常量

1. **依赖 `tokio-util`** 的 CancellationToken/TaskTracker 作手写 actor 的生命周期骨架（§4.6/§7/§8），不引入 actor 框架。
2. **末端丢弃策略**（§6.3）：纯 `try_send` 丢弃 + diagnostics（`send_timeout` 平滑为可选细化）。
3. **mailbox 容量与 idle TTL**：`event_tx` 1024、lane mailbox 256、ConnectionActor mailbox 256、writer 256；ChatActor idle-TTL 默认 300s。OneBot 出站根量是 `ONEBOT_MAX_WIRE_FRAME_BYTES`（64 MiB 序列化帧）；内联原文 cap 与 `[telegram.media].max_download_bytes` 默认值由它推导（`(64 MiB − 64 KiB) × 3/4` ≈ 48 MiB）。
4. **单 universal 连接 + 两虚拟通道**（§6.5）：两物理连接作为扩展点保留，未实现。
5. **pending 无锁化**（§6.2）：出站 call 经 mailbox 交给单一 ConnectionActor 任务独占 pending 表，彻底无锁。
6. **出站资源预算与 pending 回收（§6.6）**：每 endpoint 跨代际 weak-shared `EndpointBudgets{bytes, slots}`。`bytes` = **下载前端到端 resident reservation**——由 pipeline 的 `ResidentReservation` 在 enrich/下载前以 reserve-then-true-up 预留、贯穿 download→deliver，约束 raw 媒体字节+base64 跨 lane 常驻：**已知 size 精确预留、未知 size 按 `inline_media_download_cap()` 预留**，故所有内联媒体下载前即 gate（限流器在 gate 下游）；转码输出也 cap 在同一下载预算，故 true-up 通常只 shrink（`GrowMode::Block` 用于 baseline、`GrowMode::BestEffort` 用于下载后 top-up），grow 仅在已知 size hint 少报时发生且为 best-effort 非阻塞。超大消息（baseline > capacity）下载前即拒、经 effects 作为 `DeliveryFailed` diagnostic 暴露（非静默 pipeline error）。sender 不再单独取 byte permit。`slots` 覆盖所有 `call()` 路径（锁序无死锁）。被放弃 call 的 cancelled pending 由**活动驱动的 time-gated prune** 回收（每个 continuing demux 迭代触发，不依赖会被饿死的 `prune_tick` select 臂）；writer 两层 `select!` 把 dequeue 与 send 都与 retire 竞争。诚实残留见 §6.6（转码瞬态、size-hint 少报的 best-effort grow 瞬时超额）。
