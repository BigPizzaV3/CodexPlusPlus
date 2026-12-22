# 任务面板 · 关联会话 / Task Board · Session Links

一个任务可以同时用已有会话排查问题、开新会话写代码，再用第三个会话做验证。这个可选的本地拓展把它们放在同一项任务下，方便切换，并在所有会话正常结束后把任务送到「待验收」。

Use an existing chat to investigate a problem, start another to implement the change, and run checks in a third. This optional local extension keeps those chats together on one task and moves it to **In review** once all linked chats finish successfully.

| 内置面板 / Built-in board | 关联后 / Linked chats | 选择会话 / Picker |
| --- | --- | --- |
| ![内置面板](../../docs/images/task-session-links/board.png) | ![关联后的任务](../../docs/images/task-session-links/detail.png) | ![选择会话](../../docs/images/task-session-links/picker.png) |

## 安装 / Installation

将整个 `tools/task-session-links` 目录复制到 Codex++ 的 `user_scripts` 目录。macOS 示例：`~/.config/Codex++/user_scripts/task-session-links/codexpp.json`。下次正常启动时加载，也可以在管理器「拓展」中选择「热重载拓展」。可从「本地拓展」停用。

Copy the entire `tools/task-session-links` folder into the Codex++ `user_scripts` directory. On macOS the manifest should be at the path shown above. Load it at the next launch or use **热重载拓展** in the extension manager. Disable it under **本地拓展**.

## 使用 / Usage

1. **关联已有会话**：在任务详情中勾选多个本地未归档会话，点击「关联」。默认按最近活动排序，每页 20 条。可按侧栏名称、原始标题、首条消息、项目路径或会话 ID 跨页搜索。支持忽略大小写、全半角、跳字（`演文PPT`）与多个关键词（`PPT 演示`）。换页或修改搜索词时保留选择。
2. **继续或解除**：点击标题或日期，按会话 ID 在当前窗口打开原会话。「解除」只移除当前任务的关联，不会删除聊天。同一会话可以关联到多个任务。
3. **在 Codex 中开始**：在当前窗口预填新草稿。确认项目，保留首条消息中的 `[T-编号]` 并手动发送。重复操作可新开多个会话。若原任务为「待验收」，确认草稿已填好后即回到「进行中」。放弃发送时可在面板中「取消等待」，输入框内容不会被清空。

1. **Link existing chats (关联已有会话).** Select local, unarchived chats and confirm with **关联**. The picker shows 20 chats per page, most recent first. Search across pages by sidebar name, original title, first message, project path or ID. Matching ignores case and character width. Type letters in order or combine words with spaces. Selections survive page and query changes.
2. **Resume or unlink.** Click a title or date to open the chat by ID in the current window. **解除** removes only this link. A chat can belong to several tasks.
3. **Start in Codex (在 Codex 中开始).** Check the project, keep the `[T-<number>]` marker in the draft and send it yourself. Repeat to start more chats in this window. A task in review returns to **In progress** once the draft is confirmed. If you abandon the draft, **取消等待** resumes tracking the existing chats without clearing the composer.

## 状态与存储 / Status and storage

- 手动和原生关联按会话 ID 去重。任一运行则「进行中」，全部正常结束才「待验收」。未开始、中断或未知不算完成。「卡住」「完成」「已取消」不自动修改。只有一个原生会话且没有手动关联或等待中的草稿时，由内置面板跟踪。
- 拓展使用本地 Node 后台（需要 `node:sqlite`），约每 3 秒检查状态。只读当前实例的会话索引和日志。多份索引并存时选择会话更新时间最新的一份。关联和草稿等待记录按任务目录和编号保存在拓展本地存储中，清空存储会丢失这些记录。状态变化时只更新任务 Markdown 的 `status`、`statusAt` 和 `updatedAt`。依赖 Codex++ 2.9.13 的任务面板结构。

- Manual and native links are deduplicated by chat ID. Any running chat keeps the task in progress. Idle, interrupted or unknown chats do not count as finished. Blocked, done and cancelled tasks retain their status. The built-in board handles a single native chat without manual links or a pending draft.
- The local Node backend requires `node:sqlite` and polls about every three seconds. It reads the current instance’s index and logs, choosing the index with the most recent chat update if several exist. Links and pending draft markers are keyed by task directory and ID in extension storage. Clearing storage removes them. Only `status`, `statusAt` and `updatedAt` in the task Markdown are updated. The extension targets the Codex++ 2.9.13 task board DOM.

## 验证 / Verification

在仓库根目录使用 Node 24 运行。浏览器检查需要 Playwright 和 Chromium；可用 `TASK_LINKS_CHROME` 指定浏览器路径。测试使用临时数据库和模拟会话。

Run from the repository root with Node 24. The browser check requires Playwright and Chromium; set `TASK_LINKS_CHROME` to override the executable. Tests use temporary databases and synthetic chats.

```sh
node --test scripts/test-task-links.mjs apps/codex-plus-manager/src/task-board.test.ts
node scripts/check-task-session-links.cjs
```
