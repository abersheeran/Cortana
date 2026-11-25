# Cortana 桌面应用

Cortana 的 macOS 桌面端。使用现有的 `~/.cortana/config.toml` 即可启动，也可以和正在运行的 Telegram bot 共用配置及数据目录。

## 开发与安装

从源码启动需要 macOS、Node.js 24 LTS 或更新版本，以及仓库要求的 Rust 工具链。在仓库根目录运行：

```sh
cd desktop
npm install
npm start
```

`npm start` 将 Rust 后端构建到仓库的 `target/desktop/release/cortana`，再构建并启动 Electron。

构建后端后，运行 `npm run package`。在 Finder 中打开生成的 `release/mac-*/Cortana.app`（Intel 上是 `release/mac/Cortana.app`），也可以先把它移到「应用程序」。这个应用包使用适合本机使用的临时签名（ad hoc）。它使用内置的 `Contents/Resources/bin/cortana`，从登录 shell 补全环境，并默认读取 `~/.cortana/config.toml`。需要打包其他已构建的后端时，通过 `CORTANA_BIN` 指定它的可执行文件路径。

关闭窗口后，桌面对话发起的任务仍会执行。点击 Dock 图标回到窗口，用 ⌘Q 退出应用及后端。

## 后端与配置

桌面端启动 `cortana desktop`，通过 [stdio 协议](PROTOCOL.md) 与后端通信。它优先使用 `CORTANA_BIN`，打包版默认使用 `Cortana.app/Contents/Resources/bin/cortana`，开发版默认使用仓库里的 `target/desktop/release/cortana`。设置 `CORTANA_CONFIG` 可以指定 TOML 配置，否则后端使用 `~/.cortana/config.toml`。配置示例和 MCP 命令见 [cortana README](../crates/cortana/README.md)。

从 Finder 或 Dock 启动时，桌面端会从登录 shell 补全后端的 PATH、代理等环境。shell 未能在约 5 秒内完成时，使用桌面端原有的环境。

桌面版可以与 `cortana telegram` 同时使用同一个配置和数据目录。两端共用记忆、任务和原始记录，各自处理本会话的工作。桌面应用从不连接 Telegram。「设置」显示 Telegram 是否配置及本机机器人进程的 PID。

- 后端日志在 `~/Library/Logs/Cortana/backend.log`，「设置」可查看最近的输出。
- 外观、通知、全局快捷键、侧边栏与窗口位置保存在 `~/Library/Application Support/Cortana/preferences.json`。
- 「记忆」可在应用内阅读及搜索 `memory/` 下的 Markdown 和文本笔记。每份笔记最多 512 KiB。
- 等待作答的请求在输入框上方的待确认托盘中显示完整卡片，对话里留有一行提示。托盘可独立滚动。请求结束后，托盘移除该卡片，对话里显示最终内容与处理状态。

## 快捷键

| 按键 | 操作 |
| --- | --- |
| ⌘1 至 ⌘7 | 依次打开对话、任务、Claude Code、记忆、记录、MCP、设置 |
| ⌘. | 停止当前对话 |
| Esc | 关闭命令菜单或确认框 |
| Return / ⇧Return | 发送消息 / 换行 |
| ⌃⌥空格 | 显示或隐藏 Cortana，可在「设置」关闭 |

## 离线验证

```sh
npm ci
npm run typecheck
npm test
npm run build
npm run e2e
```

`npm run e2e` 使用 `e2e/fake-backend.mjs`，截图写入 `test-results/screenshots/light/` 和 `test-results/screenshots/dark/`。验证真实后端时，在仓库根目录运行：

```sh
CARGO_TARGET_DIR=target/desktop cargo build --release -p cortana
cd desktop
npm run test:real
npm run e2e:real
npm run package
npm run e2e:package
```

真实后端测试用临时配置、数据、HOME 和本机随机端口上的模拟模型。`test:real` 直接从 Node 驱动后端。`e2e:real` 通过隐藏的 Electron 窗口测试实际交互，截图写入 `test-results/real/light/` 和 `test-results/real/dark/`。缺少 release 后端时，这两项会提示构建命令并跳过。`e2e:package` 从打包应用启动内置后端。Electron 测试需要能连接 macOS 窗口服务器。
