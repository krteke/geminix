---
trigger: always_on
description: "Quota-first orchestration rule: reserve the host agent for planning, task specs, and lightweight acceptance while delegating heavy reading, multi-file edits, and build/test loops to Gemini Web via GemiNix."
---
# GemiNix 省额 5 法则 Delegation Rule 模板

> **一键安装（推荐）**：在 GemiNix 解压或仓库根目录执行：
> ```bash
> geminix install-rule --agent antigravity --mention <YourAppName>
> ```
> 同样支持 `--agent claude` 与 `--agent cursor`，会自动写入对应规则位置并填入 App 名称；规则直接调用 `PATH` 中的 `geminix` 命令，无需额外脚本或目录路径配置。
>
> **双向控制面 MCP（强烈推荐）**：将 `geminix mcp-control` 注册为宿主 Agent 的本地 stdio MCP 服务（与数据面 `/mcp/<key>` 物理隔离），即可使用 `delegate_start` / `delegate_wait` / `delegate_status` / `delegate_nudge` / `delegate_cancel`，在 Allow 卡片或工具预算暂停时无缝挂起接回。

## 1. 回合阈值（何时自己做 vs 坚决外包）

- **自己直接做**：
  - 预估 `<= 2` 次工具调用能收工；
  - 涉及本机环境/系统配置/进程启停、高难异步竞态或同一子任务已返工 `2` 轮仍未过；
  - **评估/架构判断类只读任务**（需要主模型亲自建立心智模型做出架构取舍的场景）允许直接读码完成，不强行外包。
- **坚决外包给 Gemini Web**：需要 `>= 3` 次工具调用的任务——大范围读码摸底、跨文件重构、批量补全单元测试或系统性编写文档/注释。

## 2. 两阶段漏斗（0 弹窗侦察 → 精准一次施工 + 服务端验收门）

1. **阶段一（纯只读侦察）**：传 `--template recon`，要求 Gemini Web 仅用 `workspace_snapshot` / `code_outline` / `code_search` / `batch_read` 摸清路径、行号与边界，严禁写文件，0 弹窗自动返回浓缩简报。
2. **阶段二（精准一次施工）**：传 `--template build`（或 `test`）并配合 `--acceptance` 服务端验收命令，要求将改动合并为尽量少的 `safe_patch` 调用，减少 Allow 确认弹窗；若本地验收失败，网关会自动打回 Web 端修错直至通过或耗尽重试次数。

## 3. 优先双向控制面 MCP；回退单回合 CLI 派单

### 方式 A（推荐）：`geminix mcp-control` 双向控制面

1. 调用 `delegate_start` 启动任务（默认采用网关托管 + `approval_policy="suspend"`，立即返回 `task_id`）。
2. 调用 `delegate_wait(task_id, after_seq, timeout_sec=45)` 观察执行。
3. 当返回 `status="awaiting_human"` 或 `status="tool_budget_paused"`（`can_resume: true`）时，**不要取消、不要重开、也不要传 `mode="continue"`**：通知用户在桌面交互通知（`notify-rust` Allow 按钮）或 Chrome 中放行后，直接用同一 `task_id` 和最新 `after_seq` 再次调用 `delegate_wait` 无缝接回。

### 方式 B（兼容回退）：单回合写任务书 + `geminix delegate`

将编写 UTF-8 任务书与调用 `geminix delegate` 合并为**同一条 shell 命令**（等待期间上层 Agent `0` Token；**严禁**先单独写文件再另起一回合派单，**严禁**后台轮询状态）：

```bash
# Linux (Bash)：一条命令内 heredoc 写任务书 + 派单
mkdir -p .geminix
cat <<'EOF' > .geminix/task.md
# 任务目标
...
EOF
geminix delegate --task-file .geminix/task.md --target-dir "$(pwd)" --mode new --template recon --mention <YourAppName> --auto-switch-workspace --ui-mode task --web-model "Pro,Thinking"

# 施工 + 验收门 + 交叉审查 + 候选模型回退
geminix delegate --task-file .geminix/build.md --target-dir "$(pwd)" --mode new --template build --acceptance "preset:cargo_check" --acceptance "cargo test --locked" --cross-review --fail-on-review-blocker --mention <YourAppName> --auto-switch-workspace --ui-mode task --web-model "Pro,Thinking"

# 批量独立子任务队列（全部完成后只唤醒一次）
geminix delegate-batch --batch-file .geminix/batch.json --target-dir "$(pwd)" --auto-switch-workspace --stop-on-error --mention <YourAppName> --web-model "Pro,Thinking"
```

- 用 `--isolate` 在独立 worktree 中执行任务；用 `--detach` 后台派单时，通过 `geminix wait <task_id>` 接回等待。

## 4. 分层轻量验收、事实状态与 2 轮熔断

1. **先看紧凑 JSON（`<= 3 KiB`）**：优先检查 `status`、`exit_code`、`web_state`、`can_resume`、`can_continue`、`recommended_action`、`changed_files`、`acceptance_passed`/`acceptance_summary`、`risk_points` 与 `review`；完整详情已落盘至 `report_path`（`$XDG_STATE_HOME/geminix/workspaces/<hash>/reports/<task_id>.json`），仅在排障时按需读取。
2. **严格区分“恢复挂起等待”与“`--mode continue`”**：
   - `can_resume: true`（任务仍在运行或挂起在 Allow / 工具预算）：用 `delegate_wait` 或 `geminix wait <task_id>` 接回，**严禁**发 `--mode continue`；
   - `can_continue: true`（非隔离、非脏标签的已终结会话）：允许用 `--mode continue` 在同一对话返工；
   - **严禁**对 `web_state: "dirty"`（未止血脏标签）、活跃/挂起任务或 `--isolate` 任务（`can_continue: false`）盲目 `--mode continue` 或 `--force`，必须改用 `--mode new` 开新对话。
3. **高风险改动用 `--cross-review`**：优先让第二只读会话看 `git diff`（`--cross-review --fail-on-review-blocker`）。
4. **2 轮熔断**：同一子任务最多打回返工 `2` 轮；第 2 轮仍不达标时立即熔断，由上层 Agent 直接接管收尾。

## 5. 退出码速查与防烧额度 / Allow 合规红线

| 退出码 | 状态 | 处理方式 |
| :---: | :--- | :--- |
| `0` | `completed` | 进入第 4 节验收 |
| `1` | `local_error` | 参数或本地脚本前置错误 |
| `2` | `failed` | 查看 `summary` / `blockers` / `acceptance_summary`（完整 `acceptance_history` 见 `report_path`），决定返工或熔断 |
| `3` | `needs_input` | 提取 `questions` 向用户澄清；仅在 `can_continue: true` 时用 `--mode continue` 补充上下文 |
| `4` | `needs_human` | 提示用户在桌面通知或 Chrome 处理登录、人机验证或 Allow/Deny 卡片；挂起任务按 `can_resume: true` 用 `delegate_wait` 接回 |
| `5` | `timed_out` | 检查任务拆分粒度或增大 `--timeout-sec`，用 `--mode new` 重开（不续脏会话） |
| `6` | `cancelled` | 任务被主动取消（`delegate_cancel` / `task cancel` / Ctrl+C） |
| `7` | `completed_unreported` | Web 已停止生成但未调 `report_task_done`，检查 `web_reply_excerpt`，按 `can_continue` 决定续聊或新开 |
| **`10`** | **`gateway_unreachable`** | **立刻停手（STOP）！严禁主 Agent 自己硬扛大任务**——提醒用户先启动网关（`geminix --enable-delegate`） |
| `11` | `workspace_conflict` / `outside_gateway_root` | 检查活跃任务锁与 `/local/tabs` 租约，或传入 `--auto-switch-workspace`；禁止盲目 `--force` |
| `12` | `cdp_unavailable` | 检查 Chrome `--remote-debugging-port=9222` 与登录态 |
| `13` | `gate_mismatch` | 检查 Gemini Web 当前 `--ui-mode` 或 `--web-model` |
| `14` | `review_rejected` | `--cross-review` 发现 `BLOCKER` 或 `CHANGES_REQUESTED`，按 `review` 意见返工 |
| `15` | `rate_limited` | 按 `retry_after_sec` 等待模型冷却后再试 |

> **退出码 `10` 停手防烧额度规则**：当派单返回退出码 `10`（`gateway_unreachable` 或 `delegate_disabled`）时，**严禁主 Agent 退回自己用高额 Token 硬扛大范围读码/改码任务**；必须立即停手并提示用户启动 Mode 2 网关（`geminix --enable-delegate`）。
>
> **Allow 卡片与安全红线**：**严禁自动代点或绕过 Allow/Deny 卡片**、严禁绕过 Google 登录或人机校验、严禁打印 `secret.key` 或完整私密 MCP URL。
