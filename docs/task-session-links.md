# 任务面板：关联多个会话 / Link multiple chats to a task

在内置任务面板选中任务，点 **关联已有会话**，勾选本机未归档的会话后点 **关联**。每页 20 条，按最近活动排序。可以用侧栏名称、标题、首条消息、项目路径和 ID 模糊搜索，例如用「演文 PPT」找「演示文稿 PPT」。翻页和换关键词时保留勾选。点对话行返回会话；**解除**只移除这个任务的手动关联。

Select a task in the built-in task board and click **关联已有会话**. Search unarchived local chats by sidebar name, title, first message, project path or ID. Results show 20 chats per page. Selections survive page and query changes. Click a row to open the chat in this window. **解除** removes the manual link from this task without deleting the chat.

| 新增会话 / Start | 选择会话 / Select | 汇总 / Track |
| --- | --- | --- |
| ![任务详情](images/task-session-links/board.png) | ![跨页选择](images/task-session-links/picker.png) | ![会话状态](images/task-session-links/detail.png) |

## 状态规则 / Status rules

- 保留新草稿开头的 `[T-编号]` 并手动发送，面板会自动识别。待验收任务在确认填入草稿后回到进行中；放弃草稿时点 **取消等待**。没有匹配的项目时，请在发送前手动选择。
- 面板打开时刷新；关闭后停止，下次打开时补读进展。手动和自动关联按 ID 去重。只响应进入当前状态后的新事件。关联已经结束的旧会话不会直接送验；没有会话在跑、手动关联的都正常结束，并且有新完成事件才待验收。手动关联的会话中断、未开始或状态未知都不算完成；带编号自动认回的会话中断后，另一个会话做完即可送验。卡住、完成和已取消不会被自动移动。
- 关联 ID 和时间保存在任务文件的 `linkedThreads` 字段。无需安装拓展。试用过早期独立拓展的用户，请先停用旧拓展再使用此版本，并重新关联原有会话。不会自动导入旧拓展的本地存储。

Keep the `[T-number]` prefix when sending a new draft. A confirmed draft moves a task in review back to in progress. Click **取消等待** if you discard it. Choose the project manually if no unique match is available.

The board refreshes while open and catches up when reopened. Manual links and marker-based chats count once per ID. Only new events can advance a task. Linking a past completion does not trigger review. A task moves to review when nothing is running, every manually linked chat has finished successfully and there is a fresh completion. An interrupted, idle or unavailable linked chat holds the task back. An interrupted marker-based chat does not, once another chat finishes after it. Blocked, done and cancelled tasks stay put.

The task file stores IDs and link timestamps in `linkedThreads`. No extension is needed. If you tested the standalone prototype, disable it before using this build and re-link its chats. Prototype storage is not imported automatically.
