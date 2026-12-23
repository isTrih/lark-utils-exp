# HTTP API 说明

本文档描述当前 Salvo 服务暴露的 HTTP 接口。示例默认服务地址为：

```text
https://api.example.com
```

## 通用约定

所有请求和响应默认使用 JSON，除非接口没有请求体。

成功响应大体分两类：

- 包装响应：`{ "ok": true, ... }`
- 查询列表：直接返回 JSON 数组

错误响应统一为：

```json
{
  "ok": false,
  "code": "bad_request",
  "message": "错误信息",
  "request_id": "8a2c..."
}
```

服务会接受或生成 `X-Request-ID`，在响应头和错误体中回传。内部错误只向客户端返回
`internal_error + 服务内部错误`，完整错误链仅进入结构化日志。除健康检查、文档、飞书登录入口
、独立飞书连接器、创作者网站公开查询和现有按期次与 key 的匿名查询外，数据查询与管理接口默认要求
`Authorization: Bearer <JWT>`。默认飞书应用登录可查看并管理全部项目；非默认应用登录只可
访问默认管理员授予的项目，并按 `can_manage` 决定是否可编辑项目和期次。为兼容内部运维，
`MUTATION_API_TOKEN` 仍等价于默认管理员；`INTERNAL_API_TOKEN` 只允许读取全部查询接口。

临时项目 UID 授权使用独立的只读 Token 和 `/api/v1/temporary/**` 接口。其管理接口仅允许
主应用用户 JWT，运维 Token 和非主应用均不可操作；接口、字段和生命周期见
[临时项目 UID 只读访问](./temporary-access.md)。

### 飞书登录

1. `GET /api/v1/auth/apps` 获取可选登录应用；`feishu_app_id=null` 表示由环境变量
   `DEFAULT_FEISHU_APP_ID` 指定的数据库默认应用。
2. `POST /api/v1/auth/authorize` 传入 `feishu_app_id` 与白名单中的完整 `redirect_uri`，得到
   `authorization_url` 后跳转飞书。
3. 飞书回调后，将查询参数中的 `code`、`state` 传给 `POST /api/v1/auth/callback`。成功响应
   包含有效期 7 天的 JWT、头像、union ID、open ID、用户名及项目权限。
4. `GET /api/v1/auth/me` 校验并返回当前会话；`POST /api/v1/auth/logout` 立即撤销 JWT。

非默认应用也可以使用默认管理员生成的长期应用 Token 登录：

```http
POST /api/v1/auth/app-token
Content-Type: application/json

{ "token": "sk-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" }
```

成功后同样返回有效期 7 天的 JWT。`sk-...` 应用 Token 本身不自动过期，只有管理员轮换或撤销
后才失效；它只能获得所属非默认应用在 `xingtu_feishu_app_project_access` 中配置的项目权限，
不能获得默认应用的全局管理员权限。

服务端仅使用飞书 `user_access_token` 获取一次基础用户信息，不保存该 Token，也不申请文档、
通讯录或消息权限。飞书应用需要将看板 `/login` 完整地址加入重定向 URL 白名单。

默认管理员通过以下接口完整替换非默认应用的项目授权：

```http
PUT /api/v1/admin/feishu/apps/{feishu_app_id}/project-access
Authorization: Bearer <默认应用 JWT 或 MUTATION_API_TOKEN>
Content-Type: application/json

{
  "projects": [
    { "project_id": 1, "can_view": true, "can_manage": true },
    { "project_id": 2, "can_view": true, "can_manage": false }
  ]
}
```

`can_manage=true` 必须同时 `can_view=true`。权限每次请求实时读取，修改后对已有 JWT 立即生效。

默认管理员通过 `/api/v1/admin/feishu/apps/{feishu_app_id}/login-token` 管理应用 Token：

- `GET`：查询是否已配置、是否有效、脱敏前缀、备注和最后使用时间，不返回明文。
- `PUT`：生成或轮换 Token，请求体为 `{ "remark": "上海运营团队" }`；明文只返回一次。
- `PATCH`：只修改备注，传 `null` 或空字符串可清空。
- `DELETE`：撤销 Token，使其不能再换取新的 JWT。

服务端数据库只保存 Token 的 SHA-256 摘要和脱敏前缀，不保存可还原的明文。轮换会立即使旧
`sk-...` Token 失效；已签发 JWT 仍按七天有效期运行，且继续受实时项目权限约束。

飞书连接器外，旧写接口曾统一要求 `Authorization: Bearer <MUTATION_API_TOKEN>`；未配置时兼容
回退到 `ADMIN_API_TOKEN`。唯一例外是 `POST /api/v1/xingtu/sessions`：内部浏览器插件可使用
共享的 `XINGTU_SESSION_UPLOAD_TOKEN`，管理员 Token 也继续兼容。上传专用 Token 不能访问
工作流、账号检查或管理接口。生产环境必须配置长随机 Token。

分页查询参数：

| 参数 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `limit` | integer | `50` | 返回条数，服务端限制为 `1..500` |
| `offset` | integer | `0` | 偏移量，小于 0 时按 0 处理 |

时间说明：

- 业务日期、调度时间、`stat_date` 均按 `Asia/Shanghai` 计算。
- `TIMESTAMPTZ` 字段是绝对时间点；服务端数据库连接会话设置为 `Asia/Shanghai`。

跨域访问：

- 服务使用 Salvo CORS 中间件处理普通请求和 `OPTIONS` 预检请求。
- 允许域名由 `CORS_DOMAIN` 环境变量配置，只接受 `http/https` Origin。
- `example.com` 只匹配主域，`*.example.com` 只匹配任意层级子域；需要同时允许二者时必须分别声明。
- 支持 JSON 数组（推荐）、方括号逗号列表和纯逗号列表，例如 `CORS_DOMAIN=["example.com","*.example.com"]`。
- 未配置 `CORS_DOMAIN` 时不返回跨域许可；空值、协议、端口、路径、格式错误或全开放 `*` 会导致服务拒绝启动。
- 响应中的 `Access-Control-Allow-Origin` 会回显实际请求 Origin，不会使用全局 `*`。
- 预检允许 `GET`、`POST`、`PUT`、`PATCH`、`DELETE`、`OPTIONS`，并回显浏览器申请的请求头。

## 响应压缩与可选数据保护

服务支持通过标准 `Accept-Encoding` 协商 `gzip`、`br` 和 `zstd` HTTP 响应压缩。生产访问仍必须使用 HTTPS；压缩只节省带宽，不是安全机制。

受信任服务端客户端调用 `/api/v1/**` 时，可以显式发送 `X-Data-Protection: aes-256-gcm+zstd`，请求将原 JSON 响应先 zstd 压缩、再用 AES-256-GCM 加密并封装。不发该头时响应保持完全兼容。飞书 `/api/data-sync/*` 协议不使用应用层信封。

密钥配置、信封格式、curl 与 Bun 解密脚本见 [API 数据保护与解密](./data-protection.md)。

## OpenAPI 文档

服务启动后会自动暴露 Salvo 官方 OpenAPI 文档：

| 地址 | 说明 |
| --- | --- |
| `GET /api-doc/openapi.json` | OpenAPI JSON |
| `GET /swagger-ui` | Swagger UI 页面 |

## 飞书多维表格数据同步插件

该协议用于飞书多维表格“数据同步插件”，不属于普通业务 API，因此响应格式遵循飞书连接器协议，而不是项目的 `{ "ok": true }` 包装格式。

### 接口列表

| 方法 | 地址 | 说明 |
| --- | --- | --- |
| `GET` | `/meta.json` | 返回数据同步插件元信息、配置页和数据接口地址 |
| `GET` | `/data-sync/config` | 项目选择配置页 |
| `GET` | `/api/data-sync/projects` | 配置页专用的启用期次最小清单，不包含看板指标或管理配置 |
| `POST` | `/api/data-sync/table-meta` | 返回日报表名和 15 个字段 |
| `POST` | `/api/data-sync/records` | 按飞书 `maxPageSize/pageToken` 返回日报记录 |

配置页读取专用的 `GET /api/data-sync/projects`，展示当前全部启用项目；看板使用的 `/api/v1/queries/**` 仍必须登录。用户选择后，配置页通过飞书官方 SDK 保存：

```json
{
  "activity_period_id": 1
}
```

数据同步插件固定部署在服务根路径：配置页为 `/data-sync/config`，静态资源和
项目列表分别使用 `/data-sync/config/*` 与 `/api/v1/queries/projects`。
生产环境应显式设置 `DATA_SYNC_PUBLIC_BASE_URL`，例如 `https://api.example.com`，
此时 `/meta.json` 返回的配置页是 `https://api.example.com/data-sync/config`。
该变量只填写协议、域名和可选端口，不包含路径。连接器地址始终规范化为 HTTPS；
即使后端收到 HTTP 请求，也只使用 `Forwarded` 或 `X-Forwarded-Host` 确定外部
Host，不会返回 HTTP 配置页地址。

`table-meta` 与 `records` 接收飞书协议请求，其中 `params` 和 `datasourceConfig` 均为 JSON 字符串。`records` 的分页 token 格式为 `offset_N`，每条记录使用 `period_{activity_period_id}_{YYYYMMDD}` 作为稳定主键。每次同步返回项目 `task_month` 所在自然月的全部日期，飞书负责依据主键完成新增、更新和删除。

### 日报字段口径

| 字段 | 统计口径 |
| --- | --- |
| 日期 | 项目 `task_month` 所在自然月的日期 |
| 星期 | 日期对应的中文星期 |
| 活动周期 | 从 `task_month` 起算的第 N 天 |
| 每日新增活跃作者 | 首次发布稿件日期为当天的去重作者数；优先使用作者 UID，缺失时使用作者名 |
| 累计活跃作者 | 从 `task_month` 月初截至当天发布过稿件的去重作者数 |
| 每日新增视频 | 发布日期为当天的稿件数 |
| 累计视频 | 截至当天已发布的稿件数 |
| 每日视频最终播放 | 当天发布稿件的当前最新播放量总和；后续同步会随最新数据更新 |
| 每日新增播放量 | 当天所有视频播放总量减去昨日所有视频播放总量 |
| 累计播放量 | 截至当天，每个视频取不晚于当天的最新快照后求和 |
| 每日新增主播 | 首次开播日期为当天的去重主播数；优先使用主播 UID，缺失时使用主播名 |
| 累计主播数 | 从 `task_month` 月初截至当天已开播的去重主播数 |
| 每日新增观看人次 | 当天直播场次的 `live_exposure_pv` 总和 |
| 累计观看人次 | 从 `task_month` 月初截至当天直播场次的 `live_exposure_pv` 总和 |
| 平均ACU | 当天直播场次 ACU 的算术平均值，保留两位小数；当天没有直播场次时为空 |

### 请求签名

配置 `DATA_SYNC_SECRET_KEY` 后，`table-meta` 与 `records` 会校验飞书请求签名：

```text
SHA1(timestamp + nonce + secretKey + 原始请求体)
```

对应请求头为 `X-Base-Request-Timestamp`、`X-Base-Request-Nonce` 和 `X-Base-Signature`。
服务只接受与当前时间相差不超过 5 分钟的 Unix 秒级 timestamp，并将 nonce 保存 10 分钟；
重复 nonce 会被拒绝，从而阻止合法请求被重放。校验失败时按照飞书协议返回错误码 `1254403`。
未配置 `DATA_SYNC_SECRET_KEY` 时允许无签名调用，仅适合本地调试。

## 健康检查

- `GET /live`：进程存活，不访问数据库或外部服务。
- `GET /ready`：数据库和关键内部结构就绪。
- `GET /health`：数据库检查与完整构建版本。
- 业务任务与账号状态见受保护的 `GET /api/v1/admin/status`。

### `GET /health`

检查服务和数据库连接是否正常。

请求示例：

```bash
curl "https://api.example.com/health"
```

响应示例：

```json
{
  "ok": true,
  "status": "healthy",
  "version": "0.2.0+build.20260806T010203Z.git.fa2eb7ca7c9e",
  "git_commit": "fa2eb7ca7c9e",
  "built_at": "2026-08-06T01:02:03.000Z"
}
```

`version` 是当前二进制的完整 SemVer；Docker 发布版会在基础版本后附加构建时间和
Git 提交。`git_commit` 与 `built_at` 同时写入镜像 OCI labels 和程序启动日志。

## 星图登录态

### `POST /api/v1/xingtu/sessions`

写入或更新某个项目星图账号的登录态。浏览器插件会调用这个接口。
登录态会以 AES-256-GCM 信封密文落库，账号 ID 作为附加认证数据；数据库不再保存新的
Cookie/CSRF 明文。部署必须配置 `XINGTU_SESSION_ENCRYPTION_KEY`，或显式复用
`API_DATA_ENCRYPTION_KEY`。

从 3.14.0 开始，先独立校验候选凭证，明确通过才在一个事务内保存、标为 `valid` 并记录上传结果。
只有此时返回 HTTP 200 和 `{ "ok": true }`。校验不通过时保留原凭证与原检测状态，不发送失效通知。
工作流在每项导出前从数据库读取已接受的版本。旧版本曾被覆盖的有效凭证无法恢复，升级后需重新登录并提交一次。

| HTTP | 上传记录 outcome | 处理 |
|---|---|---|
| 200 | accepted | 已采用 |
| 400 | invalid / malformed | 星图返回 11001 未登录或必填凭证为空，未采用 |
| 409 | superseded | 更新的有效版本已提交，旧请求未采用 |
| 503 | check_failed | 网络、权限、限流或响应异常，无法确认有效性，未采用 |

已鉴权且请求体可解析的已知账号会写入 `xingtu_session_upload_history`。只记录来源和设备摘要，
不存原始请求、凭证或完整 UA。仅供授权运维查询，同一出口 IP 或浏览器版本不代表同一台设备。

```sql
SELECT received_at AT TIME ZONE 'Asia/Shanghai' AS received_bj,
       host(peer_ip) AS peer, host(source_ip) AS source, client_os, browser, outcome
FROM xingtu_session_upload_history
WHERE xingtu_account_id = 'demo-xingtu-account'
ORDER BY received_at DESC LIMIT 50;
```

默认使用直连 IP。若经 Nginx，确认后端端口只允许该代理访问，在代理中设置
`proxy_set_header X-Real-IP $remote_addr;` 覆盖客户端输入，再将后端看到的代理 IP 写入
`XINGTU_TRUSTED_PROXY_IPS`（精确 IP，多个用逗号分隔）。可信代理未传有效 IP 时只保留 peer。

请求体：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `xingtu_account_id` | string | 是 | 项目星图账号 ID，例如 `demo-xingtu-account` |
| `cookie` | string | 是 | `xingtu.cn` 登录 Cookie，形如 `a=1; b=2` |
| `csrf_token` | string | 是 | 星图 CSRF Token |
| `session_key` | string 或 null | 否 | 星图页面/存储中可选的 session key |
| `user_agent` | string 或 null | 否 | 浏览器 User-Agent |
| `extra_headers` | object | 否 | 额外请求头，默认 `{}` |

请求示例：

```bash
curl -X POST "https://api.example.com/api/v1/xingtu/sessions" \
  -H "Authorization: Bearer $XINGTU_SESSION_UPLOAD_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "xingtu_account_id": "demo-xingtu-account",
    "cookie": "passport_auth_status_ss=...; passport_csrf_token=...",
    "csrf_token": "...",
    "session_key": "...",
    "user_agent": "Mozilla/5.0 ...",
    "extra_headers": {}
  }'
```

响应示例：

```json
{
  "ok": true
}
```

### `GET /api/v1/xingtu/sessions/{account_id}/check`

检查指定星图账号登录态是否有效。

检测从数据库读取最新凭证。网络或响应异常返回错误，记录检查时间和错误原因，但保留最近
一次已确认的 `session_status`，不发送失效通知。旧凭证的检测结果不会覆盖新上传凭证。
批量巡检遇到一个账号检测异常时继续处理其他账号，全部完成后汇总错误。

路径参数：

| 参数 | 类型 | 说明 |
| --- | --- | --- |
| `account_id` | string | 星图账号 ID |

请求示例：

```bash
curl "https://api.example.com/api/v1/xingtu/sessions/demo-xingtu-account/check"
```

响应示例：

```json
{
  "ok": true,
  "data": {
    "xingtu_account_id": "demo-xingtu-account",
    "project": "ROK",
    "valid": true,
    "notice_sent": false,
    "status_message": "success"
  }
```

字段说明：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `valid` | boolean | 登录态是否可用 |
| `notice_sent` | boolean | 登录态失效时是否已发送运维通知 |
| `status_message` | string 或 null | 星图接口返回或错误摘要 |

### `POST /api/v1/xingtu/sessions/check-all`

检查所有启用巡检的星图账号登录态。

请求示例：

```bash
curl -X POST "https://api.example.com/api/v1/xingtu/sessions/check-all"
```

响应示例：

```json
{
  "ok": true,
  "data": [
    {
      "xingtu_account_id": "demo-xingtu-account",
      "project": "ROK",
      "valid": true,
      "notice_sent": false,
      "status_message": "success"
    }
  ]
}
```

### 星图及工作流错误通知

登录态巡检发现失效，或 `morning`、`periodic`、`night` 完整工作流任一阶段执行失败时，服务会使用项目账号配置的通知模板和接收群发送错误卡片。

卡片变量：

| 变量 | 说明 |
| --- | --- |
| `ops_ids` | 项目账号配置的运维人员 ID，逗号分隔 |
| `project_name` | 项目账号对应的项目名称 |
| `error_type` | `星图登陆状态失效`、`星图数据拉取失败` 或 `工作流执行失败` |
| `error_detail` | 错误摘要、星图原始中文原因、账号 ID、工作流类型和北京时间 |

登录态失效详情示例：

```text
星图登陆态失效，请及时更新星图登陆态。
账号ID:demo-xingtu-account
错误信息:未登录
2026:07:30 12:00:00
```

星图导出接口、长任务或网络请求失败时，服务优先分类为 `星图数据拉取失败`。例如长任务 `status = 4` 中嵌套的 `result.data = "文档创建失败"` 会保留在 `error_detail`，不会只返回笼统的内部错误。每个项目工作流的错误上下文都会包含该期次绑定的账号 ID，因此只通知对应项目。若工作流在确定项目范围前失败、无法识别具体账号，服务会向启用账号的通知目标发送告警，并按 `receive_id_type + receive_id` 去重，避免多个账号配置到同一群时重复发送。

## 工作流

### `POST /api/v1/workflows/{kind}/run`

手动执行工作流。

工作流先检索仍处于追踪窗口内的启用活动期次，再按项目受控并行执行，并发数由
`WORKFLOW_PROJECT_CONCURRENCY` 控制，默认 `3`，允许 `1-16`。每个项目内部仍按“星图拉取 ->
pending 来源导入 -> 数据库及飞书表同步 -> 夜间审核结果回写或早间审核通知”的顺序执行。
单个项目失败不会中止其他项目；全部结束后统一汇总成功期次和失败详情。

单个项目完整流程受 `WORKFLOW_PROJECT_TIMEOUT_SECONDS` 总时间预算限制，默认 3600 秒。
可恢复的网络、上游服务和临时数据库错误会在该预算内自动重试，最大尝试次数由
`WORKFLOW_PROJECT_MAX_ATTEMPTS` 控制（默认 3）；初始退避由
`WORKFLOW_PROJECT_RETRY_DELAY_SECONDS` 控制（默认 15 秒）。登录态失效、权限或确定性配置错误
不会执行无效重试。服务每 5 分钟巡检一次异常退出遗留的运行台账，在确认没有其他实例执行工作流后，
会回收孤儿任务并自动发起一次周期同步补偿。

路径参数：

| 参数 | 可选值 | 说明 |
| --- | --- | --- |
| `kind` | `morning` | 每日早审核工作流：拉取、导入、同步、通知审核 |
| `kind` | `periodic` | 周期同步工作流：拉取、导入、同步，不通知审核 |
| `kind` | `night` | 每日晚最终同步工作流：拉取、导入、同步并回写审核结果；不通知审核，数据标记为每日最终 |

请求示例：

```bash
curl -X POST "https://api.example.com/api/v1/workflows/morning/run"
```

所有工作流接口都支持可选的项目范围。不传请求体时执行全部符合条件的项目；传入
`activity_period_id` 时只处理该项目：

```bash
curl -X POST "https://api.example.com/api/v1/workflows/morning/run" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{ "activity_period_id": 2 }'
```

响应示例：

```json
{
  "ok": true,
  "data": {
    "workflow_run_id": 302,
    "workflow_kind": "morning",
    "processed_activity_period_ids": [2],
    "trace": {
      "traced_count": 2,
      "skipped_count": 0,
      "results": [
        {
          "content_config_id": 1,
          "feishu_source_id": 101,
          "project": "ROK",
          "period": "2026年7月第十四期",
          "xingtu_account_id": "demo-xingtu-account",
          "content_type": "video",
          "xingtu_task_id": "demo-video-task-id",
          "spreadsheet_url": "https://example.larksuite.com/sheets/ExampleSpreadsheetToken",
          "stat_date": "2026-07-05",
          "is_daily_final": false,
          "changed": true,
          "ticket_id": "xxx",
          "polls": 3
        }
      ]
    },
    "pending_import": {
      "discovered_sources": 1,
      "imported_sources": 1,
      "partial_sources": 0,
      "failed_sources": 0,
      "dead_lettered_sources": 0,
      "persisted_rows": 2660,
      "quarantined_rows": 0,
      "failures": []
    },
    "synced_activities": 1,
    "audit_result_sync": null,
    "audit_notice_sent": true,
    "failed_activities": []
  }
}
```

返回字段说明：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `workflow_run_id` | integer | 可在管理接口中关联运行与步骤台账 |
| `workflow_kind` | string | 实际执行的工作流类型 |
| `processed_activity_period_ids` | integer[] | 本轮按照顺序完整执行成功的活动期次 ID |
| `trace.traced_count` | integer | 本轮尝试拉取的内容配置数量 |
| `trace.skipped_count` | integer | 本轮跳过数量 |
| `trace.results` | array | 每个内容配置的星图导出结果 |
| `pending_import` | object | 本轮来源发现、成功、部分、失败、死信、入库和隔离汇总 |
| `synced_activities` | integer | 本轮同步到多维表的活动配置数量 |
| `audit_result_sync` | object/null | `night` 工作流的审核结果回写汇总；其他工作流为 `null` |
| `audit_notice_sent` | boolean | 是否发送了审核通知 |
| `failed_activities` | array | 失败项目列表，包含 `project_id`、`activity_period_id`、`xingtu_account_id` 和错误摘要；一个项目失败不影响其余项目继续执行 |

工作流台账在全部项目成功时记录为 `succeeded`；部分项目成功时记录为
`partial_failed`；所有项目均失败时记录为 `failed`。HTTP 请求完成后仍返回本轮完整汇总，调用方
应同时检查 `failed_activities`，不能只根据 HTTP 状态判断每个项目是否成功。

Night 工作流可以在同一业务日期重复执行。同一 `content_config_id + stat_date`
已有每日最终飞书来源时，服务会复用原 `feishu_source_id`，更新为本次导出的链接，
并将来源重置为 `pending` 后重新导入，不会触发
`uq_feishu_source_daily_final` 唯一约束错误。

同步主表和审核表前会尽力读取目标多维表字段清单。如果字段清单可用且来源数据包含目标表
不存在的字段，工作流会在批量写入前终止，错误链包含 `table_id`、`missing_fields`、
`write_fields` 和 `table_fields`。字段清单按宽松 JSON 结构读取，仅要求 `field_name`，不会因
SDK 字段模型中的其它可选属性缺失而误判失败。如果飞书字段列表接口返回空 `data` 或暂时
不可用，字段预检会记录包含 `table_id`、操作类型和全部写入字段的告警，然后继续执行原有
批量写入，不会让诊断步骤阻断业务同步。若飞书在写入阶段返回 `FieldNameNotFound`，错误中
仍会包含失败批次的完整字段列表，避免只看到错误码却无法判断缺少哪一列。

### `POST /api/v1/workflows/manual-sync/run`

只同步当前启用活动中已配置的直播、视频手动登记表。该接口不会请求星图导出、不会更新
`source_spreadsheet_url`、不会读取任何星图 Sheet、不会导入 pending 星图来源，也不会发送审核通知。

手动登记数据的完整业务字段会按现有规则写入数据库和业务主表；同步到 audit 表时只保留业务
唯一键，并在启用手动数据自动审核时写入审核结果。手动登记表或业务主表中供其他业务展示的
额外字段会直接丢弃，不会写入 audit 表。主表中同一唯一键已经标记为 `星图数据` 时会跳过该
手动记录，继续保持星图数据优先。

请求示例：

```bash
curl -X POST "https://api.example.com/api/v1/workflows/manual-sync/run"
```

指定项目时传入：`{ "activity_period_id": 2 }`。该专项接口是人工修复入口，不受
`tracking_end_date` 限制，但项目仍须处于启用状态。

响应示例：

```json
{
  "ok": true,
  "data": {
    "synced_activities": 1,
    "live_configs": 1,
    "video_configs": 1
  }
}
```

### `POST /api/v1/workflows/audit/run`

只检查当前 audit 表待审核数量并发送审核通知，不执行星图拉取、pending 导入或同步流程。
审核卡片的 `project_name` 模板变量取自当前项目配置的 `project`。不同活动期次独立统计、
独立发送，一张卡片不会再混入其他项目；审核人也分别读取所属项目当前启用的 auditor。

请求示例：

```bash
curl -X POST "https://api.example.com/api/v1/workflows/audit/run"
```

可选请求体：`{ "activity_period_id": 2 }`。显式指定项目时可人工检查已过追踪窗口但仍启用
的历史项目；不指定时只处理当前追踪窗口内的项目。

响应示例：

```json
{
  "ok": true,
  "data": {
    "audit_notice_sent": true,
    "pending_items": [
      {
        "project_name": "ROK",
        "period": "2026年7月第十四期",
        "video_nums": "12",
        "live_nums": "3",
        "audit_table_url": "[2026年7月第十四期](https://example.feishu.cn/base/xxx)"
      }
    ]
  }
}
```

### `POST /api/v1/workflows/audit-results/sync`

只读取当前启用活动的直播/视频审核表，将已经填写的非空审核结果回写到数据库。视频审核表还会同时读取文本字段 `审核标签`，回写为视频的 `label`。不会执行星图拉取、Sheet 导入、飞书主表同步或审核通知。

视频按 `视频/图文ID` 更新 `video_content.audit_result` 和 `video_content.label`，直播按 `直播间ID` 更新 `live_session.audit_result`。空白审核结果保持数据库中的审核结果和标签原值，避免将待审核记录误清空；审核结果非空时，空白或缺失的 `审核标签` 会将 `label` 清为 `null`。

请求示例：

```bash
curl -X POST "https://api.example.com/api/v1/workflows/audit-results/sync"
```

可选请求体：`{ "activity_period_id": 2 }`。

响应示例：

```json
{
  "ok": true,
  "data": {
    "tables_processed": 4,
    "records_read": 320,
    "reviewed_records": 128,
    "database_rows_updated": 12
  }
}
```

`reviewed_records` 是审核表中已填写结果且唯一键有效的记录数；`database_rows_updated` 只统计数据库中实际发生变化的行数，因此重复执行是幂等的。

### `POST /api/v1/workflows/pending/import`

只导入数据库中已有的未导入飞书来源。适合补偿“已经拿到 Sheet 链接，但还没有入库”的数据。

请求体：

| 字段 | 类型 | 必填 | 默认值 | 说明 |
| --- | --- | --- | --- | --- |
| `limit` | integer | 否 | `200` | 最多处理多少条来源 |
| `activity_period_id` | integer | 否 | 全部 | 只补偿指定活动期次的来源 |

请求示例：

```bash
curl -X POST "https://api.example.com/api/v1/workflows/pending/import" \
  -H "Content-Type: application/json" \
  -d '{ "limit": 200, "activity_period_id": 2 }'
```

响应示例：

```json
{
  "ok": true,
  "data": {
    "discovered_sources": 12,
    "imported_sources": 10,
    "partial_sources": 1,
    "failed_sources": 2,
    "dead_lettered_sources": 1,
    "persisted_rows": 12000,
    "quarantined_rows": 1,
    "failures": []
  }
}
```

说明：自动补偿只处理已到 `next_retry_at` 且未忽略、未进入 dead-letter 的来源。单项失败不会
阻断队列后续项；失败按 5 分钟起步指数退避，最多 8 次后进入 dead-letter。缺失发布时间或
开播时间的业务行不会用当前时间兜底，而是进入隔离区并把来源标记为 `partial`。

## 项目汇报

### `GET /api/v1/queries/projects`

一次性查询全部当前启用项目，仅返回前端选择项目所需的三个字段，不需要管理员令牌。

```json
[
  {
    "activity_period_id": 1,
    "project": "ROK",
    "period": "2026年7月第十四期"
  }
]
```

### `POST /api/v1/projects/{activity_period_id}/report/send`

读取项目 CPM 配置和数据库当前累计数据，并向请求指定的飞书群聊发送模板卡片。
发送应用取自项目绑定的审核配置；审核配置未指定独立 `feishu_app_id` 或项目尚未绑定审核配置时，
回退到项目数据应用。消息历史会保存本次实际使用的应用 ID。

请求体：

| 字段 | 类型 | 必填 | 说明 |
| --- | --- | --- | --- |
| `mission` | string | 是 | 今日事项 Markdown |
| `hot_videos` | string/null | 否 | 平台热点 Markdown；空白或不传时使用无热点模板 |
| `chat_id` | string | 是 | 接收消息的飞书群聊 ID |

模板选择：

- `hot_videos` 为空：`$PROJECT_REPORT_TEMPLATE_ID`
- `hot_videos` 非空：`$PROJECT_REPORT_WITH_HOT_VIDEOS_TEMPLATE_ID`

请求示例：

```bash
curl -X POST \
  "https://api.example.com/api/v1/projects/1/report/send" \
  -H "Content-Type: application/json" \
  -d '{
    "mission": "1. 跟进审核\n2. 汇总数据",
    "hot_videos": "- 平台热点内容",
    "chat_id": "oc_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
  }'
```

卡片变量：

| 变量 | 数据来源 |
| --- | --- |
| `video_play` | 该期 `task_month` 自然月内发布的视频，各取最新 `play_count` 后求和并除以 10000，单位为万，保留两位小数 |
| `video_cpm` | CPM 表字段 `视频CPM`，保留两位小数 |
| `live_pv` | 该期 `task_month` 自然月内直播场次的 `live_exposure_pv` 总和除以 10000，单位为万，保留两位小数 |
| `live_cpm` | CPM 表字段 `直播CPM`，保留两位小数 |
| `date` | 接口触发时的北京时间日期，格式 `YYYY-MM-DD` |
| `mission` | 请求中的今日事项 Markdown |
| `hot_videos` | 请求中的平台热点 Markdown，允许空字符串 |
| `period` | 该项目的活动期数 |
| `project_name` | 该项目配置中的 `project` |

项目的 `cpm_table_id` 保存在 `xingtu_activity_period`。该表与本期业务表共用 `bitable_url` 中解析出的 app token，表内必须存在非空的 `直播CPM` 和 `视频CPM` 字段。

数据库中的播放量和直播 PV 始终保留原始整数；仅在项目汇报卡片和接口响应中按万换算并格式化。以上四个数值变量均以字符串返回，确保固定保留两位小数。

## 管理接口

管理接口需要请求头 `Authorization: Bearer <MUTATION_API_TOKEN>`；为兼容旧部署也可只配置
`ADMIN_API_TOKEN`。服务端两者都未配置时默认拒绝访问。浏览器可打开 `/admin-console` 使用
轻量内部控制台，token 只保存在页面内存。

### 飞书机器人群聊与成员

```text
GET /api/v1/admin/feishu/chats
GET /api/v1/admin/feishu/chats/{chat_id}/members
```

两个接口使用服务端配置的飞书应用身份和 tenant access token；调用方只提供本系统的登录 JWT
或管理员 Bearer Token，不传飞书 Token。可传 `project_id` 使用项目应用，或传 `audit_config_id`
使用任意审核配置的通知应用，两者不能同时传。`project_id` 配合 `app_usage=audit_notice` 时，使用
该项目当前绑定审核配置的通知应用，配置未指定独立应用时回退项目数据应用。按审核配置查询仅允许默认应用管理员；
非默认应用必须传入拥有配置权限的 `project_id`。响应会保留飞书官方的 HTTP 状态码以及完整 `code/data/msg`
JSON 信封，不转换成项目自己的列表结构。每次请求只代理一页，下一页继续传入响应中的
`page_token`，避免自动聚合改变官方分页语义。

查询机器人所在群聊：

```bash
curl "https://api.example.com/api/v1/admin/feishu/chats?project_id=1&app_usage=audit_notice&user_id_type=union_id&sort_type=ByActiveTimeDesc&page_size=100" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN"
```

| 参数 | 可选值/范围 | 说明 |
| --- | --- | --- |
| `project_id` | 正整数 | 默认应用管理员可省略；非默认应用必填且须拥有配置权限 |
| `audit_config_id` | 正整数 | 使用审核配置中的飞书应用；仅默认应用管理员可用，不能与 `project_id` 同传 |
| `app_usage` | `project_data`、`audit_notice` | 默认 `project_data`；`audit_notice` 必须同时传 `project_id` |
| `user_id_type` | `open_id`、`union_id`、`user_id` | 返回群主 ID 的类型；不传时使用飞书默认值 |
| `sort_type` | `ByCreateTimeAsc`、`ByActiveTimeDesc` | 创建时间升序或活跃时间降序 |
| `page_size` | 1..100 | 飞书默认 20 |
| `page_token` | string | 上一页返回的分页标记 |

查询指定群聊成员：

```bash
curl "https://api.example.com/api/v1/admin/feishu/chats/oc_xxxxxxxxxxxxxxxx/members?project_id=1&app_usage=audit_notice&member_id_type=union_id&page_size=100" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN"
```

成员接口同样支持 `project_id`、`audit_config_id` 和 `app_usage`；`member_id_type` 支持 `open_id`、`union_id`、`user_id`，还支持 `page_size` 和
`page_token`。机器人必须已在目标群内；飞书不会在该接口中返回机器人成员。使用 `user_id`
时还需要为应用开通相应的用户 ID 字段权限。部署前请在飞书开放平台开启机器人能力以及群信息/
群成员读取权限。官方参考：[获取用户或机器人所在的群列表](https://open.feishu.cn/document/server-docs/group/chat/list)、
[获取群成员列表](https://open.feishu.cn/document/server-docs/group/chat-member/get)。

### 根据多维表链接枚举数据表

```text
GET /api/v1/admin/feishu/bitable/tables?url=<飞书链接>&page_token=<可选>
```

接口接受 `/wiki/{app_token}` 或 `/base/{app_token}` 的飞书/Lark HTTPS 链接，也兼容直接复制的
Markdown 链接文本。服务端只提取路径中的 `app_token`，调用飞书
`GET /open-apis/bitable/v1/apps/{app_token}/tables`，并把 `page_size` 固定为 `99`。返回值保留
飞书官方 HTTP 状态及完整 `code/data/msg` 信封；如 `has_more=true`，将响应的 `page_token`
继续传给本接口读取下一页。

```bash
curl --get "https://api.example.com/api/v1/admin/feishu/bitable/tables" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN" \
  --data-urlencode "url=https://example.feishu.cn/wiki/ExampleBitableToken?table=tblExampleDataTable&view=vew3grghtl"
```

### 主项目配置

主项目把运维通知、星图账号、审核配置绑定和活动期次组织在同一个稳定的 `project_id` 下。
审核配置独立于项目，可供多个项目共享：

```text
GET   /api/v1/admin/projects
POST  /api/v1/admin/projects
GET   /api/v1/admin/projects/{project_id}
PATCH /api/v1/admin/projects/{project_id}

GET   /api/v1/admin/projects/{project_id}/notification
PATCH /api/v1/admin/projects/{project_id}/notification

GET    /api/v1/admin/projects/{project_id}/feishu-app
PUT    /api/v1/admin/projects/{project_id}/feishu-app
DELETE /api/v1/admin/projects/{project_id}/feishu-app

GET    /api/v1/admin/projects/{project_id}/audit-notice-feishu-app
PUT    /api/v1/admin/projects/{project_id}/audit-notice-feishu-app
DELETE /api/v1/admin/projects/{project_id}/audit-notice-feishu-app

GET    /api/v1/admin/audit-configs
POST   /api/v1/admin/audit-configs
GET    /api/v1/admin/audit-configs/{audit_config_id}
PUT    /api/v1/admin/audit-configs/{audit_config_id}
DELETE /api/v1/admin/audit-configs/{audit_config_id}
POST   /api/v1/admin/audit-configs/{audit_config_id}/targets
PUT    /api/v1/admin/audit-configs/{audit_config_id}/targets/{audit_notification_target_id}
DELETE /api/v1/admin/audit-configs/{audit_config_id}/targets/{audit_notification_target_id}
POST   /api/v1/admin/audit-configs/{audit_config_id}/targets/{audit_notification_target_id}/auditors
PUT    /api/v1/admin/audit-configs/{audit_config_id}/targets/{audit_notification_target_id}/auditors/{audit_notification_auditor_id}
DELETE /api/v1/admin/audit-configs/{audit_config_id}/targets/{audit_notification_target_id}/auditors/{audit_notification_auditor_id}

GET    /api/v1/admin/projects/{project_id}/audit-config-binding
PUT    /api/v1/admin/projects/{project_id}/audit-config-binding
DELETE /api/v1/admin/projects/{project_id}/audit-config-binding

GET  /api/v1/admin/feishu/apps
POST /api/v1/admin/feishu/apps
GET  /api/v1/admin/feishu/apps/{feishu_app_id}
PUT  /api/v1/admin/feishu/apps/{feishu_app_id}

GET   /api/v1/admin/projects/{project_id}/accounts
POST  /api/v1/admin/projects/{project_id}/accounts
PATCH /api/v1/admin/projects/{project_id}/accounts/{xingtu_account_id}

GET   /api/v1/admin/projects/{project_id}/auditors
POST  /api/v1/admin/projects/{project_id}/auditors
PATCH /api/v1/admin/projects/{project_id}/auditors/{project_auditor_id}

GET   /api/v1/admin/projects/{project_id}/periods
POST  /api/v1/admin/projects/{project_id}/periods
GET   /api/v1/admin/projects/{project_id}/periods/{activity_period_id}
PUT   /api/v1/admin/projects/{project_id}/periods/{activity_period_id}
PATCH /api/v1/admin/projects/{project_id}/periods/{activity_period_id}/status
```

项目工作流状态提供两个只读查询接口，均要求登录 JWT 或 `INTERNAL_API_TOKEN`，非默认应用只能查询
已授权可见的项目：

```text
GET /api/v1/queries/projects/{project_id}/workflows/today
GET /api/v1/queries/projects/{project_id}/workflows/latest
```

`today` 按北京时间 `00:00:00` 到当前时间返回项目今日参与过的全部 workflow；`latest` 返回最近
一条，从未运行时 `data` 为 `null`。定时批量 workflow 可能同时执行多个项目，这两个接口的
`status`、`activity_period_ids` 和 `error_messages` 只根据指定项目的期次阶段计算，不会把同批次
其他项目的失败误报到当前项目。

两个接口都支持可选查询参数 `activity_period_id`。传入后，服务端先校验期次属于路径中的项目，
再只根据该期次的 `workflow_step` 计算 `status`、`step_count`、`activity_period_ids` 和
`error_messages`；省略时保持原有项目级查询行为。

### 项目级飞书开放平台应用

一个飞书应用可以绑定多个主项目，一个主项目同时只绑定一个飞书应用。应用凭据只保存一份；
`APP_SECRET` 使用 AES-256-GCM 加密落库，密文完整性绑定内部应用 ID 与飞书 APP_ID。所有查询响应
只返回 `secret_configured: true`，不会返回 APP_SECRET 或密文。上述接口均要求
`Authorization: Bearer <MUTATION_API_TOKEN>`，生产环境还必须使用 HTTPS。

创建应用：

```http
POST /api/v1/admin/feishu/apps
Content-Type: application/json

{
  "app_id": "cli_example",
  "app_secret": "仅在本次请求传入",
  "display_name": "生态业务飞书应用"
}
```

轮换密钥或更新应用使用 `PUT /api/v1/admin/feishu/apps/{feishu_app_id}`，请求体增加
`is_active`。完整替换要求再次提供 APP_SECRET，避免出现无法判断“保留旧密钥还是写入空值”的歧义。

绑定项目：

```http
PUT /api/v1/admin/projects/1/feishu-app
Content-Type: application/json

{ "feishu_app_id": 2 }
```

解除绑定后，该项目恢复使用 `DEFAULT_FEISHU_APP_ID` 指定的数据库默认应用。旧部署未配置该变量时，
才回退使用环境变量 `LARK_APP_ID`、`LARK_APP_SECRET`。
工作流中的来源 Sheet 导入、主表与审核表同步和错误通知都会按项目选择数据处理应用。
审核通知与日报卡片使用项目所绑定审核配置中的应用；配置未指定独立应用时回退到项目数据应用。
项目绑定同时选择配置内的一项通知方案，因此切换绑定会一并切换应用、模板、群聊和审核员：

```http
PUT /api/v1/admin/projects/1/audit-config-binding
Content-Type: application/json

{
  "audit_config_id": 3,
  "audit_notification_target_id": 8
}
```

审核通知应用只负责发送卡片，待审核数据仍由项目数据处理应用读取，因此通知应用不需要访问项目多维表格。通知方案必须属于所选审核配置，数据库复合外键和绑定接口都会校验该约束。共享配置的修改会影响所有绑定项目，所以配置及绑定接口仅允许默认应用管理员调用。旧的 `audit-notice-feishu-app`、项目通知和项目审核员接口保留兼容，并同步修改当前绑定配置；新管理端应使用审核配置接口。

群列表和群成员接口可增加 `project_id` 或 `audit_config_id` 查询参数指定应用身份；带 `project_id` 时还可用
`app_usage=audit_notice` 解析项目当前审核通知应用。多维表数据表枚举继续使用 `project_id`。
电子表格格式化接口则在 JSON 请求体中增加可选 `project_id`。不传时均使用全局兜底应用。

`GET /projects/{project_id}` 会同时返回 `feishu_app`、`audit_notice_feishu_app`、`audit_config_binding`、`notification`、
`accounts`、`auditors` 和 `periods`；未绑定数据应用时 `feishu_app.uses_global_fallback=true`；
未绑定独立审核通知应用时 `audit_notice_feishu_app.uses_project_feishu_app=true`。
创建项目时通知配置必填：

```json
{
  "project_key": "ROK",
  "display_name": "[ROK]生态",
  "is_active": true,
  "notification": {
    "notification_receive_id_type": "chat_id",
    "notification_receive_id": "oc_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
    "audit_notice_card_template_id": "replace-with-audit-card-template-id",
    "audit_result_field": "审核结果",
    "login_notice_card_template_id": "replace-with-login-notice-card-template-id"
  }
}
```

账号和审核员分别通过其嵌套接口新增。一个项目最多一个默认账号；第一个账号会自动成为默认账号，
停用仍被启用期次引用的账号会返回 `409`。期次请求只包含期次自身字段、`xingtu_account_id`
和 `contents`；省略账号时使用项目默认账号。未知字段以及已经终结的旧通知字段会返回 `400`。
所有停用操作均保留历史数据。

### 卡片消息历史与撤回

错误日志、审核和日报卡片发送成功后，会保存消息摘要、发送时间、接收群信息和飞书 `message_id`。历史表不保存完整卡片内容或星图登录凭据。

```text
GET  /api/v1/admin/card-messages
POST /api/v1/admin/card-messages/{message_id}/recall
```

历史查询参数：

| 参数 | 类型 | 说明 |
| --- | --- | --- |
| `category` | string | 可选：`error_log`、`audit`、`daily_report` |
| `date_from` | date | 可选，北京时间发送日期起点，闭区间 |
| `date_to` | date | 可选，北京时间发送日期终点，闭区间 |
| `limit` | integer | 默认 50，范围 1..500 |
| `offset` | integer | 默认 0 |

查询示例：

```bash
curl "https://api.example.com/api/v1/admin/card-messages?category=error_log&date_from=2026-08-01&date_to=2026-08-06&limit=100" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN"
```

响应按 `sent_at` 从新到旧返回：

```json
[
  {
    "card_message_history_id": 12,
    "message_id": "om_xxxxxxxxxxxxxxxx",
    "category": "error_log",
    "summary": "ROK：星图数据拉取失败",
    "receive_id_type": "chat_id",
    "receive_id": "oc_xxxxxxxxxxxxxxxx",
    "project_name": "ROK",
    "activity_period_id": null,
    "sent_at": "2026-08-06T01:20:30Z",
    "last_recall_attempt_at": null,
    "recalled_at": null,
    "recall_error": null
  }
]
```

撤回示例：

```bash
curl -X POST \
  "https://api.example.com/api/v1/admin/card-messages/om_xxxxxxxxxxxxxxxx/recall" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN"
```

撤回成功后接口返回更新后的历史记录，并写入 `recalled_at`。对已经撤回的记录再次调用会直接返回成功，不重复请求飞书。飞书拒绝撤回时接口返回错误，同时保存 `last_recall_attempt_at` 和 `recall_error`，便于排查消息权限或飞书撤回时限。

### 运行历史、失败补偿和隔离区

```text
GET  /api/v1/admin/status
GET  /api/v1/admin/periods/statuses
GET  /api/v1/admin/workflow-runs
GET  /api/v1/admin/workflow-runs/{workflow_run_id}/steps
GET  /api/v1/admin/failed-sources
POST /api/v1/admin/failed-sources/{feishu_source_id}/retry
POST /api/v1/admin/failed-sources/{feishu_source_id}/ignore
GET  /api/v1/admin/quarantine
POST /api/v1/admin/live-sessions/normalize
```

重试接口只处理指定来源并受 PostgreSQL 全局工作流锁保护；忽略后自动队列不再处理该来源。
隔离行在同一业务键后续成功入库时自动标记 `resolved_at`。

直播数据规整接口根据开播时间，将记录归入同一主项目下 `task_month` 对应的活动期次。同一目标期次已有相同 `直播间ID` 时删除错期副本，否则移动记录并关联目标期次的飞书来源。由于星图源中的 `SDxxx` 会跨项目、跨月份复用，唯一范围是“主项目 + 活动月份 + 直播间ID”，不是全平台 ID。

默认仅预览：

```bash
curl -X POST "https://api.example.com/api/v1/admin/live-sessions/normalize" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"dry_run":true,"project_id":1,"activity_period_id":10}'
```

确认返回的 `duplicate_rows_removed`、`rows_moved` 和 `unresolved_rows` 后，将 `dry_run` 改为 `false` 执行。找不到目标期次或目标飞书来源的记录不会被删除。

活动状态更新示例：

```bash
curl -X PATCH "https://api.example.com/api/v1/admin/projects/1/periods/1/status" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "is_active": true,
    "need_trace": true,
    "morning_review_enabled": false,
    "periodic_sync_enabled": true
  }'
```

`contents` 是当前期次的完整启用内容配置，可以只传一个 `live`，也可以只传一个 `video`；
不要求直播和视频同时存在。更新期次时，未出现在 `contents` 中的旧内容类型会被停用，并且不再参与
星图导出、数据库/飞书表同步、夜间审核结果同步和审核通知。`contents` 至少保留一个内容类型。

特殊内容类型不需要审核表时，可以省略 `tables.audit_table_id`、传 JSON `null` 或空字符串；服务会
统一保存为数据库 `NULL`。该内容仍正常写入业务主表，但会跳过审核表写入、night 审核结果回写和
morning 待审核数量统计。不要把字符串 `"NULL"` 当作表 ID。

完整期次配置使用 `workflows.morning_workflow_enabled=false`，状态接口使用
`morning_review_enabled=false`，表示该期次不发送 morning 审核通知，但不影响直播或视频的星图拉取
和数据同步。两个入口也兼容更直观的输入别名 `audit_notice_enabled`。

期次详情返回期次固有配置和其下直播/视频内容配置。旧 `/admin/activities*` 和全局
`/admin/auditors*` 已移除；这是 1.0.0 的不兼容收口，不提供别名路由。

## 创作者网站公开查询

以下两个接口不需要 Authorization，沿用服务的 CORS 域名配置。响应不包含 UID、作品明细、审核扩展字段或业务配置。原来的项目、内容、视频、直播及门槛查询接口仍需鉴权。

### `GET /api/v1/queries/public/projects`

无参数。返回项目 1、2、3 中项目与期次均启用的记录，按期次 ID 降序。浏览器可按项目过滤、校验 URL 中的项目和期次归属。示例：

```json
[
  {"project_id":1,"activity_period_id":68,"period":"万国26年12月第十九期"},
  {"project_id":2,"activity_period_id":67,"period":"万龙11月18期"},
  {"project_id":3,"activity_period_id":61,"period":"26年10月·第二期"}
]
```

服务端列表缓存无 TTL。每次读取只核对数据库版本，版本变化后按需重载。同版本并发加载合并，不因指标同步刷新。项目或期次启停、期次增删、改名或变更归属等操作由数据库触发器维护版本。响应带 `ETag` 和 `Cache-Control: public, no-cache`（可存储，复用前须验证）。浏览器可自动验证，手动传 `If-None-Match` 命中时返回 304，无响应体。

### `POST /api/v1/queries/public/summary`

只接受两个正整数。多传条件、门槛或 UID 返回 400。项目与期次不匹配、未启用或没有公开汇总（包括项目 2）返回 404。只统计审核通过数据，使用常规查询缓存（工作流写入后失效，最长 5 分钟）。下例均为展示结构的示例，不是固定值。

```js
async function summary(project_id, activity_period_id) {
  const response = await fetch("https://api.example.com/api/v1/queries/public/summary", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ project_id, activity_period_id }),
  });
  const data = await response.json();
  if (!response.ok) throw new Error(data.message);
  return data;
}
```

ROK：`await summary(1, 68)`。分别按作者最新累计播放量合计 < 100000、主播时长加权 ACU < 10 取分母。分母不大于 0 时不展示占比。

```json
{"summary":{"total_play_count":1499144,"total_live_exposure_pv":55132}}
```

塔塔：`await summary(3, 61)`。一次请求替代配置查询及视频、直播明细分页。

```json
{
  "strategy":{"total":14631075,"participants":50,"cutoffs":[{"top":3,"value":1163093},{"top":10,"value":598516},{"top":30,"value":51710}]},
  "creative":{"total":5699461,"participants":56,"cutoffs":[{"top":3,"value":628325},{"top":10,"value":71047},{"top":30,"value":4811}]},
  "acu":{"participants":41,"cutoffs":[{"top":3,"value":81.74059254651257},{"top":10,"value":33.089955757636545},{"top":30,"value":6.185813244666113}]},
  "live":{"total":1175568},
  "eligibleLive":{"total":787191}
}
```

- 攻略、二创按作者累计每个视频的最新播放量。双标签分别计入两类。主播 ACU 按时长加权，排除 ACU 缺失或时长非正的场次。
- 排名仅统计正值，按降序取第 3、10、30 名，不足则取末位，无人则返回 null。前端以个人值大于等于门槛判断，含并列，多个相应 UID 时不展示个人名次。
- 直播总 PV 累加全部过审场次的 `live_exposure_pv`。按主播和北京时间开播日期合计，当天过审时长 **≥ 3600 秒** 即算有效天。有效天 ≥ 15、总时长 ≥ 45 小时、总 PV ≥ 20000 时，该主播的过审总 PV 计入达标池。

## 查询接口

### `GET /api/v1/admin/live-sessions/{live_room_id}/replay-url`

按直播场次 ID 查询数据库最近同步的回放链接。自 3.9.1 起仅接受内部只读 Token：
`Authorization: Bearer <INTERNAL_API_TOKEN>`；`MUTATION_API_TOKEN`、`ADMIN_API_TOKEN`、
飞书登录 JWT、临时 Token 和登录态上传 Token 均不能代替内部只读 Token。未配置内部 Token
时返回 503。接口路径保持不变，其他管理接口的权限不变。

```bash
curl -H "Authorization: Bearer <INTERNAL_API_TOKEN>" \
  "https://api.example.com/api/v1/admin/live-sessions/001234/replay-url"
```

响应直接为 URL 字符串，例如 `"https://www.xingtu.cn/player?code=abc123"`；未找到、链接为空、
链接无效或星图 `player?code=` 中 code 为空时，响应为 HTTP 200 和 JSON `null`，不是字符串
`"NULL"`。ID 按字符串处理，保留前导零。

可选 `?content_config_id=42` 只查指定内容配置。同一场次在多个配置中出现时，不传该参数
默认取 `last_seen_at` 最新的一条（相同时按内容配置 ID 降序）；最新记录没有链接时不回退旧链接。
结果最多缓存 5 分钟，业务写工作流后通过现有共享版本失效；本次未调整其他接口缓存。
此接口不向星图重新申请链接，返回的已同步链接仍受星图有效期限制。

新管理前端应优先使用统一分页接口：

```text
GET /api/v1/queries/v2/videos
GET /api/v1/queries/v2/videos/label-summary
GET /api/v1/queries/v2/live-sessions
GET /api/v1/queries/v2/feishu-sources
```

它们统一返回 `{ "ok": true, "data": [], "meta": { "total", "has_more", "next_cursor" } }`，
分页接口统一支持 `activity_period_id`、`content_config_id`、`status`、`date_from`、`date_to`、
`search`、`limit`、`offset` 和优先级更高的 `cursor`。视频接口额外支持 `label`：该参数对
去除首尾空白后的完整标签做忽略大小写精确匹配；`search` 会同时模糊搜索视频 ID、标题、
作者名称和标签。旧裸数组接口继续保留兼容。

直播 V1/V2 共用 `LiveSessionDto`，同时返回 `acu: number | null` 和
`live_duration_seconds: number | null`。时长为数据库真实秒数，缺失时为 `null`，不会补零。
前端按相同筛选条件遍历全部分页后，可按 `anchor_uid` 计算
`Σ(acu × live_duration_seconds) / Σ(live_duration_seconds)`：仅纳入 ACU 非空且时长大于 0
的场次，ACU 为 0 仍纳入；没有有效场次时结果为 `null`。例如 ACU 为 100、10，时长为
60、540 秒时，结果为 19。临时直播接口也返回同一数据库时长字段。

`date_from`/`date_to` 都按 `Asia/Shanghai` 业务日期解释。视频列表筛选发布时间，直播列表筛选
开播时间；开始日从 `00:00:00` 起，结束日包含到 `23:59:59` 以及其后的小数秒。实现使用
“结束日下一天 00:00:00 之前”的半开区间，因此不会漏掉带微秒的记录，也不会包含下一日零点。
若 `date_from > date_to`，接口返回 `400 bad_request`。

### `GET /api/v1/queries/projects`

精简项目列表见“项目汇报”章节。该接口返回当前启用期次的 `activity_period_id`、`project_id`、
`project_key`、`project_display_name` 和 `period`，无分页。

### `GET /api/v1/queries/periods`

查询启用中的活动期次配置。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/periods"
```

响应示例：

```json
[
  {
    "activity_period_id": 1,
    "project_id": 1,
    "project_key": "ROK",
    "project_display_name": "[ROK]生态",
    "period": "2026年7月第十四期",
    "period_code": "rok-2026-07-p14",
    "xingtu_account_id": "demo-xingtu-account",
    "task_month": "2026-07-01",
    "bitable_url": "https://example.feishu.cn/wiki/xxx",
    "need_trace": true,
    "morning_review_enabled": true,
    "periodic_sync_enabled": true,
    "tracking_start_date": "2026-07-01",
    "tracking_end_date": "2026-08-15"
  }
]
```

`tracking_end_date` 表示业务追踪的最后日期。最后一次自动更新发生在结束日北京时间
`23:59:59`，次日起不再拉取星图，也不会再读取旧 Sheet、更新业务多维表或发送自动审核通知。

### `GET /api/v1/queries/contents`

查询活动直播/视频内容配置。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/contents"
```

响应示例：

```json
[
  {
    "content_config_id": 1,
    "activity_period_id": 1,
    "period": "2026年7月第十四期",
    "content_type": "video",
    "xingtu_task_id": "demo-video-task-id",
    "xingtu_task_name": "短视频-万国觉醒2026年7月执政官创作营",
    "source_spreadsheet_url": "https://example.larksuite.com/sheets/ExampleSpreadsheetToken",
    "manual_table_id": "tblExampleVideoManual",
    "main_table_id": "tblExampleVideoMain",
    "audit_table_id": null,
    "sync_enabled": true,
    "trace_enabled": true
  }
]
```

### `GET /api/v1/queries/feishu-sources`

查询星图导出的飞书 Sheet 来源。

查询参数：支持 `limit`、`offset`。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/feishu-sources?limit=50&offset=0"
```

响应示例：

```json
[
  {
    "feishu_source_id": 101,
    "content_config_id": 1,
    "content_type": "video",
    "feishu_sheet_url": "https://example.larksuite.com/sheets/ExampleSpreadsheetToken",
    "trigger_type": "morning",
    "stat_date": "2026-07-05",
    "pulled_at": "2026-07-05T10:00:12+08:00",
    "is_daily_final": false,
    "import_status": "imported",
    "imported_row_count": 2660
  }
]
```

`import_status` 常见值：

| 值 | 说明 |
| --- | --- |
| `pending` | 已拿到链接，待导入 |
| `imported` | 已导入 |
| `failed` | 导入失败，可通过补偿导入重试 |
| `partial` | 有效行已导入，缺失业务时间等异常行已进入隔离区 |

### `GET /api/v1/queries/pending-summary`

查询飞书来源待导入/失败数量。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/pending-summary"
```

响应示例：

```json
{
  "pending_sources": 2,
  "failed_sources": 1
}
```

### `GET /api/v1/queries/videos`

查询视频/图文基础内容数据。

查询参数：支持 `limit`、`offset`。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/videos?limit=50&offset=0"
```

响应示例：

```json
[
  {
    "content_config_id": 1,
    "video_id": "demo-content-id",
    "publish_time": "2026-07-05T09:30:00",
    "author_name": "作者名称",
    "author_uid": "123456",
    "title": "视频标题",
    "audit_result": null,
    "label": null,
    "last_seen_at": "2026-07-05T10:02:30+08:00"
  }
]
```

### `GET /api/v1/queries/video-metrics`

查询视频每日追踪指标。

查询参数：支持 `limit`、`offset`。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/video-metrics?limit=50&offset=0"
```

响应示例：

```json
[
  {
    "content_config_id": 1,
    "stat_date": "2026-07-05",
    "video_id": "demo-content-id",
    "play_count": 1200,
    "valid_play_count": 900,
    "like_count": 88,
    "comment_count": 12,
    "share_count": 6,
    "is_daily_final": false,
    "imported_at": "2026-07-05T10:03:12+08:00"
  }
]
```

说明：当前只有视频写入每日追踪指标；直播只保存最新场次数据。星图中不存在的手动登记视频同步时也会写入播放量快照：`播放量`有值时保存实际值，缺失时保存 `0`，其他未提供的指标保持为 `null`。同一稿件同时存在于星图和手动登记表时使用星图数据。

### `GET /api/v1/queries/video-trace-metrics`

查询视频每次星图追踪导入的快照指标。这个接口读取历史导入表，适合查看 09:00、13:00、18:00、23:59:59 固定拉取和手动触发留下的快照数据。

查询参数：支持 `content_config_id`、`video_id`、`author_uid`、`author_name`、`label`、`date`、`date_from`、`date_to`、`limit`、`offset`。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/video-trace-metrics?content_config_id=1&video_id=demo-content-id&date=2026-07-05&limit=100"
```

响应示例：

```json
[
  {
    "feishu_source_id": 12,
    "content_config_id": 1,
    "stat_date": "2026-07-05",
    "video_id": "demo-content-id",
    "trigger_type": "periodic",
    "pulled_at": "2026-07-05T12:01:00+08:00",
    "is_daily_final": false,
    "play_count": 1200,
    "valid_play_count": 900,
    "like_count": 88,
    "valid_like_count": 70,
    "comment_count": 12,
    "share_count": 6,
    "component_click_count": 3,
    "android_activate_count": 1,
    "ios_activate_count": 0,
    "reservation_success_count": 0,
    "reservation_install_complete_count": 0,
    "follower_increase_count": 4,
    "like_rate": 0.073333,
    "comment_rate": 0.01,
    "imported_at": "2026-07-05T12:03:12+08:00"
  }
]
```

### `GET /api/v1/queries/live-sessions`

查询直播场次最新数据。

查询参数：支持 `limit`、`offset`。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/live-sessions?limit=50&offset=0"
```

响应示例：

```json
[
  {
    "content_config_id": 2,
    "live_room_id": "demo-content-id",
    "start_time": "2026-07-05T20:00:00",
    "anchor_name": "主播名称",
    "anchor_uid": "123456",
    "title": "直播标题",
    "cumulative_viewer_count": 5600,
    "live_exposure_pv": 8800,
    "acu": 82.5,
    "live_duration_seconds": 3600,
    "audit_result": null,
    "last_seen_at": "2026-07-05T23:59:59+08:00"
  }
]
```

说明：`live_exposure_pv` 来自星图字段 `直播曝光pv`，业务展示名为“场观PV”；`cumulative_viewer_count` 继续保留，用于兼容旧数据和旧前端。

## 分析查询接口

分析查询接口都支持 5 分钟服务端缓存；任一写工作流结束时无论最终成功或失败都会失效缓存，
数据库版本号会让其他实例同时绕过旧缓存。

视频通用筛选参数：

| 参数 | 类型 | 说明 |
| --- | --- | --- |
| `content_config_id` | integer | 限定某一期活动的视频配置 |
| `video_id` | string | 精确筛选视频 ID，仅视频详情/汇总接口支持 |
| `author_uid` | string | 精确筛选作者 uid |
| `author_name` | string | 模糊筛选作者名称 |
| `label` | string | 忽略大小写精确筛选审核标签 |
| `date` | date | 指定单日，优先于 `date_from`/`date_to` |
| `date_from` | date | 日期区间开始，闭区间 |
| `date_to` | date | 日期区间结束，闭区间 |
| `limit` | integer | 返回条数，详情接口默认 50，增长榜默认 20 |
| `offset` | integer | 分页偏移，仅详情接口支持 |

视频指标类接口的 `date`/`date_from`/`date_to` 按北京时间业务日筛选 `stat_date`，范围两端均
包含；发布时间列表则按上文的 `00:00:00` 至 `23:59:59` 语义筛选。所有接口都会拒绝反向日期
范围。

### `GET /api/v1/queries/v2/videos/label-summary`

按审核标签生成视频周报数据。`date_from` 和 `date_to` 必填，最长允许 366 天；还可使用
`activity_period_id`、`content_config_id`、`status` 和 `label` 缩小范围。空或全空白标签会单独
归到 `label=null`、`label_name="未标注"`。

- `published_video_count`：发布时间落在北京时间范围内的稿件数。
- `active_video_count`：范围内至少出现过一天指标快照的稿件数。
- `author_count`：该标签下上述发布或活跃稿件涉及的去重作者数。
- `*_growth`：对每日累计快照与前一日快照做非负差值后，在范围内求和。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/v2/videos/label-summary?activity_period_id=1&date_from=2026-08-03&date_to=2026-08-09"
```

响应示例：

```json
{
  "ok": true,
  "range": {
    "timezone": "Asia/Shanghai",
    "date_from": "2026-08-03",
    "date_to": "2026-08-09",
    "start_at": "2026-08-03T00:00:00",
    "end_at": "2026-08-09T23:59:59"
  },
  "data": [
    {
      "label": "攻略",
      "label_name": "攻略",
      "published_video_count": 18,
      "active_video_count": 42,
      "author_count": 31,
      "play_growth": 860000,
      "valid_play_growth": 610000,
      "like_growth": 23000,
      "comment_growth": 1700,
      "share_growth": 920
    },
    {
      "label": null,
      "label_name": "未标注",
      "published_video_count": 2,
      "active_video_count": 3,
      "author_count": 3,
      "play_growth": 12000,
      "valid_play_growth": 8000,
      "like_growth": 320,
      "comment_growth": 28,
      "share_growth": 16
    }
  ],
  "total": {
    "published_video_count": 20,
    "active_video_count": 45,
    "play_growth": 872000,
    "valid_play_growth": 618000,
    "like_growth": 23320,
    "comment_growth": 1728,
    "share_growth": 936
  }
}
```

`total` 中不提供作者数，因为同一作者可能出现在多个标签下，直接相加会重复计数。若只需要
某个标签，可传 `label=攻略`；标签筛选同样会命中标签检索索引。

### `GET /api/v1/queries/videos/with-metrics`

查询视频基础信息 + 每日线性指标。`metrics` 按 `stat_date` 升序返回，并包含按上一条实际快照计算的增量。手动登记视频完成同步后也会包含播放量指标；播放量字段缺失时为 `0`，有值时返回实际数值。尚未重新同步的历史手动视频仍会返回基础信息，此时 `metrics` 可能为空数组。

`metrics_mode` 可选值：

- `history`（默认）：保留每日快照和增量；增量基线为上一条实际快照，可能跨缺日，也可能早于筛选范围。用于增长卡片、趋势图和同期增长对比。
- `latest`：每个视频只返回筛选指标日期范围内最后一条快照，不计算增长，`play_increment`、`like_increment`、`comment_increment` 均为 JSON `null`。保留最新快照本身的 `null`，不以旧的非空值回补。用于视频表格、KOC 和当前累计量汇总，避免为这些场景翻页读取完整历史。

两种模式使用相同的内容/作者/标签筛选、视频分页和排序；`date` 优先于 `date_from`/`date_to`，它们筛选的是指标日期，不是视频发布时间。完全无快照的视频仍返回 `metrics: []`；已有快照但范围内无快照的视频不返回。`latest_*_count` 始终取返回范围内最后一条快照，不能将不同日期的累计快照相加。

只读取当前累计量的请求示例：

```bash
curl "https://api.example.com/api/v1/queries/videos/with-metrics?content_config_id=139&metrics_mode=latest&limit=500&offset=2000"
```

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/videos/with-metrics?content_config_id=1&date_from=2026-07-01&date_to=2026-07-07&limit=20"
```

响应示例：

```json
[
  {
    "content_config_id": 1,
    "video_id": "demo-content-id",
    "publish_time": "2026-07-05T09:30:00",
    "author_name": "作者名称",
    "author_uid": "123456",
    "title": "视频标题",
    "audit_result": null,
    "label": null,
    "latest_play_count": 1800,
    "latest_like_count": 120,
    "latest_comment_count": 16,
    "metrics": [
      {
        "stat_date": "2026-07-05",
        "play_count": 1200,
        "valid_play_count": 900,
        "like_count": 88,
        "comment_count": 12,
        "share_count": 6,
        "play_increment": 300,
        "like_increment": 20,
        "comment_increment": 3,
        "is_daily_final": false,
        "imported_at": "2026-07-05T10:03:12+08:00"
      }
    ]
  }
]
```

### `GET /api/v1/queries/videos/summary`

查询视频播放量、点赞量、评论量、稿件数量、作者数量汇总。播放/点赞/评论按每日增量口径汇总，避免区间内多天快照重复计算。

本接口仍保留增长口径，`metrics_mode` 不改变该口径。当前累计量应读取 `with-metrics?metrics_mode=latest` 并按视频最后快照汇总；每日增量、增长榜和标签周报不能直接替换为当前累计量。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/videos/summary?content_config_id=1&date_from=2026-07-01&date_to=2026-07-07"
```

响应示例：

```json
{
  "play_count": 350000,
  "like_count": 12000,
  "comment_count": 900,
  "content_count": 2660,
  "author_count": 1800
}
```

直播通用筛选参数：

| 参数 | 类型 | 说明 |
| --- | --- | --- |
| `content_config_id` | integer | 限定某一期活动的直播配置 |
| `anchor_uid` | string | 精确筛选主播 uid |
| `anchor_name` | string | 模糊筛选主播名称 |
| `date` | date | 指定开播日期，优先于 `date_from`/`date_to` |
| `date_from` | date | 开播日期区间开始，闭区间 |
| `date_to` | date | 开播日期区间结束，闭区间 |

### `GET /api/v1/queries/lives/summary`

查询直播场观 PV、ACU 平均值、直播场次数量、主播数量汇总。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/lives/summary?content_config_id=2&date=2026-07-05"
```

响应示例：

```json
{
  "live_exposure_pv": 560000,
  "avg_acu": 82.5,
  "live_session_count": 54,
  "anchor_count": 48
}
```

### `GET /api/v1/queries/videos/top-growth`

查询指定范围内播放量增长最快的前 N 条内容。增长量按每日播放增量求和。

请求示例：

```bash
curl "https://api.example.com/api/v1/queries/videos/top-growth?content_config_id=1&date_from=2026-07-01&date_to=2026-07-07&limit=10"
```

响应示例：

```json
[
  {
    "content_config_id": 1,
    "video_id": "demo-content-id",
    "publish_time": "2026-07-05T09:30:00",
    "author_name": "作者名称",
    "author_uid": "123456",
    "title": "视频标题",
    "audit_result": null,
    "label": null,
    "play_growth": 120000,
    "avg_daily_play_growth": 17142.85,
    "metric_days": 7,
    "latest_play_count": 350000,
    "latest_stat_date": "2026-07-07"
  }
]
```

## 按作品 ID 查询审核信息

两个接口均使用 `Authorization: Bearer <INTERNAL_API_TOKEN>`。

```http
GET /api/v1/queries/audit-results?video_id=00123
GET /api/v1/queries/audit-results?live_room_id=00456
```

单条查询在 `video_id`（视频稿件 ID）和 `live_room_id`（直播场次 ID）中选择一个。

```http
POST /api/v1/queries/audit-results/batch
Content-Type: application/json

{"video_ids":["00123","00124"],"live_room_ids":["00456"],"limit":500}
```

Batch 支持单种或混合 ID，至少传一个。ID 按字符串精确匹配，保留前导零，首尾空格会清理，同类型重复 ID 会去重。每个 ID 最长 256 字节。接口不设 ID 数量上限，服务端每批最多查询 100 个 ID。JSON 请求体上限为 1 MiB。

两个接口均返回 `{data, meta}`。`data` 中每条记录包含 `content_type`、`video_id` 或 `live_room_id`、`project_id`、`activity_period_id`、`content_config_id`、`audit_result`、`label` 和 `audit_extra`。审核结果或标签缺失时为 `null`，扩展 JSON 移除顶层 `key`。相同 ID 在不同期次或项目命中时，返回每条记录及其归属。无匹配时 `data` 为空。

`limit` 默认 50，范围 1..500，`offset` 默认 0。分页作用于全部命中记录，先按类型（直播在前），再按 ID 和内容配置 ID 排序。取下一页时保留原 ID 参数或数组，把 `meta.next_offset` 传为 `offset`。

## KOC 期次数据

期次新增、完整替换和详情接口支持 `settlement_table_id`（结算表）与 `special_handling_table_id`（特殊处理表），都选自本期 `bitable_url`，可独立留空。管理前端在期次编辑页选表，保存后从期次列表的「KOC 数据」执行同步或查询。完整替换时请保留仍在使用的表 ID。更换或清空绑定会立即清除对应的旧快照，更换多维表地址会清除两张快照。

| POST 接口 | 权限 | 作用 |
| --- | --- | --- |
| `/api/v1/workflows/settlement/sync` | 项目管理 | 同步结算表 |
| `/api/v1/workflows/special-handling/sync` | 项目管理 | 同步特殊处理表 |
| `/api/v1/queries/v2/koc/search` | 期次和 key | 查询两张快照 |
| `/api/v1/queries/v2/audit-extra/search` | 仅按期次和 key 查询可匿名 | 查询视频、直播及最新汇总 |

两条同步接口都接收 `{"activity_period_id":67}`，成功返回期次 ID 和 `records_synced`。使用项目的数据应用读取整张表，校验成功后仅替换当前期次对应的快照。空表同步成功会清空该快照。读取失败、无效行和重复组合会中止本次写入。

每行使用 `uid`（也接受 `UID`、`koc_uid`）和 `key`，其余列保存到 `content`。两表各自按期次、UID 和 key 联合唯一。建议 UID 和 key 用文本列，保留前导零。相同 key 在同一期次匹配多个 UID 时，持有该 key 的人能看到这些 UID 对应的全部公开内容。生产环境请使用足够长的随机 key，避免可枚举的短码。

两条只读接口都接受以下匿名请求体。浏览器按 `CORS_DOMAIN` 配置放行。请使用 HTTPS、`Content-Type: application/json`，匿名请求省略 `Authorization`，不要将 key 放入 URL。

```json
{
  "project_id": 2,
  "activity_period_id": 67,
  "conditions": { "key": "00123" },
  "limit": 500,
  "offset": 0
}
```

也可简写为 `{"activity_period_id":67,"key":"00123"}`。传入 `project_id` 时必须匹配期次归属。匿名请求仅接受单个非空字符串 key，区分大小写，不能附加其他条件或审核状态。查询结果不回显查询 key。对象和数组会递归移除以尖括号包裹的字段以及字段名中含 `<x>` 的列，包含 JSON 对象或数组的文本列也会过滤。

KOC 查询返回 `activity_period_id`、`settlements` 和 `special_handlings`。后两项都是 `{koc_uid, content}` 数组，各自按 UID 排序和分页，默认全部返回，指定 limit 时每表最多 500 行。无匹配时对应数组为空。审核查询默认每类返回 100 条，最多 500 条，匿名未命中统一返回 404。

## audit_extra 扩展查询

### `POST /api/v1/queries/v2/audit-extra/search`

按主项目、活动期次和一个或多个 `audit_extra` 条件查询视频、直播最新详情及汇总。除上述匿名精确查询外均需项目读取权限。多个条件使用 AND，字符串、数字和布尔值按业务 JSON 类型精确匹配。

飞书返回的 `{ "type": 1, "value": [{ "text": "..." }] }` 传输包装会在入库前转换为普通字符串；数字和布尔值也会去掉 `type/value` 外壳并保留原类型。因此客户端只传业务值，不要传飞书富文本结构。

顶层字段名 `key` 属于机密字段：可以作为筛选条件，但不会出现在过滤条件回显、视频详情、直播详情或查询缓存中。

```bash
curl -X POST "https://api.example.com/api/v1/queries/v2/audit-extra/search" \
  -H "Authorization: Bearer ${JWT}" \
  -H "Content-Type: application/json" \
  -d '{
    "project_id": 1,
    "activity_period_id": 2,
    "conditions": {
      "rok_key": "ROK",
      "key": "<保密值>"
    },
    "audit_result": "审核通过",
    "limit": 100,
    "offset": 0
  }'
```

汇总中的 `total_play_count` 是每个命中视频最新指标快照的播放量之和；`total_live_exposure_pv` 只统计直播的 `live_exposure_pv`。

### `POST /api/v1/queries/v2/audit-extra/live-pv/weighted-acu-below`

先在指定主项目和活动期次中应用可选的 `audit_extra` 条件与审核结果，再按非空 `anchor_uid` 聚合直播数据。每个 UID 的加权平均 ACU 计算方式为：

```text
Σ(acu × live_duration_seconds) / Σ(live_duration_seconds)
```

只有同时具有 ACU 且 `live_duration_seconds > 0` 的场次参与加权平均计算。完全没有有效 ACU/时长组合的 UID 不参与门槛判断，避免把未知数据误判为低 ACU。筛出加权平均 ACU 严格小于 `weighted_average_acu_lt` 的 UID 后，接口汇总这些 UID 在相同 `audit_extra`、审核结果和期次范围内全部场次的 `live_exposure_pv`；选中 UID 缺少 ACU 的其他场次仍计入最终 PV。

`conditions` 可以省略或传 `{}`，表示不限制 `audit_extra`。顶层机密条件 `key` 仍可用于筛选，但不会在响应中回显，也不会进入查询缓存键。

```bash
curl -X POST "https://api.example.com/api/v1/queries/v2/audit-extra/live-pv/weighted-acu-below" \
  -H "Content-Type: application/json" \
  -d '{
    "project_id": 1,
    "activity_period_id": 2,
    "conditions": {
      "rok_key": "ROK"
    },
    "audit_result": "审核通过",
    "weighted_average_acu_lt": 10
  }'
```

响应示例：

```json
{
  "ok": true,
  "scope": {
    "project_id": 1,
    "project_key": "rok",
    "project_display_name": "ROK 生态",
    "activity_period_id": 2,
    "period": "2026年8月第十五期",
    "period_code": "rok-2026-08-p15"
  },
  "filters": {
    "conditions": {
      "rok_key": "ROK"
    },
    "audit_result": "审核通过",
    "weighted_average_acu_lt": 10.0
  },
  "summary": {
    "candidate_user_count": 38,
    "evaluated_user_count": 36,
    "selected_user_count": 9,
    "selected_live_session_count": 21,
    "total_live_exposure_pv": 582100
  }
}
```

字段说明：

- `candidate_user_count`：筛选范围内具有非空 `anchor_uid` 的 UID 数量。
- `evaluated_user_count`：至少有一场可参与加权计算的 UID 数量。
- `selected_user_count`：加权平均 ACU 严格低于门槛的 UID 数量。
- `selected_live_session_count`：选中 UID 在筛选范围内的全部直播场次数。
- `total_live_exposure_pv`：这些直播场次的业务场观 PV 总和，只使用 `live_exposure_pv`。

### `POST /api/v1/queries/v2/audit-extra/video-play/author-total-below`

先在指定主项目和活动期次中应用可选的 `audit_extra` 条件与审核结果，再按非空 `author_uid` 聚合视频。每条视频只取 `stat_date` 最新、同日 `imported_at` 最新的一条 `video_daily_metric`，然后将最新 `play_count` 按 UID 相加。

筛出 UID 总播放量严格小于 `author_total_play_count_lt` 的用户后，接口返回这些 UID 的视频数量和总播放量。没有指标或最新 `play_count` 为空的视频按 `0` 参与聚合，因此在正数门槛下，对应 UID 也可能被选中。空 `author_uid` 不参与统计。

```bash
curl -X POST "https://api.example.com/api/v1/queries/v2/audit-extra/video-play/author-total-below" \
  -H "Content-Type: application/json" \
  -d '{
    "project_id": 1,
    "activity_period_id": 2,
    "conditions": {
      "rok_key": "ROK"
    },
    "audit_result": "审核通过",
    "author_total_play_count_lt": 100000
  }'
```

响应示例：

```json
{
  "ok": true,
  "scope": {
    "project_id": 1,
    "project_key": "rok",
    "project_display_name": "ROK 生态",
    "activity_period_id": 2,
    "period": "2026年8月第十五期",
    "period_code": "rok-2026-08-p15"
  },
  "filters": {
    "conditions": {
      "rok_key": "ROK"
    },
    "audit_result": "审核通过",
    "author_total_play_count_lt": 100000
  },
  "summary": {
    "candidate_user_count": 143,
    "selected_user_count": 51,
    "selected_video_count": 126,
    "selected_video_with_metric_count": 121,
    "total_play_count": 1836500
  }
}
```

字段说明：

- `candidate_user_count`：筛选范围内具有非空 `author_uid` 的 UID 数量。
- `selected_user_count`：UID 最新视频总播放严格低于门槛的用户数量。
- `selected_video_count`：选中 UID 在筛选范围内的视频数量。
- `selected_video_with_metric_count`：选中视频中至少具有一个指标快照的视频数量。
- `total_play_count`：选中 UID 的视频最新播放量总和。

## 缓存说明

配置和汇总等查询使用 5 分钟服务端内存缓存；明细分页、视频追踪指标与视频明细加指标查询
直接从数据库读取，避免大量不同分页和筛选组合占据缓存。缓存值是 zstd level 1 压缩后的 JSON，
按压缩后的实际字节数执行 32 MiB 容量淘汰，单条超过 512 KiB 的查询结果不缓存；
命中时在服务端透明解压，客户端响应结构不变。损坏条目会被自动
丢弃并重新查询。缓存通过 PostgreSQL revision 实现跨实例失效。以下写操作
结束后无论最终成功或失败都会尝试失效缓存，避免部分提交后继续展示旧数据：

- `POST /api/v1/xingtu/sessions`
- `POST /api/v1/workflows/{kind}/run`
- `POST /api/v1/workflows/manual-sync/run`
- `POST /api/v1/workflows/audit-results/sync`
- `POST /api/v1/workflows/pending/import`

调度器每轮执行结束后也会失效共享缓存。

## 常用调试命令

```bash
# 健康检查
curl "https://api.example.com/health"

# 上传星图登录态
curl -X POST "https://api.example.com/api/v1/xingtu/sessions" \
  -H "Authorization: Bearer $XINGTU_SESSION_UPLOAD_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"xingtu_account_id":"demo-xingtu-account","cookie":"...","csrf_token":"..."}'

# 执行每日早工作流
curl -X POST "https://api.example.com/api/v1/workflows/morning/run" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN"

# 手动将审核表结果同步到数据库
curl -X POST "https://api.example.com/api/v1/workflows/audit-results/sync" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN"

# 只同步直播、视频手动登记数据
curl -X POST "https://api.example.com/api/v1/workflows/manual-sync/run" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN"

# 补偿导入 pending/failed 来源
curl -X POST "https://api.example.com/api/v1/workflows/pending/import" \
  -H "Authorization: Bearer $MUTATION_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"limit":200}'
```
