# MemRW3 × AI 协作调试

分工：AI 配置观测、读数据、给建议；用户改参数、让机构跑、对写变量逐次同意。

## 一、标准流程

1. **确认实例**：`list_sessions` → `get_status`（connected、running、固件/ELF、sampling_hz）。多实例时后续都带 `session_id`。
2. **装好要看的量**
   - 有现成配置：先 `set_acquisition` 暂停、`disconnect`，再 `load_config`（会替换当前 Table/Chart/工作区，先问用户界面里有没有没保存的改动，必要时先 `save_config` 另存）。
   - 现场搭：`search_symbols`（空格分隔关键词全部命中，如 `launcher_tune stall`）→ `add_variables`（`to`: table/chart/both，可带 `label`、`comment` 中文注释）。
   - 加变量前先读源码确认含义、单位、枚举，注释依据代码。
3. **精简采集（速度关键）**
   - 采样率主要取决于读取块数，不是变量个数：地址相邻的变量会合成一块读。实测（2026-12-05，C 板）关掉 34 个地址连续的参数只从约 285 Hz 升到 318 Hz（+11%）。优先关**零散地址**的无关变量、删不看的 Chart 曲线；不需要的整组用 `remove_variables` 删。
   - **调参期间不要关参数组**（PID 增益、在线参数）：触发捕获的参数快照只记录正在轮询的变量，关掉后快照里没有这些参数，`compare_with` 无法确认两次试验改了什么；而关掉的提速收益很小。
   - Chart 只留本轮判断要用的曲线（一般 ≤8 条）；`list_chart_curves` 看各曲线实际采样率和总 `sampling_hz`。
   - 参数类变量刷新率可用 `set_table_refresh` 调低。
4. **连接与采集**：`connect`（普通 attach，不复位不暂停，属只读观测）→ 查 `get_status.connected` 为真 → `set_acquisition` 开始。
5. **布置事件抓取**（可选）：`set_trigger` 选曲线、条件（Rising/Falling/Either/Equals/Change）、阈值、前后 ms、是否连续；例如状态变量 `Equals` 故障值。只改上位机，不写 MCU。
6. **告诉用户做什么**：目的 → 改哪个变量、改成多少 → 怎么跑（几次、多久）→ 我会看什么、合格标准。试验前可 `clear_chart` 清掉旧历史，让数据只含本轮。
7. **用户说"跑完了/看看"后读数据**（见第三节），给结论和下一步建议，一次只改一个参数。
8. **收尾**：`save_captures` 存关键片段；`save_config` 存成新文件（不覆盖原配置，除非用户要求）；调好的参数提醒写回固件宏。

## 二、工具速查

| 类别 | 工具 | 说明 |
| --- | --- | --- |
| 状态 | `list_sessions`、`get_status` | 只读 |
| 变量 | `search_symbols`、`list_variables`、`list_table` | 只读 |
| | `add_variables`、`remove_variables`、`set_variables_enabled`、`set_table_refresh` | 改软件界面；Table 只能删顶层，删字段用关闭 |
| 读数 | `read_variables` | 最新值；检查 stale，暂停时不是实时值 |
| | `history_summary` | **首选**：多变量一次批量读，本机统计，可 `segment_by` 状态分段、`conditions` 找事件、`before_s` 向前翻窗 |
| | `export_history` | 要逐点细看时导出 CSV 到 `%LOCALAPPDATA%\MemRW3\ai-export`，再本地分析 |
| | `get_history` | 单变量原始点，体积大，少用；`format: columns` 减半 |
| 曲线 | `list_chart_curves`、`set_curve`、`clear_chart`、`set_plugin_paused` | `set_curve` 改显隐/名称/注释/buffer_size |
| 抓取 | `set_trigger`、`list_captures`、`get_capture`、`delete_captures`、`save_captures` | `get_capture` 含触发时参数快照，`compare_with` 对比两次参数差异 |
| 连接/采集 | `connect`、`disconnect`、`set_acquisition` | connect 为普通 attach |
| 配置 | `load_config`、`save_config`、`load_elf` | load 需先断开；save 默认不覆盖；load_elf 不烧录，已有变量地址不自动重定位 |
| 写变量 | `get_write_permissions`、`write_variable`、`get_write_result` | 每次先征得用户同意，带预期旧值和唯一 request_key，轮询结果，不确定不重试 |
| PID | `pid_begin/snapshot/apply/accept/rollback/end` | 每轮只改一个增益，守 max_step |

## 三、读数据和下结论

- 一次 `history_summary` 拿全部相关曲线，不要逐个 `get_history`。
- 先看数据质量：采样间隔中位/p95、断档；采样率不够时先精简变量再下结论。
- 按状态分段（`segment_by` 状态变量）分别看各阶段；用 `conditions` 统计事件次数和时长（如"转速 < X 且电流 > Y 持续 > Z ms"判堵转）。
- 汇报**最大值/平均/超限次数**，不只给平均；说明数据窗口（多少秒、多少次动作）。
- 抓到的片段用 `get_capture` 看触发时刻前后的峰值与参数快照；两次试验用 `compare_with` 确认只改了一个参数（前提是参数组一直勾选，见第一节第 3 步）。
- 触发要在事件发生**之前**布防：只扫描布防之后的新样本，阈值已被越过就不会触发。
- 结论分开写：现象 → 依据（数值）→ 判断 → 建议改哪个参数、改多少、为什么。分清已确认、推断、待实测。

## 四、权限边界

| 可以直接做（做完一句话告知） | 先问用户 | 不存在/不做 |
| --- | --- | --- |
| 查询类全部；加变量、开关变量、改刷新率、改曲线设置、暂停面板、设触发；connect/disconnect、开始/暂停采集；save_config 到新文件、save_captures | 会丢数据的：`clear_chart`、`delete_captures`、从 Chart 删曲线（历史随之丢弃）、`load_config`（替换当前界面）、覆盖已有配置；**任何 `write_variable` / `pid_apply` / `pid_rollback`**（每次都问） | 烧录、复位、halt、断点、寄存器写——没有对应工具，需要时让用户自己在软件或 Keil 里操作 |

- 写变量可能让机构动作：写前提醒人手离开行程，确认一根轴只有一个控制源。
- 用户正在界面上看的东西被 AI 改了（关变量、隐藏曲线）要告诉用户，避免用户以为数据丢了；用户看到某行显示"--"多半是该行被关闭轮询。
- 正在烧录时除查询外的控制操作会被软件拒绝。
