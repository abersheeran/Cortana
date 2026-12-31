# Cortana 桌面应用

Cortana 的 Windows 和 macOS 桌面端。按 Ctrl + ,（Mac 使用 ⌘,）打开「设置」，可按中文名称或配置键查找和编辑设置。

## Windows

在 Windows x64 上运行 `release\win-unpacked\Cortana.exe`，保留整个目录。首次打开时填写「主模型名称」「接口地址」「API 密钥」，使用服务商提供的基础地址，例如 `https://api.openai.com/v1`。点击「保存更改」和「重启后端」，再按 Ctrl + 1 返回对话。首次保存默认采用本机当前 UTC 偏移，可在「对话与记忆」中更改。

- 默认配置为 `%USERPROFILE%\.cortana\config.toml`。设置 HOME 后改用该主目录，CORTANA_CONFIG 可指定配置文件。密钥写入本机配置，应用读取设置时隐藏密钥。不要分享配置文件。
- 在「设置 → Shell」中启用命令执行，选择 PowerShell 版本，保存并重启后端。自动模式优先使用 PowerShell 7，未安装时使用 Windows PowerShell 5.1。指定版本后若找不到该版本，执行时会提示错误。
- 默认每次询问，按完整命令匹配允许和询问规则。临时授权仅对同一话题、目录和完整命令生效。Ctrl + K 打开菜单，Ctrl + S 保存设置，Ctrl + Alt + 空格显示或隐藏窗口。
- 从源码构建需要 Node.js 24、Rust 1.100+ MSVC、Visual Studio C++ 工具、Windows SDK 和 CMake。下面的命令从仓库根目录运行。已构建后端时可以将 CORTANA_BIN 指向该 exe。

```powershell
$env:AWS_LC_SYS_PREBUILT_NASM = '1'
cargo test --release -p cortana --test windows
Set-Location desktop
npm ci
npm run package:win
$env:CORTANA_RELEASE_BIN = (Resolve-Path '..\target\desktop\release\cortana.exe').Path
npm run test:real
npm run e2e:package
```

## DeepSeek Harness

在「设置 → Code Agent → DeepSeek Harness」启用本机 DSH。需要支持 ACP 会话续接的 `dsh` 命令。也可以把启动命令设为 Node 可执行文件的完整路径，把已安装的 `@deepseek-ai/dsh/lib/bin.js` 完整路径填到参数第一行。Cortana 会追加 `--profile acp`，请勿重复填写。模型与登录由 Harness 管理。保存并重启后端后，说「用 DSH 检查这个项目」即可指定代理。要继续原来的工作，可在会话列表中复制续接提示。

## macOS

首次使用时，选择「编辑设置」并填写主模型，即可在应用内创建配置。

### 开发与安装

从源码启动需要 macOS、Node.js 24 LTS 或更新版本，以及仓库要求的 Rust 工具链。在仓库根目录运行：

```sh
cd desktop
npm install
npm start
```

`npm start` 将 Rust 后端构建到仓库的 `target/desktop/release/cortana`，再构建并启动 Electron。

首次打包前运行 `npm run setup-signing`，在登录钥匙串创建并信任 10 年期的 `Cortana Local Signing` 证书。再次执行时会复用该证书。打包优先使用它，其次使用钥匙串中唯一有效的 `Developer ID Application` 证书。已有签名证书时，也可以运行 `CORTANA_SIGN_IDENTITY="<证书名或 SHA-1>" npm run package` 指定身份。CI 可以通过 `CSC_LINK` 和 `CSC_KEY_PASSWORD` 提供已有的 `.p12`。

运行 `npm run package` 构建后端和桌面端并安装到固定位置 `release/mac-arm64/Cortana.app`（Intel 为 `release/mac/Cortana.app`）。首次安装后从访达打开这里的应用。应用和内置后端使用同一持久签名身份，以便更新时沿用 macOS 系统授权。Apple 建议使用由 Apple 签发的签名身份，以可靠保留本地网络权限。[Apple 本地网络隐私说明](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy)

### 本地更新

以后仍运行 `npm run package`。打包期间原版继续运行。签名验证通过后，如果本仓库正式版或 `test-results` 下的预览版正在托管默认的 `~/.cortana`，会自动正常退出并从固定位置启动新版。打包前请先保存编辑中的内容，重启会关闭窗口、清除未发送的草稿并短暂中断通道。应用未运行时只安装。其他位置的副本不参与自动更新。

更新会核对应用和后端的签名要求。构建或签名失败时保留原版。切换后检查界面、后端和之前持有的通道锁，启动失败会自动恢复并重新打开原版。上一版存放在命令打印的 `Cortana.previous`，回退只替换应用，保留当前用户数据。指定不同的 `CORTANA_PACKAGE_OUT` 只生成独立测试包，临时 ad-hoc 签名也应使用独立目录。

打包版从登录 shell 补全环境，默认读取 `~/.cortana/config.toml`。需要打包其他已构建的后端时，通过 `CORTANA_BIN` 指定其可执行文件路径。

关闭窗口后，启用的通道和它们发起的任务会继续运行。点击 Dock 图标回到窗口。打包版可在「设置」开启「登录时启动（在后台）」，登录 macOS 后启动 Cortana 并保持窗口隐藏。

⌘Q 会退出应用及托管的后端。有通道正在运行、连接或进行网络重试时，默认先确认，可以在确认框勾选「不再提示」，也可以在「设置」调整「退出时确认」。系统关机或注销时直接进入关闭流程。退出时会先等待后端完成通道收尾。

## Mac 系统权限

按 ⌘, 选择「系统权限」，或者点击受阻回复下方的「检查与授权」。按需申请辅助功能和录屏权限。没有系统提示时点「打开设置」，在「隐私与安全」中开启对应开关。macOS 27 起，辅助功能这一项也可能显示为「设备控制与数据访问」（Device Control and Data Access）。

通过 Homebrew 安装的是命令行版 Peekaboo。由 Cortana 启动时，macOS 可能把后台进程的权限请求归到 Cortana 名下。即使列表里已有 `peekaboo`，也请检查 Cortana 的开关。

点「打开设置」，从屏幕边缘的小浮窗或引导中把 Cortana 图标拖入对应的系统权限列表，打开开关并按 macOS 提示确认。两项权限分别设置，已有 Cortana 时直接开启即可。返回主窗口时浮窗自动收起。若系统不接受拖放，展开「列表里找不到应用？」可在访达中定位当前 Cortana.app，也可以复制路径，在系统权限列表下点「＋」，按 ⇧⌘G 后粘贴路径。

「后台可用」只统计当前 Peekaboo 后台进程实际可用的权限。如果 Cortana 已开启而后台仍未生效，请检查启动该进程的应用，并在没有其他任务使用它时重启 Peekaboo 后台进程。使用独立 Bridge 时，请为运行它的应用授权。

返回 Cortana 后会自动检查。若系统要求退出并重新打开，先保存手头的工作，再按提示操作。回到原消息后可以回复「继续」。授权本身不会重试任务。

## 后端与配置

「通用」中的桌面偏好即时生效。其他分组可调整角色、时区、记忆整理、数据目录、步数、模型服务、上下文预算与压缩、文件与 Shell 权限、Code Agent 以及 MCP 服务器。模型的附加参数支持文本、数字、布尔值和 JSON 对象或数组。命令行参数按行传入。API 密钥、环境变量值、请求头值和可能含凭据的整组参数保存后不回显，未修改的项会原样保留。

在「设置 → Code Agent」选择新编程会话的默认代理，点击「编码代理」中的 Claude Code、Codex 或 DeepSeek Harness 可启用、修改启动命令、参数与审批方式。命令留空时使用 PATH 中的 `claude`、`codex` 或 `dsh`。也可搜索代理名称或 `codex.approval` 等字段直达设置。停用并移除配置会在保存时删除该代理的配置段，保存前可恢复。保存后重启后端生效，「通用 → Cortana 后端」显示当前启用的代理和默认项。

默认选择写入 `[code_agent]` 的 `default`，可选 `"claude_code"`、`"codex"` 或 `"dsh"`。选择自动会清除该字段，优先使用 Claude Code。首选代理未启用时自动使用其他已启用的代理，并保留首选项。已有会话由原代理续接。新任务可以点名代理，点名的代理被停用、命令不存在或未登录时，Cortana 会说明原因。

按 ⌘S 或点「保存更改」一次保存多个分组，准备好后点「重启后端」应用。重启会中断当前回复和通道。更改数据目录不会迁移旧目录的内容。如果文件已在别处修改，应用会保留当前草稿并提示重新载入。

桌面端使用 [Desktop Protocol v4](PROTOCOL.md) 与 `cortana desktop` 通信。它优先使用 `CORTANA_BIN`，打包版默认使用 `Cortana.app/Contents/Resources/bin/cortana`，开发版默认使用仓库里的 `target/desktop/release/cortana`。设置 `CORTANA_CONFIG` 可以指定 TOML 配置，否则后端使用 `~/.cortana/config.toml`。配置示例和 MCP 命令见 [cortana README](../crates/cortana/README.md)。

从 Finder 或 Dock 启动时，桌面端会从登录 shell 补全后端的 PATH、代理等环境。shell 未能在约 5 秒内完成时，使用桌面端原有的环境。

后端启动失败或意外退出后，桌面端从 1 秒开始退避重启，最长等 60 秒。连续连接 5 分钟后恢复初始间隔。「设置」显示下次重试的倒计时，「重启后端」可以立即重启。

## 通道

从「设置」选择「Telegram 与飞书」，也可以直接搜索某个通道字段。通道独立保存并即时应用。飞书可按组设置轮询与归档、自动代答、附件和文档缓存。更换 Telegram token 时验证 bot 身份，保存飞书设置时检查本机 lark-cli 登录。

桌面对话始终开启，`cortana chat` 可在终端单独运行。在「通道」页可以配置并启停 Telegram，查看运行状态、允许的用户数量、代理状态和诊断。保存会修改配置文件中的通道设置。已保存的 token 以「已设置」表示，编辑框留空时保留原有 token。使用外部编辑器修改 Telegram 配置后，可在通道页点击「应用」。

桌面应用和 `cortana telegram` 可以共用配置和数据目录，同一时间由一个进程接收 bot 的消息。如果命令行 bot 已在运行，通道页会显示它的 PID。可在启动该 bot 的终端按 Ctrl-C。命令行 bot 停止后，已启用 Telegram 的桌面后端会自动接管。桌面对话和 Telegram 对话分别接收各自的审批和任务结果。

- 后端日志在 `~/Library/Logs/Cortana/backend.log`，「设置」可查看最近的输出。
- 外观、通知、快捷键、登录时启动、退出确认与窗口位置保存在 `~/Library/Application Support/Cortana/preferences.json`。
- 「记忆」可在应用内阅读及搜索 `memory/` 下的 Markdown 和文本笔记。每份笔记最多 512 KiB。
- 等待作答的请求与正在处理的回复、排队消息、运行中的后台任务和记忆整理状态一起显示在对话右侧的活动栏（空闲时自动隐藏，窄窗口下可按需展开，有待确认请求时自动弹出）。对话里留有一行提示；请求结束后，对话里留下处理状态，可展开查看最终内容。

## 外观与辅助功能

浅色和深色外观可在「设置」中切换，也可跟随系统。两种外观都保留 Cortana 的扁平标识，采用纸白或深松石灰背景，主操作、选中项和用户消息以青玉绿点缀。窗口顶部和边栏透出系统材质。应用内的浮动控件用 CSS 和 SVG 对下方内容进行模糊和边缘折射，正文保持清晰。开启系统的「减少透明度」或「增强对比度」会使用不透明背景。「减少动态效果」会停用标识动画、按钮回弹和分段选择滑动。

在具备 macOS 26 或更新版 SDK 和 Node 头文件的 Mac 上，`npm run build` 会用 `xcrun` 构建本地 Node-API 模块。macOS 26 及以上版本通过该模块把 AppKit 的 `NSGlassEffectView` 放在 Electron 内容视图后方。缺少构建条件、运行系统版本较低或模块不可用时，应用使用系统侧栏材质。

空白对话的输入栏位于中央，发送第一条消息后移至底部。添加附件或按 Shift+Enter 换行后，文字区自动加宽，附件、命令和发送键排列在文字区下方。

## 对话与记录

点消息时间旁的回复箭头，可以直接接着那条消息说，包括自己的消息、Cortana 的中途回复和某一次后台任务结果。输入栏会显示作者和原文摘录。再选一条可更换对象，点击关闭或在输入框按 Esc 可取消，已写的文字和附件都会保留。发送后点击引用可回到原消息，重载后仍有效。

只有已保存的对话消息可以回复。系统通知、审批卡片和仍在生成的回复不显示回复箭头。需要执行应用命令时先取消回复。附件说明继续按普通消息处理。

Cortana 自动延续上下文，并行处理不同事项。消息、进度、任务结果与待确认提示都进入同一条时间线。宽窗左侧可切换功能，点击最近任务结果可定位原消息。启用任一编码代理后侧栏会显示「Code Agent」。MCP 启用后也会出现在侧栏。窄窗或分栏预览时侧栏自动收起，左上角菜单或 ⌘K 仍可打开全部功能。最小窗口为 480 × 540。切换页面会保留阅读位置、未发出的对话文字和附件，退出应用或重载窗口不会保存草稿。

点击活动栏中的任务可定位到这一项，有待确认请求时还能跳回相应的审批卡片。「任务」可以按说明、编号、来源搜索，也可筛选需关注、进行中和已安排的任务。点击「新任务」可选择定时提醒、每日安排或后台任务，在对话中补充内容后发送。活动栏中的「停止」、⌘. 和输入 `/stop` 会停止当前桌面对话进行中与排队的全部回复。「Code Agent」汇总各代理的会话，可按代理筛选，搜索标题、目录、代理名或会话 ID，并复制对应的继续命令或定位工作目录。

「记录」按桌面、终端、Telegram 会话、任务和记忆整理显示。可以切换来源、搜索并跳转到命中位置，或用「显示事件」检查执行记录。「MCP」汇总当前对话已加载的工具，可查看服务器、运行提示词和撤销已保存的授权。服务器较多时可以按名称或描述查找。

## 快捷键

| 按键 | 操作 |
| --- | --- |
| ⌘K | 打开或关闭功能菜单 |
| `⌘\` | 在宽窗口中收起或展开侧栏 |
| ⌘F | 在对话或记录页聚焦记录搜索框 |
| ⌘1 至 ⌘8 | 依次打开对话、任务、Code Agent、记忆、记录、MCP、通道、设置 |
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

macOS 的窗口透明度须在创建 `BrowserWindow` 时声明。隐藏窗口的 `capturePage` 只能检查 Chromium 画面，无法检查系统合成后的玻璃层。改动窗口材质时，在可见的独立测试窗口中分别检查浅色和深色外观。窗口宽度至少为 1080 像素，展开侧栏，连续用 ⌘K 和 Esc 开关菜单六次，再从「Code Agent」切到「记忆」。不移动窗口或强制刷新，确认侧栏上没有菜单图标、短标题右侧没有旧字样，再收放侧栏并缩放窗口复查。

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
| `CORTANA_BACKEND_BIN` | 为后端测试指定已有的本地可执行文件，优先于 `CORTANA_RELEASE_BIN` | 未设置 |
| `CORTANA_RELEASE_BIN` | `test:real` 和 `e2e:real` 使用的后端 | 仓库的 `target/desktop/release/cortana` |
| `CORTANA_PACKAGE_OUT` | `npm run package` 的输出目录 | `desktop/release/` |
| `CORTANA_PACKAGE_APP` | `e2e:package` 测试的 `.app` | `desktop/release/mac-arm64/Cortana.app`（Intel 上为 `desktop/release/mac/Cortana.app`） |

真实后端测试使用临时配置、数据和 HOME，通过 loopback 上的模拟模型和 Bot API 收发消息。`test:real` 直接从 Node 驱动后端，`e2e:real` 和 `e2e:package` 使用隐藏的 Electron 窗口。真实测试的截图跟随临时测试目录一起清理。缺少 release 后端时，`test:real` 和 `e2e:real` 会提示构建命令并跳过。

Electron 测试需要访问 macOS 窗口服务器。Telegram 真实后端用例需要没有其他 `cortana telegram` 进程的隔离环境，以便测试租约交接和自动接管。用例只关闭它自己启动的子进程。
