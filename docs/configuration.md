# 配置文件

本文描述 TelePorter 的启动配置文件形状。真实入口默认读取工作目录下的 `config.toml`；也可以把配置路径作为第一个命令行参数传入。配置文件只负责表达启动参数；真正的正确性校验集中在配置装载阶段——`BridgeConfigDocument::into_loaded_config()` 在解析后统一调用各段校验（`validate_store_config` / `validate_http_config` / `validate_telegram_client_config` / `validate_transcode_cache_config` 等，见 `src/app/config*.rs`），任何一条不满足都会让启动失败。

## TOML 示例

```toml
[store]
database_url = "sqlite://teleporter.db"
# 可选，默认 1。SQLite 只允许单个写者，但 WAL 下读可并发；>1 让消息 resolve（读）能与批量刷新（写）
# 并行，消除重启后的 resolve 排队。写仍串行在单写者上，故提高该值时请同步调大 busy_timeout_secs。
max_connections = 1
# 可选，默认 5。写锁获取的重试窗口；超时则写以 SQLITE_BUSY 失败。max_connections > 1 时建议调大，
# 让并发写者在启动写风暴下等待而非报错。
busy_timeout_secs = 5
# 可选，默认 true
create_if_missing = true
# 可选。文件库默认 WAL + synchronous=NORMAL（仅在 checkpoint 时 fsync，而非每次提交），这是 WAL 的
# 安全搭配，可把批量花名册写入移出消息关键路径。内存库默认不覆盖 journal mode。
# 可用值参考 SQLite journal_mode，也支持 "default"/"none" 表示不设置。
journal_mode = "wal"

[runtime]
# 可选。message_mapping（回复映射表）按年龄保留的天数；配置后必须大于 0。
# 默认不裁剪（不配置该项时表保持只增不删的历史行为）。
# 配置后后台任务每 ~6 小时（启动约 1 分钟后先跑一次）删除 created_at 早于保留期的映射行。
# 注意：裁剪后超过保留期的旧消息将无法再作为回复映射解析（回复会退化为不带 reply 的普通消息）。
message_mapping_retention_days = 90

[http]
bind_addr = "127.0.0.1:8080"

[http.onebot]
# 可选。配置后 OneBot 反向 WebSocket 必须带 Authorization: Bearer <token>。
bearer_token = "change-me"
# 可选，默认 30
call_timeout_secs = 30
# 可选，默认 64 MiB。出站（Telegram→OneBot）序列化 JSON 帧上限（含 inline base64）。
# Telegram 下载默认 = (本值 − 64 KiB) × 3/4。必须 ≥ 65540。
# 必须 ≥ 65540，且单笔原文+base64 须能放入 u32（约 2.2 GiB 帧）。
# 常驻池随本值放大：max(256 MiB, 2 × (原文+base64))。
# outbound_max_wire_frame_bytes = 67108864
# 可选。入站 OneBot WS 单条消息/单帧的字节上限。约束读循环缓冲的单帧——含 `base64://` 内联媒体
# （如无 CDN url 的微信视频）——超限的入站消息在协议层被拒。默认 64 MiB 消息 / 16 MiB 帧。调大只是让
# 更大的入站帧能被「收下」（从而降级为占位、而非拆掉连接），代价是单连接入站内存更高；要真正「投递」
# 更大的媒体还需调大下面的 media_max_download_bytes。两者都必须 > 0，且帧上限不得超过消息上限。
# 帧上限还决定 get_* API 路径媒体的声明尺寸预检上限（clamp 到 ws_max_frame_bytes*3/4，见
# media_max_download_bytes 注释）。
# 注意：帧上限是按「单帧」生效——若对端把大媒体作为单帧发来，需把 ws_max_frame_bytes 设成和
# ws_max_message_bytes 一样大（如都设 268435456 = 256 MiB）。
# ws_max_message_bytes = 67108864
# ws_max_frame_bytes = 16777216
# 可选。入站（remote -> Telegram）OneBot 媒体下载的「解码后」字节上限（get_image/get_file/get_record/CDN url）。
# 默认 64 MiB；必须 > 0。这才是真正决定能投递多大媒体的上限——调大 WS 上限只让帧被收下，调大这个才能下载+投递
# （并受 Telegram 自身上传上限约束）。是 [telegram.media].max_download_bytes 的入站对应项。
# 注意：对 get_* API 路径（平台缓存文件），声明尺寸预检自动把上限 clamp 到 min(本值, ws_max_frame_bytes*3/4)
# ——该路径的 base64 响应以单个入站 WS 帧到达，帧上限才是真正的约束（默认配置下有效上限 12 MiB），命中时
# 消息降级为占位符，诊断消息会指出该上限由 WS 帧限制约束。CDN/http url 路径不经 WS，只受本值约束。要桥接
# 更大的 API 路径媒体，须把 ws_max_frame_bytes/ws_max_message_bytes 与本值一起调大。预检无法预知对端会
# 返回 base64 还是 url：开了 enableLocalFile2Url（NapCat 返回 url）的部署上，声明尺寸介于两上限之间的
# API 路径媒体同样被拦为占位符（守 WS 连接优先）。
# media_max_download_bytes = 67108864
# 可选，默认 60；必须 > 0。media-not-ready 重试环的总等待预算（秒）：get_* 返回视频缩略图、QQ 视频结构
# 残缺（MP4 容器判定，声明尺寸对转码变体不可信）、或 File/非 BMFF 视频短于声明尺寸（NapCat 仍在从腾讯
# 服务器缓存）时，按 1.5/3/5/8/12s 爬坡、之后 12s 平推的退避重询，直到累计等待将超出该预算（最后一跳
# 不越预算；预算小于首跳即零重试）。按 chat 串行投递 lane 的最坏停顿上界理解：字节数连续 4 跳不涨
# （对端传输疑似已失败）会提前放弃，只有仍在增长的传输才会等满预算——调大它只会在真正有进展的媒体上多等。
# media_not_ready_max_wait_secs = 60

[telegram.client]
# Telegram 管理员用户 ID；只有这个用户的 Telegram 消息、命令、callback 会进入桥接。
admin_id = 123456789
# Telegram application API ID / hash，来自 my.telegram.org。
api_id = 12345
api_hash = "change-me"
# bot token，用于 MTProto bot sign in。
bot_token = "123456:change-me"
# 可选。用于过滤 /command@BotName，也可作为 custom emoji set name 的默认 bot_username。
bot_username = "teleporter_bot"
# 可选，默认 "bot.session"。grammers session SQLite 文件。
session_path = "bot.session"
# 可选，默认 true。是否消费离线期间积压的 Telegram updates。
# false 表示每次重启永久跳过停机窗口内的 Telegram 消息。重放对消息是幂等的（store 按
# message mapping 去重；若启用 [runtime].message_mapping_retention_days，超过保留期的
# 重放会失去去重——仅在恢复极旧 bot.session 备份时可能触及）；运行中每 ~30s 持久化一次
# update state，因此即使被 SIGKILL，重放窗口也只有最后几十秒（窗口内的 /command 会重新
# 执行一次）。
catch_up = true
# 可选，默认 100。grammers update buffer 上限；必须大于 0。
update_queue_limit = 100

[telegram.management]
chat_id = -1001234567890
# 可选。管理会话在 forum topic 内时使用。
topic_id = 1

[telegram.media]
# 可选，默认 4。Telegram 媒体下载最大并发数；用于 Telegram -> OneBot 时把媒体转成 base64。
max_concurrent_downloads = 4
# 可选，默认 50。每次启动 Telegram 媒体下载前等待的毫秒数；0 表示不做启动间隔限制。
request_interval_millis = 50
# 可选，默认 ≈48 MiB（50282496）。单个 Telegram 媒体下载允许缓冲进内存的最大字节数，
# 流式下载时强制；超过即快速失败。必须大于 0。
# 默认值由出站帧上限 ONEBOT_MAX_WIRE_FRAME_BYTES = 64 MiB 推导：
# 内联原文 cap = (64 MiB − 64 KiB JSON 余量) × 3/4，使 base64 后仍装进一帧。
# 可调低；调高超过该 cap 会在启动期失败（MediaDownloadCapExceedsInlineRaw），
# 因为更大的文件无法内联到 OneBot。常驻池 = max(256 MiB, 2 × (cap+base64(cap)))：
# size-unknown 媒体按 cap+base64(cap) 预留，超过预算会 MediaDownloadCapExceedsResidentBudget。
max_download_bytes = 50282496
# 可选，默认 45（秒），配置后按 ≥1s 收底。单个 Telegram 媒体下载的整段 wall-clock 超时；
# 一个卡死的下载会阻塞同 chat 后续消息直到超时，该值决定队头阻塞的上限。
download_timeout_secs = 45
# 可选，默认 256。动画表情（webm/tgs）渲染成 GIF 时的最大边长（像素）。
sticker_gif_max_side = 256
# 可选，默认 15。该动画表情 GIF 的帧率（fps）。
sticker_gif_fps = 15

[refresh]
# 可选，默认 500。endpoint 连上后最多刷新多少个带 avatar_url 的远端身份头像 hash。
avatar_limit = 500
# 可选，默认 4。头像下载最大并发数。
avatar_max_concurrent_downloads = 4
# 可选，默认 100。每启动一个新的头像下载任务前等待的毫秒数；0 表示不做启动间隔限制。
avatar_request_interval_millis = 100
# 可选，默认 5242880。单个头像响应最大 bytes。
avatar_max_bytes = 5242880
# 可选，默认 true。拒绝解析到 loopback/私有/link-local/云元数据地址的头像 URL（SSRF 防护）。
# 仅当 OneBot/头像服务器位于私有 LAN 时才设为 false。
avatar_block_private_hosts = true
# 可选。SSRF 防护的加性 CIDR 白名单：命中这些网段的地址即使落在被封锁的私有/保留网段也放行
# （例如路由器 fake-ip 段 198.18.0.0/15）。同时作用于头像与 OneBot 媒体下载；
# avatar_block_private_hosts = false 时忽略。每项必须是带前缀的 CIDR；格式错误或裸 IP 启动即失败。
# 注意：SSRF 防护的 HTTP 请求（头像/OneBot 媒体下载）不走 HTTP_PROXY/HTTPS_PROXY/ALL_PROXY
# 环境代理、始终直连——经代理时主机名由代理解析，DNS 层私网筛查会整个失效。
ssrf_allowed_cidrs = ["198.18.0.0/15"]
# 可选，默认 360（= 6 小时）。endpoint 周期性全量刷新的间隔（分钟）；0 关闭周期刷新，
# 但每次连上 endpoint 的 per-connect 刷新仍会运行。
refresh_interval_minutes = 360
# 可选，默认 1 小时。同一群组消息触发的群资料查询之间的最小间隔（分钟）；0 关闭该节流。
chat_lookup_throttle_minutes = 60
# 可选，默认 15。每次连上 endpoint 后，per-connect 刷新的启动延迟（秒）：让追赶积压的消息先用满资源
# 排空，再跑批量花名册+头像刷新（否则会争抢单 SQLite 写者、抬高重启后首批消息延迟）。0 表示连上即刷新
# （旧行为）。不影响上面的周期性全量刷新。
startup_refresh_delay_seconds = 15

[refresh.custom_emoji]
# 可选，默认 false。启用后 endpoint 资料刷新会在头像 hash 刷新后继续刷新 Telegram custom emoji。
enabled = false
# 可选。不配置时回退到 [telegram.client].bot_username，再不配则启动期用已连接 bot 的 get_me 自动解析。
# 用于生成 sticker set short name，例如 teleporter_ce_0_by_<bot_username>。
bot_username = "teleporter_bot"
# enabled = true 时必填。总 slot 数；每 200 个 slot 对应一个 Telegram custom emoji set。
total_slots = 1000
# 可选，默认 500。每次 endpoint 刷新最多检查多少个已有头像 hash 的远端身份。
limit = 500
# 可选，默认 🙂。Telegram 创建 custom emoji sticker 时需要一个关联 emoji。
sticker_emoji = "🙂"
# 可选。Telegram sticker set 标题前缀；不配置时使用 adapter 默认值。
set_title_prefix = "TelePorter Custom Emoji"

# 注意：远端 sender 规则（rename / collapse / filter）已不再用 config 配置——`[[rules.remote_sender]]`
# 段落连同 [rules] 表已移除。规则改为运行时通过 Telegram `/rule` 命令管理、存 DB，改动免重启即时生效。
# 顶层配置启用了 deny_unknown_fields：旧 config 里若仍留着 [rules]/[[rules.remote_sender]] 会在启动时
# 解析失败——升级前先用 `/rule` 把规则迁进 DB，并删掉该段。详见 docs/rule-command.md。

[transcode_cache]
# 可选，默认 true。表情/贴纸转码结果的内容寻址磁盘缓存（同一表情反复出现时把重复转码变成一次文件读）。
enabled = true
# 可选，默认 "transcode-cache"（相对工作目录）。请放在持久卷上，否则重新部署后缓存全部失效。
dir = "transcode-cache"
# 可选，默认 8 MiB（8388608）。单个输出超过该值时照常投递但不写入缓存（一次性的巨型 GIF 不应挤占预算）。
single_entry_max_bytes = 8388608
# 可选，默认 2 GiB（2147483648）。缓存目录总预算，进程内周期清扫按 mtime 最旧优先裁回到该值；
# 0 = 不设上限（不启动清扫循环）。
max_bytes = 2147483648
# 可选，默认 900（15 分钟）。清扫周期（秒）。
sweep_interval_secs = 900
# 注意：[transcode_cache] 是后加的表，与 [telemetry] 同类——旧镜像因 deny_unknown_fields 不认识该表，
# 务必先升级镜像、再下发带该表的配置（回滚同理）。

[telemetry]
# 可选，默认 false。开启后为每条消息记录分阶段处理耗时（log 形式的 StageTimer，不是 tracing crate）。
trace_timing = false
# 可选。仅当某条消息端到端耗时 ≥ 该毫秒数时才输出 timing 行（slow-only）；不配置则
# trace_timing 开启时每条消息都输出。
trace_timing_slow_ms = 800
# 注意：[telemetry] 是后加的表。把含 [telemetry] 的配置喂给不认识该表的旧镜像会因
# deny_unknown_fields 在启动时直接报错——务必先升级镜像、再启用该表（回滚同理）。

[logging]
# 可选，默认 "info"
level = "info"
# 可选，默认 true
stdout = true

[logging.file]
# 可选，默认 false
enabled = false
# 可选，默认 "logs"
directory = "logs"
# 可选，默认 "daily"。可用 daily / size / size_bytes。
rotation = "daily"
# rotation = "size" 时必填。
# size_bytes = 10485760
# 可选，默认 14
keep_files = 14

[diagnostics]
# 可选，默认 true。写入普通日志，不包含消息正文。
log = true
# 可选，默认 false。启用后通过启动期 effect sink 把 diagnostic 发到 Telegram 管理会话。
telegram_notify = false
```

## 校验原则

影响运行正确性的配置必须启动阶段失败：

* SQLite database URL 不能为空，且必须能被 SQLx SQLite options 解析。
* SQLite max connections、busy timeout 必须大于 0。
* `message_mapping_retention_days` 可选，默认不裁剪；配置后必须大于 0（`0` 启动即失败，"不裁剪"通过不配置表达）。裁剪后超过保留期的旧消息将无法再作为回复映射解析（回复会退化为不带 reply 的普通消息）。
* HTTP bind port 必须显式配置，不能是 `0` 随机端口。
* OneBot bearer token 如果配置了就不能是空白字符串。
* OneBot API call timeout 必须大于 0。
* OneBot WS 大小上限（`ws_max_message_bytes` / `ws_max_frame_bytes`）与媒体下载上限（`media_max_download_bytes`）可选，默认各 64 MiB / 16 MiB / 64 MiB；配置后各自必须大于 0，且帧上限不得超过消息上限（否则该帧永远无法组装）。`media_not_ready_max_wait_secs` 可选，默认 60，配置后必须在 1..=3600 内（预算在启动期展开成退避表，无上限的超大值会让展开本身变成启动卡死，故在装载期拒绝）。**部署顺序告警**：这些是 `[http.onebot]` 下的新键，配置层用 `deny_unknown_fields`——把带这些新键的 config 喂给不认识它们的旧镜像会在启动时解析失败。务必**先升级二进制、再下发带新键的配置**（与 `[telemetry]`/`[rules]` 同类）。
* endpoint 头像刷新 limit、并发数、单头像最大 bytes 必须大于 0；请求启动间隔可以是 `0`。 头像 URL 默认拒绝解析到 loopback/私有/link-local/云元数据地址（`avatar_block_private_hosts` 默认 `true`，SSRF 防护）；仅当头像服务器位于私有 LAN 时才设为 `false`。`refresh_interval_minutes`、`chat_lookup_throttle_minutes` 是不做校验的分钟数旋钮，`0` 表示关闭对应功能；`startup_refresh_delay_seconds` 是不做校验的秒数旋钮，`0` 表示连上即刷新。
* custom emoji 默认关闭；启用后只有总 slot 数（`total_slots`）必填，limit 必须大于 0。`bot_username` 可选（缺省回退 `[telegram.client].bot_username`，再缺省则启动期 `get_me` 自动解析）；`sticker_emoji` 可选（默认 🙂，配置了必须是 emoji、非纯 ASCII）。
* 远端 sender 规则不再走 config 校验——已从配置层移除，改由运行时 `/rule` 命令管理并存 DB（见 docs/rule-command.md）。
* Telegram client 配置必填：admin id 不能是 `0`，api id 必须大于 0，api hash、bot token、session path 不能为空，update queue limit 必须大于 0；bot username 如果配置了，只允许字母、数字和下划线，可带前导 `@`。
* Telegram 媒体下载并发数必须大于 0；请求启动间隔可以是 `0`；`download_timeout_secs` 配置后按 ≥1s 收底（clamp，不报错）。`max_download_bytes` 默认等于 OneBot 出站内联原文 cap（由出站帧推导，默认约 48 MiB）；超过该 cap 启动失败（`MediaDownloadCapExceedsInlineRaw`）。常驻池 = `max(256 MiB, 2 × (cap+base64(cap)))`；size-unknown 媒体按 `cap + base64(cap)` 预留，超过该池启动失败（`MediaDownloadCapExceedsResidentBudget`）。
* `[transcode_cache]` 启用时：`dir` 不能为空白、不能是文件系统根（清扫会遍历其子目录）；`single_entry_max_bytes` 必须大于 0；`max_bytes > 0` 时 `sweep_interval_secs` 必须大于 0，且 `single_entry_max_bytes` 不得超过 `max_bytes`。`max_bytes = 0` 表示不设上限、不启动清扫。
* Telegram 管理会话必填；管理 chat id 不能是 `0`，topic id 如果配置了必须大于 0。
* 日志必须至少启用 stdout 或 file 之一；按大小滚动时 size 必须大于 0。
* diagnostics 默认写日志，不默认发 Telegram 管理提醒。可以同时启用二者。

真实启动入口使用 `telegram_effect_sinks_from_config(...)` 从 `LoadedBridgeConfig` 生成 notify/diagnostic sinks，确保 `[diagnostics]` 的开关和 `telegram.management` 里的管理会话使用同一份已校验配置。

测试可以绕过配置文件层，直接构造 `BridgeServerParts::from_components(...)`，例如使用 `127.0.0.1:0` 绑定随机端口。
