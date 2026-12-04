# -*- coding: utf-8 -*-
"""
MemRW3 配置工具(妙板工程通用)：按 AXF 的 DWARF 调试信息重算变量地址。

  retarget  把已有配置(如 C 板版)换到新 AXF：按变量名重算地址，保留分组、
            中文注释和曲线设置；名字找不到或大小对不上时报错，不生成文件。
  build     按 spec JSON(分组、变量名、注释、曲线)从 AXF 生成新配置。

地址和类型全部取自 AXF：调用 Keil fromelf 导出 .debug_info 文本后解析，
支持 a.b.c、a[2].b 这类路径；build 的条目写结构体或数组名时整体展开，
表格按 结构体 -> 成员 建树。只读文件，不连探针、不烧录、不写 MCU。
每次重新编译固件后，都要重新运行一次再在 MemRW3 中加载。

  python tools/memrw3_tool.py retarget --config 旧.json --axf 新.axf --out 新.json \
         [--chip STM32H723VGTx] [--source-root 工程目录]
  python tools/memrw3_tool.py build --spec spec.json --axf 新.axf --out 新.json \
         [--chip STM32H723VGTx] [--source-root 工程目录]
"""
import argparse
import itertools
import json
import os
import re
import subprocess
import sys
import tempfile

FROMELF = r"G:\Keil 5\Core\ARM\ARMCC\bin\fromelf.exe"
MAX_ARRAY = 32  # 整体展开时单个数组元素上限

TAG_RE = re.compile(r"^\s*([0-9a-f]+):(\s+)(\d+)\s+=\s+0x[0-9a-f]+\s+\((DW_TAG_\w+)\)")
NULL_RE = re.compile(r"^\s*([0-9a-f]+):(\s+)0\s+null")
AT_RE = re.compile(r"^\s*([0-9a-f]+):\s+(DW_AT_\w+)\s*(.*)$")
QUAL = ("DW_TAG_typedef", "DW_TAG_volatile_type", "DW_TAG_const_type", "DW_TAG_restrict_type")


class Die(object):
    def __init__(self, off, tag, cu_base):
        self.off = off
        self.tag = tag
        self.cu_base = cu_base
        self.attr = {}
        self.children = []


class Dwarf(object):
    def __init__(self, axf):
        tmp = tempfile.mkdtemp()
        txt = os.path.join(tmp, "dwarf.txt")
        subprocess.check_call([FROMELF, "--text", "-g", axf, "-o", txt],
                              stdout=subprocess.DEVNULL)
        self.dies = {}
        self.vars = {}
        self.ref_check = [0, 0]
        try:
            self._parse(txt)
        finally:
            os.remove(txt)
            os.rmdir(tmp)

    def _ref(self, die, text):
        m = re.search(r"\((0x[0-9a-f]+)\)", text)
        vals = re.findall(r"0x[0-9a-f]+", text)
        rel = int(vals[0], 16) if vals else 0
        if "ref_addr" in text:
            return int(vals[-1], 16)
        if m:
            absv = int(m.group(1), 16)
            self.ref_check[0] += 1
            if rel + die.cu_base != absv:
                self.ref_check[1] += 1
            return absv
        return rel + die.cu_base

    def _parse(self, path):
        in_info = False
        stack = []
        cu_base = 0
        cur = None
        with open(path, encoding="latin-1") as f:
            for line in f:
                if line.startswith("** Section"):
                    in_info = "'.debug_info'" in line
                    continue
                if not in_info:
                    continue
                m = TAG_RE.match(line)
                if m:
                    off, depth, tag = int(m.group(1), 16), len(m.group(2)), m.group(4)
                    if tag == "DW_TAG_compile_unit":
                        cu_base = off - 11
                        stack = []
                    while stack and stack[-1][0] >= depth:
                        stack.pop()
                    cur = Die(off, tag, cu_base)
                    if stack:
                        stack[-1][1].children.append(cur)
                    stack.append((depth, cur))
                    self.dies[off] = cur
                    continue
                if NULL_RE.match(line):
                    cur = None
                    continue
                m = AT_RE.match(line)
                if m and cur is not None:
                    cur.attr[m.group(2)] = m.group(3).strip()
        for die in self.dies.values():
            if die.tag != "DW_TAG_variable" or "DW_AT_name" not in die.attr:
                continue
            loc = die.attr.get("DW_AT_location", "")
            m = re.search(r"DW_OP_addr (0x[0-9a-f]+)", loc)
            if not m or "DW_AT_type" not in die.attr:
                continue
            self.vars.setdefault(die.attr["DW_AT_name"], {})[int(m.group(1), 16)] = die

    def type_of(self, die):
        return self.dies.get(self._ref(die, die.attr["DW_AT_type"]))

    def strip(self, t):
        while t is not None and t.tag in QUAL:
            if "DW_AT_type" not in t.attr:
                return None
            t = self.type_of(t)
        return t

    @staticmethod
    def _num(text):
        m = re.search(r"plus_uconst (\d+)", text)
        if m:
            return int(m.group(1))
        m = re.search(r"0x[0-9a-f]+", text)
        return int(m.group(0), 16) if m else int(text.split()[0])

    def dims(self, arr):
        out = []
        for c in arr.children:
            if c.tag == "DW_TAG_subrange_type":
                if "DW_AT_count" in c.attr:
                    out.append(self._num(c.attr["DW_AT_count"]))
                elif "DW_AT_upper_bound" in c.attr:
                    out.append(self._num(c.attr["DW_AT_upper_bound"]) + 1)
        return out

    def size(self, t):
        t = self.strip(t)
        if t is None:
            return 0
        if t.tag == "DW_TAG_array_type":
            n = 1
            for d in self.dims(t):
                n *= d
            return n * self.size(self.type_of(t))
        if "DW_AT_byte_size" in t.attr:
            return self._num(t.attr["DW_AT_byte_size"])
        if t.tag == "DW_TAG_pointer_type":
            return 4
        return 0

    def ext_type(self, t):
        t = self.strip(t)
        n = self.size(t)
        if t is None:
            return None, 0
        if t.tag == "DW_TAG_base_type":
            enc = t.attr.get("DW_AT_encoding", "")
            if enc.endswith("_float") and "complex" not in enc:
                return ("Float" if n == 4 else "Double"), n
            if enc in ("DW_ATE_signed", "DW_ATE_signed_char"):
                return "I%d" % (8 * n), n
            return "U%d" % (8 * n), n
        if t.tag in ("DW_TAG_enumeration_type", "DW_TAG_pointer_type"):
            return "U%d" % (8 * n), n
        return None, n

    def resolve(self, path):
        """返回 (地址, 叶类型DIE)；失败抛 KeyError"""
        toks = re.findall(r"[A-Za-z_]\w*|\[\d+\]", path)
        if not toks or toks[0].startswith("["):
            raise KeyError("路径格式错误")
        cands = self.vars.get(toks[0], {})
        if len(cands) != 1:
            raise KeyError("变量 %s 在 AXF 中有 %d 处定义" % (toks[0], len(cands)))
        addr, die = list(cands.items())[0]
        t = self.type_of(die)
        pending = []   # 多维数组剩余维度
        for tok in toks[1:]:
            if tok.startswith("["):
                idx = int(tok[1:-1])
                if not pending:
                    t = self.strip(t)
                    if t is None or t.tag != "DW_TAG_array_type":
                        raise KeyError("%s 不是数组" % tok)
                    pending = self.dims(t)
                    elem = self.type_of(t)
                    t_arr_elem = elem
                if idx >= pending[0]:
                    raise KeyError("下标 %s 越界" % tok)
                stride = self.size(t_arr_elem)
                for d in pending[1:]:
                    stride *= d
                addr += idx * stride
                pending = pending[1:]
                if not pending:
                    t = t_arr_elem
                continue
            if pending:
                raise KeyError("多维数组下标不全")
            st = self.strip(t)
            if st is None or st.tag not in ("DW_TAG_structure_type", "DW_TAG_union_type"):
                raise KeyError("%s 前不是结构体" % tok)
            for c in st.children:
                if c.tag == "DW_TAG_member" and c.attr.get("DW_AT_name") == tok:
                    if "DW_AT_bit_size" in c.attr:
                        raise KeyError("%s 是位域，MemRW3 不能直接读写" % tok)
                    loc = c.attr.get("DW_AT_data_member_location", "0")
                    addr += self._num(loc) if loc else 0
                    t = self.type_of(c)
                    break
            else:
                raise KeyError("找不到成员 %s" % tok)
        if pending:
            raise KeyError("数组下标不全")
        return addr, t


    def expand(self, path, t, max_array, skipped):
        """把结构体/数组递归展开为数值叶子路径；展不开的记入 skipped"""
        st = self.strip(t)
        if st is None:
            skipped.append("%s：无类型信息" % path)
            return []
        out = []
        if st.tag == "DW_TAG_array_type":
            dims = self.dims(st)
            total = 1
            for d in dims:
                total *= d
            if not dims or total > max_array:
                skipped.append("%s：数组 %d 个元素，超过上限 %d" % (path, total if dims else 0, max_array))
                return []
            for idx in itertools.product(*[range(d) for d in dims]):
                sub_path = path + "".join("[%d]" % i for i in idx)
                out += self.expand(sub_path, self.type_of(st), max_array, skipped)
            return out
        if st.tag in ("DW_TAG_structure_type", "DW_TAG_union_type"):
            for c in st.children:
                if c.tag != "DW_TAG_member":
                    continue
                name = c.attr.get("DW_AT_name")
                if not name:
                    skipped.append("%s：匿名成员" % path)
                elif "DW_AT_bit_size" in c.attr:
                    skipped.append("%s.%s：位域" % (path, name))
                else:
                    out += self.expand(path + "." + name, self.type_of(c), max_array, skipped)
            return out
        if self.ext_type(st)[0] is None:
            skipped.append("%s：不支持的类型" % path)
            return []
        return [path]


def walk_table(nodes, fn):
    for n in nodes:
        fn(n)
        walk_table(n.get("children", []), fn)


def finish(cfg, axf, chip, root, out):
    cfg["elf_path"] = os.path.abspath(axf)
    if chip:
        cfg["probe_chip"] = chip
    for p in cfg.get("plugins", []):
        if p.get("plugin_id") == "debug" and root:
            p["payload"]["source_root_override"] = os.path.abspath(root)
    with open(out, "w", encoding="utf-8") as f:
        json.dump(cfg, f, ensure_ascii=False, indent=2)


def cmd_retarget(a):
    dw = Dwarf(a.axf)
    with open(a.config, encoding="utf-8") as f:
        cfg = json.load(f)
    errors = []
    cache = {}

    def lookup(name, size=None):
        if name not in cache:
            try:
                addr, t = dw.resolve(name)
                cache[name] = (addr, dw.ext_type(t))
            except KeyError as e:
                cache[name] = None
                errors.append("%s：%s" % (name, e))
        r = cache[name]
        if r is not None and size is not None and r[1][1] != size:
            errors.append("%s：配置大小 %d，AXF 中为 %d" % (name, size, r[1][1]))
        return r

    for v in cfg["variables"]:
        r = lookup(v["name"], v["size"])
        if r:
            v["address"] = r[0]
    for p in cfg.get("plugins", []):
        pl = p.get("payload", {})
        for lg in pl.get("legends", []):
            r = lookup(lg["variable_name"], lg["variable_size"])
            if r:
                lg["variable_address"] = r[0]

        def fix(n):
            if n.get("source_name"):
                r = lookup(n["source_name"])
                if r:
                    n["source_address"] = r[0]
            var = n.get("variable")
            if var:
                r = lookup(var["variable_name"], var["variable_size"])
                if r:
                    var["variable_address"] = r[0]
        walk_table(pl.get("roots", []), fix)
    if errors:
        print("未生成，%d 处问题：" % len(errors))
        for e in sorted(set(errors)):
            print("  " + e)
        sys.exit(1)
    finish(cfg, a.axf, a.chip, a.source_root, a.out)
    print("已生成 %s：%d 个变量全部按 AXF 重算地址" % (a.out, len(cfg["variables"])))


COLORS = [[240, 100, 140, 255], [50, 170, 230, 255], [230, 150, 40, 255],
          [160, 100, 220, 255], [50, 170, 120, 255], [190, 160, 60, 255]]


def cmd_build(a):
    dw = Dwarf(a.axf)
    with open(a.spec, encoding="utf-8") as f:
        spec = json.load(f)
    errors, skipped = [], []
    variables, roots, legends = [], [], []
    seen = set()

    def node(siblings, path, label):
        for n in siblings:
            if n["source_name"] == path:
                return n
        try:
            addr = dw.resolve(path)[0]
        except KeyError as e:
            errors.append("%s：%s" % (path, e))
            addr = 0
        n = {"label": label, "comment": "", "source_name": path, "source_address": addr,
             "expanded": True, "variable": None, "children": []}
        siblings.append(n)
        return n

    def insert(kids, path):
        """按路径逐级建树：根变量 -> 成员/下标，返回末级节点"""
        prefix, n, siblings = "", None, kids
        for seg in re.findall(r"[A-Za-z_]\w*|(?:\[\d+\])+", path):
            prefix += seg if not prefix or seg.startswith("[") else "." + seg
            n = node(siblings, prefix, seg)
            siblings = n["children"]
        return n

    def leaf(kids, name):
        addr, t = dw.resolve(name)
        typ, size = dw.ext_type(t)
        n = insert(kids, name)
        n["variable"] = {"variable_name": name, "variable_address": addr,
                         "variable_type": typ, "variable_size": size,
                         "enabled": True, "refresh_hz": 20}
        if name not in seen:
            seen.add(name)
            variables.append({"name": name, "address": addr, "ext_type": typ, "size": size})
        return n

    for g in spec["groups"]:
        kids = []
        for it in g["items"]:
            name = it["name"]
            try:
                t = dw.resolve(name)[1]
                paths = dw.expand(name, t, it.get("max_array", MAX_ARRAY), skipped)
            except KeyError as e:
                errors.append("%s：%s" % (name, e))
                continue
            if not paths:
                errors.append("%s：没有可读取的数值字段" % name)
                continue
            for path in paths:
                leaf(kids, path)
            top = insert(kids, name)
            if it.get("label"):
                top["label"] = it["label"]
            if it.get("comment"):
                top["comment"] = it["comment"]
            for rel, text in it.get("comments", {}).items():
                full = name + ("" if rel.startswith("[") else ".") + rel
                hit = []
                walk_table(kids, lambda n: hit.append(n) if n["source_name"] == full else None)
                if hit:
                    hit[0]["comment"] = text
                else:
                    errors.append("%s：comments 里的字段不在展开结果中" % full)
            if it.get("curve"):
                v = top["variable"]
                if v is None:
                    errors.append("%s：曲线只能加在单个数值字段上" % name)
                    continue
                legends.append({"variable_name": v["variable_name"],
                                "variable_address": v["variable_address"],
                                "variable_type": v["variable_type"],
                                "variable_size": v["variable_size"],
                                "curve_name": it["curve"], "comment": top["comment"],
                                "color": COLORS[len(legends) % len(COLORS)],
                                "visible": bool(it.get("visible", True)),
                                "buffer_size": 0, "retain_all": True})
        base = g.get("source", "")
        try:
            baddr = dw.resolve(base)[0] if base else 0
        except KeyError:
            baddr = 0
        roots.append({"label": g["label"], "comment": g.get("comment", ""), "source_name": base,
                      "source_address": baddr, "expanded": True, "variable": None,
                      "children": kids})
    if errors:
        print("未生成，%d 处问题：" % len(errors))
        for e in errors:
            print("  " + e)
        sys.exit(1)
    cfg = {
        "workspace": {"chart_on_top": True, "primary_ratio": 0.55, "secondary_ratio": 0.65,
                      "order": ["chart", "table", "debug"]},
        "elf_path": "", "probe_chip": "STM32H723VGTx", "probe_protocol": "SWD",
        "probe_speed_khz": 1000, "variables": variables,
        "plugins": [
            {"plugin_id": "chart", "payload": {"legends": legends, "legend_open": True,
                                               "x_mode": "Auto", "y_mode": "Auto",
                                               "show_sparse_points": False}},
            {"plugin_id": "table", "payload": {"roots": roots, "show_svd": False,
                                               "wrap_text": True}},
            {"plugin_id": "debug", "payload": {"breakpoints": [], "source_root_override": "",
                                               "start_mode": "Attach"}},
        ],
    }
    finish(cfg, a.axf, a.chip, a.source_root, a.out)
    print("已生成 %s：%d 个变量，%d 条曲线" % (a.out, len(variables), len(legends)))
    if skipped:
        print("展开时跳过 %d 处：" % len(skipped))
        for e in skipped:
            print("  " + e)


def main():
    ap = argparse.ArgumentParser(description="MemRW3 配置工具")
    sub = ap.add_subparsers(dest="cmd")
    for name in ("retarget", "build"):
        p = sub.add_parser(name)
        if name == "retarget":
            p.add_argument("--config", required=True)
        else:
            p.add_argument("--spec", required=True)
        p.add_argument("--axf", required=True)
        p.add_argument("--out", required=True)
        p.add_argument("--chip", default="STM32H723VGTx")
        p.add_argument("--source-root", default="")
    a = ap.parse_args()
    if a.cmd == "retarget":
        cmd_retarget(a)
    elif a.cmd == "build":
        cmd_build(a)
    else:
        ap.print_help()


if __name__ == "__main__":
    main()
