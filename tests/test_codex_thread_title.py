import io
import json
import os
import sys
import tempfile
import unittest
from argparse import Namespace
from pathlib import Path
from unittest.mock import patch

SCRIPT_DIR = Path(__file__).resolve().parents[1] / "plugins" / "codex-thread-title" / "scripts"
sys.path.insert(0, str(SCRIPT_DIR))

import codex_thread_title as ctt  # noqa: E402


SESSION_ID = "019ed5f4-24cc-72d3-9589-06d5bf79734a"


class FakeResponse:
    def __init__(self, value):
        self.value = value

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc_value, traceback):
        return False

    def read(self):
        return json.dumps(self.value, ensure_ascii=False).encode("utf-8")


class ThreadTitleTests(unittest.TestCase):
    def payload(self, **overrides):
        value = {
            "session_id": SESSION_ID,
            "turn_id": "turn-1",
            "cwd": "/repo",
            "transcript_path": "/repo/session.jsonl",
            "model": "gpt-test",
            "prompt": "请帮我修复 GitNexus MCP 调试问题",
            "last_assistant_message": "已经定位并修复了连接问题。",
        }
        value.update(overrides)
        return value

    def test_local_title_is_short_and_human_readable(self):
        title = ctt.local_title("请帮我修复 GitNexus MCP 调试问题？后面是无关内容")

        self.assertEqual(title, "修复 GitNexus MCP 调试问题")
        self.assertLessEqual(len(title), ctt.MAX_TITLE_LENGTH)

    def test_title_does_not_cut_an_english_word(self):
        title = ctt.local_title("重构 Codex standalone 与 thread title 钩子")

        self.assertEqual(title, "重构 Codex standalone 与")

    def test_title_removes_turn_number_prefix(self):
        title = ctt.local_title("第 4 轮：继续完善 standalone daemon")

        self.assertEqual(title, "继续完善 standalone daemon")

    def test_bootstrap_text_is_ignored(self):
        self.assertTrue(ctt.is_bootstrap_text("# AGENTS.md instructions\nnoise"))
        self.assertTrue(ctt.is_bootstrap_text("<environment_context>noise"))
        self.assertFalse(ctt.is_bootstrap_text("修复当前项目"))

    def test_plugin_data_is_separate_from_codex_home(self):
        with patch.dict(
            os.environ,
            {"CODEX_HOME": "/tmp/codex-home", "PLUGIN_DATA": "/tmp/plugin-data"},
            clear=False,
        ):
            self.assertEqual(ctt.codex_home(), Path("/tmp/codex-home"))
            self.assertEqual(ctt.plugin_data(), Path("/tmp/plugin-data"))

    def test_settings_file_is_overridden_by_environment(self):
        with tempfile.TemporaryDirectory() as td:
            config_path = Path(td) / "config.toml"
            config_path.write_text(
                "[codex_thread_title]\nmodel = 'file-model'\nsummary_interval_seconds = 12\n",
                encoding="utf-8",
            )
            with patch.dict(
                os.environ,
                {
                    "CODEX_THREAD_TITLE_CONFIG": str(config_path),
                    "CODEX_THREAD_TITLE_MODEL": "env-model",
                },
                clear=False,
            ):
                settings = ctt.plugin_settings()

            self.assertEqual(settings.model, "env-model")
            self.assertEqual(settings.summary_interval_seconds, 12)

    def test_auto_mode_uses_local_fallback_without_api_key(self):
        with tempfile.TemporaryDirectory() as td:
            config_path = Path(td) / "config.toml"
            config_path.write_text("summary_mode = 'auto'\n", encoding="utf-8")
            with patch.dict(
                os.environ,
                {"CODEX_THREAD_TITLE_CONFIG": str(config_path)},
                clear=True,
            ):
                title, source = ctt.summarize_dialogue(
                    Path(td),
                    {"kind": "periodic-summary", "api_base": ""},
                    "用户：修复标题调度\n助手：已完成",
                )

            self.assertEqual(title, "修复标题调度")
            self.assertEqual(source, "local-fallback")

    def test_ensure_scheduler_starts_only_one_process(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            process = Namespace(pid=123)
            with patch.object(
                ctt,
                "scheduler_process_is_alive",
                side_effect=lambda pid: pid == 123,
            ):
                with patch.object(ctt.subprocess, "Popen", return_value=process) as popen:
                    self.assertTrue(ctt.ensure_scheduler(root))
                    self.assertFalse(ctt.ensure_scheduler(root))

            popen.assert_called_once()
            self.assertEqual(ctt.load_json(ctt.scheduler_pid_path(root))["pid"], 123)

    def test_first_prompt_creates_model_summary_job(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with patch.object(ctt, "enqueue_job") as enqueue:
                job = ctt.handle_user_prompt(root, self.payload(), enqueue=True)
            state = ctt.load_json(ctt.state_path(root, SESSION_ID))

            self.assertEqual(job["kind"], "first-summary")
            enqueue.assert_called_once_with(root, job)
            self.assertEqual(job["prompt"], "请帮我修复 GitNexus MCP 调试问题")
            self.assertEqual(state["completed_turns"], 0)
            self.assertEqual(state["pending_user"], "请帮我修复 GitNexus MCP 调试问题")
            self.assertEqual(state["title_source"], "local-first-pending")
            self.assertTrue(state["active_turn"])
            self.assertEqual(ctt.load_index(root)[SESSION_ID]["title"], state["title"])

    def test_later_prompt_updates_pending_text_without_duplicate_first_job(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ctt.handle_user_prompt(root, self.payload(), enqueue=False)
            job = ctt.handle_user_prompt(
                root,
                self.payload(prompt="继续检查测试覆盖"),
                enqueue=False,
            )
            state = ctt.load_json(ctt.state_path(root, SESSION_ID))

            self.assertIsNone(job)
            self.assertEqual(state["pending_user"], "继续检查测试覆盖")
            self.assertEqual(state["first_user_prompt"], "请帮我修复 GitNexus MCP 调试问题")

    def test_stop_counts_once_per_turn_and_does_not_use_turn_interval(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ctt.handle_user_prompt(root, self.payload(), enqueue=False)
            for number in range(1, 6):
                if number > 1:
                    ctt.handle_user_prompt(
                        root,
                        self.payload(prompt=f"第 {number} 轮用户问题", turn_id=f"turn-{number}"),
                        enqueue=False,
                    )
                self.assertIsNone(
                    ctt.handle_stop(
                        root,
                        self.payload(
                            turn_id=f"turn-{number}",
                            last_assistant_message=f"第 {number} 轮最终回答",
                        ),
                        enqueue=False,
                    )
                )
            state = ctt.load_json(ctt.state_path(root, SESSION_ID))

            self.assertEqual(state["completed_turns"], 5)
            self.assertEqual(len(state["recent_pairs"]), 5)
            self.assertFalse(state["active_turn"])

    def test_stop_without_root_prompt_is_ignored(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)

            job = ctt.handle_stop(root, self.payload(), enqueue=False)

            self.assertIsNone(job)
            self.assertFalse(ctt.state_path(root, SESSION_ID).exists())

    def test_invalid_assistant_message_does_not_count(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ctt.handle_user_prompt(root, self.payload(), enqueue=False)

            job = ctt.handle_stop(
                root,
                self.payload(last_assistant_message=""),
                enqueue=False,
            )
            state = ctt.load_json(ctt.state_path(root, SESSION_ID))

            self.assertIsNone(job)
            self.assertEqual(state["completed_turns"], 0)
            self.assertFalse(state["active_turn"])

    def test_stop_disables_periodic_scheduler_immediately(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ctt.handle_user_prompt(root, self.payload(), enqueue=False)
            ctt.handle_stop(
                root,
                self.payload(last_assistant_message="已完成", turn_id="turn-1"),
                enqueue=False,
            )
            state = ctt.load_json(ctt.state_path(root, SESSION_ID))
            state.update(
                {
                    "first_summary_at": 100.0,
                    "last_summary_at": 1.0,
                    "summary_queued_at": 0.0,
                }
            )
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), state)

            with patch.object(ctt, "runtime_owner_is_alive", return_value=True):
                with patch.object(ctt, "enqueue_job") as enqueue:
                    self.assertEqual(ctt.scheduler_scan(root, 10_000.0), 0)
            enqueue.assert_not_called()

    def test_new_prompt_reactivates_periodic_scheduler(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ctt.handle_user_prompt(root, self.payload(), enqueue=False)
            ctt.handle_stop(root, self.payload(last_assistant_message="已完成"), enqueue=False)
            ctt.handle_user_prompt(
                root,
                self.payload(prompt="继续做第二阶段", turn_id="turn-2"),
                enqueue=False,
            )
            state = ctt.load_json(ctt.state_path(root, SESSION_ID))
            state.update(
                {
                    "first_summary_at": 100.0,
                    "last_summary_at": 1.0,
                    "summary_queued_at": 0.0,
                }
            )
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), state)
            with patch.object(ctt, "runtime_owner_is_alive", return_value=True):
                with patch.object(ctt, "enqueue_job") as enqueue:
                    self.assertEqual(ctt.scheduler_scan(root, 10_000.0), 1)
            self.assertEqual(enqueue.call_args.args[1]["kind"], "periodic-summary")

    def test_periodic_dialogue_does_not_fall_back_to_recent_pairs(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            state = {
                "session_id": SESSION_ID,
                "transcript_path": "",
                "recent_pairs": [{"user": "旧用户问题", "assistant": "旧助手回答"}],
            }
            job = {"kind": "periodic-summary", "session_id": SESSION_ID}
            with patch.object(ctt, "read_thread_dialogue", side_effect=RuntimeError("closed")):
                self.assertEqual(ctt.read_job_dialogue(root, job, state), "")

    def test_runtime_owner_rejects_reused_pane_and_dead_codex(self):
        state = {
            "tmux_pane_id": "%5",
            "tmux_pane_pid": 77,
            "tmux_pane_pid_start_time": "pane-old",
            "codex_pid": 123,
            "codex_pid_start_time": "codex-old",
        }
        with patch.object(ctt, "process_identity_matches", return_value=True):
            with patch.object(
                ctt,
                "tmux_pane_identity",
                return_value={
                    "tmux_pane_id": "%5",
                    "tmux_pane_pid": 77,
                    "tmux_pane_pid_start_time": "pane-new",
                },
            ):
                self.assertFalse(ctt.runtime_owner_is_alive(state))
        with patch.object(ctt, "process_identity_matches", return_value=False):
            self.assertFalse(ctt.runtime_owner_is_alive({**state, "tmux_pane_id": ""}))

    def test_capture_runtime_owner_records_pane_and_process_identity(self):
        with patch.dict(os.environ, {"TMUX_PANE": "%5"}, clear=False):
            with patch.object(ctt, "runtime_tty", return_value="/dev/pts/5"):
                with patch.object(
                    ctt,
                    "tmux_pane_identity",
                    return_value={
                        "tmux_pane_id": "%5",
                        "tmux_pane_pid": 77,
                        "tmux_pane_pid_start_time": "pane-start",
                    },
                ):
                    with patch.object(ctt, "find_codex_process", return_value=123) as find_process:
                        with patch.object(ctt, "process_start_time", return_value="codex-start"):
                            owner = ctt.capture_runtime_owner()

        find_process.assert_called_once_with(pane_pid=77, tty="/dev/pts/5")
        self.assertEqual(owner["tmux_pane_id"], "%5")
        self.assertEqual(owner["tmux_pane_pid_start_time"], "pane-start")
        self.assertEqual(owner["codex_pid"], 123)
        self.assertEqual(owner["codex_pid_start_time"], "codex-start")

    def test_capture_runtime_owner_falls_back_to_codex_tty(self):
        with patch.dict(os.environ, {"TMUX_PANE": ""}, clear=False):
            with patch.object(ctt, "runtime_tty", return_value="/dev/pts/7"):
                with patch.object(ctt, "find_codex_process", return_value=123) as find_process:
                    with patch.object(ctt, "process_tty", return_value="/dev/pts/7"):
                        with patch.object(ctt, "tmux_pane_for_tty", return_value="%5") as pane_for_tty:
                            with patch.object(
                                ctt,
                                "tmux_pane_identity",
                                return_value={
                                    "tmux_pane_id": "%5",
                                    "tmux_pane_pid": 77,
                                    "tmux_pane_pid_start_time": "pane-start",
                                },
                            ):
                                with patch.object(ctt, "process_start_time", return_value="codex-start"):
                                    owner = ctt.capture_runtime_owner()

        find_process.assert_called_once_with(pane_pid=0, tty="/dev/pts/7")
        pane_for_tty.assert_called_once_with("/dev/pts/7")
        self.assertEqual(owner["tmux_pane_id"], "%5")
        self.assertEqual(owner["codex_pid"], 123)

    def test_update_state_skips_atomic_write_for_noop_mutation(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), {"session_id": SESSION_ID})
            with patch.object(ctt, "atomic_write_json") as write_json:
                state, job = ctt.update_state(
                    root,
                    SESSION_ID,
                    lambda value: (value, None),
                )

            self.assertEqual(state["session_id"], SESSION_ID)
            self.assertIsNone(job)
            write_json.assert_not_called()

    def test_rebuild_index_skips_identical_payload(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ctt.atomic_write_json(
                ctt.state_path(root, SESSION_ID),
                {"session_id": SESSION_ID, "title": "标题", "updated_at": "2026-07-23T00:00:00+0800"},
            )

            self.assertTrue(ctt.rebuild_index(root))
            before = ctt.index_path(root).stat().st_mtime_ns
            self.assertFalse(ctt.rebuild_index(root))
            self.assertEqual(before, ctt.index_path(root).stat().st_mtime_ns)

    def test_owner_hints_bind_uuid_title_before_cwd_fallback(self):
        owner = ctt.owner_for_session_hints(
            SESSION_ID,
            "/repo",
            {
                "panes": [
                    {
                        "tmux_pane_id": "%5",
                        "tmux_pane_pid": 77,
                        "tmux_pane_pid_start_time": "pane-start",
                        "tty": "/dev/pts/5",
                        "cwd": "/repo",
                        "title": f"codex | Ready | {SESSION_ID}",
                    }
                ],
                "processes": [
                    {
                        "pid": 123,
                        "start_time": "codex-start",
                        "tty": "/dev/pts/5",
                        "cwd": "/repo",
                        "argv": ["codex"],
                    }
                ],
            },
        )

        self.assertEqual(owner["tmux_pane_id"], "%5")
        self.assertEqual(owner["codex_pid"], 123)

    def test_owner_hints_reject_ambiguous_cwd(self):
        catalog = {
            "panes": [
                {
                    "tmux_pane_id": "%5",
                    "tmux_pane_pid": 77,
                    "tmux_pane_pid_start_time": "pane-start-1",
                    "tty": "/dev/pts/5",
                    "cwd": "/repo",
                    "title": "codex | Ready",
                },
                {
                    "tmux_pane_id": "%6",
                    "tmux_pane_pid": 78,
                    "tmux_pane_pid_start_time": "pane-start-2",
                    "tty": "/dev/pts/6",
                    "cwd": "/repo",
                    "title": "codex | Ready",
                },
            ],
            "processes": [
                {"pid": 123, "start_time": "codex-1", "tty": "/dev/pts/5", "cwd": "/repo", "argv": ["codex"]},
                {"pid": 124, "start_time": "codex-2", "tty": "/dev/pts/6", "cwd": "/repo", "argv": ["codex"]},
            ],
        }

        self.assertEqual(ctt.owner_for_session_hints(SESSION_ID, "/repo", catalog), {})

    def test_scheduler_marks_unowned_old_turn_inactive(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ctt.atomic_write_json(
                ctt.state_path(root, SESSION_ID),
                {
                    "session_id": SESSION_ID,
                    "root_initialized": True,
                    "active_turn": True,
                    "active_turn_id": "turn-current",
                    "last_activity_at": 1.0,
                    "updated_at": "1970-01-01T00:00:01+0000",
                    "cwd": "/repo",
                },
            )
            with patch.object(ctt, "runtime_owner_is_alive", return_value=False):
                self.assertIsNone(
                    ctt.claim_state_job(
                        root,
                        SESSION_ID,
                        now=10_000.0,
                        owner_catalog={"panes": [], "processes": []},
                    )
                )

            updated = ctt.load_json(ctt.state_path(root, SESSION_ID))
            self.assertFalse(updated["active_turn"])
            self.assertEqual(updated["inactive_reason"], "owner-unavailable")

    def test_provider_lease_blocks_parallel_request_and_reopens_after_success(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self.assertEqual(ctt.acquire_provider_lease(root, 100.0), "ok")
            self.assertEqual(ctt.acquire_provider_lease(root, 101.0), "provider-busy")
            ctt.record_provider_result(root, success=True)
            self.assertEqual(ctt.acquire_provider_lease(root, 102.0), "ok")

    def test_permanent_api_failure_is_not_retryable(self):
        should_retry, delay, source = ctt.retry_policy(
            Path("/tmp"),
            {"content_generation": 1, "summary_failure_count": 0},
            "api-400",
            100.0,
        )

        self.assertFalse(should_retry)
        self.assertEqual(delay, 0.0)
        self.assertEqual(source, "api-400")

    def test_hook_internal_failure_returns_nonzero(self):
        with tempfile.TemporaryDirectory() as td:
            payload = json.dumps(self.payload(hook_event_name="Stop"))
            with patch("sys.stdin", io.StringIO(payload)):
                with patch.object(ctt, "plugin_data", return_value=Path(td)):
                    with patch.object(ctt, "handle_stop", side_effect=RuntimeError("boom")):
                        with patch.object(ctt, "append_log"):
                            result = ctt.hook_command(Namespace(event="stop"))

        self.assertEqual(result, 1)

    def test_log_rotation_keeps_previous_log(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with patch.object(ctt, "LOG_MAX_BYTES", 20):
                ctt.append_log(root, "first log entry")
                ctt.append_log(root, "second log entry")

            self.assertTrue((root / "log" / f"{ctt.LOG_NAME}.1").exists())

    def test_scheduler_can_recover_a_unique_live_owner(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            state = {
                "session_id": SESSION_ID,
                "root_initialized": True,
                "first_summary_at": 100.0,
                "last_summary_at": 1.0,
                "last_activity_at": 9_999.0,
                "content_generation": 4,
                "remote_socket": "/tmp/codex.sock",
                "cwd": "/repo",
                "active_turn": True,
                "active_turn_id": "turn-current",
            }
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), state)
            owner = {
                "tmux_pane_id": "%5",
                "tmux_pane_pid": 77,
                "tmux_pane_pid_start_time": "pane-start",
                "codex_pid": 123,
                "codex_pid_start_time": "codex-start",
            }
            with patch.object(ctt, "runtime_owner_is_alive", side_effect=[False, True, True]):
                with patch.object(ctt, "recover_runtime_owner", return_value=owner):
                    with patch.object(ctt, "enqueue_job") as enqueue:
                        self.assertEqual(ctt.scheduler_scan(root, 10_000.0), 1)

            updated = ctt.load_json(ctt.state_path(root, SESSION_ID))
            self.assertEqual(updated["tmux_pane_id"], "%5")
            self.assertEqual(enqueue.call_args.args[1]["kind"], "periodic-summary")

    def test_thread_dialogue_keeps_visible_messages_and_filters_internal_items(self):
        dialogue = ctt.format_dialogue(
            ctt.thread_messages(
                {
                    "turns": [
                        {
                            "items": [
                                {
                                    "type": "userMessage",
                                    "content": [{"type": "text", "text": "修复标题调度"}],
                                },
                                {"type": "reasoning", "text": "不要发送这段"},
                                {"type": "agentMessage", "text": "已经加入 15 分钟策略。"},
                                {"type": "mcpToolCall", "arguments": "不要发送这段"},
                            ]
                        }
                    ]
                }
            )
        )

        self.assertIn("用户：修复标题调度", dialogue)
        self.assertIn("助手：已经加入 15 分钟策略。", dialogue)
        self.assertNotIn("不要发送这段", dialogue)

    def test_summary_request_uses_fixed_model_and_low_reasoning(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            response = FakeResponse({"output_text": "标题调度实现"})
            with patch.dict(os.environ, {"CRS_OAI_KEY": "test-key"}, clear=False):
                with patch.object(ctt, "provider_settings", return_value=("https://example.test/v1", "CRS_OAI_KEY")):
                    with patch.object(ctt.urllib.request, "urlopen", return_value=response) as urlopen:
                        title, source = ctt.summarize_dialogue(
                            root,
                            {"kind": "periodic-summary", "api_base": ""},
                            "用户：修复标题\n助手：更新调度",
                        )

            request = urlopen.call_args.args[0]
            body = json.loads(request.data.decode("utf-8"))
            self.assertEqual(title, "调度实现")
            self.assertEqual(source, "model-periodic-summary")
            self.assertEqual(body["model"], "gpt-5.6-luna")
            self.assertEqual(body["reasoning"], {"effort": "low"})
            self.assertEqual(urlopen.call_args.kwargs["timeout"], ctt.SUMMARY_REQUEST_TIMEOUT_SECONDS)

    def test_empty_model_output_does_not_create_generic_title(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with patch.dict(os.environ, {"CRS_OAI_KEY": "test-key"}, clear=False):
                with patch.object(ctt, "provider_settings", return_value=("https://example.test/v1", "CRS_OAI_KEY")):
                    with patch.object(ctt.urllib.request, "urlopen", return_value=FakeResponse({})):
                        title, source = ctt.summarize_dialogue(
                            root,
                            {"kind": "periodic-summary", "api_base": ""},
                            "用户：完整对话\n助手：继续处理",
                        )

            self.assertEqual(title, "")
            self.assertEqual(source, "empty-model-output")

    def test_worker_applies_periodic_title_and_records_fingerprint(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            state = {
                "session_id": SESSION_ID,
                "root_initialized": True,
                "first_summary_at": 100.0,
                "content_generation": 3,
                "remote_socket": "/tmp/codex.sock",
                "title": "旧标题",
                "active_turn": True,
                "summary_queued_at": 200.0,
            }
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), state)
            job = {
                "kind": "periodic-summary",
                "session_id": SESSION_ID,
                "remote_socket": "/tmp/codex.sock",
                "content_generation": 3,
                "claimed_at": 200.0,
            }
            job_path = Path(td) / "job.json"
            ctt.atomic_write_json(job_path, job)
            dialogue = "用户：继续改造标题\n助手：完成调度设计"
            with patch.object(ctt, "read_job_dialogue", return_value=dialogue):
                with patch.object(ctt, "summarize_dialogue", return_value=("当前标题调度", "model-periodic-summary")):
                    with patch.object(ctt, "set_thread_name") as set_name:
                        with patch.object(ctt, "runtime_owner_is_alive", return_value=True):
                            with patch.object(ctt, "plugin_data", return_value=root):
                                result = ctt.worker_command(Namespace(job=str(job_path)))

            updated = ctt.load_json(ctt.state_path(root, SESSION_ID))
            self.assertEqual(result, 0)
            set_name.assert_called_once_with("/tmp/codex.sock", SESSION_ID, "当前标题调度")
            self.assertEqual(updated["title"], "当前标题调度")
            self.assertEqual(updated["title_source"], "model-periodic-summary")
            self.assertEqual(updated["last_summary_fingerprint"], ctt.dialogue_fingerprint(dialogue))
            self.assertFalse(job_path.exists())

    def test_worker_keeps_old_title_when_summary_fails(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            state = {
                "session_id": SESSION_ID,
                "root_initialized": True,
                "first_summary_at": 100.0,
                "content_generation": 3,
                "remote_socket": "/tmp/codex.sock",
                "title": "旧标题",
                "title_source": "model-periodic-summary",
                "active_turn": True,
                "summary_queued_at": 200.0,
            }
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), state)
            job_path = Path(td) / "job.json"
            ctt.atomic_write_json(
                job_path,
                {
                    "kind": "periodic-summary",
                    "session_id": SESSION_ID,
                    "remote_socket": "/tmp/codex.sock",
                    "content_generation": 3,
                    "claimed_at": 200.0,
                },
            )
            with patch.object(ctt, "read_job_dialogue", return_value="用户：完整内容\n助手：仍在处理"):
                with patch.object(ctt, "summarize_dialogue", return_value=("", "api-error")):
                    with patch.object(ctt, "set_thread_name") as set_name:
                        with patch.object(ctt, "runtime_owner_is_alive", return_value=True):
                            with patch.object(ctt, "plugin_data", return_value=root):
                                self.assertEqual(ctt.worker_command(Namespace(job=str(job_path))), 0)

            updated = ctt.load_json(ctt.state_path(root, SESSION_ID))
            self.assertEqual(updated["title"], "旧标题")
            self.assertEqual(updated["title_source"], "model-periodic-summary")
            self.assertEqual(updated["summary_queued_at"], 0.0)
            self.assertGreater(updated["summary_retry_after"], 0.0)
            set_name.assert_not_called()

    def test_worker_keeps_old_title_when_full_dialogue_is_empty(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            state = {
                "session_id": SESSION_ID,
                "root_initialized": True,
                "first_summary_at": 100.0,
                "content_generation": 3,
                "remote_socket": "/tmp/codex.sock",
                "title": "旧标题",
                "active_turn": True,
                "summary_queued_at": 200.0,
            }
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), state)
            job_path = Path(td) / "job.json"
            ctt.atomic_write_json(
                job_path,
                {
                    "kind": "periodic-summary",
                    "session_id": SESSION_ID,
                    "remote_socket": "/tmp/codex.sock",
                    "content_generation": 3,
                    "claimed_at": 200.0,
                },
            )
            with patch.object(ctt, "read_job_dialogue", return_value=""):
                with patch.object(ctt, "set_thread_name") as set_name:
                    with patch.object(ctt, "runtime_owner_is_alive", return_value=True):
                        with patch.object(ctt, "plugin_data", return_value=root):
                            self.assertEqual(ctt.worker_command(Namespace(job=str(job_path))), 0)

            updated = ctt.load_json(ctt.state_path(root, SESSION_ID))
            self.assertEqual(updated["title"], "旧标题")
            set_name.assert_not_called()

    def test_queued_periodic_worker_is_discarded_after_stop(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            state = {
                "session_id": SESSION_ID,
                "root_initialized": True,
                "first_summary_at": 100.0,
                "content_generation": 4,
                "remote_socket": "/tmp/codex.sock",
                "title": "旧标题",
                "active_turn": False,
                "summary_queued_at": 200.0,
            }
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), state)
            job_path = Path(td) / "job.json"
            ctt.atomic_write_json(
                job_path,
                {
                    "kind": "periodic-summary",
                    "session_id": SESSION_ID,
                    "remote_socket": "/tmp/codex.sock",
                    "content_generation": 4,
                    "claimed_at": 200.0,
                },
            )
            with patch.object(ctt, "set_thread_name") as set_name:
                with patch.object(ctt, "runtime_owner_is_alive", return_value=True):
                    with patch.object(ctt, "plugin_data", return_value=root):
                        self.assertEqual(ctt.worker_command(Namespace(job=str(job_path))), 0)

            updated = ctt.load_json(ctt.state_path(root, SESSION_ID))
            self.assertEqual(updated["title"], "旧标题")
            self.assertEqual(updated["summary_queued_at"], 0.0)
            set_name.assert_not_called()

    def test_scheduler_claims_due_active_job_and_skips_idle_thread(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            now = 10_000.0
            state = {
                "session_id": SESSION_ID,
                "root_initialized": True,
                "first_summary_at": 100.0,
                "last_summary_at": now - ctt.SUMMARY_INTERVAL_SECONDS - 1,
                "last_activity_at": now - ctt.IDLE_LEASE_SECONDS - 1,
                "content_generation": 4,
                "remote_socket": "/tmp/codex.sock",
                "active_turn": True,
            }
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), state)
            with patch.object(ctt, "runtime_owner_is_alive", return_value=True):
                with patch.object(ctt, "enqueue_job") as enqueue:
                    self.assertEqual(ctt.scheduler_scan(root, now), 1)
            job = enqueue.call_args.args[1]
            self.assertEqual(job["kind"], "periodic-summary")

            claimed = ctt.load_json(ctt.state_path(root, SESSION_ID))
            claimed["summary_queued_at"] = 0.0
            claimed["active_turn"] = False
            ctt.atomic_write_json(ctt.state_path(root, SESSION_ID), claimed)
            with patch.object(ctt, "runtime_owner_is_alive", return_value=True):
                with patch.object(ctt, "enqueue_job") as enqueue:
                    self.assertEqual(ctt.scheduler_scan(root, now), 0)
                    enqueue.assert_not_called()

    def test_extract_response_text(self):
        value = {
            "output": [
                {
                    "type": "message",
                    "content": [{"type": "output_text", "text": "Codex 标题重构"}],
                }
            ]
        }

        self.assertEqual(ctt.extract_response_text(value), "Codex 标题重构")

    def test_atomic_state_file_is_valid_json(self):
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "state.json"
            ctt.atomic_write_json(path, {"title": "测试标题"})

            self.assertEqual(json.loads(path.read_text(encoding="utf-8"))["title"], "测试标题")
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)

    def test_legacy_hook_command_infers_stop_event(self):
        payload = json.dumps(
            self.payload(hook_event_name="Stop", last_assistant_message="")
        )
        with patch("sys.stdin", io.StringIO(payload)):
            with patch.object(ctt, "ensure_scheduler"):
                result = ctt.hook_command(Namespace(event=""))

        self.assertEqual(result, 0)


if __name__ == "__main__":
    unittest.main()
