# Aero 上令下效

Aero 换成了新的内置实现。在 EMP 的模组页安装并启用后，通过「上令下效」添加模型配对，
再在 Codex 选择 `aero/配对名称`。Codex 继续负责工具执行、权限审批与公开会话历史。

## 构建与验收

正式制品从 [Aero Rust crate](../../crates/emp-mod-aero-api3/Cargo.toml) 构建。
在仓库根目录运行：

```sh
cargo xtask package-module aero --host-api 3 --output /tmp/emp-aero
cargo xtask module-e2e --aero-only
```

打包保留平台资产名、SHA256 和探针报告。黑盒在 Linux x86_64 上使用固定标签和 SHA256 的
已发布制品检验旧会话续接、回退与面板兼容；完整入口见[开发规范](../../docs/development-sop.md)。
