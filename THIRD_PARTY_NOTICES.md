# 第三方组件声明（Third-Party Notices）

Nexus 的发行包包含下列开源组件。许可证文本请见各组件包内附带的 LICENSE 文件，或通过
`node_modules/<包名>/LICENSE*`（前端）与 `Cargo.lock` 对应 crate 仓库（Rust）查看。
本文件按 `package.json` 的直接依赖生成（版本与许可证取自本地 `node_modules` 的
`package.json`），**完整传递依赖清单**见 `pnpm-lock.yaml` 与 `src-tauri/Cargo.lock`。

## 随应用分发的前端组件

| 组件 | 版本 | 许可证 |
|---|---|---|
| react / react-dom | 18.3.1 | MIT |
| zustand | 5.0.14 | MIT |
| sonner | 1.7.4 | MIT |
| marked | 18.0.13 | MIT |
| pdfjs-dist | 4.10.38 | Apache-2.0 |
| docx-preview | 0.4.1 | Apache-2.0 |
| dompurify | 3.5.0 | MPL-2.0 OR Apache-2.0 |
| @tanstack/react-virtual | 3.14.5 | MIT |
| @dnd-kit/core / sortable / utilities | 6.3.1 / 10.0.0 / 3.2.2 | MIT |
| @tauri-apps/api | 2.11.1 | Apache-2.0 OR MIT |
| @tauri-apps/plugin-dialog / plugin-shell | 2.7.1 / 2.3.5 | MIT OR Apache-2.0 |
| CodeMirror 6 系列（@codemirror/*、@lezer/common） | 见 package.json | MIT |
| @replit/codemirror-indentation-markers | 6.5.3 | MIT |

## 随应用分发的第三方资源

| 组件 | 许可证 | 说明 |
|---|---|---|
| CFR 0.152 | MIT | Java 字节码反编译，`src-tauri/resources/cfr-0.152.jar`；许可证原文见 `src-tauri/resources/cfr-LICENSE.txt` |

## Rust 依赖

Rust 侧直接/传递依赖的许可证见 `src-tauri/Cargo.lock` 各 crate 的 `Cargo.toml`；
`cargo about` / `cargo license` 可生成本地完整清单。本项目自身以 MIT 许可发布（见 `LICENSE`）。
