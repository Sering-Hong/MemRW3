import importlib.util
import pathlib
import unittest
import json
import socket
import threading
import tempfile
import subprocess
import sys
from unittest import mock

spec = importlib.util.spec_from_file_location("memrw3_mcp", pathlib.Path(__file__).with_name("memrw3_mcp.py"))
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)

READ_ONLY = {"list_sessions", "get_status", "list_variables", "read_variables", "get_history", "list_chart_curves",
             "list_captures", "get_capture", "history_summary", "get_write_permissions", "get_write_result",
             "search_symbols", "list_table"}

class ProtocolTests(unittest.TestCase):
    def test_handshake_and_readonly_tools(self):
        result = m.dispatch({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"protocolVersion":"2024-11-05"}})
        self.assertEqual(result["result"]["protocolVersion"], "2024-11-05")
        tools = m.dispatch({"id":2, "method":"tools/list"})["result"]["tools"]
        self.assertEqual({t["name"] for t in tools}, {"list_sessions", "get_status", "list_variables", "read_variables", "get_history", "list_chart_curves", "list_captures", "get_capture", "set_trigger", "history_summary", "export_history", "search_symbols", "list_table", "add_variables", "remove_variables", "set_variables_enabled", "set_table_refresh", "set_curve", "clear_chart", "set_plugin_paused", "set_acquisition", "connect", "disconnect", "delete_captures", "save_captures", "load_config", "save_config", "load_elf", "get_write_permissions", "write_variable", "get_write_result", "pid_begin", "pid_snapshot", "pid_apply", "pid_accept", "pid_rollback", "pid_end"})
        self.assertTrue(all(t["annotations"]["readOnlyHint"] for t in tools if t["name"] not in ("write_variable", "export_history", "set_trigger") and t["name"] in READ_ONLY and not t["name"].startswith("pid_")))
        self.assertFalse(next(t for t in tools if t["name"] == "write_variable")["annotations"]["readOnlyHint"])

    def test_notifications_have_no_response(self):
        self.assertIsNone(m.dispatch({"jsonrpc":"2.0", "method":"notifications/initialized"}))

    def test_unknown_write_tool_is_rejected(self):
        result = m.dispatch({"id":3,"method":"tools/call","params":{"name":"write_variable","arguments":{}}})
        self.assertTrue(result["result"]["isError"])

    def test_missing_session_and_bad_arguments_are_errors(self):
        for arguments in [{"session_id":"does-not-exist"}, {"session_id":[]}]:
            result = m.dispatch({"id":4,"method":"tools/call","params":{"name":"get_status","arguments":arguments}})
            self.assertTrue(result["result"]["isError"])

    def test_batch_and_invalid_requests_are_rejected(self):
        self.assertEqual(m.dispatch([])["error"]["code"], -32600)
        self.assertEqual(m.dispatch({"id":5,"method":"tools/call","params":[]})["error"]["code"], -32602)

class WriteToolTests(unittest.TestCase):
    def test_write_arguments_are_required_and_preserve_exact_strings(self):
        definition = next(t for t in m.TOOLS if t["name"] == "write_variable")
        self.assertFalse(definition["annotations"]["readOnlyHint"])
        self.assertTrue(definition["annotations"]["destructiveHint"])
        with self.assertRaises(ValueError):
            m.call_tool("write_variable", {"variable_id":0,"value":"2"})
        args = {"variable_id":0,"value":"18446744073709551615","expected_value":"0","request_key":"write-1"}
        with mock.patch.object(m,"select_session",return_value={}), mock.patch.object(m,"query_local",return_value={"state":"pending"}) as query:
            self.assertEqual(m.call_tool("write_variable",args)["state"],"pending")
            self.assertEqual(query.call_args.args[2]["value"],"18446744073709551615")

class HistoryToolTests(unittest.TestCase):
    def test_history_summary_routes_through_readonly_history_batch(self):
        reply = {"curves": [{"variable_id": 5, "curve_name": "speed", "t": [1.0, 1.005], "v": [2.0, 4.0]}]}
        with mock.patch.object(m, "select_session", return_value={}), mock.patch.object(m, "query_local", return_value=reply) as query:
            result = m.call_tool("history_summary", {"ids": [5], "seconds": 5})
        self.assertEqual(result["curves"][0]["mean"], 3.0)
        self.assertEqual(query.call_count, 1)
        self.assertEqual(query.call_args.args[1], "get_history_batch")
        self.assertEqual(query.call_args.args[2], {"ids": [5], "seconds": 5.0, "limit": 10000})

    def test_set_trigger_is_host_state_only_and_passes_arguments(self):
        definition = next(t for t in m.TOOLS if t["name"] == "set_trigger")
        self.assertFalse(definition["annotations"]["readOnlyHint"])
        self.assertFalse(definition["annotations"]["destructiveHint"])
        args = {"variable_id": 3, "edge": "Equals", "threshold": 5, "arm": True}
        with mock.patch.object(m, "select_session", return_value={}), mock.patch.object(m, "query_local", return_value={"armed": True}) as query:
            self.assertTrue(m.call_tool("set_trigger", args)["armed"])
        self.assertEqual(query.call_args.args[1:], ("set_trigger", args))

class ControlToolTests(unittest.TestCase):
    def test_control_tools_pass_through_and_are_marked_by_risk(self):
        tools = {t["name"]: t for t in m.TOOLS}
        for name in ("search_symbols", "list_table"):
            self.assertTrue(tools[name]["annotations"]["readOnlyHint"])
        for name in ("remove_variables", "clear_chart", "delete_captures", "load_config"):
            self.assertTrue(tools[name]["annotations"]["destructiveHint"], name)
        for name in ("add_variables", "set_acquisition", "connect", "save_config"):
            self.assertFalse(tools[name]["annotations"]["readOnlyHint"], name)
            self.assertFalse(tools[name]["annotations"]["destructiveHint"], name)
        args = {"items": ["launcher_dial.state", {"path": "dail_motor.speed", "comment": "转速"}], "to": "chart"}
        with mock.patch.object(m, "select_session", return_value={}), mock.patch.object(m, "query_local", return_value={"results": []}) as query:
            m.call_tool("add_variables", args)
        self.assertEqual(query.call_args.args[1:], ("add_variables", args))
        with self.assertRaises(ValueError):
            m.call_tool("set_acquisition", {})

class TransportTests(unittest.TestCase):
    def test_authenticated_loopback_response_and_multiple_instances(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            server = socket.socket()
            server.bind(("127.0.0.1", 0))
            server.listen(1)
            server.settimeout(3)
            port = server.getsockname()[1]
            token = "a" * 64
            session = {"session_id":"test-one", "port":port, "token":token, "pid":1}
            (root / "session-test-one.json").write_text(json.dumps(session), encoding="utf-8")
            def reply():
                with server:
                    connection, _ = server.accept()
                    with connection, connection.makefile("rb") as reader:
                        request = json.loads(reader.readline())
                        self.assertEqual(request["token"], token)
                        self.assertEqual(request["method"], "get_status")
                        connection.sendall(b'{"ok":true,"data":{"connected":false,"readonly":true}}\n')
            thread = threading.Thread(target=reply)
            thread.start()
            with mock.patch.object(m, "session_dir", return_value=root):
                result = m.call_tool("get_status", {})
                self.assertTrue(result["readonly"])
                self.assertFalse(result["connected"])
                listed = m.call_tool("list_sessions", {})
                self.assertNotIn("token", json.dumps(listed))
                self.assertNotIn("port", json.dumps(listed))
                other = dict(session, session_id="test-two")
                (root / "session-test-two.json").write_text(json.dumps(other), encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "session_id"):
                    m.call_tool("get_status", {})
            thread.join(3)
            self.assertFalse(thread.is_alive())

    def test_real_stdio_handshake_and_tool_listing(self):
        requests = [
            {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}},
            {"jsonrpc":"2.0","method":"notifications/initialized"},
            {"jsonrpc":"2.0","id":2,"method":"tools/list"},
            {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"write_variable","arguments":{}}},
        ]
        completed = subprocess.run([sys.executable, str(pathlib.Path(m.__file__))],
            input="".join(json.dumps(r)+"\n" for r in requests), text=True,
            encoding="utf-8", capture_output=True, timeout=5)
        self.assertEqual(completed.returncode, 0, completed.stderr)
        replies = [json.loads(line) for line in completed.stdout.splitlines()]
        self.assertEqual(len(replies), 3)
        self.assertEqual(replies[0]["result"]["protocolVersion"], "2025-06-18")
        self.assertEqual(len(replies[1]["result"]["tools"]), 37)
        self.assertTrue(replies[2]["result"]["isError"])

if __name__ == "__main__":
    unittest.main()
