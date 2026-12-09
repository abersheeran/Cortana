# Cortana 桌面应用

Cortana 的 macOS 桌面端。应用使用现有的 `~/.cortana/config.toml` 启动，可以在「通道」页管理 Telegram。

## 开发与安装

从源码启动需要 macOS、Node.js 24 LTS 或更新版本，以及仓库要求的 Rust 工具链。在仓库根目录运行：

```sh
cd desktop
npm install
npm start
```

`npm start` 将 Rust 后端构建到仓库的 `target/desktop/release/cortana`，再构建并启动 Electron。

首次打包前运行 `npm run setup-signing`，在登录钥匙串创建并信任 10 年期的 `Cortana Local Signing` 证书。再次执行时会复用该证书。打包优先使用它，其次使用钥匙串中唯一有效的 `Developer ID Application` 证书。已有签名证书时，也可以运行 `CORTANA_SIGN_IDENTITY="<证书名或 SHA-1>" npm run package` 指定身份。CI 可以通过 `CSC_LINK` 和 `CSC_KEY_PASSWORD` 提供已有的 `.p12`。

构建后端后，运行 `npm run package`。在 Finder 中打开生成的 `release/mac-*/Cortana.app`（Intel 上是 `release/mac/Cortana.app`），也可以先把它移到「应用程序」。应用和内置的 `Contents/Resources/bin/cortana` 使用同一持久签名身份，以便更新时沿用 macOS 系统授权。首次从旧版 ad-hoc 签名切换时，请在「系统设置」重新授权一次。也可以先运行 `tccutil reset All dev.abersheeran.cortana` 清除 Cortana 之前的 TCC 授权记录，再重新授权。Apple 建议使用由 Apple 签发的签名身份，以可靠保留本地网络权限。[Apple 本地网络隐私说明](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy)

打包版从登录 shell 补全环境，默认读取 `~/.cortana/config.toml`。需要打包其他已构建的后端时，通过 `CORTANA_BIN` 指定其可执行文件路径。

关闭窗口后，启用的通道和它们发起的任务会继续运行。点击 Dock 图标回到窗口。打包版可在「设置」开启「登录时启动（在后台）」，登录 macOS 后启动 Cortana 并保持窗口隐藏。

⌘Q 会退出应用及托管的后端。有通道正在运行、连接或进行网络重试时，默认先确认，可以在确认框勾选「不再提示」，也可以在「设置」调整「退出时确认」。系统关机或注销时直接进入关闭流程。退出时会先等待后端完成通道收尾。

## 后端与配置

桌面端使用 [Desktop Protocol v4](PROTOCOL.md) 与 `cortana desktop` 通信。它优先使用 `CORTANA_BIN`，打包版默认使用 `Cortana.app/Contents/Resources/bin/cortana`，开发版默认使用仓库里的 `target/desktop/release/cortana`。设置 `CORTANA_CONFIG` 可以指定 TOML 配置，否则后端使用 `~/.cortana/config.toml`。配置示例和 MCP 命令见 [cortana README](../crates/cortana/README.md)。

从 Finder 或 Dock 启动时，桌面端会从登录 shell 补全后端的 PATH、代理等环境。shell 未能在约 5 秒内完成时，使用桌面端原有的环境。

后端启动失败或意外退出后，桌面端从 1 秒开始退避重启，最长等 60 秒。连续连接 5 分钟后恢复初始间隔。「设置」显示下次重试的倒计时，「重启后端」可以立即重启。

## 通道

桌面对话始终开启，`cortana chat` 可在终端单独运行。在「通道」页可以配置并启停 Telegram，查看运行状态、允许的用户数量、代理状态和诊断。保存会修改配置文件中的通道设置。已保存的 token 以「已设置」表示，编辑框留空时保留原有 token。使用外部编辑器修改 Telegram 配置后，可在通道页点击「应用」。

桌面应用和 `cortana telegram` 可以共用配置和数据目录，同一时间由一个进程接收 bot 的消息。如果命令行 bot 已在运行，通道页会显示它的 PID。可在启动该 bot 的终端按 Ctrl-C。命令行 bot 停止后，已启用 Telegram 的桌面后端会自动接管。桌面对话和 Telegram 对话分别接收各自的审批和任务结果。

- 后端日志在 `~/Library/Logs/Cortana/backend.log`，「设置」可查看最近的输出。
- 外观、通知、快捷键、登录时启动、退出确认与窗口位置保存在 `~/Library/Application Support/Cortana/preferences.json`。
- 「记忆」可在应用内阅读及搜索 `memory/` 下的 Markdown 和文本笔记。每份笔记最多 512 KiB。
- 等待作答的请求与正在处理的回复、排队消息、运行中的后台任务和记忆整理状态一起显示在对话右侧的活动栏（空闲时自动隐藏，窄窗口下可按需展开，有待确认请求时自动弹出）。对话里留有一行提示；请求结束后，对话里留下处理状态，可展开查看最终内容。

## 对话与记录

主界面默认只展示纯粹的对话。Cortana 自动延续对话上下文，并行回复不同话题。文本、思考、工具进度、任务结果与待确认提示都进入同一条时间线。右侧活动栏的「停止」、⌘. 和输入 `/stop` 会停止当前桌面对话进行中与排队的全部回复。点击左上角功能菜单（或按 ⌘K）可打开任务、Claude Code、记忆、记录、MCP、通道与设置，浅色与深色外观均可在「设置」切换。

「记录」按桌面、终端、Telegram 会话、任务和记忆整理显示。可以切换来源、搜索并跳转到命中位置，或用「显示事件」检查执行记录。「MCP」汇总当前对话已加载的工具，也可以查看服务器、运行提示词和撤销已保存的授权。

## 快捷键

| 按键 | 操作 |
| --- | --- |
| ⌘K | 打开或关闭功能菜单 |
| ⌘1 至 ⌘8 | 依次打开对话、任务、Claude Code、记忆、记录、MCP、通道、设置 |
| ⌘, | 打开设置 |
| ⌘. | 停止正在进行和排队的回复 |
| Esc | 关闭确认框、命令菜单、功能菜单，或在二级视图中返回对话 |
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

`npm run e2e` 使用 `e2e/fake-backend.mjs`，截图按主题和窗口尺寸写入 Playwright 输出目录。可以用 `npm run e2e -- --output /tmp/cortana-e2e` 指定临时目录。

签名集成测试在 macOS 上使用独立临时钥匙串。真实后端测试需要支持协议 v4 的可执行文件。以下命令从仓库根目录开始，在独立目录构建和打包。离线验证或 CI 没有证书时，可显式指定 `CORTANA_SIGN_IDENTITY=-` 使用 ad-hoc 签名。

```sh
(
  set -e
  cortana_test_root=$(mktemp -d)
  trap 'rm -rf "$cortana_test_root"' EXIT
  CARGO_TARGET_DIR="$cortana_test_root/target" cargo build --release -p cortana
  cd desktop
  export CORTANA_RELEASE_BIN="$cortana_test_root/target/release/cortana"
  npm run test:real
  npm run e2e:real -- --output "$cortana_test_root/e2e-real"
  CORTANA_SIGN_IDENTITY=- CORTANA_BIN="$CORTANA_RELEASE_BIN" \
    CORTANA_PACKAGE_OUT="$cortana_test_root/release" npm run package
  cortana_bundle_dir=mac
  if [ "$(uname -m)" = arm64 ]; then cortana_bundle_dir=mac-arm64; fi
  CORTANA_PACKAGE_APP="$cortana_test_root/release/$cortana_bundle_dir/Cortana.app" \
    npm run e2e:package -- --output "$cortana_test_root/e2e-package"
)
```

| 环境变量 | 用途 | 默认路径 |
| --- | --- | --- |
| `CORTANA_RELEASE_BIN` | `test:real` 和 `e2e:real` 使用的后端 | 仓库的 `target/desktop/release/cortana` |
| `CORTANA_PACKAGE_OUT` | `npm run package` 的输出目录 | `desktop/release/` |
| `CORTANA_PACKAGE_APP` | `e2e:package` 测试的 `.app` | `desktop/release/mac-arm64/Cortana.app`（Intel 上为 `desktop/release/mac/Cortana.app`） |

真实后端测试使用临时配置、数据和 HOME，通过 loopback 上的模拟模型和 Bot API 收发消息。`test:real` 直接从 Node 驱动后端，`e2e:real` 和 `e2e:package` 使用隐藏的 Electron 窗口。真实测试的截图跟随临时测试目录一起清理。缺少 release 后端时，`test:real` 和 `e2e:real` 会提示构建命令并跳过。

Electron 测试需要访问 macOS 窗口服务器。Telegram 真实后端用例需要没有其他 `cortana telegram` 进程的隔离环境，以便测试租约交接和自动接管。用例只关闭它自己启动的子进程。
