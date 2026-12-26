# GemiNix `delegate` 使用指南

GemiNix 提供 **本地任务总线 + 纯 Rust CDP 闭环委派 + 服务端验收门 + 交叉审查 + 批量队列**，让 Antigravity（或任何本地 CLI/IDE Agent）仅负责规划、验收与交付，把高 Token 的读码、改码与编译修错闭环交给已登录的 Gemini Web Custom MCP App 执行。

## 1. 启动前提

### 1.1 以远程调试端口启动独立配置目录 Chrome（仅回环 `127.0.0.1`）

```bash
# Linux（推荐一键启动：自动发现 Chrome/Chromium/Brave 并检测 profile 锁冲突）
geminix browser start --cdp-port 9222

# 或手动启动
google-chrome --remote-debugging-port=9222 --user-data-dir="${XDG_CACHE_HOME:-$HOME/.cache}/geminix/chrome-profile"
```

> **Chrome 136+ 与安全提示**：自 Chrome 136 起，默认用户配置目录会静默忽略 `--remote-debugging-port`，因此必须配合独立 `--user-data-dir=<path>`，首次需在该独立 profile 中登录一次 Gemini。`--remote-debugging-port=9222` 默认仅绑定本机回环 `127.0.0.1`。GemiNix 的 CDP 客户端严格拒绝任何非 `127.0.0.1`/`localhost` 地址，绝不外发公网请求，也不会绕过 Google 登录、人机校验或 Allow/Deny 确认卡片。

### 1.2 开启 `--enable-delegate` 启动网关

```bash
geminix --root /path/to/your/project --enable-delegate
```

默认不加 `--enable-delegate` 时仍保持 **9 工具（安全模式）/ 10 工具（`--enable-shell-exec`）**；开启后增加 `get_pending_task`（纯只读）与 `report_task_done`（变为 11 / 12 工具）。也可在 `config.toml` 的 `[gateway]` 中设置 `enable_delegate = true`。

> **重要提示**：**首次从模式一（8 工具）切到模式二（10 工具）时，务必回 Gemini 网页端 Developer Mode 刷新 / 重新保存一次 MCP App，确认工具数变为 10 个后再派单**（Gemini 网页端会缓存旧工具列表）。

### 1.3 `geminix install-rule` 一键安装主 Agent 全局规则

无需手动复制模板并修改路径，直接运行 `geminix install-rule` 即可把委派规则写入对应宿主 Agent 的规则位置（直接调用 `geminix delegate` 并自动填入 `--mention` 名称）：

```bash
geminix install-rule --agent antigravity --mention <YourAppName>
```

| 参数 | 说明 |
|---|---|
| `--agent antigravity\|claude\|cursor` | 目标宿主 Agent（必填） |
| `--mention <name>` | Gemini Web 中绑定的 Custom MCP App 名称（默认 `geminix`） |
| `--lang zh\|en` | 规则语言（默认 `zh`） |
| `--scope global\|project` | 写入全局配置或当前项目配置（Antigravity / Claude 默认 `global`，Cursor 默认 `project` 且不支持 `global`，除非显式指定 `--output`） |
| `--ui-mode <mode>` | 可选，预设默认 `--ui-mode` 门禁（如 `task`） |
| `--web-model <models>` | 可选，预设默认 `--web-model` 门禁（如 `"Pro,Thinking"`） |
| `--dry-run` | 仅预览写入路径与内容，不实际落盘 |

各 Agent 默认写入路径：
- **Antigravity**：`~/.gemini/config/rules/geminix-delegation.md`（保留 `trigger: always_on` frontmatter）。
- **Claude Code**：global 为 `~/.claude/CLAUDE.md`，project 为当前目录 `CLAUDE.md`（使用幂等标记块更新，不破坏已有内容）。
- **Cursor**：当前项目 `.cursor/rules/geminix-delegation.mdc`（Cursor `.mdc` frontmatter 格式）。

## 2. 诊断与常用命令

```bash
# 0. 一键全链路体检（网关 + delegate 模式 + Chrome CDP + Gemini 登录与输入框）
geminix doctor --port 3006 --cdp-port 9222
geminix doctor --port 3006 --skip-cdp   # 仅检查模式一本地网关

# 1. 体检 Chrome CDP 连接、Gemini 标签页、登录态与 DOM 选择器
geminix task probe-cdp --cdp-port 9222

# 2. 发起新对话委派（阻塞直到完工，等待期间上层 Agent 0 Token）
geminix delegate --task-file .geminix/task.md --mention geminix --new-chat --format json

# 3. 验收不通过时复用同一会话打回返工（跳过 @ 唤醒）
geminix delegate --task-file .geminix/review.md --continue --format json

# 4. 查看当前任务状态与 MCP 心跳 / 取消卡死任务
geminix task status --port 3006
geminix task cancel --port 3006 <task_id> --abort-inflight

# 5. 查看或热切网关工作区（仅本机回环可用，且要求无活跃任务/飞行中写入）
geminix workspace get --port 3006
geminix workspace set /path/to/another/project --port 3006

# 6. 派单时自动热切工作区（无需重启网关）
geminix delegate --task-file .geminix/task.md --workspace /path/to/another/project --mention geminix --new-chat --format json

# 7. 任务模板 + 服务端验收门 + 第二会话交叉审查 + 候选模型回退
geminix delegate --task-file .geminix/build.md --template build --acceptance "preset:cargo_check" --acceptance "cargo test --locked" --cross-review --fail-on-review-blocker --web-model "Pro,Thinking" --format json

# 8. 顺序执行批量任务队列（全部完成后只唤醒一次）
geminix delegate-batch --batch-file .geminix/batch.json --stop-on-error --web-model "Pro,Thinking" --format json
```

#### `geminix doctor` 输出样例

当 Chrome 136+ 未以独立 `--user-data-dir` 开启 CDP `9222` 端口时，运行 `geminix doctor` 会定位到 `cdp_connection` 失败并给出可直接复制的启动 `Hint`：

```text
[PASS] gateway: reachable on 127.0.0.1:3006 (version=0.5.2, tools=10, fs_mode=sandbox, root=/path/to/your/project)
[PASS] tunnel: active (ngrok, https://your-domain.ngrok-free.app)
[PASS] delegate_mode: enable_delegate=true (get_pending_task & report_task_done active)
[FAIL] cdp_connection: cannot connect to 127.0.0.1:9222: connection refused
  Hint: Start Chrome with remote debugging: `geminix browser start --cdp-port 9222` or manually run `google-chrome --remote-debugging-port=9222 --user-data-dir="${XDG_CACHE_HOME:-$HOME/.cache}/geminix/chrome-profile"` (Chrome 136+ requires a dedicated --user-data-dir; use google-chrome-stable, chromium, or chromium-browser if google-chrome is unavailable).
[SKIP] gemini_tab: skipped because CDP connection failed
[SKIP] gemini_language: skipped because CDP connection failed
[SKIP] gemini_login: skipped because CDP connection failed
[SKIP] gemini_input: skipped because CDP connection failed
Summary: 1 check(s) failed; resolve the Hint(s) above and re-run `geminix doctor`.
```

全部就绪时，`geminix doctor` 会输出完整 `[PASS]` 状态以及当前观测到的 `ui_mode`、`web_model`，并附带 `tunnel`（本地隧道轻量检测，未检测到时输出 `[WARN]` 而不阻塞退出码）与 `gemini_language`（检测页面 `lang` 属性，非 `en*` 时输出 `[WARN]` 提示切至 English (US)）两项检查：

```text
[PASS] gateway: reachable on 127.0.0.1:3006 (version=0.5.2, tools=10, fs_mode=sandbox, root=/path/to/your/project)
[PASS] tunnel: active (ngrok, https://your-domain.ngrok-free.app)
[PASS] delegate_mode: enable_delegate=true (get_pending_task & report_task_done active)
[PASS] cdp_connection: connected to 127.0.0.1:9222 (2 page tab(s))
[PASS] gemini_tab: found 'Gemini' (https://gemini.google.com/app/9f3eb000901ad530)
[PASS] gemini_language: page lang='en-US' (English UI)
[PASS] gemini_login: logged in (ready_state=complete)
[PASS] gemini_input: input_ready=true, ui_mode=task, web_model=Pro, url=https://gemini.google.com/app/9f3eb000901ad530
Summary: all active checks passed (port=3006, cdp_port=9222, skip_cdp=false).
```

### 2.1 `--ui-mode` 与 `--web-model` 硬性门禁（Fail-Closed）

`geminix delegate` 支持强制校验 Gemini Web 的 UI 模式与模型名称，未达标时**直接取消远端任务并以退出码 `13`（`gate_mismatch`）拒发**，避免误在普通对话或非目标模型上空耗额度：

- **参数优先级**：CLI 参数（`--ui-mode` / `--web-model`） > 环境变量（`GEMINIX_UI_MODE` / `GEMINIX_WEB_MODEL`） > 默认不强制（`None`，仅做空白裁剪）。
- **匹配语义**：
  - `--ui-mode`：忽略大小写的精确匹配（如 `task` / `chat`）。模式探测和切换共用同一套控件发现逻辑：优先使用 `selectors.toml` 的 `mode_button`，并兼容可见按钮、ARIA button/tab/menuitem 等语义控件；名称从精确文本、`aria-label`、`title`、显式 mode data 属性识别（兼容 Material 图标字形与 `Beta`/`New` 徽章）。控件优先位于输入区所属主区域，无主区控件时可回退至页面顶部同时可见的 Chat/Task 成对按钮，且须可见、可操作、未禁用。当前状态由控件自身的 `aria-pressed`、`aria-selected`、`aria-current` 或明确的选中 class token 判断。发现 Task 按钮本身不会被当作已经处于 Task。
  - `--web-model`：支持逗号分隔或重复传参的候选模型列表（如 `"Helium,Hydrogen"` 或 `"Pro,Thinking"`），按优先级依次匹配；按非字母数字分词，选择菜单项时优先精确匹配，再回退子集包含匹配。若当前页面布局既无模型标签也无可选模型项，会 fail-closed 报错拒发（退出码 `13`），不会仅凭 Task 模式放行。
  - `--task-reasoning <auto|everyday|deep>`：显式开启 Task 模式推理档位选择（与 `--web-model` 互斥，自动要求 `--ui-mode task`）：`everyday` 优先匹配 `Helium` 并回退 `Hydrogen`；`deep` 匹配 `Neon`；`auto` 按提示词复杂度在 `everyday` 与 `deep` 间自动分流。未指定该参数时不影响原有 `--ui-mode` / `--web-model` 行为。
- **执行链路**：`ensure_ui_mode`（`--continue` 续接时若 DOM 切换栏不可见，可回退校验 `delegate-session.json` 中已保存的 `ui_mode`） → `ensure_web_model` → 发送前 `probe_page` 二次复核。

若 Gemini 更新后无法发现模式控件，委派会继续 fail-closed 并返回退出码 `13`。可用 `geminix task probe-cdp --cdp-port 9222` 检查 `ui_mode`，或通过 `selectors.toml` 的 `mode_button` 配置经页面验证的选择器：

```toml
mode_button = ["gem-segmented-button button", "button[aria-pressed]"]
```

自定义选择器只影响控件发现；控件仍须通过可见性、可操作性、区域和选中状态检查。

```bash
# 同时要求处于 task 模式且使用指定模型
geminix delegate --task-file .geminix/task.md --mention geminix --ui-mode task --web-model Pro --format json
```

### 2.2 `probe-cdp` 与委派报告新增字段

`geminix task probe-cdp` 的 `probe` 对象、`delegate` 最终 JSON/Markdown 报告以及 `$XDG_STATE_HOME/geminix/workspaces/<hash>/delegate-session.json` 均包含当前观测到的 `ui_mode` 与 `web_model`（不存在时在报告中自动省略）：

```json
// geminix task probe-cdp --cdp-port 9222（节选）
{
  "ok": true,
  "gemini_tab_found": true,
  "probe": {
    "url": "https://gemini.google.com/app/9f3eb000901ad530",
    "logged_in": true,
    "input_ready": true,
    "ui_mode": "task",
    "web_model": "Pro"
  }
}
```

```json
// geminix delegate --format json（节选）
{
  "task_id": "task_20261202_095051_377ec4",
  "status": "completed",
  "chat_url": "https://gemini.google.com/app/9f3eb000901ad530",
  "ui_mode": "task",
  "web_model": "Pro",
  "summary": "..."
}
```

### 2.3 本机热切工作区与显式 `--unrestricted-fs` 自由模式

- **本机热切与多工作区（默认安全模式可用）**：通过 `POST /local/workspace`、`POST /local/workspaces`、`geminix workspace set/add/list/default` 或 `geminix delegate --target-dir <DIR> --auto-switch-workspace`，可在**无活跃任务且无飞行中写入**时原子切换默认工作区或注册多个工作区（忙碌返回 `409 Conflict`，安全模式下目标目录包含 `config.toml` / `secret.key` 返回 `400`；接口受 `local_only` 中间件保护，经公网隧道访问一律 `403`）。
- **显式 `--unrestricted-fs` 自由模式（Safe-by-Default）**：默认关闭；仅当启动时显式传入 `--unrestricted-fs` 或在 `config.toml` 的 `[gateway]` 中设置 `allow_unrestricted_fs = true` 时启用。开启后允许工具使用绝对路径与 `..` 跨目录读写，并支持省略 `--root`（默认当前目录）；但 **XDG 控制与状态目录（`config_dir` / `data_dir` / `state_dir` / `runtime_dir`、`config.toml`、`secret.key`）与 `.git` 仍强制受保护并拒绝访问**。

### 2.4 核心特性速览

- **任务书模板（`--template recon|build|test|review`）**：由服务端在 `get_pending_task` 中自动注入标准化工具约束与汇报规范。
- **上下文文件锚点（`--context-file`）**：支持普通路径、`path:start-end`（1-based 行区间）与 `path#symbol`（`.rs` / `.ts` / `.tsx` 唯一符号名），在 `get_pending_task` 中按最高 24 KiB 预算直接内联并附带 `sha256_prefix`（供 `safe_patch` CAS 校验）与 `context_omitted` 诊断。
- **服务端验收门（`--acceptance` / `--acceptance-note` / `--acceptance-cwd` / `--acceptance-timeout-sec` / `--max-acceptance-retries`）**：`report_task_done` 触发服务端真实执行命令（支持 `preset:<name>`），按 `acceptance_attempt`（默认 `1`）幂等去重：重复提交同一轮直接重放已记录结果而不重跑命令，失败时返回 `next_acceptance_attempt` 供修复后推进下一轮直至通过或耗尽重试上限。
- **两层汇报（`--max-stdout-bytes` 默认 `3072` + `--report-path`）**：stdout 严格控制在 `<= 3 KB` 内，完整报告自动落盘至 `$XDG_STATE_HOME/geminix/workspaces/<hash>/reports/<task_id>.json` 按需读取。
- **第二会话交叉审查（`--cross-review` / `--review-model` / `--review-timeout-sec` / `--fail-on-review-blocker`）**：任务完成后另开独立只读会话审查 `git diff`，不污染主任务会话；若发现 `BLOCKER` 或 `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker`，返回退出码 `14`。
- **批量队列（`geminix delegate-batch --batch-file`）**：顺序执行 JSON 清单中的多个独立子任务，支持 `--stop-on-error` 与优先级退出码聚合（单个任务项支持 `"attach": [...]` 与 `"attach_any": true/false`）。

### 2.5 本地图片与文档附件（`--attach` / `--attach-any`）

由于 Gemini Web Developer Mode 云端 MCP 桥当前会剥离 MCP 工具返回的 `ImageContent` 图像块，需要在 Gemini 网页端查看本机图片、截图、PDF 或文档时，请直接通过模式二原生附件通道上传：

```bash
# 启动网关时配置只读外部目录白名单（严禁写入与作为命令 cwd）
geminix --root /path/to/your/project --enable-delegate --read-root shots=~/Pictures/Screenshots

# 派单时可重复传入 --attach（支持工作区路径、@alias/rel/path 与白名单内绝对路径）
geminix delegate --prompt "分析这张 UI 截图与需求文档" --template recon --mention geminix --attach @shots/ui.png --attach docs/spec.pdf --format json

# 确需上传白名单外文件或敏感文件名时，须显式传 --attach-any（网关控制文件仍永久禁止）
geminix delegate --prompt "检查临时日志" --attach /tmp/debug.log --attach-any --format json
```

- **安全边界（Fail-Closed）**：默认仅允许位于 `workspace_root ∪ extra_read_roots` 内、`<= 20 MiB` 的普通文件，禁止 `..` 穿越与符号链接逃逸，默认拦截 `.env*`、`id_rsa*`、`id_ed25519*`、`id_ecdsa*`、`id_dsa*`、`*.pem`、`*.p12`、`*.key`；受保护网关控制与状态路径（`config.toml`、`secret.key` 与 XDG `config_dir`/`data_dir`/`state_dir`/`runtime_dir`）即使传入 `--attach-any` 亦永久禁止。校验失败在触碰 Chrome 前即返回退出码 `1`。
- **上传与就绪保障**：优先通过 CDP `Page.setInterceptFileChooserDialog` + 受信任点击触发 `Page.fileChooserOpened`（并回退 `DOM.querySelector`），上传后等待预览芯片渲染且加载动画消失再发 Prompt；超时或被网页拒绝返回退出码 `12`，绝不静默丢附件继续发消息。
- **可选环境变量**：`GEMINIX_ATTACH_TIMEOUT_SEC`（附件预览等待超时，默认 `30`，范围 `1..=120`）；`GEMINIX_READY_TIMEOUT_SEC`（新标签页冷启动输入框就绪超时，默认 `60`，范围 `1..=300`）；`GEMINIX_CONNECTING_STALL_SEC`（Neon 卡死在 `Connecting to ...` 且本地 MCP 心跳空闲时自动停止并原地恢复的等待阈值，默认 `45`，范围 `2..=300`，设为 `0` 关闭）。

## 3. 退出码规范

| 退出码 | 状态 | 含义 |
| :---: | :--- | :--- |
| `0` | `completed` | 任务完成，可检查 `report_path` 与改动验收 |
| `1` | `local_error` | 本地参数或脚本前置错误 |
| `2` | `failed` | Gemini Web 回报失败，或服务端 `--acceptance` 耗尽重试仍未通过 |
| `3` | `needs_input` | Gemini Web 提出澄清问题（见 `questions` / `web_reply_excerpt`） |
| `4` | `needs_human` | 登录过期、人机校验或 Allow/Deny 确认卡片超时，需切去 Chrome 人工处理 |
| `5` | `timed_out` | 超过 `--timeout-sec` |
| `6` | `cancelled` | 任务被取消（`task cancel` 或 `Ctrl+C`） |
| `7` | `completed_unreported` | Web 停止生成但未调用 `report_task_done`（默认不采信文本中的 `GEMINIX_DONE:`；仅在显式开启 `--allow-text-sentinel`、`task_id` 匹配且未配置服务端 `--acceptance` 门时作为兜底生效），可查看 `web_reply_excerpt` |
| `10` | `gateway_unreachable` | 网关未启动或未开启 `--enable-delegate` |
| `11` | `workspace_conflict` | 存在未完成的活跃任务（可传 `--force`）或目标目录位于 `gateway_root` 外 |
| `12` | `cdp_unavailable` | Chrome CDP 不可达或页面未就绪 |
| `13` | `gate_mismatch` | 当前 `--ui-mode` 或 `--web-model` 不满足门禁要求 |
| `14` | `review_rejected` | `--cross-review` 发现 `BLOCKER` / `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker` |
| `15` | `rate_limited` | Gemini Web 模型限流，`retry_after_sec` 表示重试前的等待秒数 |

## 4. 自定义 DOM 选择器覆盖

若 Gemini Web 前端更新导致默认选择器失效，无需重新编译，传入 `--selectors path/to/selectors.toml` 即可覆盖：

```toml
input = ['div.ql-editor[contenteditable="true"]', 'rich-textarea [contenteditable="true"]', 'div[role="textbox"][contenteditable="true"]']
send_button = ['button[aria-label*="Send"]', 'button[aria-label*="发送"]', 'button[aria-label*="提交"]', 'button[data-test-id="send-button"]', 'button.send-button']
stop_button = ['button[aria-label*="Stop"]', 'button[aria-label*="停止"]', 'button[data-test-id="stop-button"]', 'button.stop-button']
assistant_message = ['message-content', '[data-test-id="message-content"]', '.model-response-text', 'model-response', '[data-test-id*="model-response"]']
mention_option = ['.at-mentions-v2-item', '.cdk-overlay-container [role="menuitem"]', '.cdk-overlay-container [role="option"]', '[role="option"]', '[role="menuitem"]', 'mat-option', '.mention-item', 'gem-menu-item']
mention_chip = ['[data-at-mention-chip="true"]', '[data-chip-raw-text]', '.inline-chip-pill', '.inline-chip', '[contenteditable="false"][data-mention]', '[data-mention]', '[contenteditable="false"]', '[class*="mention"]', '[class*="chip"]', '[aria-selected="true"]']
approval_button = ['button[aria-label*="Allow"]', 'button[aria-label*="允许"]', 'button[data-test-id*="allow"]']
mode_button = ['gem-segmented-button button', 'button[aria-pressed]']
model_picker = ['button[data-test-id="bard-mode-menu-button"]', 'button[aria-label*="mode picker"]']
model_option = ['[role="menuitemradio"]', 'gem-menu-item', '[data-test-id^="bard-mode-option-"]', '[role="menuitem"]']
upload_button = ['button[aria-label*="Upload & tools"]', 'button[aria-label*="Upload"]', 'button[aria-label*="Add files"]', 'button[aria-label*="上传"]', 'button[aria-label*="添加文件"]', 'button[data-test-id="open-upload-menu-button"]', 'button[data-test-id="local-images-files-uploader-button"]']
upload_menu_item = ['.cdk-overlay-container gem-menu-item', '.cdk-overlay-container [role="menuitem"]', 'button[data-test-id="local-images-files-uploader-button"]', 'gem-menu-item', '[role="menuitem"]']
file_input = ['input[type="file"][name="Filedata"]', 'images-files-uploader input[type="file"]', 'input[type="file"].hidden-file-input', 'input[type="file"]']
attachment_preview = ['uploader-file-preview', '[data-test-id*="file-preview"]', '.file-preview-chip', 'file-preview', 'gem-media-attachment']
```

## 5. 开箱即用模板（省额委派规则与原生派单能力）

仓库 `examples/` 目录内置了可直接复用的委派规则模板，所有单回合预检、工作区切换与冷启动重试均已内建在 `geminix delegate` / `geminix delegate-batch` 中：

- **委派规则模板**：[`examples/delegation-rule.md`](../examples/delegation-rule.md)（中文）与 [`examples/delegation-rule.en.md`](../examples/delegation-rule.en.md)（English），可直接通过 `geminix install-rule` 安装，或复制到 Antigravity（`~/.gemini/config/rules/`）、Claude Code（`CLAUDE.md`）或 Cursor（`.cursor/rules/`），并按需调整 Mention 名称与 `--ui-mode` / `--web-model` 门禁。

`geminix delegate` / `geminix delegate-batch` 原生支持 `--target-dir`、`--auto-switch-workspace`、`--allow-cross-root` 与 `--check-only`：会检查 `/health`（不可达返回 `10`）与工作区边界（越出 `gateway_root` 返回 `11`），当 `--target-dir` 位于 `gateway_root` 子目录且传了 `--acceptance` 时默认自动推导相对 `--acceptance-cwd`，并在单任务及 `delegate-batch` 模式下支持 `--auto-switch-workspace` 热切工作区；新对话冷启动遇到输入框超时时会自动进行 1 次退避重试。

## 6. FAQ：为什么 Gemini 网页端会一直弹 Allow / Deny 授权窗口？如何减少弹窗？

### 为什么会弹窗？
这是 **Google Gemini Developer Mode 的原生安全机制**：
- 声明了 `readOnlyHint: true` 的只读工具（`workspace_snapshot`、`code_outline`、`code_search`、`batch_read`、`git_diff`、`get_pending_task`）默认 **0 弹窗**自动放行；
- 写文件工具（`safe_patch`、`rollback_last`）和执行命令工具（`scoped_exec`、`shell_exec`）会被 Gemini 网页端强制拦截并弹出 **Allow / Deny** 确认卡片；
- **GemiNix 合规红线**：严禁通过 CDP 自动代点 Allow 或绕过安全确认卡片。检测到 Allow / Deny 确认卡片时，CLI 会即时在终端响铃提示并在桌面端弹出提醒通知（不会自动点击，设置 `GEMINIX_NO_NOTIFY=1` 可静音桌面通知）。

### 如何合规减少弹窗？
1. **两阶段漏斗（Recon → 一次合并施工）**：先用 `--template recon` 让 Gemini 纯只读摸清所有路径与行号（0 弹窗），再用 `--template build` 要求它把所有文件改动合并成 **1–2 次多文件 `safe_patch`** 一次性提交，而不是改一个文件弹一次。
2. **用 `--acceptance` 服务端验收门替代对话内跑命令**：把 `cargo check` / `cargo test` / `pytest` 等放进 `--acceptance`，由网关在 `report_task_done` 后直接在本地执行并打回报错，省掉 Gemini 在对话里反复调用 `scoped_exec` 的弹窗。
3. **按需使用 Gemini 原生“本对话始终允许”选项**：在可信仓库中，若 Gemini 网页端官方弹窗提供了类似“本对话始终允许”的原生勾选/选项，可由用户本人按需手动开启。

> **重要澄清**：`--unrestricted-fs`（自由模式）**仅放开跨目录/跨盘路径边界**，**不会**关闭或减少 Gemini 网页端的 Allow / Deny 确认卡片。

## 隔离派单与后台等待

```bash
geminix delegate --isolate --detach --task-file task.md --allow-write "src/**" --forbid-write "Cargo.toml"
geminix wait <task_id> --timeout 600 --format json
```

隔离 checkout 在系统缓存目录中从 `HEAD` 或 `--base-ref` 建立。原工作区的未提交改动不会进入 checkout。网关同一时刻持有一个租约，隔离期间外部工作区切换返回 `409 workspace_conflict`。`--share-cargo-target` 可复用原仓库的 Cargo 构建目录。

成功改动提交到 `geminix/<task_id>`，报告包含 `commit_sha`、`diff_stat` 和 `merge_command`。可用 `--export-patch-only` 导出文本补丁，含脱敏标记的补丁仅供检查。失败改动保存在网关的 `$XDG_STATE_HOME/geminix/ports/<port>/reports/<task_id>.failed.patch`，避免在原仓库生成未跟踪文件。完整报告和冷却状态同样位于 `$XDG_STATE_HOME/geminix/ports/<port>/`。

`--detach` 输出任务 ID 和后台 worker PID。`wait` 仅读取回环长轮询和已持久化的报告，可反复运行。`wait` 超时会返回退出码 `5`，后台任务仍可继续。登录、CAPTCHA 和审批卡返回 `4`。模型限流返回 `15` 与 `retry_after_sec`，下次派单会跳过冷却中的 `--web-model` 候选项。
