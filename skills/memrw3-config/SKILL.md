---
name: memrw3-config
description: 当用户用 MemRW3 和 AI 协作调试/调参（AI 配变量和曲线、读数据、出建议，用户改参数并执行）、要 AI 操作 MemRW3（加删开关变量、曲线、采集、触发捕获、加载/保存配置），或要求生成、修改、更新、排查 MemRW3 配置 JSON（变量分组、中文注释、曲线、调参配置）、重编译后重定位地址、加载配置报错时使用。也支持显式调用 /memrw3-config。Ozone、Keil Watch 配置不适用。
---

# MemRW3：AI 协作调试与配置

## 使用场景（先读）

用户的分工：**AI 负责配好要看的变量和曲线、读数据、分析并给改参建议；用户是执行者，只负责改参数、让机构跑，并在需要时同意 AI 写变量。** 读数据要快、结论要直接，不要让用户自己翻曲线。

两条路径，按情况选：

| 情况 | 做法 |
| --- | --- |
| 新调试目的、要长期复用、变量多 | 写 spec 用脚本生成配置（下文“配置 JSON”），AI 用 `load_config` 加载 |
| 软件已开着、临时加几个量、裁剪视图 | 直接用 MCP 控制工具现场改，完了 `save_config` 存一份新文件 |

协作流程、工具速查、读数据方法和安全边界见 `references/ai-collaboration.md`，**每次协作调试前读它**。电机轴完整调参流程另见 axis-tuning 技能。

MCP 是用户级全局注册的 `memrw3`（`dist/MemRW3/tools/memrw3_mcp.py`），常开，不要禁用。若看不到 `add_variables`、`set_acquisition` 等控制工具，说明会话加载的是旧工具列表，请用户新开会话。

# 配置 JSON

不手写地址和类型。写 spec（只含变量名和注释），由脚本从 AXF 生成配置。

## 位置

- 程序：`G:\STM32_ALL\RM\MemRW3-2.2.1-pink.1\MemRW3-2.2.1-pink.1\dist\MemRW3\MemRW3.exe`；同目录 `source\` 是配置格式的最终依据，版本更新后先核对。
- 脚本：本目录 `scripts/memrw3_tool.py`，源自 `G:\STM32_ALL\RM\code\damiao_board\tools\memrw3_tool.py`，已增加结构体树和整体展开。生成配置用本目录版本；工程自带的旧版只生成平铺表格，且不接受结构体名。
- 依赖：Python 3；Keil `fromelf.exe`（脚本内写死 `G:\Keil 5\Core\ARM\ARMCC\bin\fromelf.exe`）。只验证过 ARMCC 产出的 AXF，GCC/CLion 的 ELF 未验证。

## 流程

1. 确认目标工程、AXF 路径、芯片。AXF 应晚于最后一次源码修改，且与板上固件一致；无法确认时说明。
2. 查源码，确认变量是全局或静态存储、类型、单位、枚举含义、谁写它。注释依据代码，查不到就写明待确认，不编造。
3. 在工程目录写 `memrw3_spec*.json`。
4. 运行脚本生成。有问题时脚本列出清单且不写文件，改 spec 后重跑。
5. 覆盖已有配置前先看清内容：用户在界面里保存过的注释、曲线、布局只在配置里，`build` 会丢掉它们。只需换地址时用 `retarget`。
6. 回报变量数、曲线数、哪些是可写参数；说明只做了静态生成，加载和采集待人工确认。

## spec 格式

```json
{
  "groups": [
    {
      "label": "01 结论（先看这组）",
      "comment": "",
      "source": "g_loadcell_fb",
      "items": [
        {"name": "g_loadcell_fb.force_n", "comment": "反馈力 N", "curve": "反馈力 N", "visible": true},
        {"name": "g_loadcell_fb.valid", "comment": "1=反馈可用"}
      ]
    }
  ]
}
```

| 字段 | 含义 |
| --- | --- |
| `groups[].label` | 分组名，必填；按查看顺序编号 |
| `groups[].source` / `comment` | 根变量名、分组注释，可省 |
| `items[].name` | 变量路径，必填：结构体/数组名（整体展开）或 `a.b.c`、`a[2].b` |
| `items[].comment` / `label` | 该节点的中文注释；显示名默认是成员名或下标 |
| `items[].comments` | 整体展开时逐字段注释，键为相对路径：`{"cal.offset": "零点"}`、数组用 `"[0].online"` |
| `items[].max_array` | 展开时单个数组元素上限，缺省 32，超过则跳过并列出 |
| `items[].curve` | 有此项才建曲线，值为曲线名；只能加在单个数值字段上 |
| `items[].visible` | 曲线默认是否显示，缺省 true |

**默认写结构体名整体展开**，让用户看到全部成员；逐字段注释用 `comments`，要曲线的字段再单列一项（同一节点会合并）。只有用户要精简视图，或结构体过大且无关时才只挑字段。表格按 结构体 → 成员 建树，名称列显示短名，不要用 `label` 写长路径。

脚本输出“展开时跳过”（超限数组、位域、匿名成员、不支持类型）时如实告知用户。指针按整数显示；同名多处定义的静态变量会报错；`-O` 优化掉的变量找不到。生成的配置不带列宽，MemRW3 加载时自动适配一次。

注释写法沿用现有工程：含单位、枚举取值；可写参数写明写什么值有什么动作和前提（如“写 1 去皮；绳上必须无张力”）。分组把结论放前，状态、可写命令、参数分开，命令组标“（写）”。一份配置只服务一个调试目的。

## 命令

```powershell
python "$env:USERPROFILE\.claude\skills\memrw3-config\scripts\memrw3_tool.py" build --spec memrw3_spec.json --axf MDK-ARM\DM-MC02\DM-MC02.axf --out memrw3_config.json --chip STM32H723VGTx --source-root .
```

```powershell
python "$env:USERPROFILE\.claude\skills\memrw3-config\scripts\memrw3_tool.py" retarget --config memrw3_config.json --axf MDK-ARM\My_C\My_C.axf --out memrw3_config.json --chip STM32F407IG --source-root .
```

`--chip` 缺省为 `STM32H723VGTx`，**C 板必须显式传** `STM32F407IG`（`retarget` 也会覆盖原值）。其他芯片名以 MemRW3 列表为准。

## JSON 结构（排错或手改时用）

| 顶层字段 | 内容 |
| --- | --- |
| `elf_path` | AXF 绝对路径；移动工程后要改 |
| `probe_chip` / `probe_protocol` / `probe_speed_khz` | 如 `STM32F407IG`、`SWD`、`1000` |
| `variables[]` | `name`、`address`（十进制整数）、`ext_type`、`size` |
| `plugins[]` | `plugin_id` + `payload`；ID 不可重复，未知 ID 被跳过 |
| `workspace`、`sidebar` | 可选：面板布局；表达式 Watch 侧栏 |

- `ext_type`：`U8/U16/U32/U64/I8/I16/I32/I64/Float/Double/Other`。`Other` 不能画曲线。
- `chart.payload.legends[]`：`variable_name`、`variable_address`、`variable_type`、`variable_size`、`curve_name`、`comment`、`color`（RGBA 4 个整数）、`visible`、`buffer_size`、`retain_all`。`x_mode` 为 `"Auto"` 或 `{"Fixed": 秒}`；`y_mode` 为 `"Auto"`、`"None"` 或 `{"Fixed": {"min": 0, "max": 1}}`。
- `table.payload.roots[]`：递归节点 `label`、`comment`、`source_name`、`source_address`、`expanded`、`variable`（分组为 `null`）、`children`。叶子 `variable` 含 `variable_name/address/type/size`、`enabled`、`refresh_hz`（1–60）。

## 加载行为与报错（依据 pink 版源码）

- 加载前要先停止采集并断开目标（AI 用 `set_acquisition` 暂停、`disconnect` 后再 `load_config`）。
- 图表和表格按名称 + 地址匹配 `variables[]`，手改时三处必须一致，否则报“图表/表格变量匹配失败”。
- 匹配后按**变量名**对照 `elf_path` 重新追踪地址和类型。任一变量找不到或匹配多个，整个配置加载失败（“配置中的变量追踪失败”）。
- 因此重编译后重新加载配置，程序理应自动用新地址（静态阅读结论，未实机验证）。部分工程文档要求每次重编译后重新生成；`retarget` 成本低，仍建议执行，使文件内地址与 AXF 一致。已打开的会话不会自行更新。

## 安全边界

- 脚本只读 AXF 和 JSON，不连探针。
- 生成配置不等于允许写变量。经 MemRW3 MCP（用户级全局 `memrw3`）写变量、PID 调参会改变 MCU 内存、机构可能动作，每次先征得用户同意。
- 观测运行中的固件用 Attach，不复位、不暂停。
