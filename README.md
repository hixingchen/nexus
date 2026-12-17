# Nexus

开发环境管理平台：把多个项目的多个服务（前端/后端/中间件…）集中在一处启停、看日志、改配置、翻代码，基于 **Tauri 2 + React + TypeScript** 构建，**以 Windows 为主平台**（macOS/Linux 的 GUI 分支未参与打包、未经完整测试；2.2.0 的 AI 模块含 Windows 专有依赖，非 Windows 构建不保证通过。Linux 用户请使用下面的无界面服务端版）。

## Linux 服务端版（无界面）

仓库同时提供一个**独立的 Linux 服务端发行物**（不是 GUI 的移植）：
`nexusctl` 命令 + `nexus-boot-runner` 守护进程，由 systemd 托管，复用同一套
manifest / 就绪检查 / 崩溃重启语义。适用场景：在 Linux 服务器上用命令管理项目与服务、
开机按顺序拉起并做就绪阻断。

- 无桌面服务器默认系统级：`sudo ./install.sh --system` 一条命令完成安装并启用（经 `sudo` 安装会默认降权到
  调用 `sudo` 的登录用户；直接以 root 登录执行才以 root 运行；也可显式 `--run-as <非 root 用户>`）；
  日常用 `nexusctl add <目录> -c '<命令>' --boot`、`nexusctl status`、`nexusctl start/stop/restart <项目> [服务]`、`nexusctl logs <项目> <服务> -f`
- 安装与用法：[`packaging/linux/README.md`](packaging/linux/README.md)
- Windows 桌面版操作手册：[`docs/manuals/README.md`](docs/manuals/README.md)
- 打包/发布：与 Windows 桌面版同 tag、同一个 GitHub Release 的**两组独立资产**；
  Linux 资产同时提供 `x86_64` 与 `aarch64`（按 `uname -m` 选择）
- 不包含：GUI、编辑器、文件树、AI 面板、数据库

## 功能特性

### 项目与服务
- 项目列表管理：置顶、搜索、拖拽排序、复制项目（含服务配置与"打开工具"绑定）
- 多服务配置：命令、工作目录、环境变量、监听路径、监听包含/排除、启停顺序
- 一键启动/停止项目全部服务；单个服务的启动/停止/重启与状态指示
- 意外退出（崩溃/秒退/启动失败）标记为"失败"，日志保留可直接查因
- **崩溃自动重启**（本地服务与开机启动服务同一套规则，**可在服务/模板编辑面板 > 行为里
  关闭**，默认开启；模板会携带该开关）：运行满 10 秒后意外退出才自动重启，
  **启动失败不算崩溃**——AI 改代码改到一半导致的启动失败不会被反复拉起（文件监听自己的
  有限重试才是那条路径的处置方）；10 分钟内最多 5 次，退避 2/5/15/30/60 秒，用尽后保留
  失败态与日志并提示一次。开机启动服务由启动器自行重启，Nexus 界面没开也生效
- 用 `start` 另开窗口的服务（Tomcat 的 `startup.bat`、ActiveMQ 的 wrapper 等）会被**接管**：
  状态不再误报"已退出（退出码 0）"，点停止能把它一并结束
- 服务模板库：把服务配置另存为模板，跨项目复用
- 打开工具库：为服务绑定外部工具（IDEA 等），右键"用 XX 打开"
- 工具命令：为服务配置常用命令（构建/清理…），流式输出、可超时、可手动停止、可排序（顺序即右键菜单顺序）

### 日志
- 实时日志面板（虚拟滚动，每服务保留最新 2000 行 / 2MB）
- 暂停查看、搜索高亮与命中跳转、级别与 URL/IP/时间戳着色
- 运行状态 3 秒轮询，崩溃服务保留日志供诊断
- 失败服务的自动日志附带是**错误摘录**：优先 ERROR/异常行 ± 2 行上下文，
  日志里认不出错误行才退回最近 30 行；窗口之间的省略行数与位置明示（`mode` 字段区分
  「摘录」与「尾部」），长日志里根因不必再从尾部倒推
- 上面那类"另开窗口"的服务：自动跟随它自己写的日志文件（按"确实在写入"挑选文件，
  回看最近 64KB 后持续追加），右键服务可取消跟随

### 文件与代码
- 文件树浏览、懒加载、jar 虚拟子树展开、系统剪贴板复制/粘贴（目录行「粘贴到此处」、文件行「粘贴到同级」；
  重名**弹框问一次**：保留两者（落成 " (2)"）/ 覆盖（原项移入回收站）/ 跳过，没有重名就直接粘、不多一步；
  报出实际落地名与被替换的原项，被跳过的符号链接/联接点单独说明、不混进"已粘贴 N 个项目"）
- 文件树右键删除：文件与目录都可删，**移入系统回收站**（无法回收时会被永久删除，如超过回收站配额的大文件）；指向被删对象的编辑器标签会一并关闭
- 代码查看与编辑（CodeMirror 6，20+ 语言），UTF-8/GB18030 自动识别，换行风格与编码按原样写回（编辑保存不产生 git 误报变更）
- Markdown 文件**默认打开渲染预览**（只读），标签栏那个眼睛图标一键切到源码编辑；
  视图模式**按标签各记**，把某个文件切成源码不会连带改掉其它文件的默认
- 内建查看器：图片预览、十六进制分页视图、jar 浏览（含嵌套 fat jar）、PDF / DOCX 只读预览
  （PDF 支持翻页/缩放/加密件输入密码；DOCX 尽量还原段落/表格/图片，默认按容器宽度缩放，
  可一键恢复 100%；旧版 `.doc` 给兜底页，可交给系统默认程序打开）
- `.class` 文件：CFR 反编译为 Java 源码（无 JRE 时回退字节码视图）
- 跨文件内容搜索（按服务工作目录，支持扩展名筛选）

### 文件监听与 AI 修改后重启
- 代码变更后的重启：关闭 / 确认重启 / 自动重启 / **仅 AI 修改后重启**四档
- 自动重启：同一服务的连续变更合并成一轮，**节流窗口内的变更不再丢弃**（窗口结束会补一轮，
  否则"最后一次改动"永远加载不到）；重启后在 **60 秒观察窗内每 1.5 秒轮询状态**（以监听端口
  判定 ready，连续两拍确认），**只有判定为"失败"才自动重试**（最多 3 次，退避 2s/5s，静默进行），
  重试用尽才提示；观察窗内又改文件会立刻按新内容重开一轮。窗口结束仍只是"构建/启动中"
  则不重试——重试会把启动慢但健康的服务越搞越糟
- 重启前等旧进程真正退出（最长 3 秒）：dev server 的子进程常常还占着监听端口，
  抢端口的那一方表现为"启动即退出"（而手动重启通常已经过了这个窗口）。等不到就照旧启动，
  并把原因写进**该服务的日志**（`log::warn` 只落在应用日志里，用户在日志面板上看不到）
- **仅 AI 修改后重启**：不挂文件监听；AI 改完代码后调用 MCP 的 `restart_services_after_edit`
  并传入改动文件，Nexus 按监听路径匹配出该模式且正在运行的服务并逐个重启（人工改动仍手动重启）
- **重启前构建**：每个服务可单独配置构建命令（空 = 不构建）。重启时**先停止服务，再构建，
  成功才启动**（手动重启、确认/自动重启、AI 修改后重启）；启动、开机启动、崩溃恢复都只跑
  启动命令。构建失败时服务保持停止（不拉起旧版本），输出（`[build]` 前缀）与失败原因写进
  该服务日志；超时可配（0 = 不限）。配置后启动命令应只写启动。已停止的服务可用
  「构建并启动」先构建再启动。
- 项目级总开关 + 单服务级控制；排除 `node_modules`/`.git`/`dist` 等目录

### AI 助手
- 以原生子 WebView 内嵌 **DeepSeek Harness（dsh）** Web GUI，按项目托管会话（工作目录 = 当前项目）
- 会话生命周期自管：**每个项目（cwd）各托管一个 dsh 会话，多项目可同时运行、互不打断**；
  启用一个项目不再清掉别的项目；切到启用过的项目自动恢复面板并显示该项目的会话
  （还在跑就复用，没跑就启动）；「停止」只停当前项目；幂等复用、崩溃重启、升级/就绪探测
- **AI 会话切换**：AI 助手头部在有多个项目开着 AI 时显示「N 个会话 ▾」——列出开着 AI 的项目
  （会话中 / 启动中 / 启动失败 / 已停止可恢复），点一行切到该项目并打开其面板（已停止的会重新拉起）；
  页面重载后也能从后端发现在跑的后台会话
- 支持检查/安装/升级 dsh
- **每轮现场注入**：会话级 dsh 插件在每次组装模型提示时拉取「项目现场摘要 + 项目知识目录」——
  运行中/启动中/失败的服务、端口、失败时刻与端口冲突直接进入上下文，AI 不必先调
  `get_running` 才知道现状；摘要只在服务状态变化时更新（时间只用状态自身的失败时刻），
  并注明以工具查询为准
- **MCP 工具服务**：AI 可查询/启停/删除服务（删除需用户确认）、读取日志、修改配置，改完代码后可用
  `restart_services_after_edit` 按改动文件重启开启了「仅 AI 修改后重启」的服务；
  **AI 新建服务时按服务类型判断**：代码会被修改且改完需要重启的服务用「仅 AI 修改后重启」，
  中间件/基础设施保持关闭；「允许在浏览器中打开」同样只给前端/门户，后端 API 与中间件不开；
  **启动项目时优先用 Nexus 服务**：服务不在列表会先添加再启动，临时测试服务测试后会
  通过 `delete_service` 删除（需用户确认）；通用命令桥只允许操作当前项目。
  AI 回合结束还有一层兜底：会话级 dsh 插件在 `turn-stopping` 时把本轮改过的文件上报给
  Nexus，模型忘了调 `restart_services_after_edit` 也会按监听路径重启（bash/pwsh 改文件
  是盲区，仍需模型显式调用工具补报）。
- **回合收尾自检**：AI 改完代码后的自动重启不只"发起"——后台继续等每个服务落定
  （就绪 / 就绪检查未通过 / 失败，秒退服务至少观察 2 秒），失败时自动附错误行摘录；
  结果写进下一轮注入摘要（「上一轮 AI 改动后的自检」）并通过应用内提示告知，
  失败时窗口不在前台还会弹通知小窗。重启成功也从"已重启"变成"已验证就绪"。
  新建/改服务命令、外部打开工具、系统级操作等默认弹窗由用户点「允许一次」，可在
  「设置 > AI 运行时」关闭（默认开启，AI 自身无法修改）；确认与执行结果写入应用日志
  （`~/.nexus/logs/nexus.log` 的 `[mcp]` 行）
- **AI 规则**：可在「设置 > AI 规则」查看/编辑全局规则文档、查看历史版本并回滚、开关「AI 自动优化」；
  AI 追加经验规则经用户确认（或按开关放行）并保留历史快照
- **项目知识库**：AI 跨会话积累的项目事实（依赖关系、启动方式、踩坑、约定）按项目存储；
  目录标题随每轮现场注入，详情由 AI 按需查询；用户可在界面查看/编辑/删除，并支持导入导出 zip

### 界面
- 深色主题、自定义标题栏、可拖拽面板布局、布局状态持久化
- **项目卡片状态标识**：运行中的项目卡片带左缘绿条 + 呼吸绿点「运行中 N」（含开机启动器拉起的会带
  电源小标）；开着 AI 的项目显示机器人图标（在跑 → 青蓝呼吸光晕；启动中 → 脉冲；启动失败 → 红；
  启用过但已停 → 灰），点图标直接打开 / 切到该项目的 AI 面板
- **系统托盘与通知**：左键托盘图标显示主窗口；右键菜单可显示主窗口 / 启动当前项目 /
  停止当前项目 / 退出（菜单文字跟随当前项目）。「设置 > 通用」可开启**关闭窗口时最小化到
  托盘**（默认关；开启后关窗不退出、服务继续运行、未保存草稿不丢；要退出走托盘菜单，
  仍会经过未保存草稿确认）。窗口不在前台时，服务最终失败、崩溃自动重启放弃、
  AI 高危操作待确认会弹**应用自绘的置顶通知小窗**（不依赖 Windows 通知开关/AUMID，
  dev 与安装版一致），**点击小窗回到主窗口**；错误/警告类保留到点击或关闭，
  成功/提示类几秒后自动消失。全屏独占应用、Win+D、锁屏等系统场景下小窗仍可能被遮住
- 标题栏左上角两个菜单：**设置**（通用 / 编辑器 / Node 版本 / AI 运行时 / AI 规则 / 服务开机启动）与**帮助**（使用文档 / 报告问题 / 关于 Nexus / 检查更新）；
  其中**报告问题**直接打开 GitHub 的 issue 新建页（不做自己的弹窗——发现问题的人要的是尽快把问题说出来）；
  Node 版本入口在「设置 > Node 版本」（标题栏不再显示 Node 版本号）
- 设置面板固定宽高（左分类 + 右内容，内容区自己滚动）：切换分类时外框不跳，鼠标不必重新找按钮
- **通用**里有数据与日志位置（一键在资源管理器中打开，排障时不用再照文档手敲路径）与「恢复默认布局」
  （只清面板尺寸/折叠状态，保留当前选中的项目与编辑器字号；**不刷新窗口**，已打开的标签页与 AI 会话都不受影响）
- **编辑器**：文本字号 12–20px，影响**代码视图**、**Markdown 预览**（编辑器里的预览、帮助 > 使用文档）
  与**日志面板**；面板里给前两个面各留一块预览。改动立即作用于已打开的标签页——代码视图只重配
  CodeMirror 的字号槽，不重建编辑器，光标位置与撤销记录都保留
- 帮助 > 使用文档：内嵌仓库 README 原文渲染（离线可用），其中的相对链接指向 GitHub 网页
- 全局搜索弹窗、文件/目录二次定位、快捷键（Ctrl+S 保存、Ctrl+F 查找、Ctrl+Z / Ctrl+Shift+Z 撤销重做、Ctrl+W 关闭标签、Esc 关闭面板；Ctrl+R / F5 / Ctrl+Shift+R 在**有未保存改动**时会被拦下并走关窗确认，不做静默刷新）

## 第三方组件

- CFR（[MIT License](src-tauri/resources/cfr-LICENSE.txt)）：Java 字节码反编译，jar 随应用内嵌分发
- 随安装包分发的前端开源组件（React、CodeMirror、pdfjs-dist、docx-preview、DOMPurify 等）的
  许可证汇总见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)；完整传递依赖清单见
  `pnpm-lock.yaml` 与 `src-tauri/Cargo.lock`

以下三项**不随安装包分发**，而是首次使用 AI 面板时按需下载到用户自己的数据目录
（`~/.nexus/runtime/`，可在「设置 > AI 运行时」查看与卸载）。列出它们是因为 Nexus 会
下载并执行这些代码，而不是把它们打进了产物：

- Node.js（MIT）：AI 面板的运行环境。从 nodejs.org / npmmirror 取官方 Windows 压缩包，
  下载后核对官方 `SHASUMS256.txt` 里的 SHA-256 才解压。许可原文随之落在该 Node 目录的 `LICENSE`
- npm（Artistic-2.0）：安装 dsh 用的包管理器，随上面的 Node 压缩包自带。
  许可原文在该 Node 目录的 `node_modules/npm/LICENSE`
- @deepseek-ai/dsh（MIT，Copyright (c) 2026 DeepSeek）：AI 助手引擎，由上面那份 npm 装进
  `~/.nexus/runtime/ai/`。它自带的大量依赖由 npm 解析安装，各自遵循自身许可，
  许可文件在各自的包目录下

## 技术栈

| 层 | 技术 |
|---|---|
| 前端 | React 18, TypeScript（strict）, Tailwind CSS, Zustand, CodeMirror 6 |
| 桌面框架 | Tauri 2 |
| 后端 | Rust（rusqlite / notify / tokio / zstd） |
| 构建 | Vite + pnpm + cargo |

**依赖版本锁定**：`.npmrc` 的 `save-exact=true` 让直接依赖精确落盘，`pnpm-lock.yaml` 入库，
CI 与发布流程一律 `pnpm install --frozen-lockfile`。`package.json` 的 `pnpm.overrides` 是五条
**传递依赖的版本地板**（`package.json` 不支持注释，理由记在这里；前四条由提交 `455a603` 的审计收口引入，
第五条为 `GHSA-68fv-2mgg-jv7q` 引入）：

| 被钉的包 | 区间 | 由谁传递引入 | 区间为什么这样写 |
|---|---|---|---|
| `nanoid` | `>=3.3.18 <7` | 仅 postcss | 下界是引入时的值；`>=` 是开区间，不加上界会把任何新主版本自动拉进来——实测被拉到 6.0.1，而 postcss 自己声明的是 `^3.3.18`（跨两个主版本，没人验过） |
| `postcss` | `>=8.5.23 <9` | tailwindcss / vite / postcss-import / postcss-js / postcss-load-config / postcss-nested，同时也是本仓直接 devDependency | 同上；上界取当前 8.5.28 的下一个主版本 |
| `browserslist` | `>=4.28.7 <5` | autoprefixer、`@babel/helper-compilation-targets`（经 `@vitejs/plugin-react`） | 同上；上界取当前 4.29.0 的下一个主版本 |
| `baseline-browser-mapping` | `>=2.11.0 <3` | 仅 browserslist | 同上；上界取当前 2.11.25 的下一个主版本 |
| `source-map-js` | `>=1.2.2 <2` | postcss（经 vite / autoprefixer）与 tailwindcss 链 | 下界是 `GHSA-68fv-2mgg-jv7q`（source-map-js 的拒绝服务）的修复版本；上界取 1.x 的下一个主版本。它只在构建期解析 source map，不进安装包 |

> 区间只写在 `package.json` 一处（本表是它的说明，不是第二份可执行配置）。改动区间后
> `pnpm install --frozen-lockfile` 会先报 `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`——`pnpm-lock.yaml`
> 的 `overrides:` 段记录的是区间原文，需要 `pnpm install --no-frozen-lockfile` 同步一次。
> 同步会按新区间解析依赖：`455a603` 那次只改了区间字符串（解析版本与 integrity 未变），
> `source-map-js` 这次是真的换了版本（1.2.1 → 1.2.2）。

## 开发环境

### 环境要求
- Node.js 22（与 CI 一致；前端测试依赖其 TypeScript 类型擦除能力）、pnpm 10（版本由 `package.json` 的 `packageManager` 固定）
- Rust stable（Windows 需 MSVC 工具链）
- Java（可选）：仅 `.class` 反编译需要本机 JRE；缺失时自动回退字节码视图

### 常用命令

```bash
pnpm install          # 安装依赖
pnpm dev              # 启动开发模式（tauri dev）
pnpm dev:frontend     # 仅启动前端（vite，端口 1420）
pnpm build            # 前端类型检查 + 构建（tsc && vite build）
pnpm build:app        # 打包应用（tauri build）
```

### 校验

改动后本地跑一遍即可：

```bash
pnpm exec tsc --noEmit                       # 前端类型检查（0 错误，含 vite.config.ts）
pnpm exec vite build                         # 前端产物必须能构建（0 警告是硬门禁）
pnpm test                                    # 前端测试（utils 纯逻辑 + editor store 状态机）
pnpm lint                                    # eslint（0 错误 / ≤6 条存量告警基线）
cd src-tauri && cargo test --lib             # 后端单元测试（用例数见输出）
cd src-tauri && cargo test --lib -- --ignored  # 默认被跳过的本机资源测试（见下）
cd src-tauri && cargo clippy --all-targets   # 后端静态分析（0 警告）
```

> **`--ignored` 那一批会动本机资源**：剪贴板、回收站（真的删文件）、目录联接点、nvm 探测，
> 所以默认不跑、也不进 CI 的测试步骤（CI 只跑 `cargo test --lib -- --ignored --list`，
> 保证它们仍能编译，不实际执行）。改动这几个模块（`commands/fileops.rs`、`commands/node.rs`、
> `core/winenv.rs`）后请在真机上手动跑一次。
>
> 用例数**以命令输出为准**，不要照抄文档里的数字（写死的数字正是它出错的原因）。
> 前端测试只覆盖 `.ts` 模块链（utils / stores / services）——JSX 无法被 Node 的类型擦除处理，
> 组件仍靠真机点检；解析钩子见 `test/ts-hooks.mjs`。
> 测试分布：Rust 侧覆盖 `core/` 与 `commands/` 的纯逻辑与边界（`spawn_guard.rs` 是源码扫描式
> 守卫，`contract.rs` 是 IPC 字段契约）；前端集中在 `utils/` 与 `editor` store。

## 行为约定（容易踩到的几条）

- **关窗有确认**：有未保存的文件或服务配置时，关闭窗口会先确认（保存全部 / 放弃 / 取消）。
- **路径白名单**：文件 API 只能访问已登记项目目录（及各服务/模板工作目录）。项目外的目录需要经「选择目录」原生对话框确认一次；AI 会话的工作目录必须是已登记项目目录。
- **AI 面板是原生子 WebView**：它永远盖在所有网页元素之上（z-index 无效），因此面板网页内的鼠标右键被禁用，弹窗/浮层会主动避开面板区域。
- **AI 面板的外链走系统浏览器**：面板里点外部 http(s) 链接，由系统默认浏览器打开；环回（localhost / 127.0.0.1）链接仍留在应用内。dsh 自带的「侧边栏浏览器」是 sandbox iframe，GitHub 等站点用 `X-Frame-Options: deny` / `frame-ancestors 'none'` 拒绝被嵌，「新标签页」又会被 WebView 默认拒绝，所以 Nexus 统一接管外站链接。
- **环境变量默认遮蔽**：服务编辑面板里 `KEY=VALUE` 的值默认显示为掩码，点「显示值」后可查看与编辑（保存的始终是真实值）。
- **反编译进程受管**：`.class` 反编译用的 JVM 有 256MB 堆上限，并纳入应用级 Job Object（Nexus 退出/被强杀时不残留）。

## 数据与日志位置

| 内容 | 路径 |
|---|---|
| 数据库（项目/服务/模板/工具/布局） | `~/.nexus/nexus.db`（SQLite，WAL） |
| 应用日志 | `~/.nexus/logs/nexus.log`（超过 5MB 轮转为 `nexus.log.1`） |
| 启动致命错误 | `~/.nexus/logs/startup-error.log` |

> 打包版没有控制台，**排查问题请看 `~/.nexus/logs/nexus.log`**；开发期 `RUST_LOG=debug` 可提高日志级别。
> 这两个路径不必照文档手敲：**设置 > 通用 > 数据与日志**里可以直接打开（后端 `get_app_paths` 是这两条
> 路径的唯一来源，认 `NEXUS_DATA_DIR` 覆盖，因此被隔离的实例不会把用户指向真实数据目录）。
> **前端错误也写进同一个文件**（行首带 `[frontend]` 来源标记，出口是 `utils/error.ts` 的 `reportError`）——
> 打包版既没有控制台也没有 devtools，不这样记，故障发生的那一层就一点痕迹都不留。
> 同一个错误 60 秒内超过 5 条会被限流（`[frontend]` 那一行会写明"不再写日志"），限流不是没发生。

## 项目结构

```
nexus/
├── src/                          # 前端
│   ├── components/
│   │   ├── layout/               # 布局、标题栏与两个菜单、项目列表/详情、服务列、模板列、弹窗
│   │   ├── settings/             # 设置面板（左分类右内容：通用 / 编辑器 / Node 版本 / AI 运行时 / AI 规则 / 服务开机启动）
│   │   ├── help/                 # 帮助菜单的弹窗（使用文档 / 关于 Nexus）
│   │   ├── editor/               # 代码视图、标签栏、jar/hex/图片查看器
│   │   ├── file-tree/            # 文件树（懒加载 + jar 虚拟子树）
│   │   ├── terminal/             # 服务日志面板
│   │   ├── ai/                   # 内嵌 dsh 面板
│   │   └── ui/                   # 通用件（Modal/Toast/ErrorBoundary）
│   ├── stores/                   # Zustand 状态（编辑器/日志/运行态/AI/工具/布局/服务动作）
│   ├── services/                 # Tauri invoke 封装（所有 IPC 的唯一入口）
│   ├── hooks/                    # 业务编排 hooks（含工具命令执行）
│   └── utils/                    # 日志格式化、错误归一化、查找、配色等纯函数
├── src-tauri/                    # Rust 后端
│   ├── src/
│   │   ├── commands/             # Tauri 命令（IPC 边界）
│   │   ├── core/                 # 进程、监听、AI 会话、class/jar 解析、反编译、Job Object
│   │   ├── database/             # rusqlite + schema 增量迁移
│   │   ├── contract.rs           # IPC 字段命名契约测试（响应 snake_case / 请求 camelCase）
│   │   └── logger.rs             # 控制台 + 文件双写日志
│   ├── boot-core/                # 开机启动共享核心（无 Tauri：manifest/health/runner）
│   ├── boot-runner/              # Windows 独立启动器（依赖 boot-core）
│   ├── linux/                    # Linux 服务端：nexusctl + nexus-boot-runner
│   └── Cargo.toml                # workspace 根（GUI + 三个 crate）
├── packaging/linux/              # Linux 安装脚本、示例配置、使用说明
├── scripts/package-linux.sh      # Linux 服务端 tar.gz 打包脚本
├── tailwind.config.js
├── vite.config.ts
└── package.json
```

## 许可证

MIT
