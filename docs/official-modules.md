# EMP 官方模块

从首页右上角「设置」旁的「模组」安装决策 API、多设备网关、聚合路由、上令下效（Aero）或团队空间。发现兼容的独立更新时，「模组」入口和相应的「检查更新」图标会显示红点。打开更新说明后可选择安装。点击「?」查看模组详情。安装、启用、停用和更新即时生效。先停用再移除。移除团队空间会清除本机共享凭据，VPS 账本继续保留。

启用中的模组用图标绿色外沿表示。停用会关闭相应入口，已进入上游的 Decision 请求继续完成。Aero 还在接力时，可先停用并等待当前请求完成，随后继续更新或移除。

EMP 从官方 GitHub Release 读取对应平台的包。独立模组发布标签使用 `emp-mod-<id>-api3-v<版本>`，例如 `emp-mod-decision-api3-v0.11.0`。EMP 核对下载地址、大小和 SHA-256，以及子进程报告的模组 ID、版本和宿主接口。已安装且兼容的模组可离线启动，并可在 Core 升级时复用。单个模组更新后仍保留此前可启动的版本，以便启动失败时回退。

## 升级 Core 时，模组怎么办？

- **已安装的 API3 模组**：兼容时直接复用，不必跟着 Core 更新。需要补包时，更新器从模组自己的发布页下载并核验；找不到兼容包时停止升级，保留原安装。
- **已安装的 API2 模组**：新 Core 只运行 API3 模组。已启用的模组保留设置，在线升级时迁移到 API3；完成前对应入口暂不可用。已停用的模组不会自动下载或启用，之后可在「模组」中启用。
- **从 v0.14.3 升级**：旧更新器交接时，EMP 会识别已配置的内置功能。只有设置、没有有效模组安装记录时，无论是旧更新器交接还是手动替换 Core，都需在「模组」中安装对应模组；原有设置保留。
- **旧更新器提示缺少模组包**：先在「模组」里重新安装提示的模组。也可以等该模组的任务结束后，先停用它，再升级 Core，最后回到「模组」安装或启用。不要为此卸载模组或删除配置。
- **旧版连版本信息都读不到**：从 [Core 最新发布页](https://github.com/Killow1998/EasyMultiProvider/releases/latest) 下载当前平台安装包，正常退出 EMP 后按原方式更新。按实际需要在「模组」中安装，不必下载整套模组。

## Aero 上令下效

Aero 换成了新的内置实现，仍可在模组页单独安装。启用后，首页服务工具栏显示「上令下效」。选定规划和执行所用模型，Codex 选择器会显示对应的 `aero/配对名称`。Core 管理权限、实际调用和用量。Aero 保留配对与会话侧车库，由 Codex 处理工具与用户批准。

Codex 优先通过 WebSocket 调用 Aero，HTTP + SSE 也可使用。Core 将 Worker 的流式事件转发给客户端。Aero 用同一调用方、会话和配对最后已完成的响应接收增量输入。请求取消时丢弃本轮未完成的状态；失效的响应 ID 可用完整输入重新续聊。

从 Aero 实验版切换时，把原配置中的 `aero_profiles` 和配置目录下的 `aero/sessions.sqlite3` 一起保留。沿用原配对名称和 Codex 会话，便于匹配已经保存的编排状态。

开发和发布使用 Cargo 构建各平台的单文件资产，版本来自
[`emp-mod-aero-api3/Cargo.toml`](../crates/emp-mod-aero-api3/Cargo.toml)。

```sh
cargo xtask package-module aero --host-api 3 --output /tmp/emp-aero
cargo xtask module-e2e --aero-only
```

打包产生二进制、SHA256 和探针报告；发布以探针报告汇总兼容清单。测试使用冻结的
旧发布制品验证续接，不从旧源码重新打包。

## 团队空间

VPS 使用独立的 `empt-server`，无需安装 EMP Core、桌面模组或 Codex。桌面团队模组仍通过 `/workspace/v1` 连接同一个 HTTPS 地址。服务端和桌面模组分别更新。

从旧版 `empmod-team` 迁移时，先备份工作空间，再停止旧服务。下载 `empt-server-v<版本>` 发布页中对应平台的程序和 `.sha256`，核对摘要后将程序安装为 `empt-server`。只替换启动命令中的程序路径，沿用原服务用户、环境变量、`--state`、`--listen` 和 HTTPS 反向代理。使用原数据库时不需要恢复备份或重建成员。启动后可在 VPS 本机访问 `/healthz` 核对 `mode` 为 `workspace`。

首次启动时通过 VPS 的服务环境配置以下变量。生产环境可用权限为 `0600` 的 systemd 环境文件保存。

| 环境变量 | 含义 |
|---|---|
| `EMP_TEAM_NAME` | 第一次创建空间时保存的显示名称 |
| `EMP_TEAM_ADMIN` | 首位 VPS 管理员的账号 |
| `EMP_TEAM_ADMIN_PASSWORD` | 首次创建 VPS 管理员的登录密码 |
| `EMP_TEAM_SPACE_PASSWORD` | 用于持久数据加密的空间密码，每次启动需要 |

密码至少 12 个字符。首次初始化结束后，启动服务时只需要空间密码。VPS 维护者可在团队首页下载加密的 `.empteam` 备份。备份保留工作空间 ID、成员、订阅快照和用量账本。

用 `empt-server --version` 查看服务端版本。0.1.1 及更早版本只能备份不超过 64 MiB 的快照。从 0.1.2 起，较大的快照会先压缩再加密（v2），不超过 64 MiB 的快照仍使用 v1。网页下载上限为 96 MiB，按加密后的响应计算。恢复 v2 备份需要 0.1.2 或更高版本，新版也能读取 v1。无需更新桌面团队空间模组。

网页下载超限时，可在 VPS 上使用同一空间密码直接生成加密备份，无需停服。输出文件必须是新文件。源数据库以只读方式打开，备份不包含登录会话、邀请和临时限流记录。

```sh
empt-server backup --state /var/lib/emp-team --to /path/to/EMP-team.empteam
```

### 定时备份（可选）

Linux 上可使用 [systemd 定时器](../packaging/systemd/empt-server-backup.timer) 每天按服务器本地时间 03:30 运行一次。关机期间错过的任务会在定时器恢复后补做一次。无需停止团队服务。备份与数据库仍在同一台机器上，不能代替异地备份。

先按现有部署核对 [服务文件](../packaging/systemd/empt-server-backup.service) 中的用户、环境文件、程序和数据目录。环境文件复用原空间密码，权限设为 `0600`，不要把密码写进命令或单元文件。备份目录须单独使用，修改时同时调整 `WorkingDirectory` 和 `ReadWritePaths`。下面以服务用户 `emp-team` 为例，在源码根目录以管理员身份执行：

```sh
install -d -m 0700 -o emp-team /var/backups/empt-server-auto
install -D -m 0755 packaging/systemd/empt-server-backup /usr/local/libexec/empt-server-backup
install -m 0644 packaging/systemd/empt-server-backup.service packaging/systemd/empt-server-backup.timer /etc/systemd/system/
systemctl daemon-reload
systemctl start empt-server-backup.service
```

确认备份可以还原到空目录后，再运行 `systemctl enable --now empt-server-backup.timer`。用 `systemctl list-timers empt-server-backup.timer` 查看下次运行时间，用 `journalctl -u empt-server-backup.service` 查看执行结果。要停止后续备份，运行 `systemctl disable --now empt-server-backup.timer`。

[备份脚本](../packaging/systemd/empt-server-backup) 调用 `empt-server backup`，按 UTC 时间生成 `auto-YYYYMMDDTHHMMSSZ.empteam`。成功后保留本次和最近六份更早的自动备份；失败时不轮换。手动导出的文件请放在其他目录。为快照预留 `/var/tmp` 空间，并为轮换前的第八份文件预留磁盘空间。

### 还原备份

在目标 VPS 上设置与原空间相同的 `EMP_TEAM_SPACE_PASSWORD`，恢复到空目录后再启动服务和 HTTPS 反向代理。

```sh
empt-server restore --state /var/lib/emp-team --from /path/to/EMP-team.empteam
empt-server serve --state /var/lib/emp-team --listen 127.0.0.1:4310
```

恢复后，成员在 EMP 中使用原账号重新登录。沿用原 HTTPS 域名即可继续使用同一空间。

```sh
empt-server serve --state /var/lib/emp-workspace --listen 127.0.0.1:4310
```

将工作空间的 HTTPS 域名反向代理到 `127.0.0.1:4310`。团队服务只监听环回地址，无需在 VPS 上安装 Codex。管理员在自己的 EMP 中登录该域名后管理空间。

| 角色 | 可用操作 |
|---|---|
| VPS 维护者 | 指定团队管理员，管理成员和权限，查看全部用量 |
| 团队管理员 | 管理普通成员及其共享权限，查看全员用量，为自己和普通成员设置当前周期的 USD 上限 |
| 成员 | 查看自己的用量，按授权上传或同步 |

启用模组后，主页把「团队空间」放在「服务迁移」右侧。团队成员登录后，导入、导出和隧道需要 VPS 确认管理员权限。首次打开团队空间时填写 HTTPS 域名、昵称、七位团队码及账号密码。管理员点击「管理 → 成员管理 → 添加成员」开启 3:22 的口令，按钮显示团队码和倒计时，再点即可复制。同一 IPv4 局域网的客户端可在有效期内查找域名。管理员按昵称审批，已有账号可直接登录。

团队首页直接显示身份、团队名称、成立和加入日期。成员可查看今日 USD 用量和上限，管理员和 VPS 维护者可查看团队人数与团队用量。点用量卡片右侧箭头展开明细，可切换今天（UTC）、近 1 天、7 天、30 天或全部。成员可直接查看共享订阅或同步。管理员从「管理」进入「成员管理」或「订阅管理」。

成员、团队管理员和 VPS 维护者均可从自己的 EMP 登录工作空间。要登录另一台设备，点击团队主页的「复制登录」，粘贴到新设备团队登录页的「账号」栏，再输入密码。复制内容只包含团队名称、VPS 地址和账号。工作空间的管理、同步和用量数据都以该 VPS 为准，各设备用量按成员合并。

登录续期需要 VPS 独立服务 `empt-server 0.1.0` 和桌面团队模组 `0.11.2` 或更高版本。每台设备单独计算登录期限。使用 Native、调用共享订阅或打开团队空间，VPS 收到活动后往后顺延 30 天。仅在后台运行 EMP、定时查预算和发送心跳不会续期。升级 VPS 时，仍有效的旧登录按原登录时间延长至 30 天，已经过期的登录需要重新登录。

过期后，个人 Native 仍可独立使用。过期用量补报还需要同步更新 EMP Core。仅对过期前已获共享授权的本机 Native，EMP 在本机暂存用量。原成员在同一设备重新登录同一工作空间，并且同一账号的共享授权仍有效时，才按原调用时间补报。其他个人账号的用量不上传。主动退出后，新调用不计入团队。

「退出登录」清除本机团队登录和已同步凭据。VPS 收到请求后撤销这台设备的会话。管理员可从成员列表的「移出」结束该成员所有设备的团队会话、停止其订阅共享，并保留团队用量和审计记录。若要重新加入，该账号需用团队码重新申请。团队管理员可从「成员管理」移交权限，选择一位已启用的成员接任。交接后，原管理员的其他设备继续登录并变为普通成员。

获授权的持有者可以上传当前 Native Codex 订阅。VPS 加密保存有到期时间的访问快照，刷新令牌保留在持有者设备。管理员审核后，成员可同步并在 Codex 模型选择器中使用，持有者可以离线。同一账号重新上传只更新凭据，已批准的无需再次审核；换成其他账号仍需审核。停止共享后，下次同步会清除本机的共享凭据。复用过共享凭据的个人订阅条目会保留，可重新导入个人登录并沿用历史路由。退出团队登录或卸载团队模组同样清除本机共享凭据，个人登录与本机、VPS 账本继续保留。

切换到 EMP Local Key 时选「保留原账号」，之后在团队空间点「上传」，EMP 会使用本机保留的原 Native 订阅。已经切换的设备可在第一次上传时选择本机订阅。选择「移除原账号」后，请重新登录要上传的订阅。上传窗口会显示本次使用的账号。

「共享订阅」横向显示成员昵称、套餐、团队用量和 VPS 快照状态。「订阅管理」在昵称左侧用绿点和红点显示有效或失效。成员本机的副本失效时，点击「同步」可恢复仍有效的 VPS 版本。如果共享账号已是本机 Native，同步只登记用量归属。本机已有同账号的 Other 时，同步复用该条目及其模型设置，并保留同等或更新的个人登录。共享快照更新时，原入口可使用共享凭据，并按团队权限计量。过期的共享入口保留，待持有者更新后可重新同步。读取失败保留本机已有状态。同名订阅会加数字区分，已使用的路由名称会保留供历史会话继续使用。

管理员可在「订阅管理」点击垃圾桶移除 VPS 保存的订阅凭据。成员下次同步时停用该团队入口。历史用量和离线补报仍计入原共享订阅，持有者重新上传后需要再次审批。

VPS 按成员和设备计量已批准的共享订阅。登录团队后，本机 Native 或 Other 与已批准的共享订阅匹配时，EMP 可直接归集新用量。需要获得共享凭据时，点击「同步」。已产生的用量会在本机排队，连接恢复后补报。每日上限以 UTC 零点为边界，优先采用能够确认的实际美元金额，其次采用 API 等价估算。估算按有价格的请求汇总。达到 90% 或 100% 时，成员 EMP 发送非模态系统通知，记录可在 WebUI 通知中心查看。

团队管理员可在「成员管理」为全队选择「每日 USD」或「每周 USD」。看板和提醒采用当前周期，切换后仍保留两种周期各自的上限。每周模式可通过「每周重置」选择星期和整点。首次打开团队看板的管理员决定团队时区，默认周日 16:00，之后沿用该时区及其夏令时。VPS 按请求完成时间将各设备的花销合计到同一个成员。团队订阅请求发出前，EMP 先补报本机已完成的用量，再向 VPS 核对当前周期的预算。达到上限或暂时无法核对时，EMP 暂停新的团队请求。已发出的请求可继续完成，多设备同时开始的请求可能让最终花销超过上限。该功能需更新桌面 EMP、团队模组和 VPS 上的团队服务。

「成员管理」可在表格内直接修改当前周期的 USD 上限、Fast／Ultrafast、上传和同步权限。取消勾选「可用」会终止该成员的团队登录。VPS 维护者可以从昵称左侧的身份图标更改角色，也可以任命多位团队管理员。预算字段按 Enter 或离开时保存，留空显示 ∞。Token 和花销显示在同一列，悬停或用键盘聚焦可查看所选时间内各模型的用量。统计区间和额度周期独立。成员同步或重新登录后，由 EMP 对团队共享模型的请求校验。个人模型及账号额度沿用本机设置。

管理员和 VPS 维护者可以在「成员管理 → 操作日志」查看成员审批、权限及每日上限变更、管理员交接、共享批准和停止共享、团队共享订阅的重置请求。共享订阅的重置在 VPS 确认有权操作时记录，具体结果由上游返回。

Banked Reset 的次数和到期信息可在同步后的订阅详情查看。个人 Native 持有者按原流程操作。普通成员可查看共享订阅，管理员要在自己的 EMP 同步该订阅后执行重置；EMP 向 VPS 验证当前版本的权限。

打开「成员资料」，选择近 1 天、近 7 天或近 30 天，按 Token 或 USD 比较成员用量。横条按所选指标从高到低排列，最长一条代表当前最高值。等价 USD 只汇总有估价的请求，没有估价的用量显示「—」。团队管理员可查看团队成员的资料，并决定成员能否查看彼此的用量，默认只开放自身。

点击成员查看加入日期、累计 Token、生涯花销和所选时段的活动。近 1 天按过去 24 小时逐小时展示，近 7 天和近 30 天按连续的 24 小时分组。时间标签使用 PST（UTC−08:00）。悬停或聚焦柱子可查看起止时间、Token 和估算费用。切换时段不改变生涯数据或预算周期。

## 开发验收

Team 的 Rust 黑盒入口是 [`tests/e2e/team.rs`](../crates/emp-app/tests/e2e/team.rs)，专用夹具在 [`tests/support/team.rs`](../crates/emp-app/tests/support/team.rs)。`m03_` 用例默认忽略，通过 `EMP_E2E_TEAM_PACKAGES` 读取真实 Team 制品。热更新还需要 `EMP_E2E_MODULE_NEXT_DIR` 指向版本更高的 Team 构建目录，沿用 M01 的本地 Release 夹具。

夹具运行两个独立 EMP 和一个真实 Team 服务端。服务端使用 `empt-server serve --state DIR --listen 127.0.0.1:PORT`，随机端口大于 4300，SQLite 保存在临时目录的 `workspace.sqlite3`。初始化环境变量为 `EMP_TEAM_SPACE_PASSWORD`、`EMP_TEAM_ADMIN`、`EMP_TEAM_ADMIN_PASSWORD`、`EMP_TEAM_NAME`，夹具只使用合成凭据。桌面端经 `/api/team/*` 调用模组生成的 `/workspace/v1/*` 接口；服务端分别由 enrollment、profiles、accounts、usage、backup 处理加入、资料、身份、账本和备份，共享订阅通过正式发布、审核、同步入口进入本地账号配置。

| 测试名（均以 `m03_` 开头） | 场景与失败条件 |
|---|---|
| `roles_require_enrollment_review_and_enforce_management_permissions` | `vps_admin`、`team_admin`、`member` 的审核与权限；未审核可登录、越权晋升或备份会失败 |
| `two_devices_forward_shared_subscription_and_keep_personal_data_after_uninstall` | 共享订阅真实转发、两设备同成员账本、卸载保留个人服务、凭据和用量；错用凭据、记错成员或删除个人数据会失败 |
| `offline_completion_retries_unacknowledged_usage_without_double_billing` | 已获准的流在服务端停机后完成，恢复后补报；真实服务端入账后丢弃一次回执，要求同事件重试且再次插入数为零；用量丢失、提前确认或重复计费会失败 |
| `budget_and_revocation_block_shared_requests_before_the_upstream` | 预算上限、取消同步权限、禁用成员；拒绝后仍访问上游、共享模型仍可见或个人服务受损会失败 |
| `hot_update_switches_workers_and_delivers_each_usage_event_once` | 放行真实上报回执后热更新，检查新版激活、旧进程回收，以及 Core 和另一设备保持运行；更新前后的事件按 ID 检查交付次数，重复上报会使测试失败 |
| `sync16b_preserves_account_and_classifies_shares` | 复用个人条目、保留历史路由、选择最新共享快照。曾同步的凭据撤回后可重新导入，过期和读取失败保留条目。同时验证首次登录过期提示和成员资料的每日请求与 Token 汇总 |

用量和权限通过 HTTP 观察；本地转发夹具记录真实服务端接受的上报，在 Team 通道只控制回执时机。假上游的模型目录请求单独响应，业务响应按字节转发，门控流可在上游完成前到达 EMP。每个测试结束调用进程回收断言。取消同步权限场景先执行同步以刷新本地权限；禁用成员场景直接检查下一次请求被拒。共享调用在服务端离线时受预算核对约束，因此离线补报使用停机前已获准的流。

更新下载发生在 Team 更新锁之后，状态 API 只提供激活版本快照。验证更新在锁上等待在途上报，以及旧进程退出与新版激活的严格顺序，需要能在黑盒测试中观察对应的生命周期事件。上报任务由 Core 执行，桌面模组提供策略。

```sh
cargo xtask module-e2e --skip-aero
```

`module-e2e` 构建 Core、四个模组和 `empt-server`，把 Team 包放进 `EMP_E2E_TEAM_PACKAGES`，再用版本更高的构建目录运行热更新场景。日常只改一个模组时，运行 `cargo build --locked -p emp-mod-decision-api3`，或用 `cargo xtask package-module decision --host-api 3 --output /tmp/emp-decision` 生成该平台的安装资产和校验文件。`decision` 可换成 `gateway`、`aggregate` 或 `team`。Core 安装包使用 `cargo xtask package`，不包含任何模组。

M01 逐个使用真实模组制品验收安装、热更新、失败保留和重新启动。v0.14.3 的直接升级与回滚由 `cargo xtask package-smoke --legacy-core` 验收：已启用的 Decision 保持启用并等待下载，Core 不落地任何旧模组制品。

[`scripts/shadow_frontend/e2e_official_modules.py`](../scripts/shadow_frontend/e2e_official_modules.py) 依赖旧协议模组程序，当前版本无法运行，它覆盖的页面流程由 [`tests/web/modules.spec.mjs`](../tests/web/modules.spec.mjs) 承接。

## 发布

Core 发布只交付 Core 安装包和宿主兼容声明。官方模组按 `emp-mod-<id>-api3-v<版本>` 独立打包，发布文件包含该模组的五平台制品、SHA-256 校验文件与兼容清单；API2 资产只在已有历史发行版提供。参见[打包与发布流程](packaging.md#build-and-publication)。

## 模组契约（阶段 5 基线）

下文的同源管理接口接受本机管理会话或[具有管理权限的 EMP Key](shared-management-api.md)。仅模型调用的 EMP Key 和网关设备密钥不能管理模组。

- 通用管理入口为 `GET/POST /api/modules`，遵循同源管理接口的鉴权规则。启用、停用和换版的选择写入 `state/modules/modules.json`，同目录存放按 SHA-256 命名的制品。已启用制品在启动时校验并握手，普通启动失败时尝试上个版本。更新先验证候选再切换，卸载前须停用，卸载移除注册项及闲置制品。参见 [HTTP 管理入口](../crates/emp-app/src/server/http/modules.rs#L78)、[鉴权](../crates/emp-app/src/server/http/management.rs#L139)、[启动](../crates/emp-app/src/services/modules.rs#L124)、[生命周期操作](../crates/emp-app/src/services/modules.rs#L357)及[制品存储](../crates/emp-app/src/services/modules/packages.rs#L99)。
- 面板脚本 `GET /assets/module-<id>.js` 要求同源且模组已运行，可用 `revision` 指定当前制品。参见 [面板路由](../crates/emp-app/src/server/http/modules.rs#L26)和[制品匹配](../crates/emp-app/src/services/modules.rs#L278)。
- 旧版升级时，Decision、Gateway 和 Aggregate 逐个判断。旧注册表已启用该模组，或者存在对应设置，满足任一条件就标记为启用。只有旧协议制品的启用条目以 `module_migration_pending` 暂停，联网后自动下载当前版本，旧制品保留在磁盘上但不会启动。未命中条件的已停用条目原样保留。参见 [过渡规则](../crates/emp-app/src/services/modules/packages.rs)和[迁移](../crates/emp-app/src/services/modules.rs)。

### Decision API

- `POST /v1/decisions` 和 `POST /v1/systemone` 走 Core 代理鉴权，可用本机密钥。`POST /api/decisions/models` 和 `GET /api/decisions/connection` 遵循同源管理接口的鉴权规则。参见 [推理路由](../crates/emp-app/src/server/http/inference.rs#L60)、[代理鉴权](../crates/emp-app/src/server/http/proxy.rs#L125)、[模型发现](../crates/emp-app/src/server/http/catalog.rs#L55)和[连接信息](../crates/emp-app/src/server/http/gateway.rs#L23)。
- Core 读取 `decision_provider`、`providers[].decision_api` 的 `protocol` 和 `model`，从 Core 凭据库取 provider 密钥。配置和用量共用 Core 文件。参见 [配置规范化](../crates/emp-config/src/config.rs#L674)、[服务字段](../crates/emp-config/src/config/model_provider/provider.rs#L204)和[上游调用](../crates/emp-app/src/modules/decision.rs)。
- 旧版升级时，`decision_provider` 非空或任一 provider 含 `decision_api` 字段即视为已有设置。停用关闭新请求入口，已发往上游的请求可完成。更新替换模组制品，卸载保留 Core 配置与用量。参见 [入口检查](../crates/emp-app/src/server/http/proxy.rs#L268)和[上游调用](../crates/emp-app/src/modules/decision.rs)。

### 多设备网关

- `GET /api/gateway`、`GET/POST/DELETE /api/gateway/clients` 和 `GET /api/gateway/usage` 遵循同源管理接口的鉴权规则。代理入口接受有效的设备 Bearer 密钥，调用归到相应设备。参见 [管理路由](../crates/emp-app/src/server/http/gateway.rs#L21)和[代理身份](../crates/emp-app/src/server/http/proxy.rs#L125)。
- Core 从 `state/gateway-clients.json` 读取设备 ID、名称和密钥摘要，兼容旧明文列表，写入时使用凭据库加密。共用的本机密钥另存在 `state/gateway-key`。参见 [设备读写](../crates/emp-app/src/modules/gateway.rs#L143)和[本机密钥](../crates/emp-app/src/app.rs#L217)。
- 旧版升级时，设备列表非空或设备文件无法读取均视为已有设置。停用关闭设备管理与设备密钥鉴权。更新保留设备身份，卸载保留设备文件和本机密钥。参见 [入口检查](../crates/emp-app/src/server/http/proxy.rs#L268)和[生命周期操作](../crates/emp-app/src/services/modules.rs#L354)。

### 聚合路由

- 分组使用 Core 的 `/v1/models` 与 Responses HTTP/WebSocket 入口，继承目录访问及代理鉴权。参见 [目录访问](../crates/emp-app/src/server/http/proxy.rs#L213)、[HTTP 推理](../crates/emp-app/src/server/http/inference.rs#L84)和[WebSocket 鉴权](../crates/emp-app/src/server/http/websocket.rs#L51)。
- Core 解释 `model_groups` 的来源、名称和选源策略。会话绑定与轮转游标以事务写入 `state/usage.sqlite3`。参见 [分组配置](../crates/emp-config/src/config/aggregates.rs#L20)、[选源](../crates/emp-app/src/modules/aggregate.rs#L42)、[账本路径](../crates/emp-app/src/services/usage.rs#L43)和[绑定事务](../crates/emp-storage/src/usage/ledger/affinity.rs#L5)。
- 旧版升级时，`model_groups` 非空即视为已有设置。停用隐藏分组目录并拒绝分组请求。更新和卸载保留分组设置及既有绑定。参见 [目录过滤](../crates/emp-app/src/services/catalog.rs#L76)、[请求门禁](../crates/emp-app/src/modules/aggregate.rs#L48)和[生命周期操作](../crates/emp-app/src/services/modules.rs#L354)。

### 团队空间

- 桌面端 `GET /api/team/status`、`GET /api/team/notices` 和 `POST /api/team/*` 遵循同源管理接口的鉴权规则。VPS 的 `/workspace/v1/*` 除登录与加入入口外核验团队 Bearer 会话，再按操作检查角色和权限。参见 [桌面路由](../crates/emp-app/src/server/http/team.rs#L22)、[管理鉴权](../crates/emp-app/src/server/http/management.rs#L139)和[VPS 分派](../crates/empt-server/src/server/mod.rs#L279)。
- Core 解释 `accounts[].workspace_shared`，并用账号和密钥存储路径管理同步凭据。桌面状态包括加密的 `state/team-profile.json`、`state/team-device-id`、`state/team-budget-notices.json` 和用量账本的待上报队列。VPS 使用 `workspace.sqlite3`。参见 [桌面状态](../crates/emp-app/src/modules/team.rs#L100)、[共享配置提交](../crates/emp-app/src/modules/team.rs#L235)、[待上报队列](../crates/emp-storage/src/usage/ledger/team.rs#L34)和[VPS 存储](../crates/empt-server/src/server/mod.rs#L237)。
- 单独安装启用后，Core 运行用量补报与预算轮询。停用关闭入口并停止后台同步，更新与在途后台工作串行。参见 [入口检查](../crates/emp-app/src/server/http/proxy.rs#L268)和[宿主调度](../crates/emp-app/src/modules/team_client.rs)。
- Team 卸载钩子调用 `purge_local`，清除本机团队登录、共享配置和 Team 持有的同步凭据，保留设备 ID、个人凭据和账本。**退役或切换 Team 实例时不得走 Uninstall**。参见 [卸载钩子](../crates/emp-app/src/server/http/modules.rs#L162)和[本机清理](../crates/emp-app/src/modules/team.rs#L258)。

### Aero 上令下效

- Core 用 `/v1/models` 发布配对，通过 `POST /v1/responses`、`POST /v1/responses/compact` 和 `GET /v1/responses` 的 WebSocket 处理请求，继承代理鉴权。私有 HTTP 转发使用 Core 生成的 Bearer 密钥，回调使用绑定当前调用的委托凭据。参见 [HTTP 转发](../crates/emp-app/src/modules/backend/http.rs)、[WebSocket 转发](../crates/emp-app/src/modules/backend/websocket.rs)和[回调鉴权](../crates/emp-app/src/server/http/proxy.rs#L33)。
- Core 解释 `aero_profiles` 的配对名称、别名和规划／执行模型。模组在配置目录的 `aero/sessions.sqlite3` 保存会话。参见 [配对校验](../crates/emp-app/src/modules/aero_routes.rs)和[会话库](../crates/emp-mod-aero-api3/src/store.rs)。
- 单独安装启用后启动 worker，首个配对请求启动私有端点。停用移出配对目录并排空在途请求，繁忙时更新或卸载会返回 `module_busy`。更新和卸载保留配对配置与会话库。参见 [目录过滤](../crates/emp-app/src/services/catalog.rs#L68)、[端点转发](../crates/emp-app/src/modules/backend/mod.rs)和[排空与切换](../crates/emp-app/src/services/modules.rs#L431)。
