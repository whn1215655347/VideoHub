# VideoHub — Rust 局域网视频库 + Web 播放器

单二进制、无外部运行时依赖（除可选的 ffmpeg 用于封面和元数据探测）的自托管视频播放服务。
部署在测试机 `<server-ip>:8180`，登录后即可播放；视频按「分组」受控可见。

## 账号与权限模型

- **管理员**：`--admin-pass` 密码登录，看全部视频、管理分组 / 用户 / 视频 / 上传 / 扫描，并可在后台看到服务器 CPU / 内存 / 全部磁盘使用量与各分组资源使用量。
- **普通用户**：管理员在后台创建账号并授权分组后才能访问；**未授权的分组及其视频对用户完全不可见**（列表不出现，直链 sneak 访问 stream/thumb/subtitle/progress 一律 404）；只能看到**自己拥有权限的分组**的资源使用情况（看不到服务器 CPU/内存/磁盘和其他分组）。
- **分组授权**（按用户 × 分组，每组一个权限位组合，可授权任意数量分组）：
  - `查看`（1）：看到该分组及其视频，可播放 / 字幕 / 缩略图 / 记忆进度
  - `上传`（2）：可向该分组上传视频（主页顶栏「上传」按钮，仅列出有上传权限的分组）
  - `管理`（4）：可删除该分组内的视频（播放页「删除」按钮）
  - 权限独立：例如只给「上传」不给「查看」→ 能传但看不到该组内容。
- **会话**：登录成功发放随机 token（SQLite `sessions` 表，30 天有效）并写入 HttpOnly Cookie `vh_session`；API 用 `Authorization: Bearer <token>`，媒体元素（video/img/track 无法带请求头）走 Cookie。退出登录 / 删除用户 / 重置密码 / 删除分组授权即时失效。
- **匿名访问**：只返回登录页，所有数据接口 401；`/api/health`、`/api/login`、`/api/admin/login` 公开。

## 功能

- **目录扫描**：递归扫描 `--media` 目录（可多个），只读 `mp4/m4v/mkv/webm/mov/avi/flv/wmv/ts/m2ts/mpg/mpeg/ogv/3gp`；启动时自动扫描，管理员可随时重扫（增量：按 大小+修改时间 判断变化；重扫不丢分组与授权）。
- **流式播放**：自实现 HTTP Range（`206 Partial Content`、后缀 range、越界 `416`），拖动进度条即拖动播放。
- **字幕**：自动发现与视频同名的 `.vtt/.srt/.ass/.ssa` 以及 `.zh.srt`、`.en.srt` 等语言后缀；服务端实时转 WebVTT（SRT 逗号转点、ASS 取 Events/Dialogue 去样式），GBK 自动按 GB18030 解码。
- **缩略图封面**：首次访问 `thumb` 时用 ffmpeg 抽帧（12% 处，失败回退首帧），缓存 `data/thumbs/<id>.jpg`，信号量限并发。
- **播放进度记忆**：按设备（localStorage device id）记录播放位置，卡片显示进度条，再次打开自动续播；接近播完清零。
- **Web 播放器**：深色界面；播放/暂停、进度条（含缓冲显示）、音量、倍速 0.5x–2x、全屏、画中画、字幕选择、上一集/下一集、播完自动下一集、键盘快捷键、错误提示（损坏/不支持格式）、移动端自适应。
- **后台管理**（`#/admin`，仅管理员）：
  - 上传视频：多选 / 拖拽，流式写入媒体目录（multipart，不限大小）；同名自动 `-1/-2` 改名；入库并探测时长分辨率，可归入所选分组。
  - 分组管理：新建 / 重命名 / 删除（删除分组解除归属并清除相关授权，不删文件）。
  - 用户管理：创建用户（ argon2id 密码哈希）、删除用户（授权与会话一并失效）、改密码（旧会话失效）、授权分组（每组勾选 查看/上传/管理，留空即取消授权）。
  - 视频管理（两级视图）：第一级显示**分组卡片**（每组视频数、已用 / 上限与进度条、不足策略，未分组的视频单独显示「未分组」卡片）→ 点击进入分组，只列出该组视频（面包屑可返回分组列表，标题显示组名 / 数量 / 总量 / 上限）。行内操作：**更改分组**（下拉选目标分组或未分组，即时生效，列表与分组计数同步刷新）、**复制到…**（弹窗选择其他分组，复制一份新文件到目标分组，自动同名去重，原视频保留；弹窗实时显示目标组用量与复制后剩余，资源不足时提前标红提示）、删除；保留全选 + 批量设置分组 / 批量删除（仅作用于当前组）。复制会按目标分组上限校验（已用 + 本片 > 上限则拒绝并提示已用/上限/本次，不自动覆盖删除），目标组有扩容存储块时优先落入剩余最大的块目录。
- **界面与交互（UI 2.0）**：统一深色运维看板设计令牌（层级背景 / 细描边 / 强调色高亮 / 焦点环 / 自定义滚动条 / 减弱动效适配）；顶栏含品牌徽标、搜索、排序、图标按钮与用户胶囊（头像首字母 + 退出图标）；登录页改为左右分栏卡片，登录方式用「用户登录 / 管理员登录」分段切换（登出后自动回到用户页签，提交时按钮置忙）；卡片悬停浮起 + 播放提示层；播放页控制条改 SVG 图标（播放/暂停、上/下一集、静音、全屏状态切换），进度条新增已播放高亮层与悬停时间气泡；后台改为**分段标签页**（资源监控 / 运营统计 / 维护任务 / 存储扩容 / 上传视频 / 分组管理 / 用户管理 / 视频管理 / 行为审计 / 站点设置），一次只加载并显示当前面板、仅当前面板参与 10 秒自动刷新；所有弹窗支持 ESC 关闭（覆盖选择弹窗走取消流程清理票据）；移动端顶栏自适应、播放控制条单行排布、表格横向滚动。
- **前端交互逻辑打磨**：① 六个顶层视图（登录 / 列表 / 播放 / 详情 / 消息 / 后台）统一由 `showView()` 互斥切换，杜绝叠层或空白；② 弹窗统一管理 `MODAL_IDS`：ESC、点击遮罩、路由切换（hash 变化）自动关闭（覆盖上传弹窗走 `cancelOverwrite` 清理票据，强制改密弹窗不可关闭）；③ 401 并发去重：多个请求同时过期只触发一次登出/切登录页并 toast「登录已过期」，同时暂停并卸载播放器（避免后台继续出声），重新登录后按地址栏 hash 恢复原页面；④ 播放页标题区新增「详情」按钮直达详情页（剧集与评论入口）；同一视频重复进入时只切回播放器、不重置播放；⑤ 弹幕暂停即时冻结（暂停事件直接切换 `paused` 类，不依赖暂停后不再触发的 timeupdate）；⑥ 评论/弹幕输入框在中文输入法选字回车（`isComposing`）时不误发送；⑦ 复制分享链接 / 令牌 / 密钥：HTTPS 用 Clipboard API，明文 HTTP 自动退回隐藏 textarea + `execCommand('copy')`；⑧ 进入后台时 `refreshAdmin` 统一在视频列表加载后按当前标签页加载一次数据（`showAdminTab(t,{noLoad:true})` 避免重复请求 /api/resources 等）。
- **站点品牌自定义（后台「站点设置」）**：管理员可修改并即时对全站生效——平台名称（1–32 字，顶栏 / 登录页 / 浏览器标题 / favicon 同步）、副标题（≤ 40 字，顶栏标签与登录页）、品牌 LOGO（上传 PNG/JPG/WEBP，按文件内容识别，≤ 1 MB，存于 `data/branding/logo.*`，可一键恢复内置默认；自定义 LOGO 同时用作页面 favicon）、底部备案信息文本 + 可选备案链接（http(s)://，新窗口打开）及底部其他文案；页脚固定在短页底部。公开接口 `GET /api/site` 返回这些信息供登录页渲染（无需登录），所有修改记入行为审计（修改站点设置 / 上传站点LOGO / 重置站点LOGO）。CLI `--name` 仅作为未配置时的初始默认名称。
- **主题外观（后台「站点设置 → 主题外观」）**：管理员可即时切换并全站生效——① 夜间 / 白天模式（白天为浅色令牌体系，`html[data-theme=light]`）；② 主色（5 个预设色点 + 取色器自选 + 一键恢复默认 `#5ec9a6`，前端按主色自动派生 `--accent*` 系列变量并灰度判断 LOGO 字色对比度）；③ 背景主题：无背景 / 内置三张 16:9 图片（星夜极光、水墨松林、晨曦暖光，`include_bytes!` 编进二进制）/ 上传自定义图（PNG/JPG/WEBP，魔数校验，≤3 MB，存 `data/branding/theme_bg.*`）。启用图片背景时页面为固定背景图 + 半透明面板，登录页左栏以该图为主图并叠暗化遮罩；设置页出示内置图与自定义图缩略图。接口：`PUT /api/admin/settings/theme`（`{mode, accent, bg}`，校验 mode∈dark|light、accent 为空或 `#RRGGBB`、bg∈空|builtin:star|builtin:pine|builtin:dawn|custom，选 custom 前必须已上传）、`POST/DELETE /api/admin/settings/theme-bg`（上传/移除自定义背景，上传即切到 custom）；公开 `GET /api/theme/bg?p=star|pine|dawn|custom`（不带 `p` 按当前设置返回，未设置 404）。审计动作：修改主题设置 / 上传主题背景 / 移除主题背景。
- **播放保护（防录屏 / 用户水印，后台「站点设置 → 播放保护」）**：全局两个开关，默认均开启，点选即保存并写入审计（修改播放保护）：
  - **防录屏保护**：① 窗口失焦（blur）或切到后台/其它标签（visibilitychange）时，若视频正在播放则立即暂停并用深色遮蔽层盖住画面（保留已播放状态，未开始播则不弹），需点击「继续播放」或按空格手动恢复，避免无人看守继续录屏；② 禁用画中画（隐藏按钮 + `disablePictureInPicture` + `controlslist`），③ 播放页拦截右键菜单、拖拽保存、Ctrl/⌘+S、Ctrl/⌘+P；④ 水印层与遮蔽层均在 `#video-wrap` 内，全屏时依然生效。
  - **用户水印**：在视频画面上平铺 54 个斜向水印「账号（管理员显示“管理员”）· 站点名 · YYYY-MM-DD HH:mm」，当前账号登录态变化后重绘，打开视频时生成、每 30 秒刷新时间并随机微调偏移（防固定位置被裁掉/规避），不可选中、不挡点击；手机窄屏自动降为 3 列 18 行小字。
  - 说明：浏览器无法阻止操作系统级录屏软件或手机拍屏，以上为浏览器内可行的威慑（失焦暂停+遮蔽、禁画中画/另存）与溯源措施（个人水印）；接口 `PUT /api/admin/settings/protect`（`{anti_record?, watermark?}` 布尔，未传的保持原值，两个都不传 400），`GET /api/site` 返回 `protect:{anti_record,watermark}`。
- **视频下载（管理员 / 已开通下载权限的用户）**：播放页顶部「下载」按钮——管理员始终可见，普通用户需管理员审核开通下载权限后才可见。点击后通过带会话 Cookie 的直链下载原始文件（`GET /api/videos/{id}/download`：管理员，或已开通下载权限且对该视频所属分组有查看权限的普通用户；未登录 401、无下载权限 403、无权查看 404）。响应为 `Content-Disposition: attachment`（ASCII 回退名 + RFC 5987 UTF-8 原名）、`Content-Length` 为真实大小、`Cache-Control: no-store` + `nosniff`，流式返回；每次下载写审计「下载视频」（视频名、相对路径、大小、下载者）。
- **消息系统（顶栏铃铛 → 消息中心 `#/messages`，所有登录用户可用，角标提醒）**：
  - 公告：管理员在消息中心发布 / 删除公告（标题 1–60 字、正文 1–2000 字，保留换行），全站登录用户可见；普通用户有未读角标，打开消息中心自动标记全部已读（`announcement_reads`）。管理员视角每条公告显示「已读 x / 用户总数 y」（消息中心列表与「运营统计 → 公告已读统计」中均可查看已读率与未读数）。
  - 下载权限申请与审核：未开通的普通用户可在消息中心填写说明（≤200 字）申请下载权限（同时只能有一条待审核）；管理员在消息中心看到待审核列表（用户名、时间、说明），可填备注后「同意 / 拒绝」。同意即开通该用户下载权限（`users.can_download=1`，可下载其有权查看的视频）；拒绝不改权限并带备注；审核结果作为一条消息提醒用户（有未读角标，打开消息中心后清除）。管理员也可在「用户管理」中手动开通/撤销下载权限。管理员的角标数字为待审核申请数。
  - 接口：`GET /api/messages`（个人视图 `unread, can_download, pending_request, announcements[{read}], requests[]`；管理员视图额外 `pending_count` 与全部申请）、`POST /api/messages/read`（`{ids?}` 或 `{all:true}` 标记公告已读）、`POST /api/messages/seen`（确认审核结果）、`POST /api/messages/download-request`（`{reason?}`）、`POST /api/admin/announcements`、`DELETE /api/admin/announcements/{id}`、`POST /api/admin/download-requests/{id}/review`（`{approve, note?}`，重复审核 409）、`PUT /api/admin/users/{id}/download`（`{can_download}`）。审计动作：发布公告 / 删除公告 / 申请下载权限 / 审核下载申请 / 修改下载权限。
- **运营统计（后台「运营统计」）**：管理员查看平台运营数据，可切换近 7 / 30 / 90 天，或选「自定义」指定起止日期（YYYY-MM-DD，本地时区，含端点，跨度 1–366 天；日期非法 / 开始晚于结束 / 超跨度时自动回退为按 days 计算）：
  - 指标卡：播放次数（每次从头开始取流计 1 次，含对象存储视频）、观看时长（按日累计每位用户对每个视频的最大观看进度）、完播率（进度 ≥90% 记完成：完播记录数 / 有观看进度的记录数）、活跃用户（有播放行为的账号数）、观看视频数。
  - 异常提醒（近 24 小时，独立于所选区间，显示在页面顶部）：登录失败 ≥5 次、触发登录锁定 ≥1 次标为「提醒」，删除视频 ≥3 个标为「提示」；每条附「查看审计」按钮，点击跳到「行为审计」并自动按该动作筛选。
  - 播放趋势按日柱状图（柱高 = 当日播放次数，悬停显示当日播放次数 / 活跃用户 / 观看时长，下方显示区间日期）；分组播放分布（各分组播放次数与占比进度条）；热门视频 Top 10（播放次数、观看人数、观看时长、完播率）；活跃用户 Top 10（角色、播放次数、观看时长、最近播放时间）；公告已读统计（标题、发布时间、已读人数 / 用户总数、已读率进度条与未读数）。
  - 导出 CSV：顶部「导出 CSV」按当前区间与所选内容导出（每日趋势 / 热门视频 / 活跃用户 / 分组分布 / 公告已读），UTF-8 BOM、字段加引号转义并防公式注入。
  - 数据来源：`play_events`（播放事件，与「播放视频」审计同时于每次从头取流写入）与 `watch_stats`（按 日 × 用户 × 视频 聚合最大观看进度、视频时长、完播标记，进度上报时写入）。接口 `GET /api/admin/stats?days=7` 或 `?from=YYYY-MM-DD&to=YYYY-MM-DD`（仅管理员；普通用户 403），返回 `{days, custom, range:{from,to}, totals, daily[], top_videos[], top_users[], groups[], announcements[], warnings[]}`。
- **账号禁用与在线会话管理（后台「用户管理」）**：
  - 每个用户行新增「禁用 / 启用」与「强制下线」：禁用后该用户无法登录（密码正确也返回 403「账号已被禁用」并记审计「登录失败」），其全部会话立即吊销（会话校验每次检查 `users.disabled`），可随时重新启用；「强制下线」只吊销该用户全部登录会话，不改变授权。
  - 「用户管理 → 在线会话」列出当前有效会话（管理员与普通用户，含用户、角色、登录时间、到期时间；会话标识仅显示令牌前 12 位，不返回完整令牌），每行可「强制下线」单个会话；`GET /api/admin/users` 返回每位用户的 `disabled`。
  - 接口：`PUT /api/admin/users/{id}/disabled {disabled}`、`DELETE /api/admin/users/{id}/sessions`、`GET /api/admin/sessions`、`DELETE /api/admin/sessions/{id}`（按标识前缀吊销；非法 400、不存在 404）。审计：禁用用户 / 启用用户 / 强制下线。
- **回收站（防误删，后台「维护任务 → 回收站」）**：
  - 删除视频改为软删除：视频整行快照写入 `recycle_bin`，本地文件移到 `data/recycle/<视频id>.<ext>`，并从 `videos` 表移除（字幕 / 进度 / 收藏同时移出活动库；缩略图、清晰度版本、海报暂留以便恢复；对象存储视频无本地文件也可恢复）。
  - 回收站列出标题 / 相对路径 / 所属分组 / 大小 / 删除者 / 删除时间 / 文件是否缺失；「恢复」把文件移回原路径并还原完整 videos 行与元数据（若视频已重新入库、原位置已有同名文件或回收站文件丢失返回 409）；「彻底删除」删除回收站文件、缩略图、清晰度版本、海报与字幕/进度/收藏残留。超过保留天数（默认 30 天）由自动清理或手动清理彻底删除。
  - 接口：`DELETE /api/videos/{id}` 返回 `{ok, recycled:true, recycle_id}`（审计「删除视频」详情注明移入回收站）、`GET /api/admin/recycle`、`POST /api/admin/recycle/{id}/restore`、`DELETE /api/admin/recycle/{id}`；审计：从回收站恢复 / 彻底删除视频。
- **备份与恢复（后台「维护任务 → 备份与恢复」）**：
  - 备份内容：SQLite 在线一致性快照（`VACUUM INTO`）+ `manifest.json`（版本 / 时间 / 视频 / 用户 / 分组数量）+ `branding/`（品牌 LOGO 与主题背景）+ `posters/`，用系统 `tar` 打包为 `data/backups/backup-YYYYMMDD-HHMMSS.tar.gz`（**不含视频文件**）。支持「立即备份」、下载、恢复、删除；每次创建后按 `task_backup_keep`（1–50，默认 7）自动删除超出份数的最旧备份。
  - 恢复流程：解压到临时目录 → `PRAGMA integrity_check` 校验并对旧备份自动迁移 schema → 当前库另存为 `data/videohub.db.bak`（供回滚）→ 关闭旧连接、替换数据库并重新打开 → 覆盖品牌与海报文件 → 清空登录限速 / 验证码 / 上传票据 → 写审计「恢复备份」。**恢复后会话以备份内为准，需要重新登录**（页面自动回到登录页）；非法文件名 400、备份不存在 404、校验/解压失败 500（原库不被替换）。
  - 接口：`GET/POST /api/admin/backups`、`GET/DELETE /api/admin/backups/{name}`、`POST /api/admin/backups/{name}/restore`；审计：创建备份 / 删除备份 / 恢复备份。
- **异常提醒推送（Webhook，站点设置 → 异常提醒推送）**：
  - 可配置开关、方式（企业微信机器人 / 钉钉机器人 / 飞书机器人 / 通用 JSON Webhook）、Webhook 地址、推送事件（登录失败 / 登录锁定 / 删除视频，可多选）。后台每 30 秒检查一次近 24 小时审计，阈值与运营统计一致（登录失败 ≥5 次、登录锁定 ≥1 次、删除视频 ≥3 个），同一事件 6 小时内最多推送一次（`notify_sent_<事件>` 记录上次发送时间）。
  - 消息格式：企业微信 / 钉钉 `{msgtype:"text", text:{content:"【VideoHub 异常提醒】…"}}`、飞书 `{msg_type:"text", content:{text:"…"}}`、通用 `{event, title, text, time}`；用系统 `curl` POST 发送（8 秒超时，HTTP 2xx 视为成功）。页面内「运营统计 → 异常提醒」不受推送失败影响。
  - 接口：`GET/PUT /api/admin/settings/notify`（`{enabled, kind, url, events}`；启用时需 http(s):// 地址且 ≤500 字符）、`POST /api/admin/settings/notify/test`（按已保存配置发测试通知 → `{ok, message}`）；审计：修改通知设置 / 测试通知推送。
- **定时任务（后台「维护任务 → 定时任务」）**：
  - 三个独立开关的周期任务（间隔 1–168 小时，默认均关闭）：自动重扫媒体库（默认 24h）、自动备份（默认 24h、保留 N 份）、自动清理（默认 24h：回收站保留 30 天、审计日志保留 0 天=不清理）。后台调度器每 30 秒检查是否到期（启用且从未运行或 `last_at + 间隔 ≤ 当前`），每个任务显示上次运行时间与结果，可「立即运行」。
  - 自动清理内容：回收站超期条目彻底删除、孤儿缩略图与清晰度目录（现有视频与回收站内的保留）、30 天过期会话、超过 `audit_keep_days` 的审计日志、遗留超过 1 小时的备份/恢复临时目录。运行均写审计（手动为 admin，自动为 system 角色）。
  - 接口：`GET/PUT /api/admin/tasks`、`POST /api/admin/tasks/run {task: "scan"|"backup"|"cleanup"}`；设置键 `task_*`。
- **分享链接（管理员，视频管理 → 行内「分享」）**：
  - 可为任意本地视频创建免登录分享链接：`/s/<24 位十六进制>`，可设有效期（1 天 / 7 天 / 30 天 / 永久）、访问密码（可选，≥4 字符，argon2 存储）与是否允许下载原文件；对象存储（S3）视频不支持分享。分享记录显示状态（有效 / 已过期 / 已撤销）、有效期、访问次数与最近访问时间，可复制链接或「撤销」（撤销 / 过期后立即失效）。
  - 访问：公开分享页 `GET /s/{id}`（独立深色播放页，无需登录；有密码的分享先输入密码）；`POST /api/share/{id}/auth {password}` 校验密码并返回无状态访问凭据 `k`（`SHA-256(share_secret:分享id:密码哈希)`，服务重启不失效；错误密码复用登录限速：同分享 5 次 / 同 IP 20 次）；`GET /api/share/{id}` 返回标题 / 是否需要密码 / 是否允许下载 / 到期时间 / 站点名；`GET /api/share/{id}/stream?k=` 支持 Range 取流，从头取流时访问次数 +1 并写审计「分享访问」（角色 share）；`GET /api/share/{id}/download?k=` 仅在允许下载时返回原文件附件并写审计「分享下载」。分享失效返回 410，需密码未提供 / 密码错误 403。
  - 管理接口：`POST /api/admin/videos/{id}/share {expires_days?, password?, allow_download?}`、`GET /api/admin/shares?video_id=`、`DELETE /api/admin/shares/{id}`；审计：创建分享链接 / 撤销分享链接 / 分享访问 / 分享下载。
- **剧集 / 合集与详情页**：
  - 视频新增元数据字段：系列（≤80 字，同系列自动聚合）、季（1–999）、集（1–999）、导演（≤120 字）、演员（逗号 / 全角逗号分隔，最多 30 人）、评分（0–10，保留 1 位小数）；在「视频管理 → 行内『信息』」编辑，`PUT /api/admin/videos/{id}/meta` 新字段未传则保持原值、传 0/空清除；`GET /api/videos` 每条返回 `series/season/episode/director/actors/rating`。
  - 详情页（列表卡片「详情」按钮 / `#/d/<id>`）：海报、评分、年份 / 分辨率 / 时长 / 大小、系列与季集、导演、演员、标签、简介；「播放」与「收藏」按钮；存在同系列其他视频时显示「同系列剧集」（按季、集排序、当前集高亮，点击直接播放）；播放页标题区显示 `系列 S1E1` 标签；列表搜索扩展到系列 / 导演 / 演员。
- **转码编码器（站点设置 → 转码与播放）**：启动时探测 ffmpeg 支持的 H.264 编码器（libx264 / NVENC / QSV）；可选「自动（优先硬编）」「软件 libx264」「NVIDIA NVENC」「Intel QSV」；`PUT /api/admin/settings/transcode {encoder?|auto_variants?}`（`GET /api/admin/settings` 返回 `transcode:{auto_variants, encoder, effective_encoder, available_encoders, encoder_options}`）。自动模式在检测到的编码器里优先 nvenc → qsv → libx264；**硬编运行期失败（无 GPU / 驱动缺失）自动回退 libx264 重试一次**，进度上报 / 取消 / 串行队列 / 清理流程不变。
- **Prometheus 指标（`GET /metrics`，仅管理员 Bearer）**：`text/plain; version=0.0.4`，含 `videohub_up`、`videohub_videos_total`、`videohub_users_total`、`videohub_sessions_total`、`videohub_shares_active`、`videohub_recycle_items`、`videohub_backups_total`、`videohub_storage_library_bytes`、`videohub_plays_total`、`videohub_plays_24h`、`videohub_audit_logs_total`、`videohub_variants{status="ready|generating|error"}`、`videohub_download_requests_pending`、`videohub_build_info{version}`；未登录 401、普通用户 403。
- **容器化部署**：`Dockerfile`（多阶段：`rust:1-bookworm` 构建 → `debian:bookworm-slim` 运行，安装 ffmpeg / curl / tar / tzdata，暴露 8180 / 8443，卷 `/data` `/media`，管理员密码用环境变量 `VIDEOHUB_ADMIN_PASS`）、`docker-compose.yml`（`docker compose up -d --build`；卷 `./data:/data`、`./media:/media`；默认 `--https-port 8443`，自签证书写入 `/data/tls`）与 `.dockerignore`（排除 data / media / storage / target / .git 等）。构建机无法直连 crates.io 时加 `--build-arg CARGO_MIRROR=sparse+https://mirrors.ustc.edu.cn/crates.io-index/`（Dockerfile 会把镜像源写入构建容器的 cargo 配置）。
- **API 令牌（后台「维护任务 → API 令牌」）**：管理员为脚本 / 监控创建 `vh_<hex>` 令牌（名称 ≤40 字，完整值仅创建时显示一次，数据库只存 SHA-256 哈希，列表只显示前缀）；请求头 `Authorization: Bearer <令牌>` 即以管理员身份调用全部管理接口（含 `/metrics`），最近使用时间自动更新（60 秒节流），可随时撤销（立即 401）。接口：`GET/POST /api/admin/tokens`、`DELETE /api/admin/tokens/{id}`；审计：创建API令牌 / 撤销API令牌。
- **管理员 TOTP 二次验证（站点设置 → 管理员二次验证）**：启用后管理员登录除密码 + 图形验证码外，还需输入验证器 App（Google Authenticator / Microsoft Authenticator 等）的 6 位动态码（RFC 6238：SHA-1 / 30 秒 / 6 位，原生实现 HMAC-SHA1 与 Base32，无新依赖）。`POST /api/admin/2fa/setup` 生成 20 字节随机密钥（Base32，返回 `secret` 与 `otpauth://` URI，仅未启用时可读）；`POST /api/admin/2fa/enable {code}` 校验当前窗口动态码后启用（记录 `admin_totp_last_step`，同一动态码用过即失效，防重放）；登录 `POST /api/admin/login` 增加可选 `otp` 字段，缺失或错误返回 401「需要二次验证码 / 二次验证码错误或已失效」并计入登录限速；`POST /api/admin/2fa/disable {code}` 关闭并清除密钥；`GET /api/admin/2fa` 返回 `{enabled, secret(仅未启用且已生成时)}`；公开 `GET /api/site` 返回 `admin_2fa` 布尔供登录页显示动态码输入框。审计：重置二次验证密钥 / 启用二次验证 / 关闭二次验证。
- **片库查重（后台「视频管理 → 查重」）**：`GET /api/admin/duplicates` 返回疑似重复分组 `{groups:[{reason, videos:[{id,title,rel,size,duration,group_id,group_name,remote}]}], total_groups, total_videos}`——① 同大小（字节完全一致）；② 标题相同（忽略符号与大小写，长度 ≥2 字）；同一组视频不重复入列；仅检测展示，不自动删除。
- **字幕上传 / 删除（后台「视频管理 → 行内『字幕』」）**：管理员为本地视频上传外挂字幕（.srt / .vtt / .ass / .ssa，≤2 MB，UTF-8 或 GB18030 自动解码，语言代码 1–12 位字母数字如 zh / en / ja / zh-Hant，显示名可选 ≤40 字）→ 保存为视频同目录侧车文件 `<片名>.<lang>.<ext>`（同名语言已存在返回 409，不覆盖原字幕），重建该视频 `subtitles` 表并立刻可在播放页字幕下拉选择；重新扫描后仍有效；对象存储视频不支持。删除仅允许视频同目录的侧车字幕文件。接口：`POST /api/admin/videos/{id}/subtitle`（multipart：`file` / `lang` / `label`）、`DELETE /api/admin/videos/{id}/subtitle/{idx}`；审计：上传字幕 / 删除字幕。
- **进度条悬停预览帧（播放页）**：进度条悬停时除时间气泡外显示该时间点画面缩略图（宽 320px），`GET /api/videos/{id}/thumb?at=<秒>` 由 ffmpeg 按需抽帧并缓存到 `data/thumbs/preview/<视频id>/<整秒>.jpg`，重复访问直接命中缓存；`at` 越界按视频时长截断、非法值按 0 处理；自动清理会删除不存在视频（含回收站内保留）的预览目录。对象存储视频不支持预览帧。
- **评论（详情页底部）**：登录用户可在视频详情页发表评论（1–500 字，纯文本保留换行），按时间倒序显示昵称 / 时间 / 内容；本人可删除自己的评论，管理员可删除任意评论；需对该视频所属分组有查看权限。接口：`GET/POST /api/videos/{id}/comments`、`DELETE /api/videos/{id}/comments/{cid}`（普通用户删他人 403）；审计：删除评论。
- **弹幕（播放页覆盖层）**：登录用户在播放页「发弹幕」按当前播放进度发送 1–80 字弹幕（`ts` 秒）；视频播放到对应时间点时弹幕从右向左滚动（5 条轨道、按文本长度定时长、暂停时同步暂停、拖动进度后重新计时），「弹幕」开关本机记忆（localStorage `vh_dm`）。接口：`GET/POST /api/videos/{id}/danmaku`（`{ts, text}`，按 ts 排序最多 2000 条）、`DELETE /api/videos/{id}/danmaku/{did}`（本人或管理员）；审计：删除弹幕。
- **播放带宽限速（站点设置 → 播放带宽限速）**：全局令牌桶限制所有登录播放流与分享链接播放流的总带宽（KB/s，0=不限，上限 1048576 KB/s；突发额度 = 0.5 秒 × 速率），超出后自动按需等待；不影响下载原始文件、缩略图、静态文件与转码。接口：`GET/PUT /api/admin/settings/playback {rate_limit_kbps}`（`GET /api/admin/settings` 也返回 `playback`）；审计：修改播放限制。
- **PWA（离线应用壳）**：`GET /manifest.webmanifest`（名称取当前站点名、standalone、主题色 `#0a0e13`、192/512 图标）、`GET /sw.js`（`videohub-shell-v1` 仅预缓存 `/`、manifest 与图标；导航请求网络优先并回退缓存首页，`/api/`、`/s/` 与视频流始终走网络）、`GET /icons/icon-192.png`、`/icons/icon-512.png`（内嵌 PNG）；首页 `<link rel="manifest">` / `theme-color` / apple-touch-icon，HTTPS（或 localhost / 被标记为可信的源）下自动注册 Service Worker；CSP 增加 `worker-src 'self'; manifest-src 'self'`。
- **LDAP 目录登录（站点设置 → LDAP 目录登录）**：启用后，普通用户登录时在本地密码校验失败（或本地无此账号）时按 DN 模板（默认 `uid={username},{base}`，含 RFC 4514 常见字符转义）对 LDAP 服务器做简单绑定（极简原生 BER 客户端，经 `TcpStream` 5 秒超时，无新依赖）；绑定成功且本地无账号时自动建号（本地密码为随机不可猜哈希，**授权仍需管理员分配** → 新账号默认看不到任何视频）；管理员登录与本地用户登录逻辑不变。接口：`GET/PUT /api/admin/settings/ldap {enabled, server, base, dn_template}`、`POST /api/admin/settings/ldap/test {username?, password?}`（两者都填执行真实绑定校验，否则只测 TCP 连通）→ `{ok, message}`；审计：修改LDAP设置 / 测试LDAP连接。
- **清晰度（分辨率）选择 / 转码与播放**：
  - 转码队列：所有清晰度转码进入全局串行队列（同一时间只跑 1 个 ffmpeg 任务，避免并发打满 CPU）；ffmpeg 用 `-progress pipe:1` 上报进度（`video_variants.progress` 0–100）；任务可取消（行内「取消生成」或删除版本即置取消标志并 kill ffmpeg、清理临时文件与目录）；libx264 veryfast crf24 + AAC 128k + faststart，保持比例宽高取偶数，存放 `data/variants/<视频id>/<短边>P.mp4`；按短边定义 1080P/720P/480P/360P，降档仅生成比源明显更低的档位（q + 60 ≤ 源短边）。
  - 生成方式：① 行内「生成清晰度」弹窗勾选档位（仅列可降档档位，已存在的禁用）；`POST /api/admin/videos/{id}/variants {qualities:[480,…]}`（非法档位 400 并提示可用档位；已就绪/进行中不重复入队返回 `already`）；② 行内「兼容MP4」/ `{compat:true}`：把原画转成 H.264+AAC 的 MP4 放入同一版本体系（`quality`=源短边，下拉显示「原画 MP4（兼容）」），用于浏览器不能解码的容器/编码（AVI/MPG/部分 MKV 等；仅传 compat 默认只生成兼容版，另传 qualities 可同时降档）；③ 视频管理顶部「批量生成清晰度」/ `POST /api/admin/videos/variants-all`：为尚无任何版本且有可降档目标的本地视频入队（界面实时显示剩余版本数与平均进度）；④ 站点设置「转码与播放 → 自动转码新视频」开关（`auto_variants`，默认关）：开启后每次扫描/上传入库（probed=1、有宽高、尚无任何版本）自动入队降档。行内显示「清晰度生成中 XX% / 480P / 兼容MP4 / 失败」与生成/兼容MP4/取消/删除按钮。
  - 播放页：控制条清晰度下拉（「原画 720P / 原画 MP4（兼容） / 480P / 360P」，仅列已就绪版本），切换保持进度并续播，选择记本机（`vh_quality`）；**原画无法解码时（error）自动切换到「原画 MP4（兼容）」并重试**，无兼容版则提示可在视频管理生成；切换版本加载失败自动回退原画/兼容版；`GET /api/videos/{id}/stream?q=480`（Range；未就绪 404；需可查看）。`GET /api/videos` 的 `variants` 含 `progress`。审计：生成清晰度版本（含自动转码）、删除清晰度版本、批量生成清晰度、修改转码设置。
- **密码策略（按用户配置，后台「用户管理 → 密码策略」）**：
  - 管理员可为每个用户单独设置：最小长度 6–64（默认 8）、必须包含 大写/小写/数字/符号（默认仅要求数字）、有效期 0–3650 天（默认 0 = 永不过期）；密码始终不能与用户名相同。策略立即生效：管理员重置该用户密码、用户自行修改密码时按该用户策略校验并提示具体不合格项；新建用户的初始密码按默认策略（≥8 位含数字）校验；`PUT /api/admin/users/{id}/password-policy`、`GET /api/admin/users` 返回每个用户的 `policy` 与 `password_expired`，用户管理列表每行显示策略摘要与「已过期」标记，修改写审计「修改密码策略」。
  - 用户自助改密：普通用户顶栏钥匙图标「修改密码」→ 弹窗（当前密码/新密码/确认），弹窗内实时显示该用户的密码要求；`PUT /api/me/password {old_password,new_password}`，成功后密码哈希与 `pass_changed_at` 更新，**其他设备的旧会话失效、当前会话保留**，写审计「修改密码」（role=user）。管理员密码由服务器环境变量管理，不能在网页修改（400）。
  - 密码有效期：从上次改密/重置时间（`users.pass_changed_at`）起超过 `expire_days` → 登录仍成功但返回 `password_expired:true`；前端弹**不可关闭的强制改密弹窗**（不能点 × / ESC）；服务端 `auth_any` 对过期用户只放行 `PUT /api/me/password` 与 `POST /api/logout`（其余接口 403「密码已过期，请先修改密码」）；改密后立即恢复。登录响应还包含 `password_policy`（该用户策略，供弹窗显示要求）。
- **登录图形验证码（防爆破 / 防机器人）**：用户登录与管理员登录均必须填写 4 位图形验证码；`GET /api/captcha` 返回一次性挑战 `{id, image(data:image/png;base64), expires_in}`（服务端无第三方依赖自绘 PNG：随机颜色 5×7 点阵数字 + 位置抖动 + 浅灰干扰线/噪点；3 分钟有效、`Cache-Control: no-store`）；验证码无论对错一次即作废（防重放），登录失败后前端自动换图并清空输入，点击图片可手动换一张；与登录限速叠加（第 5 次错密码仍 429，锁定期内即使不带验证码也直接 429）。登录页支持回车提交（用户名→密码→验证码均可回车）与自动聚焦；`POST /api/login` 与 `POST /api/admin/login` 增加 `captcha_id` / `captcha_code` 字段。
- **外部存储接入（文件存储 / 对象存储，后台「存储管理 → 外部存储接入」）**：
  - 文件存储（`kind=fs`）：把服务器上已挂载的 NFS / SMB / 本地目录填绝对路径接入（目录必须存在）→ 扫描时递归纳入媒体库（rel 前缀 `src-<id>/`），直接播放/生成清晰度/复制/下载等与本地视频能力一致；可测试连接（目录可访问、直接含视频数）。支持监控目录外部变更：重新扫描自动增删。
  - 对象存储（`kind=s3`，S3 兼容：MinIO / 阿里云 OSS / 腾讯云 COS 等）：填 `endpoint / region(默认 us-east-1) / bucket / access_key / secret_key / prefix(可选)`；调用系统 `curl --aws-sigv4` 签名（无需新依赖，需 curl ≥ 7.75）：测试连接（列出对象）、扫描入库（按 prefix 列出视频对象，rel=`src-<id>/<key>`、path=`s3://<id>/<key>`、跳过 ffmpeg 探测不生成缩略图/时长）、**按需 Range 代理播放**（先 HEAD 预检，再用 curl 流式回传，支持拖动）、下载（管理员或有下载权限的用户，附件形式）；对象存储视频不支持在线转码清晰度与复制到其他分组（接口 400，管理行显示「对象存储」标签）；列对象失败的源在扫描时保留原有入库记录并标记异常；`GET /api/admin/sources` 中 secret_key 脱敏为 `******`。
  - 接入后点「立即扫描并入库」（或顶部「重新扫描」），新视频进入媒体库（未分组，可在视频管理中批量设置分组）；移除存储源仅清理入库记录/缩略图/清晰度缓存，**不删除**文件存储目录或对象存储中的原始文件；每源显示视频数、连接状态（未测试/连接正常/异常）与信息。接口：`GET/POST /api/admin/sources`、`DELETE /api/admin/sources/{id}`、`POST /api/admin/sources/{id}/test`；审计：接入存储源 / 移除存储源；每次播放/下载对象存储视频的审计含「对象存储」字样。
- **媒体管理与发现**：
  - 元数据：管理员在「视频管理 → 分组 → 行内『信息』」编辑标题（1–120 字）、年份（1900–2100，可清空）、标签（逗号/全角逗号分隔，最多 12 个、每个 ≤20 字，自动去重）、简介（≤2000 字）；审计「修改视频信息」。扫描时自动读取同目录同名 `.nfo`（plot / genre / tag / year，genre 按 `/` 拆多值）补全空缺字段，不覆盖手工编辑（标题记 `title_custom`）；接口 `PUT /api/admin/videos/{id}/meta`。
  - 海报：管理员可上传自定义海报（JPG/PNG/WEBP，魔数校验，≤2MB，存 `data/posters/<视频id>.<ext>`，可移除）；扫描时也会自动识别同目录同名图片（`<文件名>.jpg|jpeg|png|webp` 或 `<文件名>-poster.jpg`）。`GET /api/videos/{id}/poster` 按视频查看权限鉴权并带缓存头；卡片、继续观看 shelf 优先用海报，加载失败自动回退缩略图；`GET /api/videos` 每条返回 `description/tags/year/favorite/poster_url/remote`，顶层返回 `tag_cloud`（可见视频的标签及计数，最多 40）。海报写审计「修改视频海报」。
  - 发现与浏览：列表页搜索支持标题 / 文件名 / 目录 / **简介 / 标签 / 年份**；分组 chips 下新增标签云 chips（点选/取消筛选、多选其一）、「★ 收藏」chip；排序新增按年份；卡片显示年份与标签 capsule；**继续观看** shelf 列出有进度的视频（最近播放优先，带进度条，点击直接回到播放页）；网格懒渲染每批 24 个（「加载更多（还有 N 个）」）。
  - 收藏（按用户隔离，管理员以独立身份存于 uid=0）：播放页「☆ 收藏 / ★ 已收藏」按钮，`POST /api/videos/{id}/favorite` 切换并返回 `{favorite}`；列表收藏 chip 筛选、卡片右上角 ★ 标记。
- **在线元数据匹配（TMDB / Bangumi，后台「站点设置 → 在线元数据匹配」）**：
  - 配置：数据源（关闭 / TMDB / Bangumi）、TMDB API Key、Bangumi Access Token（可选）、语言（默认 zh-CN）、HTTP/SOCKS 代理（`http://`、`https://`、`socks5://` 等，留空直连；用于无公网时走云主机中转）、高级可改 API / 图片基址（默认 TMDB / Bangumi 官方地址，可指到中转地址）；`GET/PUT /api/admin/settings/meta`（Key/Token 仅返回是否已设置，不回显明文；选 TMDB 且无 Key 返回 400；审计「修改元数据设置」）、`POST /api/admin/settings/meta/test` 测试连接。
  - 单视频：「视频管理 → 行内『在线匹配』」弹窗——自动从标题/文件名推导片名并提取年份（去掉分辨率/编码/来源/语言等噪声词），可改关键词/年份重新搜索；候选卡片显示海报预览（经 `/api/admin/meta/poster?u=` 后端代理，仅允许 `image.tmdb.org`、`lain.bgm.tv` 及配置基址域名）、标题/原名/年份/简介/类型；点「应用」→ 服务端按候选来源取详情（TMDB `/{movie|tv}/{id}` 或 Bangumi `/v0/subjects/{id}`）并**只填空缺**的简介/标签/年份，无海报时下载存 `data/posters/`（不覆盖手工内容）；审计「在线匹配元数据」。
  - 批量：「视频管理 → 批量在线匹配」对缺少简介/标签/年份或海报的视频逐条按片名搜索，按标题相似度+年份评分自动采用高分候选（≥60：片名完全一致，或片名包含且年份一致），其余跳过；后台任务运行，`GET /api/admin/videos/match-status` 返回 `{running,total,done,matched,skipped,failed,message}`，界面实时显示「批量匹配中 done/total」与完成汇总，审计「批量在线匹配」；全部已完整时直接返回 nothing。
  - 接口：`POST /api/admin/videos/{id}/match/search` `{query?, year?}` → `{source, query, candidates:[{source,id,media_type,title,original_title,year,overview,poster_url,poster_preview}]}`；`POST /api/admin/videos/{id}/match/apply` `{source,id,media_type}` → `{ok, applied:{description,tags,year,poster}}`（来源与当前配置不一致 400）；`POST /api/admin/videos/match-all`；`GET /api/admin/meta/poster?u=`（管理员，域名白名单）。
- 网络实测（测试机环境，通用公网正常）：`api.themoviedb.org`、`api.bgm.tv`、`bgm.tv` 在此网络被 DNS 污染/阻断（解析到 Facebook 段 IP，连接超时）；`image.tmdb.org`（海报 CDN）与 TMDB API 同源备选域名 `https://api.tmdb.org/3` 可直连（实测返回 TMDB 的 `Invalid API key` JSON）。因此 **TMDB 无需反代**：在「高级 → TMDB 基址」填 `https://api.tmdb.org/3`、代理留空、图片基址保持默认即可（需有效 API Key）；Bangumi 或官方 `api.themoviedb.org` 则仍需 HTTP/SOCKS 代理/中转。
- **安全加固（渗透测试中危项修复）**：① 内置 HTTPS（可选 `--https-port`），TLS 链路登录的会话 Cookie 自动追加 `Secure`（还识别回环反代的 `X-Forwarded-Proto: https`）；② 管理密码不再走命令行：systemd 用 `EnvironmentFile=/etc/videohub.env`（0600，`VIDEOHUB_ADMIN_PASS`），支持 `--admin-pass-file`；单元文件 600；③ 启动时自动收紧文件权限：`data/`、`thumbs/`、`branding/`、`tls/`、`storage/` 目录 0700，`videohub.db(-wal/-shm)` 与 TLS 私钥 0600（防本机低权用户读取会话 token/哈希/审计）；④ 登录限速：15 分钟窗口内，管理入口/单账号失败 5 次→锁定 60s 起、每多一次翻倍封顶 900s；同 IP 跨账号 20 次→300s 起；返回 `429 + Retry-After`，锁定期内正确密码同样拒绝，成功登录清零，触发写审计「登录锁定」。渗透报告见 `docs/pentest-2026-12-30.md`；⑤ 安全响应头（全局中间件）：`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: no-referrer`、`Permissions-Policy`（禁用摄像头/麦克风/定位/支付/USB）、`Content-Security-Policy`（default-src 'self'，script/style 允许内联，frame-ancestors 'none'，object-src 'none'），HTTPS 请求额外下发 `Strict-Transport-Security: max-age=31536000`；⑥ CSRF 防护：写操作（POST/PUT/PATCH/DELETE）校验 `Origin` 与 `Host` 同源、`Sec-Fetch-Site` 为 same-origin/none，跨站写请求 403（curl/脚本无这些头时放行）；⑦ `/api/health` 匿名仅返回 `{"status":"ok"}`；⑧ 登录均时：用户名不存在时也对固定 dummy hash 跑一次 argon2，不能按耗时枚举用户名。
- 元数据：扫描后 `ffmpeg -i` 解析时长与分辨率（失败标记 probed=2，不重复探测）。
- **用户行为审计（后台「用户行为审计」区）**：异步落库 `audit_logs`（不阻塞请求），记录时间、用户名、角色、动作、对象、详情、**IP 与 IP 所在地区**。
  - 覆盖动作：登录 / 登录失败（含用户名不存在、密码错误、管理密码错误）/ 登录锁定（失败过多触发限速）/ 退出登录；播放视频（仅从头开始取流时记一条，拖动 Range 不刷屏）；上传视频（成功/失败/待选择覆盖/按策略覆盖数）、确认覆盖上传、取消覆盖上传；删除视频（含无权限被拒）；重新扫描；创建/重命名/删除分组、修改限额与策略、增加资源、批量设置分组、更改视频分组、复制视频到分组、下载视频、修改播放保护、发布公告、删除公告、申请下载权限、审核下载申请、修改下载权限、生成清晰度版本、删除清晰度版本、修改视频信息、修改视频海报、修改元数据设置、在线匹配元数据、批量在线匹配、批量生成清晰度、修改转码设置；创建/删除用户、分配权限、重置密码、修改密码策略、修改密码（用户自助）；分块扩容、回收存储块、移除硬盘、重试挂载、扫描新硬盘；硬盘自动初始化/离线/重新挂载等系统事件（角色 `system`）。进度保存、缩略图/字幕请求不记（避免噪声）。
  - **IP 获取**：直连取 TCP 源地址（`ConnectInfo<SocketAddr>`）；若源地址是本机回环（如 nginx 反代）则取 `X-Real-IP` / `X-Forwarded-For` 首个地址；IPv4-mapped IPv6 归一为 IPv4。
  - **地区标注**：回环/私网/链路本地/ULA 本地判定为「本机 / 局域网（内网）/ 链路本地」；公网 IP 在线查询并缓存 7 天（`ip_geo` 表，查询失败也缓存避免重复超时）：百度 opendata → 太平洋电脑网 whois（中文，如「江苏省南京市 电信」）→ ip.sb（英文兜底）；均失败显示「未知」。
  - 后台审计表支持按 动作 / 用户名 / 起止日期 筛选、关键词（详情/对象/IP/地区/用户/动作）搜索、50 条/页分页与刷新，并可「导出 CSV」（按当前筛选条件，最近 10 万条，UTF-8 BOM 便于 Excel 打开；全部字段加双引号并转义，以 `= + - @` 开头的内容前置单引号防公式注入）；`GET /api/admin/audit?limit=&offset=&action=&username=&q=&from=&to=`（`from`/`to` 为 unix 秒、含端点；仅管理员，普通用户 403）、`GET /api/admin/audit/export`（相同筛选参数，返回 `text/csv` 附件）。
- **新硬盘自动识别 / 初始化 / 分块扩容**（后台「存储管理」）：
  - 后台任务每 10 秒巡检 `lsblk`（开机立即执行）：发现「整盘无分区、无任何文件系统签名（lsblk+blkid 双保险）、未挂载、非只读、≥64MB」的新盘（`--allow-loop-disks` 时也包含 loop 设备，供无实盘环境测试）→ 自动 `mkfs.ext4`（失败回退 xfs）→ 挂载到 `/opt/videohub/storage/<盘名>` → 登记到 `storage_disks`（可用容量取挂载后 `df` 总量），日志打印；初始化失败标记 `error` 并保留错误信息。
  - 已登记硬盘自愈：每轮巡检未挂载则重新 `mount`；设备被拔掉/解绑则标 `missing`；重新接入后可点「重试挂载」（`POST .../activate`）或等巡检自动恢复。删除硬盘前会先 `umount`（要求无存储块）。
  - **分块扩容**：管理员在任一块「就绪」硬盘上「分块扩容」→ 选目标分组（需已设置上限）+ 块大小 GB + 备注 → 创建存储块（物理上在该盘挂载点下建 `blk-<id>` 目录，逻辑上该分组上限 `quota += 块大小`，并写入追加历史）；**一块盘可切成多个块分别扩容不同分组**，同一分组也可跨盘多块；总和不得超过该盘可分配容量；块可「回收」（仅当块内无视频）：删目录并从上分组上限扣回。
  - **上传落盘**：分组有可用存储块时，上传/choose 确认入库的文件优先落到剩余空间最大且能容纳该文件的块目录（同文件系统 rename，跨文件系统 copy+删临时文件）；扫描会包含所有就绪盘的块目录（rel 前缀 `blk-<id>/`），块内新文件自动归入该块所属分组；无块的组仍落原媒体目录。
  - 仅管理员可用（普通用户 401/403，且看不到硬盘与存储块）；新增 CLI：`--no-auto-disk` 关闭自动识别、`--allow-loop-disks` 允许 loop 设备参与自动初始化（测试机 systemd 单元已加，用于 loop 模拟新盘验证）。
- **资源监控**：`GET /api/resources` 管理员可见服务器信息——CPU 使用率（/proc/stat 250ms 两次采样）、核数与负载、内存/Swap（/proc/meminfo）、全部本地磁盘（df 解析 /dev/* 挂载点：总量/已用/可用/百分比）、运行时间、主机名、媒体库总大小与视频数；同时返回全部分组的使用量与上限。普通用户该接口只返回被授权分组的用量（`server: null`）。后台「资源监控」卡片每 10 秒自动刷新，也可点刷新。
- **分组资源上限与不足策略**：创建分组时必须设资源上限（GB，0=不限）和不足处理策略：
  - `reject` 拒绝：上传超出上限直接失败并提示已用/上限；
  - `oldest` 覆盖最久远对象：自动删除该分组按 文件修改时间+入库时间 最早的一批视频腾出空间后再入库（单个文件超过总上限则直接拒绝，不会误删）；
  - `choose` 选择覆盖对象：上传先流式写入隐藏临时文件，返回待确认票据和候选列表，由上传者勾选要覆盖的视频（需释放足够空间）后确认完成上传，或取消（临时文件清理）；票据 30 分钟过期、仅限上传者本人使用。
  - 上限可按 GB 小数设置，已有分组可在「限额」弹窗里修改上限与策略（上限低于已用量时不回溯删除，只影响新上传）。
  - 管理员可按需给任意分组**追加存储资源**：分组行「增加资源」→ 填追加量（快捷 +0.5/1/5/10/50/100 GB 可累加）+ 备注 → 上限直接增加 `追加量`（`POST /api/admin/groups/{id}/storage`）；当前为「不限（上限 0）」的分组需先用「限额」设上限才可追加；追加历史（时间/追加量/前后上限/备注，最近 20 条）存入 `storage_allocations`，弹窗内可看最近 5 条；上限封顶 1,000,000 GB。普通用户无权追加（403）。

## 构建与运行

```bash
# 测试机构建（cargo 已配置 ustc 稀疏索引）
cd /root/videohub && cargo build --release

# 直接运行
./target/release/videohub --media /opt/videohub/media --listen 0.0.0.0:8180 \
  --data /opt/videohub/data --ffmpeg /usr/local/bin/ffmpeg --name VideoHub \
  --admin-pass <管理密码>
```

| 参数 | 说明 | 默认 |
|---|---|---|
| `--media <目录>` | 视频目录，可重复 | `./media` |
| `--listen <地址>` | 监听地址 | `0.0.0.0:8180` |
| `--port <端口>` | 仅改端口 | — |
| `--data <目录>` | SQLite + 缩略图缓存 | `./data` |
| `--ffmpeg <路径>` | ffmpeg 可执行文件 | `ffmpeg` |
| `--name <标题>` | 站点标题 | `VideoHub` |
| `--admin-pass <密码>` | 启用管理员登录；不设则后台关闭（用户也无法登录）。**建议改用下面两种方式，不暴露在命令行** | 未设 = 关闭 |
| `--admin-pass-file <文件>` | 从文件首行读管理密码（权限建议 600） | — |
| （环境变量）`VIDEOHUB_ADMIN_PASS` | 从环境变量读管理密码（systemd `EnvironmentFile=/etc/videohub.env`，600）；优先级：命令行 > 文件 > 环境变量 | — |
| `--https-port <端口>` | 同时启用 HTTPS 监听（如 8443）；TLS 请求下会话 Cookie 自动带 `Secure` | 未设 = 仅 HTTP |
| `--tls-cert <pem>` / `--tls-key <pem>` | HTTPS 证书链与私钥；未指定则首次启动自动生成自签名证书到 `data/tls/{cert,key}.pem`（SAN 含 localhost/主机名/本机 IPv4） | 自签 |
| `--no-auto-disk` | 关闭「新硬盘自动识别/初始化/挂载」 | 默认开启（10 秒巡检） |
| `--allow-loop-disks` | 将 loop 设备也视为新硬盘自动初始化（仅测试/模拟用） | 关闭 |

> 部署时管理密码通过 `/etc/videohub.env`（权限 0600）注入：`VIDEOHUB_ADMIN_PASS=<管理密码>`（修改密码后 `systemctl daemon-reload && systemctl restart videohub`）。

## 部署（Linux 服务器）

```bash
bash /root/videohub/deploy/make_media.sh   # ffmpeg 生成演示视频与字幕（可选）
bash /root/videohub/deploy/install.sh      # 安装二进制 + systemd 并启动
systemctl status videohub                  # 服务状态
journalctl -u videohub -n 20               # 日志
```

安装目录 `/opt/videohub/`：`videohub` 二进制、`media/` 媒体库、`data/`（`videohub.db` + `thumbs/` + `branding/` + `tls/` 自签证书）、`storage/`（新硬盘自动挂载点，每盘一个子目录，内含 `blk-<id>` 存储块目录）。

> 测试机 systemd 单元已改为：`EnvironmentFile=/etc/videohub.env`（0600，含 `VIDEOHUB_ADMIN_PASS`，单元文件本身 0600、不含密码）+ `--https-port 8443`。**推荐入口：`https://<server-ip>:8443/`**（自签证书首次需信任例外）；`http://<server-ip>:8180/` 保留兼容（该链路 Cookie 无 Secure）。

## HTTP API

公开：`GET /`、`GET /api/health`（仅返回 `{"status":"ok"}`）、`GET /manifest.webmanifest` / `GET /sw.js` / `GET /icons/icon-192.png` / `GET /icons/icon-512.png`（PWA 清单、Service Worker 与图标）、`GET /api/captcha`（登录图形验证码：`{id, image(data:image/png;base64), expires_in}`，一次性、3 分钟有效、no-store）、`GET /api/site`（含 `theme:{mode,accent,bg,bg_url,custom_url}`、`protect:{anti_record,watermark}`）、`GET /api/theme/bg`（不带 `p` 按当前背景返回；`?p=star|pine|dawn` 取内置图、`?p=custom` 取自定义图；未设置 404）、`POST /api/login`（用户，必须带 `captcha_id`/`captcha_code`；返回 `token/role/username/user_id/password_expired/password_policy`；密码过期时除 `PUT /api/me/password`、`POST /api/logout` 外的接口返回 403「密码已过期」）、`POST /api/admin/login`（管理员，必须带 `captcha_id`/`captcha_code`；开启 TOTP 后另需 `otp`，缺失/错误 401「需要二次验证码」并计入限速）、分享链接（免登录）：`GET /s/{id}`（分享播放页 HTML）、`GET /api/share/{id}`（`{ok,title,has_password,allow_download,expires_at,created_at,site_name}`；失效 410）、`POST /api/share/{id}/auth {password}`（无密码返回空 `key`；有密码校验后返回 64 位 hex `k`；错误 401 并计限速）、`GET /api/share/{id}/stream?k=`（Range 取流；404/410/403）、`GET /api/share/{id}/download?k=`（仅允许下载的分享；403/404/410）

登录用户（Bearer 或 Cookie 会话）：

| 方法 | 路径 | 说明 |
|---|---|---|
| POST | `/api/logout` | 退出（吊销当前 token 并清 Cookie） |
| GET | `/api/videos` | 可见视频列表：管理员全部；用户仅被授权且有「查看」权限的分组。返回 `items`（含 `description/tags/year/series/season/episode/director/actors/rating/favorite/poster_url/remote/variants`）、`groups:[{id,name,count,perms}]`、`ungrouped`、`role`、`username`、`tag_cloud:[{name,count}]` |
| GET | `/api/videos/{id}/stream` | 视频流（Range），无权限 404；`?q=清晰度短边（如 480/360）` 时改取已就绪的清晰度版本（未就绪/不存在 404） |
| GET | `/api/videos/{id}/thumb` | JPEG 缩略图（`?at=<秒>` 时返回进度条预览帧，按整秒缓存到 `data/thumbs/preview/<id>/`，越界截断/非法按 0）；无权限 404 |
| GET | `/api/videos/{id}/subtitle/{idx}` | WebVTT 字幕，无权限 404 |
| GET | `/api/videos/{id}/poster` | 视频海报（自定义上传或同目录同名图片；需可查看该视频，否则 404；`max-age=86400`） |
| POST | `/api/videos/{id}/favorite` | 切换当前登录用户对该视频的收藏（管理员以 uid=0 独立身份）→ `{ok, favorite}`；视频不存在/无权限 404 |
| GET / POST | `/api/videos/{id}/comments` | 评论列表（`{items:[{id,username,content,created_at,mine,can_delete}], total}`，倒序最多 500）/ 发表评论 `{content}`（1–500 字）→ `{ok, item}`；需可查看该视频 |
| DELETE | `/api/videos/{id}/comments/{cid}` | 删除评论（本人或管理员；普通用户删他人 403；不存在 404）；审计「删除评论」 |
| GET / POST | `/api/videos/{id}/danmaku` | 弹幕列表（按 ts 升序最多 2000 条：`{items:[{id,username,ts,text,created_at,mine,can_delete}], total}`）/ 发送弹幕 `{ts, text}`（1–80 字，ts≥0）→ `{ok, item}` |
| DELETE | `/api/videos/{id}/danmaku/{did}` | 删除弹幕（本人或管理员）；审计「删除弹幕」 |
| PUT/POST | `/api/progress` | 保存进度 `{video_id, position, duration}`（需该视频可见） |
| DELETE | `/api/progress/{id}` | 删除当前设备该视频进度 |
| PUT | `/api/me/password` | 普通用户自行修改密码 `{old_password, new_password}`：校验原密码与该用户密码策略（且不能与原密码相同、不能与用户名相同）→ 更新密码，其他设备会话失效（当前会话保留）；审计「修改密码」 |
| GET | `/api/resources` | 资源监控：管理员返回 `{server:{cpu,memory,disks,uptime,hostname,library_bytes,video_count}, groups}`；普通用户 `server: null` 且 `groups` 仅含被授权分组 |
| POST | `/api/upload?group_id=N` | 上传（multipart 字段 `file`，可多个）→ `{uploaded, errors, pending, evicted}`；用户需目标分组「上传」权限；超出配额时按策略：errors（reject）/ 已覆盖最久远（oldest，`evicted` 计数）/ `pending:[{ticket,filename,size,need_free,used_bytes,quota_bytes,candidates}]`（choose） |
| POST | `/api/upload/confirm` | choose 策略确认：`{ticket, kill_ids:[...]}`，校验释放空间足够后删除所选对象并完成上传 → `{uploaded, killed}`；不足返回 400 并提示还需释放量 |
| POST | `/api/upload/cancel` | 取消待确认上传 `{ticket}`（删除临时文件） |
| DELETE | `/api/videos/{id}` | 删除视频（**软删除**）：管理员任意，用户需该视频所属分组「管理」权限；文件移入 `data/recycle/` 并写入回收站，返回 `{ok, recycled:true, recycle_id}`（彻底删除见 `/api/admin/recycle/{id}`） |

管理员（`Authorization: Bearer <admin token>`）：

| 方法 | 路径 | 说明 |
|---|---|---|
| POST | `/api/scan` | 重新扫描 + 探测 → `{total,added,updated,removed,probed}` |
| POST | `/api/admin/groups` | 新建分组 `{name, quota_gb, policy}`（policy: reject/oldest/choose） |
| PATCH / DELETE | `/api/admin/groups/{id}` | 重命名 `{name}` / 删除（解绑并清除授权） |
| PUT | `/api/admin/groups/{id}/quota` | 修改资源上限与策略 `{quota_gb, policy?}`（只传 quota_gb 保持原策略） |
| POST | `/api/admin/groups/{id}/storage` | **追加存储资源**（仅管理员）：`{amount_gb, note?}` → 上限 += 追加量，返回 `{delta_bytes, quota_before, quota_after}`；参数非法 400、分组不存在 404、不限分组需先设上限 400 |
| GET | `/api/admin/groups/{id}/storage` | 分组追加历史（最近 20 条：`delta_bytes, quota_before, quota_after, note, created_at`） |
| GET | `/api/admin/storage` | 扩容硬盘概览：`disks:[{id,device,kname,model,serial,size_bytes,usable_bytes,allocated_bytes,free_bytes,fs,mount_dir,status,error,mounted,blocks:[{id,group_id,group_name,size_bytes,used_bytes,path,note}]}]` |
| POST | `/api/admin/storage/scan` | 立即触发一次新盘识别/自愈 → `{logs}` |
| POST | `/api/admin/storage/disks/{id}/activate` | 重新挂载/激活指定硬盘 → `{ok,status,error?}` |
| DELETE | `/api/admin/storage/disks/{id}` | 移除硬盘（要求无存储块，先 umount） |
| POST | `/api/admin/storage/disks/{id}/blocks` | **分块扩容** `{group_id, size_gb, note?}` → 建块目录、分组上限 += 块大小、记追加历史 → `{block_id,path,quota_before,quota_after}` |
| DELETE | `/api/admin/storage/blocks/{id}` | 回收存储块（块内必须无视频）：删目录、上限 -= 块大小、记负向历史 |
| GET / POST | `/api/admin/sources` | 外部存储源列表（fs/s3，s3 secret_key 脱敏、含视频数/状态/消息）/ 接入存储源：fs `{kind:"fs", name, path}`；s3 `{kind:"s3", name, endpoint, region?, bucket, access_key, secret_key, prefix?}` → `{ok, id}` |
| DELETE | `/api/admin/sources/{id}` | 移除存储源并清理其入库记录（不删外部文件）→ `{ok, removed_videos}` |
| POST | `/api/admin/sources/{id}/test` | 测试存储源连接 → `{ok, message}`（并更新源状态） |
| GET | `/api/admin/audit` | 行为审计查询：`limit`(最大500) / `offset` / `action` / `username` / `q` / `from` / `to`（unix 秒含端点）→ `{total, items:[{id,ts,username,role,action,target,detail,ip,region}]}`，按 id 倒序 |
| GET | `/api/admin/audit/export` | 审计 CSV 导出（与查询相同筛选参数，最多 10 万条）：`text/csv; charset=utf-8` 附件（UTF-8 BOM、字段全部加引号转义、防公式注入）→ `Content-Disposition: attachment; filename="videohub-audit-YYYYMMDD-HHMMSS.csv"` |
| GET | `/api/admin/stats` | **运营统计**：`days`（1–90，默认 7）或 `from`/`to`（YYYY-MM-DD 本地日期含端点，跨度 1–366 天，合法时优先并返回 `custom:true`）→ `{days, custom, generated_at, range:{from,to}, totals:{plays,watch_seconds,completed,completion_rate,active_users,videos}, daily:[{date,plays,users,watch_seconds,completed}], top_videos:[{video_id,title,plays,users,watch_seconds,completed,completion_rate}], top_users:[{username,role,plays,last_at,watch_seconds,completed}], groups:[{group_id,name,plays}], announcements:[{id,title,created_at,read_count,total_users,unread_count}], warnings:[{level('warn'|'info'),action,count,text}]}`；warnings 固定取近 24 小时审计（登录失败≥5、登录锁定≥1、删除视频≥3）；仅管理员 |
| GET | `/api/admin/stats/export` | 运营统计 CSV 导出：筛选参数同 `/api/admin/stats`，另加 `part=daily`（每日趋势，默认）/ `videos` / `users` / `groups` / `announcements`（非法 part 400）→ `text/csv; charset=utf-8` 附件（UTF-8 BOM、转义并防公式注入，文件名 `videohub-stats-<part>-YYYYMMDD-HHMMSS.csv`）；仅管理员 |
| GET / PUT | `/api/admin/settings` | 读取 / 保存站点设置 `{name, sub, footer_icp, footer_icp_url, footer_text}`（名称必填 1–32 字；备案链接需为空或 http(s):// 开头） |
| POST / DELETE | `/api/admin/settings/logo` | 上传自定义 LOGO（multipart 字段 `file`，PNG/JPG/WEBP，魔数校验，≤1MB）/ 删除并恢复内置默认 LOGO |
| PUT | `/api/admin/settings/theme` | 保存主题 `{mode, accent, bg}`：mode `dark`/`light`；accent 空（默认）或 `#RRGGBB`；bg 空 / `builtin:star` / `builtin:pine` / `builtin:dawn` / `custom`（选 `custom` 需已上传自定义图，否则 400）→ `{ok, theme}` |
| POST / DELETE | `/api/admin/settings/theme-bg` | 上传自定义主题背景（multipart 字段 `file`，JPG/PNG/WEBP，魔数校验，≤3MB，上传后自动设置 bg=custom）/ 移除自定义背景并清空 bg |
| PUT | `/api/admin/settings/protect` | 播放保护开关 `{anti_record?: bool, watermark?: bool}`（未传项保持原值，两项都不传 400）→ `{ok, protect:{anti_record, watermark}}`；审计「修改播放保护」 |
| POST | `/api/admin/assign` | 批量设置分组 `{video_ids:[...], group_id: null|数字}` |
| PUT | `/api/admin/videos/{id}/group` | **更改单个视频所属分组** `{group_id: 数字|null}` → `{ok, updated, group_id, group_name}`；相同分组返回 `unchanged: true, updated: 0`；视频/分组不存在 404；审计「更改视频分组」（旧→新） |
| POST | `/api/admin/videos/{id}/copy` | **复制视频到其他分组** `{group_id: 数字}` → 在目标分组生成一份新文件（不移动原文件，同名自动加后缀，目标组有扩容存储块时优先落入剩余最大的块目录），探测入库并归属目标组 → `{ok, video:{id,title,rel,group_id}, group_name}`；源/目标不存在 404、同组 400、目标分组上限不足 400（不在复制时自动覆盖删除） |
| POST / DELETE | `/api/admin/videos/{id}/variants` | **生成 / 取消删除清晰度版本**：POST `{qualities?:[..], compat?:bool}` 启动后台转码（默认全部可降档目标；`compat:true` 仅生成原画兼容 MP4；非法档位 400）→ `{ok, queued, targets, already?}`；DELETE 取消正在进行的转码并删除该视频全部清晰度版本与缓存 → `{ok, deleted}` |
| POST | `/api/admin/videos/variants-all` | 批量生成清晰度：为尚无任何版本、有可降档目标的本地视频入队 → `{ok, total}` |
| PUT | `/api/admin/settings/transcode` | 转码设置 `{auto_variants?: bool, encoder?: "auto"|"libx264"|"nvenc"|"qsv"}`（至少提供一项；非法 encoder 400）→ `{ok, transcode}`；`GET /api/admin/settings` 返回 `transcode:{auto_variants, encoder, effective_encoder, available_encoders, encoder_options}` |
| POST | `/api/admin/videos/{id}/share` | 创建分享链接 `{expires_days?: 0–365（0=永久）, password?: 字符串（≥4 字符，可选）, allow_download?: bool}` → `{ok, share:{id,url,expires_at,has_password,allow_download,status,views,...}}`；对象存储视频 400；审计「创建分享链接」 |
| GET | `/api/admin/shares` | 分享链接列表（`?video_id=` 过滤，最多 500 条，按创建时间倒序）：`{items:[{id,video_id,title,created_by,created_at,expires_at,has_password,allow_download,revoked,status(active|expired|revoked),views,last_view_at,url}], active, server_time}` |
| DELETE | `/api/admin/shares/{id}` | 撤销分享链接（立即失效，记录保留显示「已撤销」）→ `{ok}`；审计「撤销分享链接」 |
| GET | `/metrics` | **Prometheus 指标**（仅管理员 Bearer）：`text/plain; version=0.0.4` 文本，指标见上方功能说明；匿名 401、普通用户 403 |
| GET | `/api/videos/{id}/download` | **下载原始视频文件**：管理员，或已开通下载权限且对该视频所属分组有查看权限的普通用户：`Content-Disposition: attachment`（保留原中文文件名，RFC 5987）、流式返回；审计「下载视频」；未登录 401、无下载权限 403、无权查看/不存在 404 |
| PUT | `/api/admin/videos/{id}/meta` | 编辑视频元数据 `{title?, description?, year?, tags?, series?, season?, episode?, director?, actors?, rating?}`：tags/actors 可为逗号字符串或字符串数组（actors 拆分中英文逗号、最多 30 人）；year 为 0/null 清除；series ≤80 字、season/episode 1–999（0 清除）、director ≤120 字、rating 0–10（0 清除，保留 1 位小数）；**未传的字段保持原值**；标题改过后记 `title_custom=1` 防扫描回退；审计「修改视频信息」 |
| POST / DELETE | `/api/admin/videos/{id}/poster` | 上传自定义海报（multipart 字段 `file`，JPG/PNG/WEBP，魔数校验，≤2MB）/ 移除海报（同时清理 `data/posters/` 中副本）→ 上传返回 `{ok, poster_url}`；审计「修改视频海报」 |
| GET / PUT | `/api/admin/settings/meta` | 读取 / 保存在线元数据设置 `{source:'', 'tmdb', 'bangumi', lang?, proxy?, tmdb_base?, img_base?, bgm_base?, tmdb_key?, bangumi_token?}`（Key/Token 不传则保持、传空则清除，接口只返回 `tmdb_key_set/bangumi_token_set`）；返回当前有效配置 |
| POST | `/api/admin/settings/meta/test` | 按当前数据源执行一次搜索测试 → `{ok, message}`（连接/鉴权失败返回 ok=false + 原因） |
| GET | `/api/admin/meta/poster?u=<url>` | 候选海报预览代理（仅管理员；仅允许 TMDB/Bangumi 及配置基址的图片域名） |
| POST | `/api/admin/videos/{id}/match/search` | 在线搜索候选 `{query?, year?}`（未传 query 时从视频标题自动推导）→ `{ok, source, query, year, candidates:[...]}`；未配置数据源 400，上游失败/无结果 502 |
| POST | `/api/admin/videos/{id}/match/apply` | 应用候选 `{source, id, media_type}`：取详情并只填空缺简介/标签/年份，无海报时下载 → `{ok, applied:{description,tags,year,poster}}` |
| POST | `/api/admin/videos/match-all` | 启动批量在线匹配（缺少简介/标签/年份或海报的视频；已有任务运行中 409；全部完整返回 `nothing:true`） |
| GET | `/api/admin/videos/match-status` | 批量匹配进度 `{running, total, done, matched, skipped, failed, message}` |
| GET | `/api/messages` | 消息中心数据：普通用户 `{role:"user", unread, can_download, pending_request, announcements:[{id,title,body,created_at,created_by,read}], requests:[...]}`；管理员 `{role:"admin", unread(=待审核数), pending_count, announcements(均 read，另含 read_count 已读人数 / total_users 用户总数), requests(全部申请，待审核在前)}` |
| POST | `/api/messages/read` | 标记公告已读 `{ids?:[..]}` 或 `{all:true}` → `{ok, unread}`（管理员调用无副作用） |
| POST | `/api/messages/seen` | 确认已查看审核结果（清除结果未读）→ `{ok, unread}` |
| POST | `/api/messages/download-request` | 普通用户申请下载权限 `{reason?}`（≤200 字；已有待审核申请或已开通时 400；管理员调用 400）→ `{ok}` |
| POST | `/api/admin/announcements` | 发布公告 `{title, body}`（标题 1–60 字、正文 1–2000 字）→ `{ok, id}` |
| DELETE | `/api/admin/announcements/{id}` | 删除公告（同时清除已读记录）；不存在 404 |
| POST | `/api/admin/download-requests/{id}/review` | 审核下载申请 `{approve, note?}`（备注 ≤200 字）：同意→开通该用户下载权限；已处理 409；不存在 404 |
| PUT | `/api/admin/users/{id}/download` | 手动开通/撤销用户下载权限 `{can_download}` → `{ok, can_download}` |
| GET / POST | `/api/admin/users` | 用户列表（含 grants）/ 创建 `{username, password}` |
| DELETE | `/api/admin/users/{id}` | 删除用户（授权与会话失效） |
| PUT | `/api/admin/users/{id}/grants` | 全量替换授权 `{grants:[{group_id, perms}]}`，perms 位：1 查看 2 上传 4 管理 |
| PUT | `/api/admin/users/{id}/password` | 重置密码 `{password}`：按该用户密码策略校验（不满足 400 并提示具体规则）；更新 `pass_changed_at`；旧会话失效 |
| PUT | `/api/admin/users/{id}/password-policy` | 设置该用户的密码策略 `{min_length, require_upper, require_lower, require_digit, require_symbol, expire_days}`（长度 6–64、有效期 0–3650）→ `{ok, policy}`；审计「修改密码策略」 |
| PUT | `/api/admin/users/{id}/disabled` | 禁用 / 启用用户 `{disabled}`：禁用即吊销该用户全部会话；禁用后登录返回 403「账号已被禁用」→ `{ok, disabled, revoked}`；审计 禁用用户 / 启用用户 |
| DELETE | `/api/admin/users/{id}/sessions` | 强制该用户全部下线（吊销其全部会话）→ `{ok, revoked}`；审计「强制下线」 |
| GET | `/api/admin/sessions` | 在线会话列表（最多 300）：`{items:[{id(令牌前12位), role, user_id, username, created_at, expires_at, expired, disabled}], server_time}`；不返回完整令牌 |
| DELETE | `/api/admin/sessions/{id}` | 吊销单个会话（按会话标识前缀匹配；非法 400、不存在 404）→ `{ok, revoked}`；审计「强制下线」 |
| GET | `/api/admin/recycle` | 回收站列表：`{items:[{id, video_id, title, rel, ext, size, group_id, group_name, deleted_by, deleted_at, has_file, external}], total_size, keep_days}` |
| POST | `/api/admin/recycle/{id}/restore` | 从回收站恢复（文件移回原路径并还原 videos 行；已重新入库 / 原位置被占用 / 文件缺失 409）→ `{ok, video_id, title}`；审计「从回收站恢复」 |
| DELETE | `/api/admin/recycle/{id}` | 彻底删除回收站条目（文件 / 缩略图 / 清晰度版本 / 海报 / 字幕 / 进度 / 收藏）→ `{ok}`；审计「彻底删除视频」 |
| GET / POST | `/api/admin/backups` | 备份列表 `{items:[{name, size, mtime}], total_size}` / 立即创建备份（按 `task_backup_keep` 保留最近 N 份）→ `{ok, name, size, kept}`；审计「创建备份」 |
| GET / DELETE | `/api/admin/backups/{name}` | 下载备份文件（`application/gzip` 附件）/ 删除备份；非法文件名 400、不存在 404 |
| POST | `/api/admin/backups/{name}/restore` | 恢复备份（校验 → 原库另存 `data/videohub.db.bak` → 替换数据库并重开连接 → 覆盖品牌 / 海报 → 清空限速/验证码/上传票据）→ `{ok, restored, relogin_required, files_copied, message}`；**恢复后需重新登录**；审计「恢复备份」 |
| GET / PUT | `/api/admin/settings/notify` | 异常提醒推送配置 `{enabled, kind:"generic"|"wecom"|"dingtalk"|"feishu", url, events:[login_fail,login_lock,video_delete]}`（启用需 http(s) 地址）；审计「修改通知设置」 |
| POST | `/api/admin/settings/notify/test` | 按已保存配置发送测试通知 → `{ok, message}`（失败 ok=false + 原因）；审计「测试通知推送」 |
| GET / POST / DELETE | `/api/admin/tokens` | API 令牌：GET 列表 `{items:[{id,name,prefix,created_at,last_used_at,revoked}]}`；POST 创建 `{name?}` → `{ok, token:"vh_…", item}`（完整令牌仅此一次）；DELETE 撤销（`/api/admin/tokens/{id}`）→ `{ok}`；审计 创建API令牌 / 撤销API令牌 |
| GET / PUT | `/api/admin/settings/playback` | 播放带宽限速 `{rate_limit_kbps}`（0–1048576 KB/s，0=不限）→ `{ok, playback}`；审计「修改播放限制」 |
| GET / PUT | `/api/admin/settings/ldap` | LDAP 目录登录配置 `{enabled, server(host:port), base, dn_template}`（启用要求 server 含端口、base 非空、模板含 `{username}`）；审计「修改LDAP设置」 |
| POST | `/api/admin/settings/ldap/test` | 测试 LDAP `{username?, password?}`：均填则执行绑定校验（成功消息含绑定 DN），否则只测 TCP 连通 → `{ok, message}`；审计「测试LDAP连接」 |
| GET / POST | `/api/admin/2fa` | TOTP 状态 `{enabled, secret}`（`secret` 仅在未启用且已生成时返回）；`/api/admin/2fa/setup` 生成密钥 → `{ok, secret, otpauth}`；`/api/admin/2fa/enable {code}` 启用（防重放）；`/api/admin/2fa/disable {code}` 关闭并清除密钥 |
| GET | `/api/admin/duplicates` | 片库查重：`{groups:[{reason:"同大小（字节完全一致）"|"标题相同（忽略符号与大小写）", videos:[...]}], total_groups, total_videos}` |
| POST / DELETE | `/api/admin/videos/{id}/subtitle` | 上传外挂字幕（multipart：`lang`、`label?`、`file`；.srt/.vtt/.ass/.ssa ≤2MB）→ `{ok, subtitles:[{idx,label,lang}]}`；同语言已存在 409；对象存储 400；`/api/admin/videos/{id}/subtitle/{idx}` DELETE 删除同目录侧车字幕 → `{ok, subtitles}`；审计 上传字幕 / 删除字幕 |
| GET / PUT | `/api/admin/tasks` | 定时任务配置与状态：`{server_time, scan:{enabled,interval_hours,last_at,last_result,next_at}, backup:{...,keep}, cleanup:{...,recycle_keep_days,audit_keep_days}}`；PUT 提交同名字段（间隔 1–168h、keep 1–50、回收站 1–3650 天、审计 0–3650 天）；审计「修改定时任务设置」 |
| POST | `/api/admin/tasks/run` | 立即运行维护任务 `{task:"scan"|"backup"|"cleanup"}` → `{ok, task, summary, result}`（未知任务 400）；审计「定时任务」 |

视频 id = 相对路径的 FNV-1a 64 位哈希（16 位十六进制）。

## 后台管理使用

1. 打开 `http://<server-ip>:8180/`：未登录显示登录页；右上角「管理员登录」展开后输入管理密码。
2. 后台 `#/admin`：资源监控（CPU/内存/Swap/磁盘/分组用量，10s 自刷）→ 运营统计 → 维护任务（备份与恢复 / 回收站 / 定时任务）→ 存储管理（新盘自动识别结果、每盘已分配/剩余、「分块扩容」把盘切块给任意分组、「回收」块、「重试挂载」/「移除」/「立即扫描新硬盘」）→ 上传视频 → 分组管理（新建时填上限 GB 与不足策略；行内「限额」改上限/策略、「增加资源」按需追加上限并记备注）→ **用户管理**（新建用户 + 点「授权分组」勾选各分组权限）→ 视频管理（第一级显示分组卡片，点击进入分组只列该组视频；行内可「更改分组」或「复制到…」把副本发到其他分组）。
3. 主页顶部 chips 按分组筛选；普通用户只看到被授权「查看」的分组；列表上方显示自己有权分组的用量条（已用/上限）。
4. 普通用户登录后：顶栏显示用户名、退出；有上传权限时出现「上传」按钮（弹窗内只列可上传分组）；有管理权限的视频播放页出现「删除」按钮；上传超限时按分组策略：被拒会显示原因，choose 策略会弹出「选择要覆盖的对象」窗口（列出候选、勾选到释放量足够后确认）。
5. 「用户行为审计」（后台）：查看全部操作记录与登录 IP 所在地区，可按动作/用户名/起止日期筛选、关键词（含 IP/地区）搜索、分页；「导出 CSV」按当前筛选条件导出（可用 Excel 打开）。
6. 「站点设置」（后台）：修改平台名称 / 副标题 / 备案信息与链接 / 底部文案，上传或恢复默认 LOGO，保存后立即在全站（顶栏、登录页、标题、favicon、页脚）生效。
7. 「站点设置 → 主题外观」（后台）：夜间/白天模式、主色（预设/自选/恢复默认）、背景主题（无 / 星夜极光 / 水墨松林 / 晨曦暖光 / 上传自定义）点选即生效。
8. 「站点设置 → 播放保护」（后台）：防录屏保护与用户水印两个开关（默认开）；开启后播放页叠账号水印，窗口失焦/切标签自动暂停并遮罩。
9. 顶栏铃铛「消息中心」：管理员发布/删除公告、审核下载权限申请（同意/拒绝+备注）；普通用户看公告（未读角标）、申请下载权限并查看审核结果；审核通过后普通用户播放页出现「下载」按钮；管理员可在用户管理手动开通/撤销下载权限。
10. 「清晰度 / 转码与播放」：管理员在视频管理行内「生成清晰度」勾选档位，或行内「兼容MP4」生成原画兼容 MP4，或顶部「批量生成清晰度」批量入队，或在站点设置「转码与播放」开启「自动转码新视频」；行内显示进度并可「取消生成」；播放页清晰度下拉（原画 / 原画 MP4（兼容）/ 480P…），原画无法解码时自动回退兼容版。
11. 「密码策略」（用户管理行内「密码策略」）：按用户设置最小长度、必须包含的字符（大写/小写/数字/符号）与有效期（天，0 不过期）；重置密码与用户自助改密按该策略校验；过期用户登录后强制改密；普通用户可用右上角钥匙图标自行修改密码。
12. 「外部存储接入」（后台「存储管理 → 外部存储接入」）：文件存储填服务器上的目录（NFS/SMB/本地挂载点），对象存储（S3 兼容）填 Endpoint/Region/Bucket/Access Key/Secret Key/前缀 →「接入存储源」→「测试连接」→「立即扫描并入库」；新视频进入视频管理（未分组）；行内可「移除」（只清入库记录，不删外部文件）。
13. 「登录图形验证码」（登录页）：用户与管理员登录均需填写 4 位图形验证码，点图片换一张，登录失败自动刷新；验证码一次性有效（3 分钟），与登录限速共同防止爆破与机器人。
14. 「媒体管理与发现」：管理员在「视频管理 → 行内『信息』」编辑标题/年份/标签/简介并上传海报（或在视频同目录放同名 `.nfo` 与同名图片，扫描自动补全）；用户侧：搜索可按简介/标签/年份命中，标签云与「★ 收藏」chips 筛选，卡片显示海报/年份/标签，列表出现「继续观看」shelf，播放页可收藏/取消收藏。
15. 「在线元数据匹配」（后台站点设置）：选数据源（TMDB 需 API Key / Bangumi 免 Key）、填代理或中转基址并保存 →「测试连接」→ 视频管理行内「在线匹配」看候选海报/简介后「应用」，或「批量在线匹配」自动处理缺元数据/海报的视频；只填空缺字段，不覆盖手工内容。
16. 「转码与播放」（站点设置）：开关「自动转码新视频」（默认关）——开启后扫描/上传入库的新视频自动入队生成可降档清晰度；全局串行 1 个 ffmpeg 任务。
17. 「运营统计」（后台）：切换近 7 / 30 / 90 天或「自定义」起止日期查看播放次数、观看时长、完播率、活跃用户、观看视频数；顶部异常提醒（近 24 小时登录失败 / 登录锁定 / 删除视频）可一键「查看审计」；下方为播放趋势柱状图、分组播放分布、热门视频 Top 10、活跃用户 Top 10 与公告已读统计；右上「导出 CSV」可选导出每日趋势 / 热门视频 / 活跃用户 / 分组分布 / 公告已读。数据随播放与进度上报自动累计，无需手工操作。
18. 「维护任务」（后台）：
    - **备份与恢复**：「立即备份」创建备份（SQLite 快照 + LOGO/主题背景 + 海报，打为 `data/backups/backup-时间.tar.gz`）；列表可下载 / 恢复 / 删除；「恢复」会覆盖当前数据库并另存 `data/videohub.db.bak` 供回滚，恢复后自动回到登录页重新登录。
    - **回收站**：删除视频默认移入回收站（`data/recycle/`），可「恢复」或「彻底删除」；超过保留天数由自动清理移除。
    - **定时任务**：勾选并保存自动重扫 / 自动备份（含保留份数）/ 自动清理（含回收站保留天数、审计日志保留天数），显示上次运行时间与结果，可「立即运行」；调度器每 30 秒检查是否到期。
19. 「账号禁用与在线会话」（后台「用户管理」）：用户行「禁用 / 启用」——禁用后无法登录、现有会话立即失效；「强制下线」只吊销该用户全部会话；页面底部「在线会话」列出全部有效会话并支持逐个「强制下线」。
20. 「异常提醒推送」（站点设置 → 异常提醒推送）：选择开关、推送方式（企业微信 / 钉钉 / 飞书机器人 / 通用 Webhook）、填写 Webhook 地址并勾选事件 →「保存通知设置」→「测试推送」；满足阈值（登录失败≥5、登录锁定≥1、删除视频≥3，近 24 小时）时后台自动推送，同一事件 6 小时内最多一次。

21. 「分享链接」：后台「视频管理」行内点「分享」→ 选有效期 / 访问密码（可选）/ 是否允许下载 → 创建，弹窗给出 `http://<站点>/s/<id>`，可复制或撤销；对方打开链接无需登录即可播放（有密码先输密码）；访问与下载记入审计，「运营统计」的播放次数不统计分享访问。
22. 「详情页与剧集」：列表卡片右下角「详情」进入详情页（海报 / 评分 / 导演 / 演员 / 简介 / 同系列剧集列表 / 播放 / 收藏）；管理员在视频管理行内「信息」里填写 系列 / 季 / 集 / 导演 / 演员 / 评分（同系列视频自动在详情页聚合为剧集，按季集排序）。
23. 「转码编码器」：站点设置 → 转码与播放 → 编码器下拉选择（自动 / libx264 / NVENC / QSV），下方提示当前生效编码器与检测列表；选择后即保存，硬编不可用时转码自动回退 libx264。
24. 「容器化与监控」：`docker compose up -d --build` 启动（映射 8180 / 8443，卷 `./data`、`./media`，管理员密码用环境变量 `VIDEOHUB_ADMIN_PASS`）；Prometheus 抓取 `GET /metrics`（需 `Authorization: Bearer <管理员 token>`）。
25. 「API 令牌」（维护任务页底部）：填名称 →「创建令牌」→ 弹窗展示一次完整 `vh_…` 令牌（可复制），此后请求头 `Authorization: Bearer <令牌>` 即可调用管理接口与 /metrics；表格显示前缀 / 创建时间 / 最近使用 / 状态，可撤销。
26. 「管理员二次验证」（站点设置）：点「生成密钥」→ 用验证器 App 扫描/手动输入密钥或 otpauth URI → 输入 App 当前 6 位动态码 →「启用二次验证」；之后登录页出现动态验证码输入框，缺失或错误会提示并计限速；关闭需输入当前有效动态码。忘记密钥时可在服务器上删除 `settings` 表中 `admin_totp_*` 三个键后重启恢复。
27. 「片库查重 / 字幕管理 / 预览帧」：视频管理顶部「查重」列出同大小与同标题的疑似重复组（仅展示不删除）；行内「字幕」上传 / 删除外挂字幕（同语言冲突不覆盖）；播放页进度条悬停显示时间与预览缩略图。
28. 「评论 / 弹幕」：详情页底部评论区可发表 / 删除评论（本人或管理员）；播放页播放列表上方「发弹幕」输入框 + 「弹幕」开关（本机记忆），弹幕按时间点从右向左滚动、暂停同步暂停、拖动后重新计时。
29. 「播放带宽限速」（站点设置）：填写全局带宽上限 KB/s（0=不限）保存即生效；登录播放与分享播放共享令牌桶，不影响下载 / 缩略图 / 转码。
30. 「LDAP 目录登录」（站点设置）：开启、填服务器 `host:port`、Base DN、DN 模板（默认 `uid={username},{base}`）保存；「测试连接」可只测 TCP 或填一组用户名/密码做真实绑定；之后本地无密码 / 本地不存在的用户在 LDAP 绑定成功后即可登录并自动建号（需管理员分配分组授权后才可见视频）。
31. 「PWA」：HTTPS（8443）访问站点后浏览器可安装为应用并离线加载应用壳（首页 / 清单 / 图标缓存于 `videohub-shell-v1`，接口与视频流仍走网络）。

上传文件落在 `--media` 的第一个目录（测试机 `/opt/videohub/media/`）根下，归属由数据库 `group_id` 决定。

## 目录结构

```
videohub/
├── Cargo.toml
├── Dockerfile           # 多阶段容器构建（rust:1-bookworm 构建 → debian:bookworm-slim 运行，含 ffmpeg/curl/tar）
├── docker-compose.yml   # 一键容器化部署（8180/8443，卷 ./data、./media，VIDEOHUB_ADMIN_PASS 环境变量）
├── .dockerignore
├── src/main.rs          # 后端：扫描/probe/缩略图/字幕转换/Range/进度/鉴权/用户与授权/分享/备份/任务/指标
├── assets/index.html    # 前端（内嵌 CSS+JS，include_str! 编译进二进制）
├── assets/icons/        # PWA 图标 icon-192.png / icon-512.png（include_bytes! 编进二进制）
├── assets/themes/       # 三张内置背景主题图（star/pine/dawn.jpg，include_bytes! 编进二进制）
├── deploy/
│   ├── videohub.service # systemd 单元
│   ├── install.sh       # 安装并启动服务
│   └── make_media.sh    # ffmpeg 生成测试视频/字幕素材
└── README.md
```

## 数据库（SQLite data/videohub.db）

- `videos`（id, path, rel, title, ext, size, mtime, duration, width, height, probed, thumb, added_at, group_id, description, tags, year, poster_path, poster_ver, title_custom, series, season, episode, director, actors, rating）
- `favorites`（user_id, video_id, created_at）— 用户收藏（管理员 uid=0）
- `subtitles`（video_id, idx, path, label, lang, ext）
- `progress`（device, video_id, position, duration, updated_at）
- `groups`（id, name, created_at, quota_bytes, policy['reject'|'oldest'|'choose']）
- `storage_allocations`（id, group_id, delta_bytes, quota_before, quota_after, operator, note, created_at）— 分组存储追加记录（含分块扩容与回收）
- `storage_disks`（id, kname, device, model, serial, size_bytes, usable_bytes, fs, mount_dir, status[ready|error|missing], error, created_at, updated_at）
- `storage_blocks`（id, disk_id, group_id, size_bytes, path, note, created_at）— 扩容硬盘切出的存储块，目录为 `<mount_dir>/blk-<id>`
- `audit_logs`（id, ts, username, role, action, target, detail, ip, region）— 用户行为审计（含登录失败、系统硬盘事件）
- `ip_geo`（ip, region, updated_at）— 公网 IP 归属地 7 天缓存
- `settings`（key, value）— 站点设置：`site_name` / `site_sub` / `footer_icp` / `footer_icp_url` / `footer_text` / `logo_file` / `logo_ts` / `theme_mode`[dark|light] / `theme_accent`[空或#RRGGBB] / `theme_bg`[空|builtin:star|builtin:pine|builtin:dawn|custom] / `theme_bg_ts` / `protect_anti_record`[1|0] / `protect_watermark`[1|0]（未设置时默认开启）/ `meta_source`[空|tmdb|bangumi] / `meta_tmdb_key` / `meta_bangumi_token` / `meta_proxy` / `meta_lang` / `meta_tmdb_base` / `meta_img_base` / `meta_bgm_base` / `transcode_encoder`[auto|libx264|nvenc|qsv，缺省 auto] / `share_secret`（分享访问凭据派生密钥，自动生成） / `admin_totp_enabled`[1|0] / `admin_totp_secret`（Base32 密钥） / `admin_totp_last_step`（已用动态码步进，防重放） / `stream_rate_limit_kbps`（全局播放限速 KB/s，缺省 0） / `ldap_enabled`[1|0] / `ldap_server` / `ldap_base` / `ldap_dn_template` / 通知推送 `notify_enabled`[1|0] / `notify_kind`[generic|wecom|dingtalk|feishu] / `notify_url` / `notify_events`[逗号分隔事件键] / `notify_sent_<事件>`（6 小时去重时间戳）/ 定时任务 `task_scan_enabled` / `task_scan_interval_hours` / `task_scan_last_at` / `task_scan_last_result` / `task_backup_enabled` / `task_backup_interval_hours` / `task_backup_keep` / `task_backup_last_at` / `task_backup_last_result` / `task_cleanup_enabled` / `task_cleanup_interval_hours` / `task_recycle_keep_days` / `task_audit_keep_days` / `task_cleanup_last_at` / `task_cleanup_last_result`；LOGO 与自定义背景文件存于 `data/branding/`，海报存于 `data/posters/`，备份存于 `data/backups/`，回收站文件存于 `data/recycle/`，恢复时的回滚副本为 `data/videohub.db.bak`）
- `users`（id, username, pass_hash[argon2id], created_at, can_download, pass_changed_at, disabled）
- `recycle_bin`（id, video_id UNIQUE, title, rel, ext, size, group_id, deleted_by, deleted_at, path, recycle_path, payload JSON）— 回收站条目；payload 为 videos 整行快照，恢复时据此还原（文件在 `data/recycle/`）
- `shares`（id[24 位 hex 令牌], video_id, title, created_by, created_at, expires_at[0=永久], password_hash[argon2，空=无密码], allow_download, revoked, views, last_view_at）— 免登录分享链接（访问凭据由 `settings.share_secret` + id + password_hash 经 SHA-256 派生，无需会话表）
- `api_tokens`（id, name, token_hash[sha256 UNIQUE], prefix[前 14 位], created_at, last_used_at, revoked）— 管理员级 API 令牌（明文仅创建时返回一次）
- `comments`（id, video_id, user_id, username, content, created_at）— 视频评论（管理员 uid=0）
- `danmaku`（id, video_id, user_id, username, ts[秒], text, created_at）— 视频弹幕
- `password_policies`（user_id, min_length, require_upper, require_lower, require_digit, require_symbol, expire_days, updated_at）— 每用户密码策略（无记录时用默认：≥8 位含数字、不过期）
- `storage_sources`（id, name UNIQUE, kind[fs|s3], config JSON, enabled, status[''|ok|error], message, created_at, updated_at）— 外部存储源（fs: path；s3: endpoint/region/bucket/access_key/secret_key/prefix）
- `announcements`（id, title, body, created_at, created_by）— 公告
- `announcement_reads`（announcement_id, user_id, read_at）— 公告已读记录（按用户）
- `download_requests`（id, user_id, username, reason, status[pending|approved|rejected], created_at, reviewed_at, reviewed_by, review_note, seen）— 下载权限申请与审核记录
- `play_events`（id, ts, user_id, username, role, video_id, title, group_id, quality, ip）— 播放事件（每次从头开始取流记一条，运营统计用）
- `watch_stats`（day[YYYY-MM-DD 本地时区], username, role, video_id, title, duration, max_pos, completed, updated_at；主键 day+username+video_id）— 每日观看统计：最大观看进度、时长与完播标记（进度 ≥90%）
- `video_variants`（video_id, quality[短边像素；等于源短边时表示兼容 MP4], width, height, path, size, status[generating|ready|error], error, created_at, progress[0–100]）— 清晰度（转码）版本，文件存于 `data/variants/<video_id>/`
- `user_groups`（user_id, group_id, perms）— 分组授权
- `sessions`（token, role['admin'|'user'], user_id, created_at）

老库首次启动自动迁移（`ALTER TABLE` 补 `videos.group_id`、`sessions.role/user_id`、`groups.quota_bytes/policy`，旧 token 视为 admin）。上传临时文件为媒体目录下的隐藏文件 `.vh-upload-*.part`（扫描忽略，启动时自动清理）。

## 依赖与环境说明

- crate：`axum 0.8`（multipart）、`tokio`、`tokio-util`、`futures-util 0.3`（限速流 unfold）、`rusqlite (bundled)`、`serde/serde_json`、`encoding_rs`、`argon2 0.5`。
- 测试机 Rust 1.101（rustup 经清华镜像安装，cargo 源为 `mirrors.ustc.edu.cn` 稀疏索引）。
- ffmpeg 9.0.2 静态版安装于 `/usr/local/bin/ffmpeg`（来自 pypi 镜像包 `imageio-ffmpeg`，含 libx264/aac）。
- 浏览器兼容：MP4(H.264/AAC)、WebM(VP9/Opus)、MOV 等可直接播放（Edge/Chrome 亦可播 MKV）。AVI/WMV 或损坏文件会显示错误提示。
- 安全边界：局域网明文 HTTP（Cookie 未设 Secure）；管理员密码在 systemd 单元中明文；普通用户密码 argon2id 哈希存储。

## 许可

本项目采用 [MIT License](LICENSE) 开源。你可以自由使用、复制、修改、合并、发布、分发、再许可和/或出售本软件，但需在所有副本或软件的重要部分中保留版权声明与许可声明；软件按「现状」提供，不附带任何明示或暗示的担保。详见根目录 `LICENSE` 文件。