# EMP Management API 操作说明

原有管理员接口以 EMP Core 0.17.0 为基线；共享 Core 能力按实际发现结果使用。路径、输入、输出介质及安全定义以 [openapi.json](openapi.json) 为准。先按 method + path 或 operationId 查接口，不要根据功能名称拼 URL。Team、Gateway、Decision 的端点还要求对应模组活动；Team 的工作空间角色独立于本机管理会话。

## 连接与读取

在目标 EMP 所在主机运行。确认配置和监听端口属于同一实例；默认配置与实例端口不是跨机器的发现机制。脚本直连 `127.0.0.1`，不用系统代理、浏览器 Cookie 或推理 Bearer。CLI 可省略 Origin；不要伪造 Host 或 Origin。已有授权的本机进程可只读复用配置同级 `state/web-session.json` 的 `token`；文件还含 `expires_at`（Unix 秒）。不要把 token 交给另一个实例或复制到别的机器。

普通 GET 无请求体；普通 POST 和 PATCH 要有 `Content-Type: application/json` 和 JSON **对象**，无业务参数时用 `{}`。账号删除无请求体；撤销网关设备的 DELETE 需要 `{"id":"…"}`。路径 ID 逐段百分号编码，例如 `@native` → `%40native`。时间范围用 Unix 秒，查询值按 URL 编码。例子从本 Skill 目录运行；端口需改成**明确授权的实例**，不把凭据写入命令行或输出：

```sh
python3 -B scripts/emp.py GET /api/config --pick /emp_version --pick /revision
python3 -B scripts/emp.py GET /api/updates --pick /state --pick /current_version
python3 -B scripts/emp.py GET '/api/calls?limit=10&category=external' --pick /total
python3 -B scripts/emp.py GET '/api/accounts/%40native/quota-history?range=1d' --pick /range
```

不要用 `POST /api/session` 自动创建或续期会话。它用 `X-EMP-Bootstrap` 交换一次性桌面引导票据，请求体可省略，WebUI 发送 `{}`；**成功会轮换这个实例当前会话**，已打开的 WebUI 与其他 Agent 会立即失去旧会话。恢复模式是另一套路由和 `X-EMP-Recovery`，正常管理不可使用。健康探测 `GET /healthz` 不属于管理契约，也不证明有目标实例的读写权限。

## 接入共享 Core

先对用户指定的回环地址执行公开查询，不需要任何凭据。返回的可选字段 `skill` 指向同一端口的 `/skill/SKILL.md`。把 4311 替换为实际监听端口：

```sh
python3 -B scripts/emp.py --port 4311 GET /api/instance --pick /product --pick /version --pick /management
```

- 确认 `product` 为 `EMP`，`management.version` 为 1，`base_path` 为 `/api/management/v1`，并核对 `capabilities`。这是能力发现，不是实例身份证明，也不是该应用已有的权限。旧版可能对匿名查询返回 401 或 404，不能据此判断订阅掉线。
- 首次授权由用户在 **设置 → 通用 → 应用授权** 完成。管理令牌只显示一次；应用应放入自己的凭据存储。网关设备 Key 用于推理和独立计量，不是管理令牌。撤销其中一个不会撤销另一个。
- 仅在用户要求启动时用 `EMP serve --shared`，同配置会复用已有服务，不新开启 Codex 接管，不打印登录链接。需要用户本人登录授权时可显式加 `--open-browser`，与托盘打开一样会更新管理会话。不要把 `POST /api/management/open` 或授权管理当作应用权限，不要为完成查询自动启动或退出共享服务。

用应用已持有的私有令牌文件查询，不在命令行中传令牌内容：

```sh
python3 -B scripts/emp.py --port 4311 --token-file /path/to/private-token GET /api/management/v1/services --pick /revision
python3 -B scripts/emp.py --port 4311 --token-file /path/to/private-token GET /api/management/v1/models
```

在 Python 中使用 `Client(port=port, token=token)`。服务和模型分别需要 `services.read`、`models.read`。401 先核对实例和应用令牌，403 核对权限或服务是否可编辑；不要用管理员重试被拒的操作。

写入还需 `external_services.write`。先读服务取得 `instance` 和 `revision`。创建用 `POST /api/management/v1/external-services`，修改用 `PATCH /api/management/v1/external-services/{id}`，带上这两个字段。修改只传变化项，不带管理员的 `draft_changes`。改变地址或认证模式时需提供新 Key，不能读回原 Key。省略 `models` 会保留现有模型；提供数组会替换这一服务的模型清单，空数组会清空。改单个模型时先读模型列表，按 `service_id` 保留其余条目，只提交契约允许的字段。订阅登录、CPA 等非可编辑服务留在 EMP 处理。

## 管理员写配置：先读现在，再改一处

脚本不传应用令牌时使用本机操作者身份。`Client.request` 返回 `(HTTP 状态, JSON 值)`。非 2xx 抛出 `ApiError`，读取 `.status`、`.code`，不要输出原始 `.payload`。流或文件用 `with api.open(method, path, body, accept=...) as response:`。

配置是全量可编辑视图，不是 JSON Merge Patch。直接传 `{"language":"zh-CN"}` 既无版本戳，又不能表达“保留其余配置”。语言、目录上下文等有专用操作时用专用接口。下面的示例只适用于已获授权的模型改名。先明确配置文件绝对路径、端口、模型 ID 和新名称；不指定就退出，不回退到默认实例。

```sh
python3 -B - <<'PY'
import os
import sys
sys.path.insert(0, "scripts")
from emp import Client

api = Client(config=os.environ["EMP_CONFIG_PATH"], port=int(os.environ["EMP_PORT"]))
_, candidate = api.request("GET", "/api/config")
model_id, name = os.environ["EMP_MODEL_ID"], os.environ["EMP_NEW_NAME"]
target = next((row for row in candidate["models"] if row["id"] == model_id), None)
if target is None:
    sys.exit("Model not found; no write made")
target["display_name"] = name
candidate["draft_changes"] = {"models": {target["id"]: "edit"}}
api.request("POST", "/api/config", candidate)
_, current = api.request("GET", "/api/config")
saved = next(row for row in current["models"] if row["id"] == target["id"])
assert saved["display_name"] == name
print({"id": saved["id"], "revision": current["revision"]})
PY
```

- 保留 `instance/revision` 和同一视图的其余配置。按 ID 表的 `add/edit/remove` 或顶层字段 `true` 描述真实修改。旧版本只有在草稿给出完整且不冲突的变更时才可能合并；换实例、目标同时编辑、依赖服务已改或缺版本均可能拒绝。不因 409 将全量旧快照换戳重发。
- 从 GET 原样保留 API Key 掩码 `•••••••`（七个圆点），不要换成星号或空字符串。修改服务源或认证类型可能主动解除旧密钥绑定，先核对预期。有网关模组时，`GET /api/gateway` 和 `GET /api/gateway/clients` **也可能返回真实密钥**，不要打印整份响应。
- 额度只是查看时优先 GET /api/accounts。登出、账号删除、集成启用/恢复、停机、模组停用/卸载、成员撤销，以及迁移导入都是状态变更，先核对实际目标和授权。没有成功回执（包括超时、断连）时先读回状态，不盲目重试。

## 额度、模组、反馈与更新

| 目的 | 请求 | 如何确认 |
| --- | --- | --- |
| 刷新 Native 或 Other 订阅 | `POST /api/accounts/%40native/quota` 或真实账号 ID，`{}` | 响应有 account 及版本戳；重读 `GET /api/accounts`。上游认证失效常包装为 503 + `quota_auth_required`，不是管理会话 401。 |
| 刷新服务账号的额度或余额 | `POST /api/providers/{provider_id}/quota` 或 `/balance`，`{"force":false}` | 拿配置中的服务 ID，不是订阅 ID。CPA/余额看 `observation.error_code` 与 `observation.quota`/ `observation.balance`；HTTP 200 也可能只有失败观测。本地 Claude Code quota 返回 `quota/history_saved`；不依 `force`。 |
| 兑现订阅额度重置 | `POST /api/accounts/{account_id}/quota-reset`，`{"idempotency_key":"<当前意图的 UUID>", "credit_id":"<可选权益 ID>"}` | 可能消耗上游权益；credit_id 不指定时省略整个字段。收到 `reset` / `alreadyRedeemed` 后不要因 `refresh_error` 再兑现。重试同一次请求使用相同幂等键。 |
| 修改模组安装状态 | `POST /api/modules`，例如 `{"id":"aggregate","action":"enable"}` | `GET /api/modules` 后核对 `active`、版本和 `restart_required`。检查更新发 `{"action":"check_updates"}`；确认安装更新时用该条 offer 的 `revision`，不是状态行的 `active_revision`。 |
| 查看团队及发布候选 | `GET /api/team/status`；更鲜状态 `POST /api/team/status`、候选 `POST /api/team/publish_source`，均为 `{}` | GET 是本机已知状态，POST status 会访问工作空间；有些只读团队操作也必须 POST。候选不上传；`publish` 会上传权限受限的订阅访问快照，`sync` 可改本机共享账号。 |
| 反馈本地整理 | `GET /api/feedback`；查询历史 `POST /api/feedback`，`{"action":"recent"}`；按 ID `{"action":"view","issue":"<UUID>"}` | `prepare` 带 `input`，返回 `draft/report`；先审阅当前草稿，仅在明确授权后 send 或 queue。 |
| Core 更新 | `GET /api/updates`；`POST /api/updates/check` / `install`，`{}` | POST 的 202 只是启动；看 `GET /api/updates` 的状态并在重启后核验当前版本和目标实例。检查涉及发布网络，安装会替换实例。 |

反馈用动作复用一个 POST：`view` 使用 issue UUID；`find` 使用 reference 字符串；`discard/export/send/queue/check/cancel/acknowledge` 使用 draft UUID；`public` 另需 chinese 布尔值。启用参与状态、清空记录及发送不是查询。附带重放步骤时，`prepare.input.participation_generation` 取当前状态；不把旧代草稿当新草稿。团队邀请码和备份等同样受模块和工作空间权限约束；不为“验证”触发这些副作用。

## SSE、文件与失败

- `GET /api/accounts/events` 是持续 SSE，事件提示重新读快照，不是其完整内容。关闭不再使用的连接；有 4 个并发席位，空闲保活是 `: keep-alive`，`emp-exiting` 表示即将退出。该流没有恢复游标或历史重放；重连后先补读快照。
- `GET /api/calls` 或 `GET /api/usage?lifetime=true&account_id=%40native` 可用 **精确**的 `Accept: text/event-stream`。进度事件 `progress` 用 completed/total，`result` 成功，`error` 失败；HTTP 200 或连接关闭本身不证明报表成功。普通用量请求不启用 SSE；生涯模式需恰一个 owner 或 account_id，不用 account 别名。
- 迁移文件导出先 `POST /api/migration/export/confirm {}`，然后在 60 秒内向同一实例提交确认码和至少 12 个 UTF-8 字节的导出密码。带 selections 返回 JSON Base64 bundle，不带返回二进制。导入首选 decode → preview → import；预览令牌临时且绑定管理会话。只有授权后才导出/导入或使用 LAN 传输。
- API 通常返回 `{"error":{"message":"…","code":"…"}}`；code、origin、type 不是所有错误都有。区分管理 401、团队/上游身份问题、409 版本或代次冲突、503 `updating`，订阅容量或更新暂停时看 Retry-After。带正文的调用可读到 X-EMP-Feedback-Ref，不能因没有此 header 判定“无故障”。恢复模式使用 `{"error":"错误码"}`，集成命令也可能返回带 error 的完整状态摘要。

本契约按 Core HTTP 路由、处理器和 WebUI/官方模组面板映射整理；动态扩展 `/api/module-runtime/{module_id}/{*path}` 不代表通用管理端点；仅已登记的活动非 Team 模组路径与方法可调用，鉴权由模组声明，细节见契约 `x-emp-dynamic-extensions`。没有列出兼容别名、`/v1`、资产、VPS 路由和 Core↔模组回调。配置大对象、诊断明细、部分团队转发回复和运行时错误可包含未列出的字段，应兼容读取。

### 存储与卸载

- `GET /api/storage` 使用本机管理员会话，按类别返回文件大小和笔数，并给出卸载的目标配置、Codex 主目录与团队待上报笔数。待上报笔数为 `null` 表示无法核验，不等于零。
- `POST /api/storage/clean` 仅接受 `{"category":"previous_logs","confirm":true}`，或把类别改为 `tutorial_cache`、`history_repair_backups`。删除前确认目标实例和类别；不要把日志清理当作删除当前日志，把移除已提交修复备份当作删除 Codex 会话，或依据文件大小推断实际释放的磁盘块。
- 整体卸载不提供 HTTP 写入口。使用 `EMP uninstall --config PATH` 预览，先让运行中的 Team 模组完成上报，或由用户明确放弃精确笔数；退出此实例后才执行 `--apply`。用量账本压缩走已退出实例的 `EMP compact-ledger --config PATH`，不清除历史。
