#!/usr/bin/env python3
"""P0 审批定义抽离——存量 BPMN 批量改造脚本（方案 §7.2，一次性）。

功能：
1. 剥离 .rs / .xml 中 userTask 的遗留审批属性（assignee/candidateUsers/candidateGroups/
   candidates/cc/formKey/formMode/formFields，方言前缀无关）与
   multiInstanceLoopCharacteristics 子元素；
2. 从剥除前的原文提取「审批定义注册清单」（def_key × 节点 → NodeApproval 直译）；
3. 在 `Engine::new(...)` / `Engine::with_clock(...)` 构造点之后注入
   `cmx_flow_tests::install_approval(&mut e, &[(KEY, SPECS), ...])` 单次多 def 调用
   （install_approval 整体替换引擎 resolver——多 def 必须合并为一次调用）。

用法：python3 scripts/strip_bpmn_approval.py <file...>   （--dry 只打印不动文件）
"""

import re
import sys

LEGACY_ATTRS = [
    "assignee", "candidateUsers", "candidateGroups",
    "candidates", "cc", "formKey", "formMode", "formFields",
]

ATTR_RE = r'(?:[\w]+:)?%s="[^"]*"'
# userTask 完整元素：自闭合 `<userTask .../>` 或包裹 `<userTask ...>子元素</userTask>`。
USER_TASK_RE = re.compile(
    r'<(?:[\w]+:)?userTask\b[^>]*/>|<(?:[\w]+:)?userTask\b[^>]*>.*?</(?:[\w]+:)?userTask>',
    re.S,
)
# multiInstanceLoopCharacteristics：自闭合或包裹。
MI_RE = re.compile(
    r'<(?:[\w]+:)?multiInstanceLoopCharacteristics\b[^>]*/>'
    r'|<(?:[\w]+:)?multiInstanceLoopCharacteristics\b.*?</(?:[\w]+:)?multiInstanceLoopCharacteristics>',
    re.S,
)
PROCESS_RE = re.compile(r'<(?:[\w]+:)?process\b[^>]*\bid="([^"]+)"')


def attr_values(tag_text: str, name: str) -> list[str]:
    return re.findall(ATTR_RE % name, tag_text)


def attr_value(tag_text: str, name: str) -> str:
    m = re.search(ATTR_RE % name, tag_text)
    return m.group(0).split('"')[1] if m else ""


def strip_one(xml: str):
    """剥一个 XML 文本；返回 (新文本, manifest: {def_key: [spec dict]})。"""
    manifest: dict[str, list] = {}
    # 按 <process id= 分段归属节点。
    bounds = [(m.start(), m.group(1)) for m in PROCESS_RE.finditer(xml)]
    def owner(pos: int) -> str:
        cur = "UNKNOWN"
        for start, key in bounds:
            if start <= pos:
                cur = key
        return cur

    def repl_user_task(m: re.Match) -> str:
        tag = m.group(0)
        start = m.start()
        key = owner(start)
        node_id = attr_value(tag, "id") or f"node@{start}"
        if "{" in key or "{" in node_id:
            # 模板 BPMN（format! 占位符）：def_key/节点运行时才确定，静态清单无法表达——
            # 跳过记录，该文件须手工走 install_dynamic_approval（动态 def_key 通配装配）。
            print(f"  [warn] 跳过模板占位节点 {key}/{node_id}（请手工装 install_dynamic_approval）")
            return tag
        mi = MI_RE.search(tag)
        spec = {"node": node_id, "objects": "", "mode": "single",
                "collection": "", "element": "", "completion": "",
                "cc": attr_value(tag, "cc")}
        if mi:
            spec["mode"] = "sequential" if 'isSequential="true"' in mi.group(0) else "parallel"
            coll = re.search(r'(?:[\w]+:)?collection="([^"]*)"', mi.group(0))
            if coll:
                spec["collection"] = coll.group(1)
            else:
                ldi = re.search(r'<loopDataInputRef>([^<]*)</loopDataInputRef>', mi.group(0))
                spec["collection"] = ldi.group(1).strip() if ldi else ""
            ev = re.search(r'(?:[\w]+:)?elementVariable="([^"]*)"', mi.group(0))
            spec["element"] = ev.group(1) if ev else ""
            cc = re.search(r'<completionCondition>([^<]*)</completionCondition>', mi.group(0))
            spec["completion"] = cc.group(1).strip() if cc else ""
            # 旧 MI 节点的 assignee 表达式 = 「每元素怎么派」：
            # - `assignee="${元素变量}"`（元素即人）→ 通道 B（objects 留空，元素值直派）；
            # - 其它表达式（元素对象字段/静态字面量）→ 通道 C（objects=user(expr)，元素作用域插值）；
            # - 无 assignee → candidates 表达式才进 objects（元素直派写法留空=通道 B）。
            a = unescape_xml(attr_value(tag, "assignee"))
            if a:
                if spec["element"] and a.strip() == "${%s}" % spec["element"]:
                    spec["objects"] = ""
                else:
                    spec["objects"] = f"user({a.strip()})"
            else:
                spec["objects"] = attr_value(tag, "candidates")
        else:
            cands = attr_value(tag, "candidates")
            if not cands:
                users = attr_value(tag, "candidateUsers")
                if users:
                    cands = ",".join(u.strip() for u in users.split(",") if u.strip())
            if not cands:
                groups = attr_value(tag, "candidateGroups")
                if groups:
                    cands = ",".join(f"role({g.strip()})" for g in groups.split(",") if g.strip())
            if not cands:
                a = attr_value(tag, "assignee")
                if a:
                    cands = f"user({a})"
            spec["objects"] = cands
        manifest.setdefault(key, []).append(spec)
        # 剥属性 + MI 子元素。
        new_tag = tag
        if mi:
            new_tag = MI_RE.sub("", new_tag)
        for name in LEGACY_ATTRS:
            new_tag = re.sub(r'\s*' + ATTR_RE % name, "", new_tag)
        return new_tag

    new_xml = USER_TASK_RE.sub(repl_user_task, xml)
    return new_xml, manifest


def unescape_xml(s: str) -> str:
    """XML 实体反转义（表达式文本搬进 Rust 字符串前必须还原，如 &gt;= → >=）。"""
    for ent, ch in (("&gt;", ">"), ("&lt;", "<"), ("&quot;", '"'), ("&apos;", "'"), ("&amp;", "&")):
        s = s.replace(ent, ch)
    return s


def gen_specs(specs: list) -> str:
    parts = []
    for s in specs:
        item = 'cmx_flow_tests::spec("%s", "%s")' % (s["node"], s["objects"])
        if s.get("cc"):
            item += '.cc("%s")' % s["cc"]
        item += '.mi("%s", "%s", "%s", "%s")' % (
            s["mode"], s["collection"], s["element"], unescape_xml(s["completion"]),
        )
        parts.append(item)
    return ", ".join(parts) if parts else ""


ENGINE_CTOR_RE = re.compile(
    r'^(\s*)let (mut )?(\w+)\s*=\s*Engine::(?:new|with_clock)\([^\n]*\);\s*$',
    re.M,
)


def gen_def_args(keys: list, manifest: dict) -> str:
    """拼 (def_key, specs) 实参列表：有直译清单用清单，否则退共享 LEAVE_REQUEST_SPECS。"""
    args = []
    for k in keys:
        specs = gen_specs(manifest.get(k, []))
        if specs:
            args.append(f'("{k}", &[{specs}])')
        else:
            args.append(f'("{k}", cmx_flow_tests::LEAVE_REQUEST_SPECS)')
    return ", ".join(args)


def inject_calls(code: str, manifest: dict) -> str:
    """在每个 Engine 构造绑定后插入 install_approval 单次多 def 调用；绑定补 mut。"""
    keys = [k for k in manifest if k != "UNKNOWN" and manifest[k]]
    uses_shared = "LEAVE_REQUEST_BPMN" in code
    if not keys and not uses_shared:
        return code
    if not keys:
        keys = ["leave_request"]

    def repl(m: re.Match) -> str:
        indent, mut, name = m.group(1), m.group(2), m.group(3)
        head = m.group(0)
        if not mut:
            head = f"{indent}let mut {name}" + head[len(f"{indent}let {name}"):]
        # 幂等：该绑定后已注入过（重跑）则只补 mut 不重复插调用。
        tail = code[m.end():m.end() + 400]
        if f"install_approval(&mut {name}" in tail or f"install_dynamic_approval(&mut {name}" in tail:
            return head
        joined = gen_def_args(keys, manifest)
        return "\n".join([
            head,
            f'{indent}cmx_flow_tests::install_approval(&mut {name}, &[{joined}]);',
        ])

    return ENGINE_CTOR_RE.sub(repl, code)


def process_file(path: str, dry: bool) -> bool:
    with open(path, encoding="utf-8") as f:
        src = f.read()
    if ".rs" in path:
        # 处理原始字符串字面量里的 XML：直接全文按 XML 规则剥（Rust 代码不含 userTask 字样）。
        new_src, manifest = strip_one(src)
        if "userTask" in src or "multiInstanceLoopCharacteristics" in src:
            new_src = inject_calls(new_src, manifest)
    else:
        new_src, manifest = strip_one(src)
    changed = new_src != src
    if changed and not dry:
        with open(path, "w", encoding="utf-8") as f:
            f.write(new_src)
    n = sum(len(v) for v in manifest.values())
    print(f"{'[dry] ' if dry else ''}{path}: {'stripped' if changed else 'clean'} ({n} specs)")
    return changed


if __name__ == "__main__":
    args = [a for a in sys.argv[1:] if a != "--dry"]
    dry = "--dry" in sys.argv
    for f in args:
        process_file(f, dry)
