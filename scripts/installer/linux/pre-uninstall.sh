#!/bin/sh
# 系统包移除脚本通常以 root 运行。只为包管理器明确提供的发起用户执行清理。
set -eu
caller_uid="${SUDO_UID:-${PKEXEC_UID:-}}"
case "$caller_uid" in
    ""|0|*[!0-9]*)
        echo "卸载前，请每位使用过本地网关的用户在自己的桌面会话中执行 codex-plus-plus --codex-plus-uninstall-cleanup。" >&2
        exit 0
        ;;
esac
caller="$(id -nu "$caller_uid")"
if [ "$(id -u "$caller")" != "$caller_uid" ]; then
    echo "无法确认卸载发起用户，请先以该用户身份恢复直连。" >&2
    exit 1
fi
# 清掉管理员的路径覆盖，再由 runuser 初始化发起用户的环境。恢复失败时返回非零。
exec env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin runuser -u "$caller" -- \
    /usr/bin/codex-plus-plus --codex-plus-uninstall-cleanup
