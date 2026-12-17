# 安全与威胁模型（Security）

本文件记录 Nexus 的信任边界与安全假设，供审计与后续改动对照。它不是法律文本。

## 信任边界

- **主窗口（webview label = `main`）** 加载本地打包资源（`tauri://localhost` / `http(s)://tauri.localhost`；
  dev 为 `http://localhost:1420`），CSP 生效，且导航只允许自身来源与 dev 的 1420 端口
  （见 `src-tauri/src/lib.rs` 的 `main_navigation_allowed`）。
- **主 WebView 内的前端脚本视为受信任的 UI**。它通过 IPC 调用 `add_service` / `start_service`
  等命令时不再逐次弹原生确认——否则正常使用每步都要二次确认。这是显式取舍：
  若主 WebView 被攻陷（XSS / 前端依赖投毒），攻击者等同于拥有当前用户权限。
  因此所有进入主 WebView 的不可信内容都必须先清洗：Markdown 预览走 DOMPurify，
  日志渲染只走文本转义，不允许任意 HTML。
- **AI 面板（`ai-panel-*` 子 WebView）** 加载 dsh 的环回 http 页面，是独立的 remote 源，
  **没有 remote capability**，不能直接调用 Tauri 命令；导航只允许与创建时 dsh 同端口
  （`commands/ai.rs::panel_own_url`）；外站链接交给系统浏览器。
- **AI 通过 MCP 发起的操作不信任模型**：MCP 只绑定 `127.0.0.1`，每会话随机 Bearer token
  （常量时间比较）；能执行代码 / 改系统级持久化 / 不可逆的命令，要用户在应用内原生对话框点
  「允许一次」（`commands/mcp_confirm.rs`），确认内容会展示真实命令、环境变量**键名**、
  工具命令、打开工具可执行文件等；AI 不能修改自己的确认开关 / npm 源等安全设置。
- **文件访问** 走路径白名单：`std::fs::canonicalize` + 路径分量比较（防 `..`、符号链接、
  8.3 名、UNC、ADS）；文件读写用**句柄级复核**（打开后再问内核真实路径，从同一句柄操作），
  关键写入（`write_file` / 知识库导出）先拿父目录句柄再写临时文件 + rename。
- **敏感目录**（`~/.nexus`、`~/.dsh`、`%APPDATA%`、`%LOCALAPPDATA%` 及 `~/.ssh` 等）按**整棵子树**拒绝
  （`commands/paths.rs::dangerous_dir_reason`）；`%TEMP%` 只拒根（测试/开发常用其子目录）。
- **服务 cwd 允许位于项目外**（AI 添加服务时没有「选择目录」按钮，中间件常在别的目录），
  但必须真实存在且不是上述敏感目录；该目录会并入文件白名单，这是已知的设计取舍。

## 已知边界（非缺陷 / 待产品决策）

- 主 WebView 被攻陷即等价于当前用户权限（见上）。若要防到这一层，高危 IPC 需要额外的
  可信手势令牌 / 后端发起确认，属于产品决策，当前未做。
- 主窗口 dev 模式下 Vite 服务的页面受 CSP 保护较弱（dev 专用，不用于发行）。
- 依赖自身的 RUSTSEC / npm advisory 由 CI 的 `cargo audit` / `pnpm audit --prod` 守门。

## 报告

发现安全问题请通过仓库 issue 或维护者私下渠道反馈；请勿在公开 issue 里贴 token/密钥。
