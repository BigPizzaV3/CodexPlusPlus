"""只使用合成消息、临时状态目录和模拟的 stdio/网关。"""

import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import codex_wechat as bridge


def event(method, turn, thread="thread", **fields):
    return {"method": method, "params": {"threadId": thread, "turnId": turn, **fields}}


def answer(turn, text, thread="thread"):
    return event("item/completed", turn, thread, item={
        "type": "agentMessage", "phase": "final_answer", "text": text,
    })


def finished(turn):
    return {"method": "turn/completed", "params": {
        "threadId": "thread", "turn": {"id": turn, "status": "completed"},
    }}


def incoming(number, text="/ping", peer="peer"):
    return {
        "message_id": number, "from_user_id": peer, "context_token": "fixture-context",
        "item_list": [{"type": 1, "text_item": {"text": text}}],
    }


class WechatTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.cfg = bridge.BridgeConfig(
            base_url="http://fixture.invalid", token="fixture", state_dir=Path(directory.name),
            account_id="bot", allow_user_ids={"peer"}, enable_typing=False,
            retry_delay_seconds=0, backoff_delay_seconds=0,
            codex=bridge.CodexConfig(app_server_command="fixture", timeout_seconds=1),
        )
        for mocked in (
            patch.object(bridge, "LOG_FILE", None),
            patch.object(bridge, "log"),
            patch.object(bridge.urllib.request, "urlopen", side_effect=AssertionError("network")),
            patch.object(bridge.subprocess, "Popen", side_effect=AssertionError("process")),
        ):
            mocked.start()
            self.addCleanup(mocked.stop)

    def test_early_completion_and_stale_turn_events(self):
        runner = bridge.CodexRunner(self.cfg)
        client = runner.app_server
        client.threads["peer"] = "thread"

        def send(request):
            self.assertEqual(request["method"], "turn/start")
            for message in [
                event("item/started", "current", item={"id": "new", "type": "agentMessage", "phase": "final_answer"}),
                event("item/started", "old", item={"id": "old", "type": "agentMessage", "phase": "final_answer"}),
                event("item/agentMessage/delta", "current", itemId="new", delta="current answer"),
                answer("old", "stale"), answer("current", "wrong thread", thread="other"),
                finished("old"), finished("current"),
                {"id": request["id"], "result": {"turn": {"id": "current"}}},
            ]:
                client.messages.put(message)

        with patch.object(client, "_start"), patch.object(client, "_send", send), patch.object(bridge, "run_codex") as fallback:
            self.assertEqual(runner.run("peer", "hello"), "current answer")
            fallback.assert_not_called()
        for message in (answer("new", "new answer"), answer("old", "late answer"), finished("new")):
            client.messages.put(message)
        self.assertEqual(client._collect_turn("thread", "new"), "new answer")

    def test_only_before_dispatch_failure_can_fall_back(self):
        runner = bridge.CodexRunner(self.cfg)
        client = runner.app_server
        with patch.object(bridge, "run_codex", return_value="exec") as fallback:
            with patch.object(client, "_start", side_effect=OSError()):
                self.assertEqual(runner.run("peer", "one"), "exec")
            client.threads["peer"] = "thread"
            with patch.object(client, "_start"), patch.object(client, "_request", side_effect=TimeoutError()):
                self.assertEqual(runner.run("peer", "two"), bridge.TURN_UNCONFIRMED)
            with patch.object(client, "_start"), patch.object(client, "_request", return_value={"turn": {"id": "id"}}), \
                    patch.object(client, "_collect_turn", side_effect=RuntimeError()):
                self.assertEqual(runner.run("peer", "three"), bridge.TURN_UNCONFIRMED)
            fallback.assert_called_once_with(self.cfg, "one")

    def test_restart_replaces_reader_queue_and_ephemeral_thread(self):
        client = bridge.AppServerCodexClient(self.cfg)
        self.addCleanup(client.close)
        client.threads["peer"] = "gone"
        client.proc = Mock()
        client.proc.poll.return_value = 1
        old_queue = client.messages
        client.early_events.append(answer("current", "old"))
        proc = Mock(stdout=[], stderr=[])
        proc.poll.return_value = None
        methods = []

        def send(request):
            method = request["method"]
            methods.append(method)
            result = {}
            if method == "thread/start":
                result = {"thread": {"id": "thread"}}
            elif method == "turn/start":
                self.assertEqual(request["params"]["threadId"], "thread")
                result = {"turn": {"id": "current"}}
                old_queue.put(answer("current", "late"))
                old_queue.put(finished("current"))
                client.messages.put(answer("current", "fresh"))
                client.messages.put(finished("current"))
            client.messages.put({"id": request["id"], "result": result})

        with patch.object(bridge.subprocess, "Popen", return_value=proc), patch.object(client, "_send", send):
            for _ in range(2):
                self.assertEqual(client.run("peer", "hello"), "fresh")
        self.assertEqual(methods, ["initialize", "thread/start", "turn/start", "turn/start"])
        self.assertIsNot(old_queue, client.messages)

    def test_interrupted_batch_resumes_from_old_cursor_and_keeps_confirmations(self):
        (self.cfg.state_dir / "get_updates_buf.txt").write_text("before")
        cursors, deliveries = [], []
        batch = [incoming(index, f"/codex {index}") for index in (1, 2, 3)]

        def api(base, endpoint, payload, token, timeout):
            if endpoint == bridge.EP_GET_UPDATES:
                cursors.append(payload["get_updates_buf"])
                if len(cursors) > 2:
                    raise KeyboardInterrupt
                return {"ret": 0, "get_updates_buf": "after", "msgs": batch}
            self.assertEqual(endpoint, bridge.EP_SEND_MESSAGE)
            msg = payload["msg"]
            deliveries.append((msg["client_id"], msg["item_list"][0]["text_item"]["text"]))
            if len(deliveries) == 2:
                raise KeyboardInterrupt
            return {"ret": 0}

        with patch.object(bridge, "api_post", api), patch.object(bridge.CodexRunner, "run", side_effect=["one", "two", "three"]) as run:
            bridge.poll_loop(self.cfg)
            self.assertEqual(bridge.load_sync_buf(self.cfg), "before")
            bridge.poll_loop(self.cfg)
            self.assertEqual(run.call_count, 3)
        self.assertEqual(cursors, ["before", "before", "after"])
        self.assertEqual([text for _, text in deliveries], ["one", "two", "two", "three"])
        self.assertEqual(deliveries[1], deliveries[2])
        self.assertTrue(all(entry is None for entry in bridge.load_progress(self.cfg).values()))
        self.cfg.account_id = "other"
        self.assertEqual(bridge.load_sync_buf(self.cfg), "")

    def test_business_rejection_retries_only_unconfirmed_chunks(self):
        self.cfg.max_reply_chars = 3
        runner = Mock()
        runner.run.return_value = "abcdefghi"
        msg = incoming(5, "/codex hello")
        responses = [{"ret": 0}, {"errcode": 3}, {"ret": -1}, {"ret": 0}, {"errcode": 0}]
        with patch.object(bridge, "api_post", side_effect=responses) as post:
            for _ in range(2):
                with self.assertRaisesRegex(RuntimeError, "sendmessage"):
                    bridge.process_message(self.cfg, runner, msg, bridge.load_progress(self.cfg))
            for _ in range(2):
                bridge.process_message(self.cfg, runner, msg, bridge.load_progress(self.cfg))
        runner.run.assert_called_once()
        sends = [call.args[2]["msg"] for call in post.call_args_list]
        self.assertEqual([msg["item_list"][0]["text_item"]["text"] for msg in sends], ["abc", "def", "def", "def", "ghi"])
        self.assertEqual(len({msg["client_id"] for msg in sends}), 3)
        if os.name == "posix":
            self.assertEqual((bridge.account_state_dir(self.cfg) / "messages.json").stat().st_mode & 0o077, 0)
        self.cfg.account_id = "other"
        self.assertEqual(bridge.load_progress(self.cfg), {})

    def test_interrupted_execution_reports_uncertainty_without_replaying(self):
        runner = Mock()
        runner.run.side_effect = KeyboardInterrupt
        msg = incoming(7, "/codex work")
        with self.assertRaises(KeyboardInterrupt):
            bridge.process_message(self.cfg, runner, msg, {})
        with patch.object(bridge, "api_post", return_value={"ret": 0}) as post:
            bridge.process_message(self.cfg, runner, msg, bridge.load_progress(self.cfg))
        self.assertEqual(post.call_args.args[2]["msg"]["item_list"][0]["text_item"]["text"], bridge.TURN_UNCONFIRMED)
        runner.run.assert_called_once()

    def test_state_write_failures_keep_dispatch_and_delivery_in_order(self):
        msg = incoming(9, "/codex work")
        seen = {}
        runner = Mock()
        runner.run.return_value = "ready"
        with patch.object(bridge, "save_progress", side_effect=OSError("disk full")):
            with self.assertRaises(OSError):
                bridge.process_message(self.cfg, runner, msg, seen)
        runner.run.assert_not_called()
        self.assertFalse(seen)

        write = bridge.save_progress
        failed = False
        cursors, sent = [], []

        def save(cfg, progress):
            nonlocal failed
            if not failed and progress[bridge.message_key(msg)] is None:
                failed = True
                raise OSError("disk full")
            write(cfg, progress)

        def api(base, endpoint, payload, token, timeout):
            if endpoint == bridge.EP_SEND_MESSAGE:
                sent.append(payload["msg"]["client_id"])
                return {"ret": 0}
            cursors.append(payload["get_updates_buf"])
            if len(cursors) > 2:
                raise KeyboardInterrupt
            return {"msgs": [msg], "get_updates_buf": "after"}

        with patch.object(bridge, "save_progress", save), patch.object(bridge, "api_post", api), \
                patch.object(bridge, "CodexRunner", return_value=runner):
            bridge.poll_loop(self.cfg)
        runner.run.assert_called_once()
        self.assertEqual(cursors, ["", "", "after"])
        self.assertEqual(len(sent), 1)
        self.assertIsNone(bridge.load_progress(self.cfg)[bridge.message_key(msg)])

    def test_pending_private_reply_respects_revoked_contact(self):
        msg = incoming(10, "/codex work")
        runner = Mock()
        runner.run.return_value = "private"
        with patch.object(bridge, "api_post", return_value={"ret": 1}):
            with self.assertRaises(RuntimeError):
                bridge.process_message(self.cfg, runner, msg, {})
        self.cfg.allow_user_ids.clear()
        with patch.object(bridge, "api_post") as post:
            bridge.process_message(self.cfg, runner, msg, bridge.load_progress(self.cfg))
            post.assert_not_called()
        self.assertIsNone(bridge.load_progress(self.cfg)[bridge.message_key(msg)])


if __name__ == "__main__":
    unittest.main()
