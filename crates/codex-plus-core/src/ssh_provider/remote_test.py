"""cargo test 调用，所有文件都在 Rust 传进来的临时主目录下，不启动 SSH。"""
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tomllib

script, root = sys.argv[1], Path(sys.argv[2])
assert Path.home() == root
module = runpy.run_path(script)
token = "1" * 64
listener = root / "tcp"
listener.write_text("header\n0: 0100007F:DEAD 0 0A\n")
assert module["loopback_only"](0xDEAD, [listener])
listener.write_text("header\n0: 00000000:DEAD 0 0A\n")
assert not module["loopback_only"](0xDEAD, [listener])
assert not module["loopback_only"](0xBEAD, [listener])

home = root / ".codex"
home.mkdir(mode=0o700)
path = home / "config.toml"
backup = home / "config.toml.codex-plus-ssh.bak"
state = home / ".codex-plus-ssh.session"
original = b"# keep\r\nmodel_provider = 'mine' # keep\r\nmodel = 'my-model'\r\n[model_providers.mine]\r\nname = 'Mine'\r\n[mcp_servers.test]\r\ncommand = 'a'\r\n"
path.write_bytes(original)
auth = home / "auth.json"
auth.write_bytes(b"untouched")

driver = """
import runpy, sys
run = runpy.run_path(sys.argv[1])['run']
run.__globals__['loopback_only'] = lambda port: True
run()
"""


def start(expected="ready"):
    proc = subprocess.Popen([sys.executable, "-IBu", "-c", driver, script], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    proc.stdin.write(("55115 " + token + "\n").encode())
    proc.stdin.flush()
    assert proc.stdout.readline() == (expected + "\n").encode()
    return proc


def stop(proc, expected=b"restored\n"):
    out, _ = proc.communicate(timeout=4)
    assert proc.returncode == 0 and out == expected


proc = start()
active = tomllib.loads(path.read_text())
assert active["model_provider"] == "codex_plus_ssh"
assert active["model_providers"]["codex_plus_ssh"]["base_url"] == "http://127.0.0.1:55115/v1"
assert active["mcp_servers"]["test"]["command"] == "a"
assert active["model"] == "my-model"
assert backup.read_bytes() == original and token not in state.read_text()
assert all((f.stat().st_mode & 0o077) == 0 for f in [backup, path, state])
stop(start("busy"), b"")
stop(proc)
assert path.read_bytes() == original and not json.loads(state.read_text())["active"]
proc = start()
path.write_bytes(path.read_bytes() + b"\n[projects.demo]\ntrust_level = 'trusted'\n")
stop(proc)
restored = tomllib.loads(path.read_text())
assert restored["projects"]["demo"]["trust_level"] == "trusted"
assert restored["model_provider"] == "mine"
assert token not in path.read_text() and "codex_plus_ssh" not in restored["model_providers"]

# 模拟远端进程消失，重新取得锁后应先恢复上一次的备份。
prior = path.read_bytes()
proc = start()
proc.kill()
proc.wait(timeout=4)
stop(start())
assert path.read_bytes() == prior
proc = start()
edited = path.read_bytes().replace(b"Codex++ SSH", b"manual")
path.write_bytes(edited)
stop(proc, b"conflict\n")
assert path.read_bytes() == edited and backup.read_bytes() == prior
stop(start("conflict"), b"")
assert path.read_bytes() == edited and auth.read_bytes() == b"untouched"
for invalid in [b"model_provider = [", b"profile='work'", b"[model_providers.codex_plus_ssh]\n", b"model_provider=2"]:
    try:
        module["overlay"](invalid, 55115, token)
    except ValueError:
        pass
    else:
        raise AssertionError()
for plain in [b"", b"model='mine'\n", b'[profiles.a]\nmodel_provider="external"\n']:
    active = tomllib.loads(module["overlay"](plain, 55115, token).decode())
    assert active["model_provider"] == "codex_plus_ssh"
other = home / "link.toml"
os.symlink(path, other)
try:
    module["read_file"](other)
except OSError:
    pass
else:
    raise AssertionError()
