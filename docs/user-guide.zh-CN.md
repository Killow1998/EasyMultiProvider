# EMP 使用指南

[快速开始与下载](../README.zh-CN.md) · [English](user-guide.md) · [动图教程](tutorials.md)

[登录](#登录) · [服务接入](#服务接入) · [模型选择器](#模型选择器) · [工具](#工具) ·
[统计](#统计) · [服务迁移](#服务迁移) · [桌面与更新](#桌面与更新) · [排障](#排障) · [命令行](#命令行)

## 登录

**Native** 指这台设备上 Codex 正在使用的登录方式。添加第二个订阅不必替换 Native：
点 **添加服务 → auth.json**，选择或粘贴你获授权使用的文件，填写名称，点 **导入订阅**。
导入的是登录快照，过期后请从原设备重新导入最新文件。不要把它发到公开渠道。

### 切换 Native

没有 Codex 订阅和 OpenAI API Key 也可使用外部模型。Codex 使用文件保存凭据且尚未登录时，
EMP 会自动建立 **EMP 本地 Key**，已有登录会保留。使用系统钥匙串时，EMP 不会因为找不到
登录文件就自动创建 Key。在 Native 右侧操作组中，
点击刷新左侧的账号图标，打开 **切换登录方式**。可通过官方设备码或浏览器登录订阅、
填写自己的 OpenAI API Key、使用已导入的 Other 订阅，或切换为 EMP 本地 Key。
切换后请重启 Codex 引擎。取消本地 Key 会恢复原生连接，EMP 继续运行。

已有 Native 订阅时，可在 **切换登录方式 → EMP 本地 Key** 中，选择
保留为 Other 账号或移除当前 Native 登录，完成后重启 Codex Runtime。
Free Native 和 EMP 本地 Key 使用一个 EMP 生图工具，沿用已配置的订阅图片路由。
付费 Native 使用原生生图工具。重启 Codex Runtime 加载工具，保留原登录和原会话。
[登录与图片路由](gateway.md#codex-image-tools-with-an-emp-local-key)。

**EMP 本地 Key** 供这台设备上的 Codex 连接 EMP。要让其他设备或 API 客户端接入，
请安装多设备网关，在设置中为每台设备创建独立的 Key。更换 Native 登录不会更换网关 Key。
[网关接入说明](gateway.md)

## 服务接入

在 **添加服务** 中选择预设或自定义 API，保存服务后打开该服务的设置，更新模型列表。
目录里能看到模型不代表账号有调用权限。测试模型会向上游发送请求，可能产生费用。

### Inception

使用 Mercury 3 时，点击 **添加服务 → Inception / Mercury**，填写 Inception API Key，
再到 **模型管理 → 更新模型列表**，选择 `mercury-3`。

### OpenAI CPA

在「添加服务 → API → OpenAI CPA」填写自建 Codex 号池的地址和服务 Key，选择
**Responses** 或 **Chat Completions**，再到「模型管理」更新模型列表。服务提供
额度观察接口时，可查看号池和各账号的 5h／7d 余量与趋势。[额度接口对接说明](usage-accounting.md#cpa-operator-integration)

号池模型的上游 ID 与本机 Codex 目录一致时，打开模型显示即可自动沿用上下文、思考强度和速度选项。
以前添加的模型也会自动识别。想单独调整窗口，在「编辑模型」中填写，清空后重新跟随 Codex。
实际能否使用所选档位由号池决定。

选择 Responses 后，EMP 在 Codex 首次通过 WebSocket 发起实际请求时自动尝试连接号池，
不额外发送测试对话。号池支持续接时，后续消息和工具结果只需发送新增内容。
号池不支持 WebSocket 时走 HTTP；能连接但拒绝上一轮回复 ID 时，Codex 可通过 WebSocket 补发完整的当前上下文。

### Vertex AI

在 **添加服务 → Vertex AI** 中选择认证方式。EMP 使用 Google Cloud API Key 调用 Gemini；项目 ID 留空时使用 Vertex AI Express，填写项目 ID 时使用绑定服务账号的 API Key。使用 Google Cloud 默认凭据（ADC）或服务账号 JSON 时，填写项目 ID 和区域，可添加 Gemini 与 Claude 模型。项目需要启用 Vertex AI，并具有相应模型的访问权限。

API Key 模式展示 EMP 收录的 Google 公开模型，选择后可测试项目和区域的访问权限；ADC 和服务账号模式从 Google 获取模型目录。ADC 使用运行 EMP 的系统账户的凭据，更换本机 ADC 后请重启 EMP。服务账号 JSON 会使用 EMP 的凭据存储加密保存。

### Claude Code

使用 Claude 时，在 Web UI 中点击 **添加服务**，在 **Claude Code** 分组选择 **本机订阅** 或 **CPA**。两种方式都需要安装 Claude Code CLI。

- **本机订阅** 使用当前操作系统用户的 Claude Code 订阅登录。每次请求前，EMP 会检查 Claude.ai 订阅登录；CLI API Key 和 Console 登录不适用于本机模式。若需登录，请在 Claude Code 中登录。打开 **模型管理**，点击 **更新模型列表**，勾选并保存即可加入 Codex 模型选择器。之后可以直接使用保存的列表，也可通过 **手动添加模型** 补充别名或完整 ID。
- **CPA** 使用兼容 Claude Code 的 CPA Base URL 和 API Key。直接连接 Anthropic API 时，请另加 **Anthropic API** Provider。
  提供 CPA observer `/v1/quota` 接口的服务会显示 5h／7d 余量和最近重置时间，
  悬停在额度上可查看各账号明细。
  点击趋势图标，可选择整个号池或单个账号，分别查看 5h／7d 曲线。
  EMP 约每五分钟记录一次，保留十五天；关闭 Web UI 后仍会记录。
  CPA 连接设置提供[额度接口对接说明](usage-accounting.md#cpa-operator-integration)。
  未提供接口的服务不显示额度刷新、趋势和圆环。

Codex 负责执行工具。Claude Code 路由会在生成完成后显示回复。
图片和内联文档需要模型配置与上游同时支持。

## 模型选择器

点订阅行右侧的 **模型管理** 设置模型可见性和上下文。服务名称需唯一且不能包含 `/`。
重命名后，旧会话仍可使用原名称。导入同一账号会沿用已有服务；
单独导入 `auth.json` 时沿用本机模型管理，迁移包中的显示或上下文设置有冲突时，可在预览中选择。
移除合并后的导入服务会一并移除它的导入别名，保留本机 Native 登录。

使用 ChatGPT 登录时，受支持的 Codex 客户端可在运行期间获取模型目录变更。
目录变更会在后续请求时生效；若新模型尚未显示，可重新打开模型菜单查看。
从旧版静态目录升级，或修改 Codex 的 Base URL 后，需要重启 Codex 一次。
没有 ChatGPT 模型发现能力的客户端继续使用静态目录。

Subscription 的编辑窗口可以逐模型管理上下文 token 数。留空使用模型默认值；
「刷新模型列表」会用该账号的登录凭据拉取订阅目录，输入不能超过目录中的
最大上下文。Codex 默认可用比例为 95%，例如设置 872,000 后可用约 828,400。
设置同时影响 Codex 模型列表和 EMP 的请求上下文检查，不会修改 API 地址或
目标 Codex 的当前登录。已有任务能否立即采用新窗口取决于客户端是否刷新了
目录；新建任务后应确认有效上下文。Native 导出后，其上下文设置随导入的账号
迁移，不覆盖目标机器 Native 的设置。外部 Provider 模型同样按 95% 计算，
例如 256,000 的窗口在 Codex 模型列表中显示为 243K。

Claude Code 模型也可在编辑窗口设置上下文预算，由 EMP 检查和压缩历史，
Claude Code 自身的压缩已关闭。预算可以小于模型容量。需要扩展上下文模式的
模型，应在上游模型名称中保留 `[1m]`；原生支持 1M 的模型不需要此后缀。
调大预算不会增加模型或账号实际提供的容量。

在右侧“模型显示”区域使用全局眼睛开关，可统一显示或隐藏该区域及 Codex 模型选择器中的
Native、Subscription 和 External Provider 上下文标签。左侧模型列表不重复显示这些标签。
此操作只改变模型目录标签，不会修改上下文窗口或请求限制。

### Codex 引擎

EMP 不会捆绑或替代 Codex。EMP 修改 Codex 的共享配置文件（默认 `~/.codex/config.toml`）。
使用同一 Codex 主目录的 CLI、App 和 IDE 扩展都会读取这份设置。
查询账户余量时，EMP 会在已知位置（Codex App、`.codex`
托管 runtime、VS Code/Cursor 插件、`PATH` 中的 `codex`）选择受信任、可执行且已观测到
版本的 Codex 引擎来执行。
Unix 上还会查找 `NVM_DIR`、`$XDG_CONFIG_HOME/nvm`、`~/.config/nvm` 和 `~/.nvm`
中的安装。即使桌面启动器的 `PATH` 不含 nvm，npm 安装的 Codex 也可以使用同一安装中
受信任的 Node，无需手动创建 `codex` 或 `node` 链接。

路径检测覆盖 Windows x64、Linux x64 和 ARM64、macOS Intel 与 macOS Apple Silicon，
支持这些平台上 CLI、IDE 插件和桌面 App 的已知安装布局。

EMP 不会停止或重启你正在使用的 Codex 后端。余量查询使用独立的 CLI 辅助进程，
不会打开桌面 App。启用后，EMP 会区分
已保存的设置和正在运行的 Codex 加载的模型目录。如果目录仍是旧的，请在当前工作
允许时，通过平时使用的启动器重启 Codex，然后再次检查目录。

Codex 下次连到 EMP（拉取模型列表或发起对话）时，EMP 会通过本地控制通道读取
`model/list`，并直接推送结果到 Web UI，不做后台轮询；也可以手动检查。
目录匹配说明模型已可见，不代表已有会话采用了新的服务商设置。检查只读取状态，
不会重新加载后端，也不会把目录匹配当作请求路由已经切换的证明。控制接口不可用时，
EMP 会显示设置已保存、共享模型目录尚未验证，不据此判断 App 已停止。

Linux 同时支持扫描当前 `CODEX_HOME/plugins/.plugin-appserver/codex`，
其他 AppImage 或发行版的安装布局仍需单独验证。

EMP 支持 Codex CLI、桌面 App 和 IDE 扩展，不以统一的最低引擎版本拒绝接入。
维护目标为最近五个 Codex 正式版本系列，即最新正式系列及前四个系列；
同系列补丁版合并计算，预发布版不推动维护窗口。
当前维护目标与分日期验收结果见[Codex 兼容性](codex-compatibility.md)。
余量读取、额度重置和模型目录检查分别取决于所用引擎提供的接口；缺少某个接口时，
只报告对应操作不可用。认证、协议和对话历史保护仍然生效。

诊断信息分别显示 App／扩展版本与 Codex 引擎版本。“引擎可用”表示 EMP
能够运行它并读到版本，不代表所有功能都已验证。模型目录刷新使用实际观测到的
引擎版本；无法确定时保留已有缓存，并提示该次刷新不可用。

## 工具

**设置 → 跨服务子代理** 决定能否委派给外部模型，子任务和权限由 Codex 管理。
启用外部模型的 Codex 联网搜索后，搜索会通过可用的 Codex 订阅执行。
[子代理兼容性](external-collaboration.md)

顶部**设置**统一管理自动启动、外部模型使用 Codex 联网搜索和路由。
自动审查使用当前对话所属订阅或 OpenAI CPA Responses 服务的专用审查模型。服务不支持时，请在 Codex 中切换到手动审批。EMP 不会换账号或交给聊天模型代审。
由 Codex 决定弹出人工审批还是发起自动审查。团队服务器离线时，需要核对团队预算的请求会暂停，独立个人订阅和 CPA 的审查不受影响。

旧设置 `auto_review_fallback` 已不再决定审查路由，无需调整。
`background_compaction` 只控制 Codex 能否在后台提前压缩长对话。关闭后，下一轮可能需要等待压缩，并不会因此切换账号。

在**设置 → 原生服务 → 生图与记忆路由**中，图片生成与编辑
提供**跟随对话**（默认）、**指定账号**、**自动选择**三种模式。自动选择兼顾一般额度
与图片接口限制；引用服务端已有图片时保留原账号。已保存的选择继续保留。

## 统计

点击活动点可查看近期调用的实际目标、返回模型、耗时、发送次数和重试过程；
生图、改图也会记录，并展示上游返回的 token 用量。

- 按时间段、账号和服务查看本机账本中的 Token 用量与 API 估算金额。价格每天后台更新。
  详见[用量统计说明](usage-accounting.md)。
- 在“计价对照”中把没有公开价格的模型按另一个模型计价（例如按 `gpt-5.5`）；
  未找到价格的记录单独标出，金额仅汇总可计价部分。
- 在“统计 → 会话账单”按名称或 ID 搜索会话，查看所选时段的总 token、各模型用量、
  缓存读写与 API 等价 USD，并按最近活动、token 或金额排序。Auto Review、Sidechat
  和子代理用量归入所属主会话，保留模型与任务明细。未知价格、缺失用量与已知零价分别显示。
- 用量按服务类型、模型分组，展开模型可查看账号和服务明细。
- 在“调用详情”查看会话、所选模型、发往服务端和服务端回报的模型，以及输入输出
  token、缓存读写、耗时、TTFT、TPS、重试和交付结果。
- 在“性能”查看所选时间范围内的汇总、趋势和各模型平均值及样本数。TTFT 从调用
  开始计至首个正文或工具参数；TPS 按首末正文或工具参数的时间计算，并扣除已报告的思考
  token。调用详情保留含等待和重试的“全程 TPS”；整批返回不估算生成 TPS。
  历史跨 EMP 重启保留，不保存提示词或回复内容。

DeepSeek 和 Moonshot/Kimi 在模型数量旁、订阅 Credits 相同的位置显示账户余额，
信息页提供官方账单入口。余额与 EMP 统计中的 API 估算费用分别显示。

订阅行的刷新按钮会即时查询额度。运行期间 EMP 还会定期采样。
点趋势图标可以查看最近 1 小时、1 天、1 周或最长 15 天的本机记录。

## 服务迁移

**服务迁移** 提供 **导入、导出、隧道** 三个入口。导入和导出共用服务选择页，返回时保留已填内容。
同一局域网内可在 **隧道** 直接迁移：发送端选择服务并生成 49 位代码，
有效期固定为 5 分钟；接收端粘贴代码，发送端确认接收方后，再在
接收端预览并导入。EMP 自动选择局域网连接，发送和接收在同一页操作。
代码使用一次后失效，凭证加密传输；也可继续使用 `.emp` 文件。

- 通过密码保护的 `.emp` 文件导入和导出数据。
  导出时可多选 Native、其他 Subscription 和 External Provider，默认全选。
  Native 包含模型显示配置和本机 Codex 登录凭据；导入后作为额外 Subscription 账号，不替换当前登录。选中模型的共享分组显示设置会一并导出。
  导入时只有身份一致的账号才会更新；冲突账号保留双方，并为导入项分配新 ID/prefix，同步对应显示设置。导出结果按文件内容统计，缺少 Native 凭据时明确提示。

迁移包不含用量历史。加入团队后，导入、导出和隧道需要管理员权限。
需要持续同步已授权的订阅时，使用[团队空间](official-modules.md#团队空间)。

当前版本可以导入 EMP v0.9.0 至 v0.9.9 的加密迁移包。接收端建议使用与导出端相同或更新的版本，以保留新增字段。

## 桌面与更新

### 托盘和启动

桌面启动会自动打开已认证的 WebUI，并在系统托盘保留 EMP 图标；macOS 使用菜单栏。
左键或右键单击图标都会打开同一个菜单，只有三个选项：**打开 WebUI**、
**恢复原生／启用 EMP**、**退出 EMP**。关闭浏览器不会退出 EMP；恢复原生后图标仍然
保留，可随时重新启用。退出时会等待活动请求结束，再恢复原生配置并结束服务。
菜单跟随 WebUI 中选择的中英文。Linux 桌面需提供兼容 StatusNotifier 的托盘或面板。

在 **设置 → 通用 → EMP 图标** 中，可选择默认墨镜黄豆、彩色或单色服务商图标，
也可导入不超过 1 MB 的正方形 SVG。选择保存在本机，并更新浏览器标签、
系统匣、桌面快捷方式和 macOS 应用／Dock 图标。

Windows 和 macOS 正常启动时通过 `localhost` 连接 Codex，使本机代理例外生效。
EMP 会自动升级同一端口的旧接管地址，并保留原设置供退出时还原，无需特殊启动命令。
如果只看到内置模型，且 Codex 请求 `/v1/models` 时返回 502，请检查代理是否允许 `localhost` 和 `127.0.0.1` 直连。
Native 登录会在线读取本机目录，EMP Local Key 则使用本机目录文件。
已打开的 Codex 客户端可能需要在当前任务结束后正常重启，以加载改变后的设置。

### 设置位置与更新

桌面启动会把配置保存到各系统标准的用户目录：

- Windows：`%LOCALAPPDATA%\EasyMultiProvider\config.json`
- macOS：`~/Library/Application Support/EasyMultiProvider/config.json`
- Linux：`$XDG_CONFIG_HOME/easy-multi-provider/config.json`，未设置时使用
  `~/.config/easy-multi-provider/config.json`

Linux 用户安装把程序放在 `$XDG_DATA_HOME/easy-multi-provider/EMP`，默认是
`~/.local/share/easy-multi-provider/EMP`；启动入口是 `~/.local/bin/EMP`。
Linux 用户安装与网页更新不需要 `sudo` 或管理员密码。
配置与账号数据保存在上述用户配置目录，更新程序不会替换它们。

“检查更新”上的红点表示有可用版本。如果旧版 Windows EMP 更新时退出后没有重新打开，
从 [Releases](https://github.com/Killow1998/EasyMultiProvider/releases/latest) 下载
`EMP.exe`，替换已关闭的程序再打开即可，账号和设置仍保留在用户配置目录。

已有系统 `.deb` 安装不会被自动卸载；停止
旧 EMP 后可安装用户版本，旧配置应先备份再迁入用户配置目录。

主程序和模组下载中断后，即使强制关闭了 EMP 或重启了电脑，也可以重新打开 EMP，再次点击同一版本的更新或安装。
如果下载源支持续传，主程序更新窗口会显示「续传中」和已复用的大小。单独安装或更新模组时，模组所在行直接从已保存的进度继续。未保存的最后一小段会重新下载。
[更新机制](self-update.md)

### 恢复原生与续接旧会话

- “恢复原生”还原 Codex 接管设置，EMP 和管理页面继续运行，可随时再次点击“启用 EMP”。
  WebUI“退出 EMP”先还原设置，再结束服务；两者都会等待活动请求完成。
  后台不会自动转换历史。显式恢复原生、WebUI 正常退出和 `EMP restore` 仍会在还原设置前
  尽力修复符合条件的空闲会话，保留原始历史和原生密文；活动会话保持原样。
  如需在关闭 EMP 后原生续接含有 EMP 压缩数据的旧会话，先关闭该会话，再显式运行
  `EMP migrate-history --thread-id ID`，命令会自动备份并直接迁移所选会话，无需交互确认，
  不改写父会话或其他会话。
  此工具转换 EMP 检查点。仍需读取原生加密子代理消息的回合可以使用原本的 Codex 路由续接。

需要在终端查看日志时，可运行 `EMP serve`。关闭该终端以及 Windows 注销、关机时，
EMP 会在进程结束前恢复自己接管的配置，不修复历史，再等待后台工作结束；进行中的调用可能中断。
取消关机不会退出 EMP。强制结束进程或断电没有执行清理的机会。

## 排障

### 代理

EMP 会自动检测启动环境或操作系统中的代理设置。
启动环境指定代理时优先使用该代理，否则读取系统代理。Windows 用户正常双击启动即可，
无需专用启动命令。本机客户端连接 EMP 的 `localhost` 地址应走代理例外；EMP 连接
`chatgpt.com` 等上游服务仍可使用代理。仅设置 `NO_PROXY` 不会关闭 EMP 的系统代理。
如果使用 TUN，请在代理软件中确认 TUN 已成功启动并按其要求配置权限；系统代理例外
不等于 TUN 路由规则。HTTP 调用失败时，可在诊断中区分代理不可用、DNS、TLS 与连接超时，
再检查对应设置。

### 去哪里检查

- **Codex 中没有目标模型**：先看EMP 的模型管理与集成状态。确认已选择并保存模型、已启用 EMP，再重新打开 Codex 的模型菜单；只有提示需要重开时才在任务结束后重开。
- **客户端报错，EMP 没有对应调用**：先看客户端服务地址、端口及本机代理规则。确认指向当前 EMP 实例，并允许本机地址直连；没有记录本身不能确定是代理问题。
- **调用限流或中断**：先看统计中的调用详情。查看上游等待建议与实际发送次数；已出现输出或工具调用时，先检查任务结果再决定是否重试。
- **想停止使用 EMP 路由**：先看系统匣或 WebUI。选择“恢复原生”保留 EMP，或选择“退出 EMP”还原设置并结束服务。

需要报告问题时，提供 EMP/Codex 版本、操作系统、错误文字和对应请求 ID，并附
“统计 → 系统诊断”下载的脱敏报告。不要附 API Key、登录凭据或完整配置文件。

### 配置恢复

首次启动时，EMP 会自动创建本机私有加密密钥，不需要设置环境变量，也不需要
手动生成密钥。

如果旧配置或加密密钥无法读取，EMP 会显示恢复页面，可选择
“清除旧配置并重新配置”或“退出 EMP”。清除需要确认，会创建新配置和主密钥，
之后需要重新导入账号或填写 API Key。“保留备份”可选，默认不勾选：勾选时一起
保留旧配置和旧密钥；不勾选则在重建成功后清除旧的本地 EMP 数据。
Codex 原生登录、对话和自定义外部数据目录保持原样。上次重建中断也可直接选择
清除并重新配置，由 EMP 自动处理，无需手动移动文件。开发者通过环境变量指定
外部主密钥时，异常会作为启动错误报告，不进入普通用户的本地配置恢复流程。

### 本地安全与诊断

EMP 默认只允许本机访问管理界面。Subscription 凭据和 Provider API Key 会在
本机加密保存，保存后不会重新返回浏览器。本地配置、加密状态和生成的模型目录
均已排除在 Git 提交之外。

每次启动还会输出 `Diagnostic log: ...`。EMP 用该文件记录排障所需的运行信息。日志位于 `state/logs/`；总量超过
10 MiB 后会自动删除最老的分片。日志不会保存提示词、模型回复、工具参数或结果、
HTTP 正文、请求头、Cookie 和凭据。

压缩摘要与诊断日志分开保存。EMP 将摘要加密写入本机的 `state/history-checkpoints.enc`，
仅在同一会话、同一服务身份且上下文匹配时复用。
[具体复用条件](sidechat-history.md#destination-budget-and-reuse) · [诊断记录规范](diagnostic-journal-spec.md)

## 命令行

需要命令行控制时仍可显式启动服务。下载 Windows 可执行文件后，在 PowerShell 中运行：

```powershell
.\EMP.exe --version
.\EMP.exe serve --config config.json
```

解压 Linux `.tar.gz` 后运行：

```bash
./EMP --version
./EMP serve --config config.json
```

EMP 默认监听 `http://127.0.0.1:4200`。只有端口被占用时才需要使用
`--port` 修改端口。

前台启动会输出一次性浏览器地址，使用该地址打开管理页面。使用 EMP 路由时请保持进程运行。

### 从源码安装

安装 Git 和 Rust 工具链（[`rustup`](https://rustup.rs/)），然后构建 EMP：

```bash
git clone https://github.com/Killow1998/EasyMultiProvider.git
cd EasyMultiProvider
cargo build --locked --release -p emp-app --bin EMP
./target/release/EMP serve --config config.json
```

构建与验收参见 [开发流程](development-sop.md) 和 [打包说明](packaging.md)。
