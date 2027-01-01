<p align="center">
  <img src="assets/branding/easy-multi-provider-icon.svg" alt="EMP" width="88">
</p>

<h1 align="center">EasyMultiProvider</h1>

<p align="center"><strong>在同一个 Codex 模型选择器里，切换多个 ChatGPT 账号和外部 API 模型。</strong></p>

<p align="center">
  <a href="https://github.com/Killow1998/EasyMultiProvider/releases/latest"><strong>下载 EMP</strong></a> ·
  <a href="#快速开始">快速开始</a> · <a href="#可选模组">可选模组</a> ·
  <a href="docs/user-guide.zh-CN.md">使用指南</a> · <a href="README.md">English</a>
</p>

EMP 在本机运行，配合 **Codex CLI、桌面 App 或 IDE 扩展** 使用。
不用退出当前账号，就能添加另一个订阅或 API 服务，在 Codex 里选择下一轮由谁回答。
会话、工具和权限仍由 Codex 管理。

![EMP 主界面：左侧显示两个订阅的剩余额度和三个 API 服务，右侧显示可在 Codex 中选择的模型](docs/assets/overview/emp.zh-CN.png)

*图中为示例数据。左侧管理服务、查看额度，右侧调整 Codex 中的模型显示。*

## 快速开始

1. 在运行 Codex 的电脑上[安装 EMP](#安装)。打开 EMP，浏览器会自动进入本机管理页。
2. **选择来源。** 以下三种方式任选一种，都不需要安装模组：
   - **当前账号**：在 Native 行打开 **模型管理**，选择要显示的模型。
   - **另一个订阅**：点 **添加服务 → auth.json**，选择获授权的文件，命名为 `Work`，点 **导入订阅**。
   - **外部 API**：点 **添加服务 → DeepSeek**，保存 API Key，再点 **模型管理 → 更新模型列表 → 显示模型**。
3. **回到 Codex 选模型。** 保存至少一个可见模型。如果 EMP 顶栏显示 **启用 EMP**，先点击它；若显示 **恢复原生**，说明已经启用。
   打开 Codex 的 `/model` 或 App 模型菜单。首次请求后，在 EMP 的 **统计 → 调用** 里确认由哪个服务回答。

例如，`gpt-6.3-astra` 使用当前账号，`Work/gpt-6.3-astra` 使用第二个订阅。
前缀只用于 EMP 选择账号，两次发给上游的模型 ID 都是 `gpt-6.3-astra`。

没有 ChatGPT 订阅？可以用 [EMP 本地 Key](docs/user-guide.zh-CN.md#登录) 连接 Codex 和 EMP。
调用外部模型仍需相应服务的访问权限。

## 功能

- **管理订阅。** 查看剩余额度和重置时间，分别设置模型可见性、显示名称和上下文窗口。窗口留空即沿用模型默认值。
- **接入外部服务。** 支持 OpenAI Responses、Chat Completions 和 Anthropic Messages。
  特殊接入方式见 [OpenAI CPA](docs/user-guide.zh-CN.md#openai-cpa)、
  [Vertex AI](docs/user-guide.zh-CN.md#vertex-ai) 和 [Claude Code](docs/user-guide.zh-CN.md#claude-code)。
- **在原会话切换服务。** EMP 使用 Codex 本轮发来的上下文，不重新载入整段会话存档。
  新服务可以收到可见消息和工具结果，但读不到只存在于 Codex 加密检查点里的信息。
  [上下文与摘要复用](docs/sidechat-history.md)
- **查看用量与性能。** 在 **统计 → 会话账单** 看每个会话的模型和子代理用量；
  在 **调用** 看缓存命中、重试和耗时。USD 按 API 价格估算，不是订阅扣款。
  [计量方式](docs/usage-accounting.md)
- **迁移服务。** 在 **服务迁移** 中选择要带走的账号、服务和模型设置，
  通过有密码保护的 `.emp` 文件或局域网隧道传到另一台电脑。用量历史留在本机。

## 可选模组

点击 **设置** 旁的 **模组**，按需安装。启用、停用和更新都不需要重启 EMP。
有新版本时会显示红点，点 **检查更新** 可先看版本说明。

| 模组 | 适合什么情况 |
| --- | --- |
| [多设备网关](docs/gateway.md#devices-and-usage) | 给其他设备或 Agent 分配独立 Key，按设备查看模型用量 |
| [聚合路由](docs/gateway.md#aggregate-routing) | 把同一模型的多个来源合成一个选项，按优先级、额度或轮询分配新会话 |
| [决策 API](docs/gateway.md#decision-api) | 让支持决策接口的应用调用你指定的模型 |
| [团队空间](docs/official-modules.md#团队空间) | 同步审核通过的订阅，管理成员权限，查看团队用量 |
| [上令下效 · Aero](docs/official-modules.md#aero-上令下效) | 将规划模型和执行模型配成一个 Codex 选项 |

只有团队部署方需要运行 `empt-server`。成员安装团队空间，用团队地址和七位团队码申请加入。
获批的共享凭据会同步到成员设备。[团队部署与权限说明](docs/official-modules.md)

## 安装

先安装 Codex，EMP 不捆绑 Codex。
[兼容范围与实测记录](docs/codex-compatibility.md) · [完整下载列表](https://github.com/Killow1998/EasyMultiProvider/releases/latest)

| 系统 | 下载 | 启动方式 |
| --- | --- | --- |
| Windows x64 | [EMP.exe](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP.exe) | 双击运行 |
| macOS Apple Silicon | [ARM64 DMG](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-macos-arm64.dmg) | 将 EMP 拖入“应用程序” |
| macOS Intel | [x64 DMG](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-macos-x86_64.dmg) | 将 EMP 拖入“应用程序” |
| Linux x64 | [x64 压缩包](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-linux-x86_64.tar.gz) | 按下方命令安装 |
| Linux ARM64 | [ARM64 压缩包](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-linux-arm64.tar.gz) | 将下方文件名改为 `EMP-linux-arm64.tar.gz` |

**macOS 首次打开：** EMP 尚无 Apple Developer ID 签名和公证。若系统仅提示无法验证开发者，请先确认下载自本项目的 Releases 且 DMG 的 SHA-256 与发布值一致，再按 [Apple 的说明](https://support.apple.com/zh-cn/102445)查看“系统设置 → 隐私与安全性 → 仍要打开”。若提示“已损坏”，请勿强行打开，改用修正后的安装包。

Linux 面向 Ubuntu 22.04 或使用 glibc 2.35 及以上的兼容发行版。
在下载目录中运行：

```bash
tar -xzf EMP-linux-x86_64.tar.gz
cd EMP
./install-user.sh
```

安装后从应用菜单打开 **EMP**。Linux 也提供独立安装脚本：
[x64](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-linux-x86_64-install.sh) ·
[ARM64](https://github.com/Killow1998/EasyMultiProvider/releases/latest/download/EMP-linux-arm64-install.sh)。

### 命令行与配置恢复

无需打开浏览器。用 `EMP status` 查看运行状态，用 `EMP models list --json` 列出模型。可信本机应用可用同一会话管理设置和调用模型，无需手动创建 Key。[命令行用法](docs/cli.md) · [接入其他应用](docs/shared-management-api.md)

让 Agent 运行 `EMP help skill`，即可离线阅读内置的[管理 Skill](skills/emp-management/SKILL.md)。EMP 运行时也可直接读取 `http://127.0.0.1:4200/skill/SKILL.md`，自定义端口请相应替换。无需导出或安装插件。

[从终端运行 EMP](docs/user-guide.zh-CN.md#命令行) · [查找配置目录](docs/user-guide.zh-CN.md#设置位置与更新) · [配置无法读取时如何恢复](docs/user-guide.zh-CN.md#配置恢复)

## 使用教程

在管理页顶栏打开 **使用教程**，可以离线观看。[查看逐步操作 GIF](docs/tutorials.md)
录屏使用示例数据和较早版本的界面，部分按钮名称可能不同。

<details>
<summary>查看动图：添加 API 服务并选择模型</summary>

![在 EMP 中添加 API 服务](docs/assets/tutorials/01-add-service.gif)

</details>

## 常见问题

**保存模型后，为什么在 Codex 里看不到？**

确认模型已设为可见、EMP 已启用，再重新打开模型选择器。
如果提示重启 Codex，请先完成当前任务。[目录刷新与引擎检查](docs/user-guide.zh-CN.md#模型选择器)

**导入的订阅过期了怎么办？**

从原设备重新导入最新的 `auth.json`。如果订阅来自团队，先在团队空间点 **同步**；
团队里的凭据也失效时，再请持有者重新上传。

**Codex 提示连接失败，先查哪里？**

打开 **统计 → 调用**，查看实际来源和上游错误。若没有对应记录，检查本机端口（默认 `4200`），
以及代理是否允许 `localhost` 和 `127.0.0.1` 直连。[网络与诊断](docs/user-guide.zh-CN.md#排障)

**如何切回原生 Codex？**

关闭浏览器不会退出 EMP。可以从系统托盘或 macOS 菜单栏重新打开管理页。
**恢复原生** 会还原 Codex 设置并保留 EMP。桌面版未退出时，下次登录系统会静默恢复托盘。
**退出 EMP** 会还原设置、结束服务并取消下次登录恢复。
[续接旧会话](docs/user-guide.zh-CN.md#恢复原生与续接旧会话)

## 文档

- [使用指南](docs/user-guide.zh-CN.md) · [服务迁移](docs/user-guide.zh-CN.md#服务迁移) · [更新机制](docs/self-update.md) · [版本记录](CHANGELOG.md)
- [项目架构](docs/architecture.md) · [开发流程](docs/development-sop.md) · [打包发布](docs/packaging.md) · [文档归档](docs/archive.md)
- [请求转发](docs/http-forwarding.md) · [请求限制](docs/request-limits.md) · [子代理](docs/external-collaboration.md) · [诊断日志](docs/diagnostic-journal-spec.md)

**遇到问题？** 在 **设置 → 通用 → 参与问题反馈** 开启后，EMP 会在本机记录之后发生的问题。
点顶栏的反馈图标，预览后可私密发送、导出 ZIP 或起草 [公开 Issue](https://github.com/Killow1998/EasyMultiProvider/issues)。
[哪些内容会发出去？](docs/user-guide.zh-CN.md#问题反馈)

[在线阅读](https://github.com/Killow1998/EasyMultiProvider/blob/main/README.zh-CN.md) · [MIT 许可证](LICENSE)
