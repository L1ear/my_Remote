# Project Guidelines (`my_Remote` / Lucidesk)

## 自动发版规则（Auto-Release Workflow）

在本仓库完成 Bug 修复或功能开发并确认本地编译与测试（`cargo test --workspace`）通过后，**无需等待用户再次催促，默认自动完成发版闭环**（除非用户明确说明暂不发版）：

1. **递增版本号**：按变更性质在根 `Cargo.toml` 的 `[workspace.package] version` 自动递增语义化版本号（修复升 patch，新特性升 minor），并运行 `cargo check --workspace` 同步更新 `Cargo.lock`。
2. **精准暂存与提交**：仅 `git add` 本次涉及的源码与配置变更（切勿误提交工作区根目录下未跟踪的临时预览文件，如 `*_preview.html`），按 Conventional Commits 规范撰写清晰的 `commit` 说明。
3. **推送分支与 Release 标签**：推送 `origin main`，随后打上对应 `v<version>` 标签并执行 `git push origin v<version>`，自动触发 `.github/workflows/release.yml` 构建三端安装包与自动更新清单 `latest.json`。
