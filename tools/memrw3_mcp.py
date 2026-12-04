"""MemRW3 MCP bridge with default read/write access to loaded numeric variables; no direct probe access."""
import argparse
import json
import os
import pathlib
import socket
import sys

PROTOCOLS = {"2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"}
MAX_REPLY = 32 * 1024 * 1024


def session_dir():
    base = os.environ.get("LOCALAPPDATA") if os.name == "nt" else os.environ.get("XDG_RUNTIME_DIR", os.path.expanduser("~/.local/state"))
    if not base:
        raise ValueError("LOCALAPPDATA is unavailable")
    return pathlib.Path(base) / "MemRW3" / "ai-readonly"


def sessions():
    result = []
    directory = session_dir()
    if not directory.exists():
        return result
    for path in directory.glob("session-*.json"):
        try:
            if path.stat().st_size > 4096:
                continue
            item = json.loads(path.read_text(encoding="utf-8"))
            if not isinstance(item, dict) or not isinstance(item.get("port"), int) or not 0 < item["port"] < 65536:
                continue
            if not isinstance(item.get("token"), str) or len(item["token"]) != 64:
                continue
            if item.get("session_id") != path.stem.removeprefix("session-"):
                continue
            result.append(item)
        except (OSError, ValueError, TypeError):
            continue
    return result


def select_session(session_id):
    if session_id is not None and not isinstance(session_id, str):
        raise ValueError("session_id must be a string")
    available = sessions()
    if session_id is not None:
        available = [s for s in available if s["session_id"] == session_id]
    if not available:
        raise ValueError("未找到运行中的 MemRW3 接口；请打开默认读写版程序。")
    if len(available) != 1:
        raise ValueError("发现多个 MemRW3 会话，请先 list_sessions，再指定 session_id。")
    return available[0]


def query_local(session, method, arguments):
    request = {"token": session["token"], "method": method, "arguments": arguments}
    payload = json.dumps(request, ensure_ascii=False, allow_nan=False).encode("utf-8") + b"\n"
    if len(payload) > 65536:
        raise ValueError("request too large")
    try:
        with socket.create_connection(("127.0.0.1", session["port"]), timeout=4) as connection:
            connection.settimeout(5)
            connection.sendall(payload)
            with connection.makefile("rb") as reader:
                raw = reader.readline(MAX_REPLY + 1)
        if not raw.endswith(b"\n") or len(raw) > MAX_REPLY:
            raise ValueError("invalid or oversized MemRW3 response")
        response = json.loads(raw)
    except (OSError, ValueError, KeyError) as error:
        # Never include the token or transport request in diagnostics.
        raise ValueError(f"MemRW3 读取失败：{error}；请确认新版软件仍运行且窗口能够响应。") from None
    if not isinstance(response, dict) or not response.get("ok"):
        # The software answered: report its own message, not a transport failure.
        raise ValueError(str(response.get("error", "MemRW3 query failed") if isinstance(response, dict) else "invalid MemRW3 response"))
    if "data" not in response:
        raise ValueError("invalid MemRW3 response")
    return response["data"]


def tool(name, description, properties=None, required=None):
    props = {"session_id": {"type": "string", "description": "多个实例时必须指定，由 list_sessions 获取"}}
    props.update(properties or {})
    return {"name": name, "description": description,
            "inputSchema": {"type": "object", "properties": props, "required": required or [], "additionalProperties": False},
            "annotations": {"readOnlyHint": True, "destructiveHint": False, "idempotentHint": True, "openWorldHint": False}}


TOOLS = [
    {**tool("list_sessions", "列出已启用AI接口的软件实例；不会连接探针。"),
     "inputSchema": {"type": "object", "properties": {}, "additionalProperties": False}},
    tool("get_status", "读取软件连接、采集、暂停、固件和接口状态；不改变软件状态。"),
    tool("list_variables", "列出已加载变量的 ID、名称、中文注释、地址及类型；先搜索再按 ID 读取。", {
        "query": {"type": "string"}, "offset": {"type": "integer", "minimum": 0},
        "limit": {"type": "integer", "minimum": 1, "maximum": 200}}),
    tool("read_variables", "批量读取软件已采集的最新值及原始字节；检查 stale 和时间字段，暂停值不能当实时值。", {
        "ids": {"type": "array", "items": {"type": "integer", "minimum": 0}, "minItems": 1, "maxItems": 128}}, ["ids"]),
    tool("get_history", "读取单个变量 Chart 中保留的原始历史（体积大）。分析数据优先用 history_summary 或 export_history。时间单位秒，每页最多10000点；用返回的 next_before_s 作 before_s 向前翻页。", {
        "variable_id": {"type": "integer", "minimum": 0},
        "seconds": {"type": "number", "exclusiveMinimum": 0, "maximum": 86400},
        "limit": {"type": "integer", "minimum": 1, "maximum": 10000},
        "before_s": {"type": "number", "description": "只取 time_s 小于此值的点，用于向前翻页"},
        "format": {"type": "string", "enum": ["points", "columns"], "description": "columns 返回 t/v 两列数组，体积约为 points 的一半"}}, ["variable_id"]),
    tool("list_chart_curves", "列出 Chart 中的曲线：变量ID、名称、注释、保留点数、首末时间、最近1秒实际采样率，以及软件总采样率 sampling_hz。看数据前先用它确认哪些变量在采、采多快。"),
    tool("list_captures", "列出触发抓取的设置（触发曲线、条件、阈值、前后时长、是否布防、状态）和已抓到的片段摘要（最多保留50个）。"),
    tool("get_capture", "读取一个触发抓取片段：各曲线在触发时刻值、最大/最小及其相对时刻、平均、首末值，以及触发时的表格参数快照。可与另一片段比较参数差异，可导出CSV；默认不返回逐点数据。", {
        "capture_id": {"type": "integer", "minimum": 0},
        "curves": {"type": "array", "items": {"type": "string"}, "maxItems": 64, "description": "只要这些曲线名或变量路径"},
        "compare_with": {"type": "integer", "minimum": 0, "description": "与该片段比较参数快照"},
        "include_params": {"type": "boolean", "description": "默认 true"},
        "include_points": {"type": "boolean", "description": "默认 false；true 时附 t/v 数组"},
        "export": {"type": "boolean", "description": "true 时写 CSV 到 %LOCALAPPDATA%/MemRW3/ai-export"}}, ["capture_id"]),
]

_COND = {"type": "object", "properties": {
    "id": {"type": "integer", "minimum": 0},
    "op": {"type": "string", "enum": ["lt", "le", "gt", "ge", "eq", "ne", "abs_lt", "abs_le", "abs_gt", "abs_ge"]},
    "value": {"type": "number"}}, "required": ["id", "op", "value"], "additionalProperties": False}
TOOLS.extend([
    tool("history_summary", "一次读取多个变量的Chart原始历史，在本机算好后只返回紧凑结果：每条曲线点数、采样间隔中位/p95/最大、断档、min/max/mean/std；可选按状态变量分段统计、按多条件(全部满足)找持续事件、等宽时间桶min/max/mean、均匀重采样表。所有曲线取共同时间窗。只读。", {
        "ids": {"type": "array", "items": {"type": "integer", "minimum": 0}, "minItems": 1, "maxItems": 16, "description": "要统计的变量ID，列顺序即此顺序"},
        "seconds": {"type": "number", "exclusiveMinimum": 0, "maximum": 86400, "description": "最近多少秒，默认30；每条最多10000点"},
        "limit": {"type": "integer", "minimum": 1, "maximum": 10000},
        "segment_by": {"type": "integer", "minimum": 0, "description": "状态变量ID：按其取值连续段分段，给出每段时长与各列min/max/mean"},
        "conditions": {"type": "array", "maxItems": 8, "items": _COND, "description": "事件条件，全部满足的连续区间算一次事件（采样保持对齐）"},
        "min_event_ms": {"type": "number", "minimum": 0, "description": "事件最短持续时间，短于此计入rejected_short"},
        "before_s": {"type": "number", "description": "只看此时刻之前的窗口；传上次结果的 window.start_s 即向前翻一窗"},
        "buckets": {"type": "integer", "minimum": 0, "maximum": 200, "description": "等宽时间桶数，0不输出"},
        "aligned_rows": {"type": "integer", "minimum": 0, "maximum": 500, "description": "均匀重采样行数，0不输出"}}, ["ids"]),
    tool("export_history", "把多个变量的Chart原始历史按时间对齐（采样保持）写成CSV到本机 %LOCALAPPDATA%/MemRW3/ai-export，返回路径和每条曲线统计，不返回逐点数据；保留最近20个文件。只写本机文件，不访问MCU。", {
        "ids": {"type": "array", "items": {"type": "integer", "minimum": 0}, "minItems": 1, "maxItems": 64},
        "seconds": {"type": "number", "exclusiveMinimum": 0, "maximum": 86400},
        "limit": {"type": "integer", "minimum": 1, "maximum": 10000},
        "before_s": {"type": "number"}}, ["ids"]),
    tool("set_trigger", "设置并布防/撤防软件 Chart 的触发抓取（只改上位机界面状态，不写MCU）。省略的字段保持原值；arm 默认 true。触发判据在主机样本上判断，时间分辨率等于主机采样周期。", {
        "variable_id": {"type": "integer", "minimum": 0, "description": "触发曲线的变量ID，必须已在 Chart"},
        "edge": {"type": "string", "enum": ["Rising", "Falling", "Either", "Equals", "Change"], "description": "上升越过/下降越过/任意越过/变为等于/值变化"},
        "threshold": {"type": "number"},
        "pre_ms": {"type": "number", "minimum": 0, "maximum": 600000},
        "post_ms": {"type": "number", "minimum": 1, "maximum": 600000},
        "continuous": {"type": "boolean", "description": "true 时抓到后继续等待下一次"},
        "arm": {"type": "boolean"}}),
])

TOOLS.extend([
    tool("get_write_permissions", "查询全部已加载的可写数值变量及类型界限；无需勾选或启用。"),
    tool("get_write_result", "查询请求的最终执行/读回结果。pending不是成功，uncertain不允许自动重试。", {
        "request_key": {"type":"string","minLength":1,"maxLength":128}}, ["request_key"]),
    tool("write_variable", "按用户明确指令修改任一已加载数值参数，无需人工授权设置。先读取变量和当前值，提交唯一request_key及预期旧值；返回排队状态后必须查询结果。不要自动重试不确定写入。", {
        "variable_id": {"type":"integer","minimum":0},
        "value": {"type":"string","description":"目标值，使用十进制字符串，保留整数精度"},
        "expected_value": {"type":"string","description":"预期旧值，软件将先从目标读取并比较"},
        "permission_epoch": {"type":"integer","minimum":0,"description":"可选授权代次；PID会话必须提供，原生端拒绝旧代次"},
        "request_key": {"type":"string","minLength":1,"maxLength":128,"pattern":"^[A-Za-z0-9_.-]+$"}},
        ["variable_id","value","expected_value","request_key"]),
])
for definition in TOOLS:
    if definition["name"] == "set_trigger":
        definition["annotations"] = {"readOnlyHint":False,"destructiveHint":False,"idempotentHint":True,"openWorldHint":False}
    if definition["name"] == "write_variable":
        definition["annotations"] = {"readOnlyHint":False,"destructiveHint":True,"idempotentHint":False,"openWorldHint":False}



TOOLS.extend([
    tool("pid_begin", "建立通用单组PID调试会话并保存原始基线；不写MCU。三个增益默认可写，max_step属于本轮调参策略。", {
        "bindings":{"type":"object","properties":{role:{"type":"string"} for role in ("kp","ki","kd","target","feedback","output")},
                    "required":["kp","ki","kd","target","feedback","output"],"additionalProperties":False},
        "max_step":{"type":"object","properties":{role:{"type":"string"} for role in ("kp","ki","kd")},"required":["kp","ki","kd"],"additionalProperties":False},
        "guards":{"type":"array","maxItems":16,"items":{"type":"object","properties":{"name":{"type":"string"},"op":{"type":"string","enum":["eq","le","ge"]},"value":{"type":"string"}},"required":["name","op","value"],"additionalProperties":False}},
        "max_age_ms":{"type":"integer","minimum":20,"maximum":1000,"description":"主机观察年龄上限，默认200ms，不代表精确硬件采样年龄"},
        "observe_seconds":{"type":"number","minimum":0.2,"maximum":60},
        "min_interval_seconds":{"type":"number","minimum":0.2,"maximum":60}}, ["bindings","max_step"]),
    tool("pid_snapshot", "读取PID会话的三个增益、目标/反馈/输出及试验状态；过期或安全条件失败时拒绝。", {"tuning_id":{"type":"string"}}, ["tuning_id"]),
    tool("pid_apply", "按明确调参指令每轮只改一个PID增益；基线先落盘，限制单步改变量，复用受控写入。", {
        "tuning_id":{"type":"string"},"gain":{"type":"string","enum":["kp","ki","kd"]},"value":{"type":"string"},"request_key":{"type":"string"}},
        ["tuning_id","gain","value","request_key"]),
    tool("pid_accept", "观察并评价后把本轮PID设为新基线。必须说明依据，不等于软件认证稳定性。", {
        "tuning_id":{"type":"string"},"reason":{"type":"string","minLength":8,"maxLength":2000}}, ["tuning_id","reason"]),
    tool("pid_rollback", "把本轮已确认写入的单个增益恢复到上一基线；先检查三项当前值，拒绝覆盖外部修改。未知或失联时不盲写。", {
        "tuning_id":{"type":"string"},"request_key":{"type":"string"}}, ["tuning_id","request_key"]),
    tool("pid_end", "关闭已解决的PID试验会话；不停止电机、不复位MCU、不改变已接受参数。", {"tuning_id":{"type":"string"}}, ["tuning_id"]),
])
for definition in TOOLS:
    if definition["name"].startswith("pid_"):
        definition["annotations"]["readOnlyHint"] = False
        definition["annotations"]["destructiveHint"] = definition["name"] in ("pid_apply","pid_rollback")
        definition["annotations"]["idempotentHint"] = False


_ITEMS = {"type": "array", "minItems": 1, "maxItems": 64, "description": "变量ID、完整变量路径（如 launcher_dial.state、motor[2].speed），或 {path|variable_id, label, comment}",
          "items": {"anyOf": [{"type": "integer", "minimum": 0}, {"type": "string"},
                              {"type": "object", "properties": {"variable_id": {"type": "integer", "minimum": 0}, "path": {"type": "string"},
                                                                 "label": {"type": "string"}, "comment": {"type": "string"}}, "additionalProperties": False}]}}
_PATH = {"type": "string", "description": "绝对路径"}
CONTROL_TOOLS = [
    tool("search_symbols", "在已加载 ELF 的符号里搜索变量完整路径（空格分隔的关键词须全部命中，不区分大小写）。返回路径、类型、大小、地址；数组给元素个数，字段用 [0] 表示。", {
        "query": {"type": "string"}, "limit": {"type": "integer", "minimum": 1, "maximum": 200},
        "max_depth": {"type": "integer", "minimum": 0, "maximum": 8, "description": "展开结构体的层数，默认4"}}, ["query"]),
    tool("list_table", "列出 Table 里的变量：ID、路径、显示名、注释、是否启用轮询、刷新率、是否同时在 Chart 采集。"),
    tool("add_variables", "按完整变量路径把变量加入 Table / Chart（与界面“添加到 Table / Chart”相同）。结构体加入 Table 时整组展开；加入 Chart 时展开为各数值字段曲线（每项最多32条）。不访问目标，开始采集后才有数据。", {
        "items": _ITEMS, "to": {"type": "string", "enum": ["table", "chart", "both"], "description": "默认 table"}}, ["items"]),
    tool("remove_variables", "从 Table 移除顶层条目和/或从 Chart 移除曲线（与界面删除按钮相同，曲线历史随之丢弃）。Table 只能删顶层条目，删字段请用 set_variables_enabled 关闭。", {
        "items": _ITEMS, "from": {"type": "string", "enum": ["table", "chart", "both"], "description": "默认 both"}}, ["items"]),
    tool("set_variables_enabled", "开/关 Table 里变量的轮询（与勾选框相同）；对结构体条目整组生效。关掉不需要的变量可减轻采集负担。", {
        "items": _ITEMS, "enabled": {"type": "boolean"}}, ["items", "enabled"]),
    tool("set_table_refresh", "设置 Table 变量的刷新率 1..60 Hz（显示与轮询频率）。", {
        "items": _ITEMS, "refresh_hz": {"type": "integer", "minimum": 1, "maximum": 60}}, ["items", "refresh_hz"]),
    tool("set_curve", "修改一条 Chart 曲线：是否显示、名称、注释、保留点数（0=保留全部，N=只留最新N点）。", {
        "variable_id": {"type": "integer", "minimum": 0}, "visible": {"type": "boolean"}, "curve_name": {"type": "string"},
        "comment": {"type": "string"}, "buffer_size": {"type": "integer", "minimum": 0, "maximum": 100000000}}, ["variable_id"]),
    tool("clear_chart", "清空 Chart 全部曲线历史并重置时间基（与“清空”按钮相同）；已抓取的片段保留。"),
    tool("set_plugin_paused", "暂停/恢复 Chart 或 Table 面板的刷新（数据保留，采集本身继续）。", {
        "plugin": {"type": "string", "enum": ["chart", "table"]}, "paused": {"type": "boolean"}}, ["plugin", "paused"]),
    tool("set_acquisition", "开始/暂停采集（与“开始/暂停”按钮相同，只读目标内存）。开始前须已连接。", {
        "running": {"type": "boolean"}}, ["running"]),
    tool("connect", "按软件当前探针设置连接目标（与“连接”按钮相同：普通 attach，不复位、不暂停目标）。异步，之后查 get_status.connected。"),
    tool("disconnect", "断开探针（与“断开”按钮相同），采集随之停止。"),
    tool("delete_captures", "删除触发抓取片段：ids 指定，或 all=true 全部删除。", {
        "ids": {"type": "array", "items": {"type": "integer", "minimum": 0}, "maxItems": 64}, "all": {"type": "boolean"}}),
    tool("save_captures", "把抓取片段保存为 MemRW3 捕获文件（.json，界面“打开…”可载入）。不给 ids 则保存全部。", {
        "path": _PATH, "ids": {"type": "array", "items": {"type": "integer", "minimum": 0}, "maxItems": 64},
        "overwrite": {"type": "boolean"}}, ["path"]),
    tool("load_config", "加载 MemRW3 配置 JSON（替换当前变量、Table、Chart 与工作区）。要求已断开且未在采集；失败时保持原状。", {
        "path": _PATH}, ["path"]),
    tool("save_config", "把当前变量、Table、Chart、触发设置与工作区保存为配置 JSON。已存在的文件需 overwrite=true。", {
        "path": _PATH, "overwrite": {"type": "boolean"}}, ["path"]),
    tool("load_elf", "加载 ELF/AXF 以搜索和添加变量（与界面加载程序相同，不烧录）。已在列表中的变量地址不自动重定位，需重新加载配置。", {
        "path": _PATH}, ["path"]),
]
_DESTRUCTIVE = {"remove_variables", "clear_chart", "delete_captures", "load_config"}
for definition in CONTROL_TOOLS:
    if definition["name"] not in ("search_symbols", "list_table"):
        definition["annotations"] = {"readOnlyHint": False, "destructiveHint": definition["name"] in _DESTRUCTIVE,
                                     "idempotentHint": False, "openWorldHint": False}
TOOLS.extend(CONTROL_TOOLS)


def call_tool(name, arguments):
    definition = next((t for t in TOOLS if t["name"] == name), None)
    if definition is None:
        raise ValueError("Unknown MemRW3 tool")
    if not isinstance(arguments, dict):
        raise ValueError("arguments must be an object")
    schema = definition["inputSchema"]
    if set(arguments) - set(schema["properties"]):
        raise ValueError("unknown arguments")
    if any(key not in arguments for key in schema.get("required", [])):
        raise ValueError("required arguments missing")
    if name.startswith("pid_"):
        import pid_online
        return pid_online.call(name, arguments, call_tool)
    if name in ("history_summary", "export_history", "get_capture"):
        import history_tools
        session = select_session(arguments.get("session_id"))
        query = lambda method, args: query_local(session, method, args)
        args = {k: v for k, v in arguments.items() if k != "session_id"}
        handler = {"history_summary": history_tools.summarize, "export_history": history_tools.export,
                   "get_capture": history_tools.capture}[name]
        return handler(query, args)
    if name == "list_sessions":
        return {"sessions": [{k: s[k] for k in ("session_id", "pid", "started_at_ms", "server_version", "supports_guarded_write") if k in s} for s in sessions()],
                "note": "退出异常时可能留下失效记录；get_status 会检查该会话是否响应。"}
    session = select_session(arguments.get("session_id"))
    return query_local(session, name, {k: v for k, v in arguments.items() if k != "session_id"})


def dispatch(request):
    if not isinstance(request, dict) or not isinstance(request.get("method"), str):
        return {"jsonrpc": "2.0", "id": request.get("id") if isinstance(request, dict) else None,
                "error": {"code": -32600, "message": "Invalid Request"}}
    if "id" not in request:
        return None
    reply = {"jsonrpc": "2.0", "id": request["id"]}
    method = request["method"]
    params = request.get("params", {})
    if not isinstance(params, dict):
        reply["error"] = {"code": -32602, "message": "params must be an object"}
        return reply
    if method == "initialize":
        version = params.get("protocolVersion")
        reply["result"] = {"protocolVersion": version if isinstance(version, str) and version in PROTOCOLS else "2025-11-25",
                           "capabilities": {"tools": {}}, "serverInfo": {"name": "memrw3", "version": "2.3.0"},
                           "instructions": "MemRW3 starts with read/write access to all loaded numeric variables; no GUI enable switch, allowlist or manual range authorization is needed. Software control tools (variables in Table/Chart, acquisition, captures, configs) act like the matching GUI buttons and never flash, reset or halt the target. Write only for a user-requested parameter change after checking current variable identity and values. Supply an expected old value and unique request_key; poll get_write_result. Never retry uncertain writes automatically. For PID trials use pid_begin/snapshot/apply/accept/rollback/end. Change one gain per trial, respect max_step and observation time. A checkpoint is not proof of stability; never guess safety thresholds. connect/disconnect are a normal attach; there are no halt, reset or flash tools."}
    elif method == "ping":
        reply["result"] = {}
    elif method == "tools/list":
        reply["result"] = {"tools": TOOLS}
    elif method == "tools/call":
        try:
            result = call_tool(params.get("name"), params.get("arguments", {}))
            reply["result"] = {"content": [{"type": "text", "text": json.dumps(result, ensure_ascii=False, allow_nan=False)}], "isError": False}
        except (ValueError, TypeError, OSError) as error:
            reply["result"] = {"content": [{"type": "text", "text": str(error)}], "isError": True}
    else:
        reply["error"] = {"code": -32601, "message": "Method not found"}
    return reply


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--call", choices=[t["name"] for t in TOOLS], help="Direct query for Codex shell fallback")
    parser.add_argument("--arguments", default="{}", help="JSON tool arguments")
    args = parser.parse_args()
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
    if args.call:
        try:
            print(json.dumps(call_tool(args.call, json.loads(args.arguments)), ensure_ascii=False, allow_nan=False))
            return 0
        except (ValueError, OSError, TypeError) as error:
            print(str(error), file=sys.stderr)
            return 1
    while True:
        raw = sys.stdin.buffer.readline(65537)
        if not raw:
            break
        try:
            if len(raw) > 65536 or not raw.endswith(b"\n"):
                return 2
            response = dispatch(json.loads(raw))
        except (ValueError, TypeError):
            response = {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}}
        if response is not None:
            print(json.dumps(response, ensure_ascii=False, allow_nan=False), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
