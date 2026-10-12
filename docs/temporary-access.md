# 临时项目 UID 只读访问

临时 Token 用于向外部使用者开放一个项目中指定作者或主播的数据。每个 Token 绑定一个
`project_id` 和一组 UID，允许查询这些 UID 在该项目全部期次中的视频最新指标、视频每日指标、
直播最新数据和按开播日汇总的数据。查询时可以进一步限定期次、UID 或日期。

临时 Token 使用独立接口和身份认证，不会获得看板管理、工作流、星图登录态、飞书配置或
其他项目的权限。数据来自数据库当前已同步的记录，查询接口不会触发星图或飞书同步。

## 权限与生命周期

- 只有通过主应用（默认飞书应用）登录的用户 JWT 可以创建、列出、调整 UID 或撤销临时 Token。
- 非主应用的 JWT 即使拥有项目管理权限，也不能管理临时 Token。
- `MUTATION_API_TOKEN`、兼容的 `ADMIN_API_TOKEN`、`INTERNAL_API_TOKEN`、应用 Token
  及临时 Token 自身不能管理临时 Token。
- 生成的 Token 为随机不透明字符串，以 `tmp_` 开头。服务端只存储 SHA-256 摘要和脱敏前缀，
  创建成功时只返回一次明文；管理列表不能找回明文。
- 每次临时查询都检查数据库授权、撤销状态和有效期。撤销或有限有效期到期后立即拒绝后续访问，
  不会另外签发具有更长生命周期的 JWT。
- 有限有效期默认 24 小时，最长 180 天；也可选择永久有效。永久 Token 的 `expires_at` 为
  `null`，仍受项目、UID 和实时撤销校验约束。
- Token 的项目和有效期在创建后固定。UID 授权列表可直接修改，保留原 Token，后续请求
  实时读取新的 UID 范围；需要改变项目或有效期时，撤销旧 Token 并创建新 Token。
- 临时 Token 只能放在指定的登录接口 JSON 请求体或 `Authorization: Bearer` 请求头中。

## 接口清单

以下路径均从服务根路径开始，不使用 `/auto` 前缀。

| 方法 | 路径 | 身份 | 用途 |
| --- | --- | --- | --- |
| `POST` | `/api/v1/admin/temporary-tokens` | 主应用用户 JWT | 创建授权并一次性返回 Token |
| `GET` | `/api/v1/admin/temporary-tokens` | 主应用用户 JWT | 分页查询授权元数据 |
| `PATCH` | `/api/v1/admin/temporary-tokens/{token_id}` | 主应用用户 JWT | 保留原 Token，完整替换授权 UID 列表 |
| `DELETE` | `/api/v1/admin/temporary-tokens/{token_id}` | 主应用用户 JWT | 撤销授权 |
| `POST` | `/api/v1/auth/temporary-token` | 请求体中的临时 Token | 校验 Token 并返回登录结果与范围 |
| `GET` | `/api/v1/temporary/me` | 临时 Token | 查询当前授权范围 |
| `GET` | `/api/v1/temporary/videos` | 临时 Token | 视频基础信息及全部最新指标 |
| `GET` | `/api/v1/temporary/videos/daily` | 临时 Token | 视频每日指标 |
| `GET` | `/api/v1/temporary/live-sessions` | 临时 Token | 直播场次基础信息及全部最新指标 |
| `GET` | `/api/v1/temporary/live-sessions/daily` | 临时 Token | 按北京时间开播日汇总直播指标 |

主应用 JWT 和其他原有凭证不能代替临时 Token 调用 `/api/v1/temporary/**`；临时 Token
也不能调用原有 `/api/v1/queries/**`、`/api/v1/auth/me` 或管理接口。

## 创建、查看、调整 UID 与撤销

创建请求：

```http
POST /api/v1/admin/temporary-tokens
Authorization: Bearer <主应用用户 JWT>
Content-Type: application/json

{
  "project_id": 1,
  "uids": ["123", "456"],
  "expires_in": 86400,
  "remark": "供应商数据核对"
}
```

| 字段 | 要求 |
| --- | --- |
| `project_id` | 必填，正整数，目标项目 ID |
| `uids` | 必填，字符串数组；去除每项首尾空白并去重后须为 `1..100` 项；空项、控制字符拒绝；每项最多 128 字节 |
| `expires_in` | 可选，秒；默认 `86400`（24 小时），范围 `60..15552000`（最长 180 天）；`null` 视为未指定 |
| `never_expires` | 可选布尔值，默认 `false`；传 `true` 创建永久 Token，此时必须省略 `expires_in` 或传 `null` |
| `remark` | 可选备注，去除首尾空白后最多 500 字符；空字符串按 `null` 保存 |

`never_expires=true` 和非 `null` 的 `expires_in` 不能同时指定，否则返回 `400 bad_request`。
省略有效期参数的行为不变，仍创建 24 小时 Token；已有 Token 的有效期不变。

创建最长 180 天的 Token：

```json
{
  "project_id": 1,
  "uids": ["123", "456"],
  "expires_in": 15552000
}
```

创建永久 Token：

```json
{
  "project_id": 1,
  "uids": ["123", "456"],
  "never_expires": true
}
```

UID 按字符串精确匹配，前导零有意义；应使用业务数据中的 `author_uid` 或 `anchor_uid`。
授权绑定项目 ID，客户端不能通过查询参数改写项目。未出现在该项目数据中的 UID 不会产生额外记录。

创建成功响应如下（Token 内容为占位示例）：

```json
{
  "token_id": 7,
  "project_id": 1,
  "uids": ["123", "456"],
  "token_prefix": "tmp_<脱敏前缀>",
  "remark": "供应商数据核对",
  "created_by_union_id": "on_<创建用户 union ID>",
  "created_by_name": "项目管理员",
  "created_at": "2026-10-12T02:00:00Z",
  "expires_at": "2026-10-13T02:00:00Z",
  "revoked_at": null,
  "revoked_by_union_id": null,
  "token": "tmp_<仅本次返回的明文>"
}
```

立即将一次性返回的明文交付给使用者。不要把明文放入 URL、日志或 Git。
列表接口直接返回 JSON 数组，每项字段与创建响应一致，但没有 `token`，也不返回摘要。
可通过 `project_id` 筛选；不传时列出全部项目的授权。按 `token_id` 倒序排列，
列表同时包含已撤销和已过期的记录，通过 `revoked_at` 和 `expires_at` 判断状态。
`expires_at=null` 表示永久有效，是否可用仍取决于 `revoked_at`。
列表使用原有管理分页约定：`limit` 默认 50、限制为 `1..500`，负 `offset` 按 0 处理；
无命中记录时返回空数组。

```http
GET /api/v1/admin/temporary-tokens?project_id=1&limit=50&offset=0
Authorization: Bearer <主应用用户 JWT>
```

调整 UID 时无需撤销或重新分发 Token。例如，保留 `token_id=7` 的原 Token，将授权由
`["123", "456"]` 改为 `["123", "789"]`：

```http
PATCH /api/v1/admin/temporary-tokens/7
Authorization: Bearer <主应用用户 JWT>
Content-Type: application/json

{ "uids": ["123", "789"] }
```

`uids` 是完整替换列表，标准化和校验规则与创建一致：去除首尾空白并去重后须为 `1..100`
项，拒绝空项和控制字符，每项最多 128 字节。请求只接受 `uids`，传入 `project_id`、
有效期参数或其他未知字段返回 `400 bad_request`。

修改成功后，使用者继续持有并使用原来的 `tmp_` Token。下一次登录、`me` 和数据查询
即使用新的 UID 列表：新增 UID `789` 可被读取，移除的 UID `456` 不再被返回，显式筛选
UID `456` 会被拒绝。Token 明文、摘要、所属项目、有效期和撤销状态均不改变。
已撤销或已过期 Token 也可以调整 UID，但调整不会恢复其访问权限。

撤销请求：

```http
DELETE /api/v1/admin/temporary-tokens/7
Authorization: Bearer <主应用用户 JWT>
```

撤销响应返回该授权元数据，`revoked_at` 和 `revoked_by_union_id` 为撤销时间与操作用户。
重复撤销同一记录仍成功，并保留首次撤销信息。撤销后，再次登录、查询 `me` 或读取数据
都会失败。若明文遗失，应撤销相应授权并重新创建。

## 临时登录与授权范围

```http
POST /api/v1/auth/temporary-token
Content-Type: application/json

{ "token": "tmp_<创建时返回的随机字符串>" }
```

成功响应中的 `access_token` 是提交的同一个临时 Token，`token_type` 为 `Bearer`，
有限有效期 Token 的 `expires_in` 为剩余有效秒数，永久 Token 的 `expires_in` 与
`scope.expires_at` 均为 `null`。`scope` 说明项目与 UID 范围。该接口只执行即时有效性校验，
不会改变有效期或扩大权限。

```json
{
  "access_token": "tmp_<提交的同一个临时 Token>",
  "token_type": "Bearer",
  "expires_in": 86390,
  "scope": {
    "token_id": 7,
    "project_id": 1,
    "uids": ["123", "456"],
    "expires_at": "2026-10-13T02:00:00Z"
  }
}
```

后续查询统一携带：

```http
Authorization: Bearer tmp_<创建时返回的随机字符串>
```

```http
GET /api/v1/temporary/me
Authorization: Bearer tmp_<创建时返回的随机字符串>
```

`me` 直接返回与登录响应中 `scope` 相同的对象。登录、管理及临时数据响应携带
`Cache-Control: no-store, max-age=0`，客户端也应避免持久化缓存敏感响应。

## 数据筛选与分页

四个数据接口使用相同的查询参数：

| 参数 | 默认值 | 含义 |
| --- | --- | --- |
| `activity_period_id` | 不限定 | 正整数，仅查询 Token 项目内的指定期次 |
| `uid` | 全部授权 UID | 非空字符串，精确匹配一个已授权 UID，只能收窄范围 |
| `date_from` | 不限定 | 北京时间开始日期，`YYYY-MM-DD`，包含当天 |
| `date_to` | 不限定 | 北京时间结束日期，`YYYY-MM-DD`，包含当天 |
| `limit` | `50` | 单页条数，限制为 `1..500` |
| `offset` | `0` | 非负整数，分页偏移量 |

超出上述取值范围的参数返回 `400`，不会自动截断。`date_from` 不能晚于 `date_to`。
传入其他项目的期次或未授权 UID 会返回权限错误，
不会退回到全项目查询。未提供 `activity_period_id` 时包含该项目全部期次，授权不受
项目是否正在追踪、期次是否启用影响。数据中没有 UID 的记录不会匹配授权列表。

四个数据接口的分页响应格式如下，不额外包裹 `ok` 字段：

```json
{
  "data": [],
  "meta": {
    "total": 0,
    "limit": 50,
    "offset": 0,
    "has_more": false,
    "next_offset": null
  }
}
```

分页结果只包含授权范围内的数据，`total` 也只统计当前授权与筛选条件下的记录。
`has_more=true` 时，将 `next_offset` 用作下一页的 `offset`；最后一页的 `next_offset`
为 `null`。未命中记录时 `data` 为空数组。

示例：读取 UID `123` 在项目期次 `10` 中、2026 年 10 月 1 日至 12 日发布的视频：

```http
GET /api/v1/temporary/videos?activity_period_id=10&uid=123&date_from=2026-10-01&date_to=2026-10-12&limit=50&offset=0
Authorization: Bearer tmp_<创建时返回的随机字符串>
```

同一 UID 的每日指标：

```http
GET /api/v1/temporary/videos/daily?uid=123&date_from=2026-10-01&date_to=2026-10-12
Authorization: Bearer tmp_<创建时返回的随机字符串>
```

直播场次及每日汇总：

```http
GET /api/v1/temporary/live-sessions?uid=123&date_from=2026-10-01&date_to=2026-10-12
Authorization: Bearer tmp_<创建时返回的随机字符串>
```

```http
GET /api/v1/temporary/live-sessions/daily?uid=123&date_from=2026-10-01&date_to=2026-10-12
Authorization: Bearer tmp_<创建时返回的随机字符串>
```

## 指标与日期口径

所有日期按 `Asia/Shanghai` 解释。接口返回数据库中的原始指标值，不执行日报卡片的
除以 `10000` 或保留两位小数等展示转换。可空指标中的 `null` 表示数据库没有该值，
不能直接当作已确认的零。

金额字段 `award_amount` 使用十进制字符串返回，保留数据库金额精度；例如 `"123.45"`，
没有金额时为 `null`。客户端应使用十进制库处理金额，避免转换为浮点数造成精度损失。
视频与直播 URL 是数据库最后同步到的临时链接，可能已经过期；读取这些接口不会自动刷新链接。

视频最新接口的日期参数筛选 `publish_time` 的北京时间日期，每个视频返回当前最新
每日指标；每日接口按 `stat_date` 筛选。同一视频的一条每日记录是该日保存的累计指标快照，
不是当天新增播放量，不能直接作为业务“每日新增播放”使用。

直播接口的日期参数筛选 `start_time` 对应的北京时间开播日。当前数据库只保留直播场次
的最新指标，没有按同步日期保存历史直播快照；因此 `/live-sessions/daily` 是将当前最新
场次指标按开播日汇总，不能用来还原“某个历史日期当时看到的直播累计数据”。

业务场观 PV 只使用 `live_exposure_pv`（星图“直播曝光pv”），不得用
`cumulative_viewer_count` 代替。每日 ACU 是该日直播场次 ACU 的平均值。

### 视频字段

视频最新数据每项包含 `activity_period_id`、`content_config_id`、`video_id`、`publish_time`、`author_name`、
`author_uid`、`title`、`audit_result`、`label`、`audit_extra`、`last_seen_at`，以及
`latest_metric`。从未同步过每日指标的视频仍可返回，`latest_metric` 为 `null`。

同时返回以下业务与同步字段，均位于每项 JSON 的顶层：

| 字段 | 含义 |
| --- | --- |
| `relevance_review` | 相关性审核 |
| `award_level`、`award_amount` | 获奖等级、获奖金额；金额为十进制字符串 |
| `submit_org_id`、`submit_org_name` | 投稿机构 ID、名称 |
| `latest_video_url`、`latest_video_url_updated_at` | 最后同步的视频临时链接及链接更新时间 |
| `first_seen_at`、`created_at`、`updated_at` | 首次采集时间、记录创建时间、记录更新时间 |

`latest_metric` 包含以下全部视频指标：

| 字段 | 含义 |
| --- | --- |
| `stat_date` | 指标统计日期 |
| `play_count`、`valid_play_count` | 播放量、有效播放量 |
| `like_count`、`valid_like_count` | 点赞量、有效点赞量 |
| `comment_count`、`share_count` | 评论量、分享量 |
| `component_click_count` | 组件点击数 |
| `android_activate_count`、`ios_activate_count` | Android、iOS 激活数 |
| `reservation_success_count`、`reservation_install_complete_count` | 预约成功数、预约安装完成数 |
| `follower_increase_count` | 涨粉数 |
| `like_rate`、`comment_rate` | 点赞率、评论率 |
| `is_daily_final` | 是否为该日最终快照 |
| `pulled_at`、`imported_at` | 拉取时间、导入时间 |

最新指标从视频的全部统计日期中选择，不会因查询的视频发布日期范围而截断。
视频每日接口按一个视频一个统计日返回记录，基础信息、业务与同步字段均与视频最新数据一致；
指标位于 `metric` 字段，字段集与 `latest_metric` 一致。
该接口只返回实际存在每日快照的记录。

每日接口中的基础信息和业务字段来自视频当前记录，只有 `metric` 是对应 `stat_date` 的
指标快照；不能将当前标题、审核、金额或链接视为该统计日的历史版本。

### 直播字段

直播最新数据每项包含 `activity_period_id`、`content_config_id`、`live_room_id`、`start_time`、`anchor_name`、
`anchor_uid`、`title`、`audit_result`、`label`、`audit_extra`、`last_seen_at` 和下列指标：

| 字段 | 含义 |
| --- | --- |
| `cumulative_viewer_count` | 累计观看人数，保留来源指标原意 |
| `live_exposure_pv`、`exposure_uv` | 直播曝光 PV、曝光 UV |
| `acu`、`pcu` | 平均在线人数、峰值在线人数 |
| `comment_count`、`share_count` | 评论量、分享量 |
| `component_click_count` | 组件点击数 |
| `android_download_or_activate_count`、`ios_download_or_activate_count` | Android、iOS 下载或激活数 |
| `live_duration_seconds`、`avg_watch_duration_seconds` | 直播时长、平均观看时长，单位秒 |
| `follower_increase_count` | 涨粉数 |
| `like_rate`、`comment_rate` | 点赞率、评论率 |
| `live_game_name` | 直播游戏名 |
| `pulled_at` | 拉取时间 |

同时返回顶层字段 `live_url`、`live_url_updated_at`（最后同步的直播临时链接和更新时间）、
`award_amount`（十进制金额字符串）以及 `first_seen_at`、`created_at`、`updated_at`
（首次采集、记录创建和更新时间）。

视频和直播中的 `audit_extra` 沿用现有查询脱敏规则，顶层机密字段 `key` 不会返回。

### 直播分日汇总字段

每项按 `stat_date + anchor_uid` 分组，包含当天该 UID 在查询期次范围中的全部场次；
未指定期次时，同项目不同期次中的场次共同参与汇总。`total` 是命中的日期与 UID 分组数。

| 字段 | 汇总方式 |
| --- | --- |
| `stat_date`、`anchor_uid` | 北京时间开播日、主播 UID |
| `anchor_name` | 最近同步的非空主播名称 |
| `live_session_count` | 场次数量 |
| `cumulative_viewer_count`、`exposure_uv` | 各场数值求和，没有跨场去重 |
| `live_exposure_pv` | 各场直播曝光 PV 求和 |
| `comment_count`、`share_count`、`component_click_count` | 各场数值求和 |
| `android_download_or_activate_count`、`ios_download_or_activate_count` | 各场数值求和 |
| `live_duration_seconds`、`follower_increase_count` | 各场数值求和 |
| `award_amount` | 各场金额求和，以十进制字符串返回 |
| `acu`、`avg_watch_duration_seconds`、`like_rate`、`comment_rate` | 各场非空值的算术平均值 |
| `pcu` | 各场非空值的最大值 |
| `last_seen_at` | 各场最后同步时间的最大值 |

求和字段缺失按 `0` 计算，金额求和结果同样保留十进制精度。平均值和最大值字段在全部场次
都缺失时返回 `null`。

## 错误响应

错误统一返回项目现有格式，并在响应头回传 `X-Request-ID`：

```json
{
  "ok": false,
  "code": "forbidden",
  "message": "错误原因",
  "request_id": "8a2c..."
}
```

| HTTP 状态 | `code` | 常见原因 |
| --- | --- | --- |
| `400` | `bad_request` | JSON、UID、有效期、日期或查询参数不合法 |
| `401` | `unauthorized` | 未提供有效临时 Token、Token 无效、已撤销或已过期；登录凭证无效 |
| `403` | `forbidden` | 非主应用用户管理临时 Token；查询期次或 UID 超出授权范围 |
| `404` | `not_found` | 管理操作的项目或 Token 记录不存在 |
| `500` | `internal_error` | 服务内部错误，完整详情仅进入服务日志 |

## 生命周期验证

集成时应在测试数据库验证：主应用创建成功、其他身份无法管理、跨项目或未授权 UID
无法读取、合法筛选与分页保持授权范围；有限有效期到期或任一 Token 撤销后，登录、`me` 及
四类数据接口立即失效，重复登录不会延长有效期。永久 Token 同样必须通过项目与 UID 检查。
调整 UID 后验证原 Token 仍可使用，新增 UID 生效、移除 UID 无法读取；修改已撤销或过期
Token 的 UID 不会恢复访问。

永久有效功能通过新增 migration 允许 `expires_at` 为 SQL `NULL`。回滚该 migration 时，
永久 Token 会转换为有限有效期，到期时间为原 `created_at + 180 天`；创建已超过 180 天的
永久 Token 在回滚后即视为过期。
