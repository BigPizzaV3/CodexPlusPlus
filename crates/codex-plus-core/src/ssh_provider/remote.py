"""OpenSSH 在远端执行。配置和备份只留在远端，stdout 只给状态码。"""
import copy
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import select
import stat
import sys
import tempfile

try:
    import tomllib
except ImportError:
    print("python", flush=True)
    sys.exit(1)

NAME = "codex_plus_ssh"
BEGIN = "# Codex++ SSH provider begin v1"
END = "# Codex++ SSH provider end v1"
ROOT = 'model_provider = "codex_plus_ssh"'
LIMIT = 2 * 1024 * 1024
KEY_LINE = re.compile(r'''^[ \t]*(?:model_provider|"model_provider"|'model_provider')[ \t]*=''')


def loopback_only(port, tables=("/proc/net/tcp", "/proc/net/tcp6")):
    # sshd GatewayPorts 可能覆盖 -R 的监听地址。不能验证就不写任何配置。
    found = False
    for path in tables:
        if not Path(path).exists():
            continue
        for line in Path(path).read_text().splitlines()[1:]:
            fields = line.split()
            address, number = fields[1].split(":")
            if int(number, 16) == port and fields[3] == "0A":
                if address != "0100007F":
                    return False
                found = True
    return found


def read_file(path):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return None
    with os.fdopen(fd, "rb") as file:
        info = os.fstat(file.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
                or info.st_nlink != 1 or info.st_size > LIMIT):
            raise ValueError()
        data = file.read(LIMIT + 1)
        if len(data) > LIMIT:
            raise ValueError()
        return data


def atomic_write(path, data, previous):
    if read_file(path) != previous:
        raise ValueError()
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=".codex-plus-ssh-")
    with os.fdopen(fd, "wb") as file:
        file.write(data)
        file.flush()
        os.fsync(file.fileno())
    if read_file(path) != previous:
        raise ValueError()
    os.replace(tmp, path)


def replace_root(text, value):
    """只操作根级单行键，靠整份 TOML 语义对比避开多行字符串及子表。"""
    before = tomllib.loads(text)
    after = copy.deepcopy(before)
    if value is None:
        after.pop("model_provider", None)
    else:
        after["model_provider"] = value
    if before == after:
        return text
    if "model_provider" not in before:
        if value != NAME:
            raise ValueError()
        return ROOT + "\n" + text
    lines = text.splitlines(keepends=True)
    candidates = [i for i, line in enumerate(lines) if KEY_LINE.match(line)]
    if len(candidates) > 16:
        raise ValueError()
    for i in candidates:
        newline = "\r\n" if lines[i].endswith("\r\n") else "\n"
        replacement = "" if value is None else "model_provider = " + json.dumps(value, ensure_ascii=False) + newline
        candidate = "".join(lines[:i] + [replacement] + lines[i+1:])
        try:
            if tomllib.loads(candidate) == after:
                return candidate
        except tomllib.TOMLDecodeError:
            continue
    raise ValueError()


def overlay(original, port, token):
    text = original.decode("utf-8")
    before = tomllib.loads(text)
    if (NAME in before.get("model_providers", {}) or before.get("model_provider") == NAME
            or BEGIN in text or END in text or "profile" in before):
        raise ValueError()
    if not isinstance(before.get("model_provider", ""), str):
        raise ValueError()
    if not re.fullmatch("[0-9a-f]{64}", token) or not 1024 <= port <= 65535:
        raise ValueError()
    fields = {
        "name": "Codex++ SSH",
        "base_url": "http://127.0.0.1:%d/v1" % port,
        "wire_api": "responses",
        "requires_openai_auth": False,
        "experimental_bearer_token": token,
        "supports_websockets": False,
    }
    lines = [BEGIN, "[model_providers." + NAME + "]"]
    lines.extend(key + " = " + json.dumps(value) for key, value in fields.items())
    lines.extend([END, ""])
    managed = replace_root(text, NAME) + "\n" + "\n".join(lines)
    expected = copy.deepcopy(before)
    expected["model_provider"] = NAME
    expected.setdefault("model_providers", {})[NAME] = fields
    if tomllib.loads(managed) != expected or len(managed.encode()) > LIMIT:
        raise ValueError()
    return managed.encode()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def restore(path, original, installed, block_hash):
    live = read_file(path)
    if live == original:
        return
    if not live:
        raise ValueError()
    if digest(live) == installed:
        atomic_write(path, original, live)
        return
    # Codex 可能在运行中更新项目或模型设置，不可覆盖其他改动。
    text = live.decode("utf-8")
    if text.count(BEGIN) != 1 or text.count(END) != 1:
        raise ValueError()
    block = text[text.index(BEGIN):text.index(END) + len(END)]
    if digest(block.encode()) != block_hash:
        raise ValueError()
    before = tomllib.loads(text)
    old = tomllib.loads(original.decode("utf-8"))
    if before.get("model_provider") != NAME:
        raise ValueError()
    del before["model_providers"][NAME]
    if not before["model_providers"] and "model_providers" not in old:
        del before["model_providers"]
    without = text.replace(block, "", 1)
    if tomllib.loads(without) != before:
        raise ValueError()
    restored = replace_root(without, old.get("model_provider"))
    atomic_write(path, restored.encode(), live)


def run():
    port, token = sys.stdin.buffer.readline(128).decode("ascii").strip().split()
    port = int(port)
    if not loopback_only(port):
        print("binding", flush=True)
        return
    home = Path.home() / ".codex"
    if (not home.is_dir() or home.is_symlink() or home.stat().st_uid != os.getuid()
            or home.stat().st_mode & 0o022):
        raise ValueError()
    path = home / "config.toml"
    backup = home / "config.toml.codex-plus-ssh.bak"
    state = home / ".codex-plus-ssh.session"
    lock = os.open(home / ".codex-plus-ssh.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print("busy", flush=True)
        return
    last = read_file(state)
    saved = read_file(backup)
    if last is not None:
        record = json.loads(last)
        if record.get("version") != 1 or saved is None or digest(saved) != record["before"]:
            raise ValueError()
        if record["active"]:
            try:
                restore(path, saved, record["installed"], record["block"])
            except Exception:
                print("conflict", flush=True)
                return
    elif saved is not None:
        raise ValueError()
    previous = read_file(path)
    original = previous or b""
    managed = overlay(original, port, token)
    block = managed[managed.index(BEGIN.encode()):managed.index(END.encode()) + len(END)]
    record = {"version": 1, "before": digest(original), "active": True,
              "installed": digest(managed), "block": digest(block)}
    stamp = json.dumps(record).encode()
    atomic_write(backup, original, saved)
    atomic_write(state, stamp, last)
    atomic_write(path, managed, previous)
    try:
        print("ready", flush=True)
        # stdin 关闭、心跳丢失或用户主动停止时都还原。
        while select.select([sys.stdin], [], [], 45)[0] and sys.stdin.buffer.readline(16) == b"ping\n":
            pass
    finally:
        try:
            restore(path, original, record["installed"], record["block"])
            record["active"] = False
            atomic_write(state, json.dumps(record).encode(), stamp)
            print("restored", flush=True)
        except Exception:
            print("conflict", flush=True)


if __name__ == "__main__":
    try:
        run()
    except Exception:
        print("invalid", flush=True)
