# Shared background browsing

A subagent starts with an isolated browser by default. Use `browser_mode = "shared"` only when the task needs an existing login. Shared calls require a local `--shared-background` server with `sites = true`. A shared subagent stops if that server is unavailable. The main conversation can still use a separately configured Playwright `--extension` server.

| Session | How to select it | What the owner sees |
| --- | --- | --- |
| Dedicated Windows profile | Omit `profile` or choose `"dedicated"` | A hidden page in a separate sign-in profile |
| Daily Chrome on Windows | Explicitly request daily Chrome and choose `"chrome"` | A new inactive tab grouped by task in the authorized window |
| Pinned Chromium session | Configure an authorized loopback endpoint in place of the dedicated profile | A hidden page with site scripts disabled |

## Set up the Windows server

Build the backend from the repository root with `cargo build --locked -p cortana`. Use PowerShell 7, Node.js 24 and a trusted Chrome for Testing executable. The following example assumes a private checkout at `C:\src\Cortana` and a separate browser binary at `C:\Tools\chrome-win64\chrome.exe`. Adjust the paths to your installation. Keep the new data directory outside the checkout, under your own Windows profile.

```powershell
Set-Location .\tools\browser-mcp
npm ci
npm run build
$profileDir = Join-Path $env:LOCALAPPDATA 'Cortana-Shared-Profile'
$chrome = 'C:\Tools\chrome-win64\chrome.exe'
node .\dist\login.js --init $profileDir
```

Initialization only creates a fresh directory. It refuses an existing path. Never point it at a normal browser profile or copy a cookie database. For the dedicated session, run `node .\dist\login.js --login $profileDir $chrome` yourself, sign in in the new window, and close it normally. Sites that only issue session cookies may require another sign-in. You can skip this interactive step when using daily Chrome exclusively.

Add the server to Cortana's configuration and restart its backend. Use the same dedicated directory and executable that you used above. The Windows server needs both settings even when you plan to use the Chrome extension.

```toml
[mcp.servers.web]
command = "node"
args = ['C:\src\Cortana\tools\browser-mcp\dist\cli.js', '--shared-background']
sites = true
description = "Background browsing. Use the dedicated profile by default. Use profile=chrome only when I explicitly request daily Chrome."

[mcp.servers.web.env]
CORTANA_SHARED_PROFILE_DIR = '${LOCALAPPDATA}\Cortana-Shared-Profile'
PLAYWRIGHT_MCP_EXECUTABLE_PATH = 'C:\Tools\chrome-win64\chrome.exe'
```

The dedicated browser runs headlessly when the sign-in window is closed. While that window is open, hidden pages can reuse the session with site scripts disabled. The MCP server never opens a sign-in window. If a profile is busy or a browser cannot confirm that a target is hidden, the task stops.

For an existing, explicitly authorized local Chromium instance, set `CORTANA_SHARED_CDP_WS` to its loopback browser WebSocket in the server environment and omit `CORTANA_SHARED_PROFILE_DIR`. Keep that address private. This optional route requires hidden-target support and allows static browsing only. Daily Chrome uses the extension below and needs no debugging port.

## Connect daily Chrome

Build the unpacked extension and its Windows native messaging host in a private location. The host directory must be named `chrome-bridge` and sit beside `browser-mcp`. The build uses the Windows .NET Framework compiler and copies `dist/dom.js` and `dist/protect.js` into the extension. It requires a new destination and leaves Chrome settings unchanged.

```powershell
$bridge = Join-Path (Split-Path $PWD.Path -Parent) 'chrome-bridge'
.\chrome\Build-DailyChrome.ps1 -Destination $bridge
```

1. Register the full path of `chrome-bridge\host.json` as the default string value of `HKCU\Software\Google\Chrome\NativeMessagingHosts\local.cortana.browser`. The native host accepts only the extension ID in the generated manifest. The directory holds a local connection file while Chrome is connected. Keep it private and out of version control.
2. In `chrome://extensions`, enable Developer mode and load the unpacked `chrome-bridge\extension` directory. Chrome may show a debugging banner while a task is attached.
3. Click **允许此窗口** in the extension on the desired normal window. The badge shows **ON**. Chrome remembers the opt-in for this profile and restores a connection on startup, extension reload or creation of the first normal window. If several windows are available, the focused normal window has priority. Closing the authorized window releases the connection. Startup never creates a tab, selects one or resumes a previous task.
4. Ask Cortana to use daily Chrome for a task. For example, ask it to read the title of a public repository, name the group **Review PRs**, and make no changes.

To uninstall, disconnect in the popup, remove the extension in Chrome, and unregister the host only if its value still points to your installation. The extension is distributed as source. Loading it requires a manual installation.

## Share one existing Chrome tab

Use version 1.6 of the extension with its matching backend and browser MCP. After updating, restart the backend and reload the unpacked extension. In the connected window, open the extension on the exact HTTP(S) tab to share. To change modes, revoke the previous grant first.

| Popup choice | When to use it | Approval boundary |
| --- | --- | --- |
| **持续只读** | Inspect the current document without reloading it. | Snapshots only. |
| **直接操作原页 · 不刷新** | Work in an already loaded chat app with a draft, WebSocket, worker, embedded frames or a leave-page listener. | Each click and edit needs its own decision, even with global bypass. |
| **受保护刷新后操作** | Use per-request network controls. Save unsaved work first. | A protected GET reloads an unprotected document. Each Fetch or XHR write needs its own decision. A page with child frames or a leave-page listener cannot be reloaded this way. |

For Telegram Web, select **直接操作原页 · 不刷新**, then tell Cortana which site and conversation to use. Direct mode leaves the page's own networking alone. Its approval covers one UI action and the effects it triggers. It cannot identify individual encrypted messages or intercept the site's independent background traffic. Only use it with a site you trust. Cortana separately asks to fill a draft, which may sync or trigger typing notifications, and to click Send. Check the recipient and draft before approving. A new decision is required after a refusal. If the outcome is uncertain, inspect the conversation before retrying.

Direct mode uses the main document only. It supports plain text in native fields and contenteditable editors, including multiline text. It never simulates desktop keystrokes, pastes from the clipboard, selects a tab or navigates the document directly. Controls that require trusted input, focus, clipboard access or a frame remain unsupported. The page keeps its own scripts and connections. The extension temporarily guards against focus changes, dialogs, popups and form submissions during an approved action.

The grant has no countdown. Later tasks on the selected tab acquire fresh handles. A change to the page, target control, detected conversation or draft during review invalidates the action. A single grant never transfers to a same-site sibling. If the tab was previously reloaded under the protected mode, revoke it and manually refresh after saving your work to remove those document restrictions.

Internally, `browser_tabs` with `{"action":"new","profile":"chrome","existing":true,"url":"https://github.com"}` requests a new task handle for the selected tab. The URL is an exact origin, never a tab selector. The extension accepts a single reservation and checks the original window, group and page. It never moves, activates, resizes or closes this tab. Read-only handles support snapshots and release. Interactive handles stay on the authorized origin. A changed page before attachment, a stale approval or an unavailable connection stops the operation without creating a substitute.

Choose **撤销此页授权** to stop sharing only this tab. Ending a task releases its handle and debugger connection while leaving the grant available. Only one tab per origin can be shared at a time. Changing the scheme, host or port revokes the grant, even if you return to the original address. Closing, moving the tab out of its window or group, dropping the extension connection, or restarting Chrome also clears access. Chrome can restore the window connection alone. Refresh after revocation to clear any document restrictions.

## Tab ownership and cancellation

By default, a shared task uses `browser_tabs` to create a page. A daily Chrome request can use `{"action":"new","background":true,"profile":"chrome","groupTitle":"Review PRs"}`. Every navigation, snapshot, click, text input and close uses the returned `tabId`. Use the latest snapshot's references. Dragging a tab into a group never authorizes it. Only the explicit handoff above can grant access to an existing page.

- The first tab names the group. Without a title the gateway uses the subagent label, the scheduled task number or a generic name. Keep titles short and free of private data. They are limited to 32 characters before any collision suffix. Concurrent tasks get separate groups. Adding another tab preserves manual title and color changes.
- You can watch the task by selecting its tab and switching back and forth. Completion leaves a watched or selected tab open. Move a tab to a different group or window to take it over. Refresh a released page to remove document restrictions.
- Choose **取消** in Chrome's debugging banner, **取消操作并断开** or **断开连接** in the popup to stop the connection and revoke pending writes. Automatic connection stays off across restarts until you explicitly authorize a window again. There is no fallback to another profile or foreground automation.

On dynamic pages a click dispatches a primary pointer and mouse press, release and one click to the same control. Direct mode asks for approval before the first event. A page may already act on the press. If it cancels an event, fires a click itself, replaces the control or changes the reviewed target, Cortana stops the sequence and returns a fresh snapshot where available. Check the result before proceeding. Never repeat an uncertain write. These synthetic events cannot satisfy sites requiring trusted physical input.

## Protected page and network limits

These request controls apply to the dedicated headless process, new Chrome task tabs and protected reloads. Direct mode uses the per-action controls above. The browser keeps its own cookies, CSP and CORS checks. Third-party script reads use the browser approval model after destination validation. Unknown or uncertain dependencies require a decision. Global bypass can approve eligible scripts. Explicit ask rules and prior refusals still apply. Each grant is scoped to one document, origin and resource type. Stylesheets, images, fonts and API reads require separate confirmation even on a previously approved script host. Every Fetch or XHR `POST`, `PUT`, `PATCH` or `DELETE` requires a separate decision, even for queries or sites already approved. A decision applies to that pending request. Unanswered requests expire after 90 seconds. A GET can still have server-side effects.

Only same-origin document GET redirects are followed, up to five hops. Arbitrary caller JavaScript, native form submission, cross-frame interaction, workers, popups and downloads are unsupported. Some sites rely on these features. Chrome's debugger and request rules are scoped to the task tab. Only newly created tabs are grouped. Page actions use DOM references without desktop input.

## Reproduce offline tests

From `tools/browser-mcp` after the build, use a separate Chrome for Testing installation and the backend you just built. The existing concurrency tests also require a cached Playwright Chromium. The local fixtures simulate the model, websites and login. They run headlessly with temporary profiles.

```powershell
$env:TEST_CHROME = 'C:\Tools\chrome-win64\chrome.exe'
$env:TEST_RELEASE = (Resolve-Path '..\..\target\debug\cortana.exe').Path
npm run typecheck
npm test
npm run test:shared
pwsh -NoProfile -File .\test\shared-gateway.ps1
$results = Join-Path $env:TEMP ('cortana-browser-' + [guid]::NewGuid())
pwsh -NoProfile -File .\test\daily\Test-DailyChrome.ps1 -ChromeForTesting $env:TEST_CHROME -Cortana $env:TEST_RELEASE -Results $results
```

The script fixture uses a local approval model by default. Test the missing-context fallback or global bypass by setting `$env:TEST_SCRIPT_POLICY` to `manual` or `bypass` and running `node test/shared-network-backend.mjs`. Clear the variable afterward. The daily suite exercises all three existing-tab modes, including a simulated one-hour delay, two separate backend tasks on the same document, concurrent reservations, revocation, focus and stale approvals.

For the real approval timeout, set `$env:TEST_EXPIRE = '1'` and run `node test/shared-network-backend.mjs` separately. Clear it afterward.

The daily integration runner builds a unique test extension with a separate native host and mutex. It temporarily registers `local.cortana.browser.test` in the current user's registry and removes its own registration on exit. It exercises full process restarts, watching, handoff, cancellation, approvals and cleanup through the Rust backend. The popup disconnect is exercised directly. The headless banner test detaches the debugger and simulates Chrome's `canceled_by_user` notification in the disposable worker.

The local chat fixture keeps an original WebSocket, child frame and leave-page listener active across two turns. It opens a conversation through a delegated mouse press and checks a denied send, a separately approved send and an unchanged sibling. The existing-tab suite also changes the chat, draft and button during review, and checks revocation. All messages stay on loopback.
