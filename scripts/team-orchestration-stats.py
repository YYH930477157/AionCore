#!/usr/bin/env python3
"""Team orchestration statistics, read-only.

Reads an AionCore backend database (aionui-backend.db) and prints counts about how a team's
lead was woken, how members messaged each other, which team tool calls were refused, and
where requirements went back and forth.

It never prints message contents, task subjects, file paths or tool output: only counts,
requirement numbers (R1, R2, ...), role labels, model names and times. Team and member names
stay hidden unless --show-names is given, so the output can be copied off a machine whose
data must stay there.

Usage:
  python team-orchestration-stats.py --list
  python team-orchestration-stats.py                     # the most recently active team
  python team-orchestration-stats.py --team <id prefix or name> \
      --since "2026-12-14 20:00" --until "2026-12-15 08:00"
  python team-orchestration-stats.py --db "D:/path/aionui-backend.db" --team 01a26580

Standard library only; Python 3.8 or newer. The database is opened read-only.
"""

import argparse
import collections
import datetime as dt
import json
import os
import re
import sqlite3
import sys
from pathlib import Path

# Text the engine itself writes; see aionui-team mcp/server.rs and orchestration.rs.
TASK_NOTICE_PREFIX = "\U0001f4cb Task assigned to you"
HANDOFF_PREFIX = "[Handoff]"
VERIFIER_ASSISTANT_ID = "woody-verifier"
VERIFIER_NAME_RE = re.compile(
    r"(?i)\b(verifier|review|reviewer|testing|tester|qa)\b|验证员|校验员|复核员|检查员|审查员|测试验证|代码审查"
)
REQ_RE = re.compile(r"\[\s*(R\d+)\s*\]", re.IGNORECASE)
# Written by the engine with the stalled member as sender (session.rs, delivery retry limit).
DELIVERY_FAILURE_RE = re.compile(r"^Teammate \S+ could not process \d+ queued message")
TEAM_TOOL_RE = re.compile(r"(team_[a-z_]+)$")

# Refusal and night-duty markers in team tool results (requirement_gate.rs, night_duty.rs,
# mcp/server.rs). Each is counted on its own.
REFUSALS = [
    ("需求未确认就派工", "is not confirmed by the user"),
    ("需求已算完成仍派工", "is finished: all its tasks are done"),
    ("超过返工额度", "correction cycles since the user confirmed"),
    ("参数错误", "Invalid params"),
    ("负责人无效", "Unknown task owner"),
    ("非负责人提交交接", "Only the task owner or team lead"),
    ("值守拒绝命令或写入", "It was not run and is listed for the user"),
    ("值守期间要求确认", "requirements are confirmed by day only"),
]
NIGHT_SAVED_MARK = "saved_for_morning"

# Rough checks on plain-message reports: only whether the words appear at all.
EVIDENCE_WORDS = re.compile(r"(?i)evidence|证据")
FILES_WORDS = re.compile(r"(?i)files?[ _]changed|改动文件|修改文件|变更文件|文件清单|涉及文件|修改的文件|改动的文件")
STATUS_WORDS = re.compile(r"(?i)\b(passed|blocked|changes_requested)\b|status|状态")

SHORT_REPLY_CHARS = 80
REPLY_WINDOW_MS = 10 * 60 * 1000
TURN_SLACK_MS = 15 * 1000
SUBSTANTIAL_REPORT_CHARS = 200

CAUSE_ORDER = [
    "用户消息",
    "引擎通知",
    "投递失败通知",
    "结构化交接",
    "验证员消息",
    "专家消息",
    "空闲通知",
    "系统消息",
    "上一轮进行中到达",
    "无邮件(引擎唤醒或其他)",
]


def short_path(path):
    """The last three parts of a path, so the user name in it stays out of the output."""
    parts = Path(path).parts
    return "/".join(parts[-3:])


def fmt_time(ms):
    if ms is None:
        return "-"
    return dt.datetime.fromtimestamp(ms / 1000).strftime("%m-%d %H:%M")


def parse_local(text):
    for pattern in ("%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"):
        try:
            return int(dt.datetime.strptime(text, pattern).timestamp() * 1000)
        except ValueError:
            continue
    sys.exit("无法识别的时间：{}（格式例如 2026-12-14 20:00）".format(text))


def load_json(text, default):
    if not text:
        return default
    try:
        return json.loads(text)
    except (TypeError, ValueError):
        return default


def as_text(value):
    if value is None:
        return ""
    if isinstance(value, str):
        return value
    try:
        return json.dumps(value, ensure_ascii=False)
    except (TypeError, ValueError):
        return str(value)


def req_keys(text):
    return sorted({m.upper() for m in REQ_RE.findall(text or "")}, key=lambda k: int(k[1:]))


def default_db_candidates():
    roots = [
        os.environ.get("APPDATA", ""),
        os.path.expanduser("~/.config"),
        os.path.expanduser("~/Library/Application Support"),
    ]
    names = ["WoodyUi", "Woody", "AionUi", "AionUi-Dev"]
    seen = {}
    for root in roots:
        if not root:
            continue
        for name in names:
            path = os.path.join(root, name, "aionui", "aionui-backend.db")
            if not os.path.isfile(path):
                continue
            real = os.path.realpath(path)
            mtimes = [os.path.getmtime(p) for p in (real, real + "-wal") if os.path.exists(p)]
            seen[real] = max(mtimes)
    return [path for path, _ in sorted(seen.items(), key=lambda item: -item[1])]


def open_db(path):
    """Opens read-only; falls back to immutable mode (skips unflushed WAL) if that fails."""
    uri = Path(path).resolve().as_uri()
    try:
        conn = sqlite3.connect(uri + "?mode=ro", uri=True)
        conn.execute("SELECT count(*) FROM teams").fetchone()
        return conn, False
    except sqlite3.Error:
        conn = sqlite3.connect(uri + "?immutable=1", uri=True)
        conn.execute("SELECT count(*) FROM teams").fetchone()
        return conn, True


class Agent:
    def __init__(self, raw, label, kind):
        self.slot_id = raw.get("slot_id", "")
        self.name = raw.get("name") or ""
        self.model = raw.get("model") or "-"
        self.backend = raw.get("backend") or "-"
        self.conversation_id = raw.get("conversation_id") or ""
        self.label = label
        self.kind = kind  # lead / verifier / expert


def label_agents(raw_agents, show_names):
    agents = []
    experts = verifiers = 0
    for raw in raw_agents:
        name = raw.get("name") or ""
        if raw.get("role") == "lead":
            label, kind = "总管", "lead"
        elif raw.get("assistant_id") == VERIFIER_ASSISTANT_ID or VERIFIER_NAME_RE.search(name):
            verifiers += 1
            label, kind = ("验证员" if verifiers == 1 else "验证员{}".format(verifiers)), "verifier"
        else:
            experts += 1
            label, kind = "专家{}".format(experts), "expert"
        if show_names and name:
            label = "{}({})".format(label, name)
        agents.append(Agent(raw, label, kind))
    return agents


def who(slot_id, by_slot):
    if slot_id in by_slot:
        return by_slot[slot_id].label
    return {"user": "用户", "team_system": "引擎", "system": "系统", "*": "广播"}.get(slot_id, "已移除成员")


def kind_of(slot_id, by_slot):
    if slot_id in by_slot:
        return by_slot[slot_id].kind
    return {"user": "user", "team_system": "engine", "system": "system"}.get(slot_id, "removed")


def list_teams(conn, show_names):
    rows = conn.execute(
        "SELECT t.id, t.name, t.agents, "
        "(SELECT max(created_at) FROM mailbox m WHERE m.team_id = t.id), "
        "(SELECT count(*) FROM mailbox m WHERE m.team_id = t.id), "
        "(SELECT count(*) FROM team_tasks k WHERE k.team_id = t.id) "
        "FROM teams t ORDER BY 4 DESC"
    ).fetchall()
    print("团队（按最近消息时间）：")
    for team_id, name, agents, last, mails, tasks in rows:
        members = len(load_json(agents, []))
        shown = "  {}".format(name) if show_names else ""
        print("  {}  成员 {}  消息 {}  任务 {}  最近 {}{}".format(team_id[:8], members, mails or 0, tasks, fmt_time(last), shown))
    return rows


def pick_team(conn, wanted):
    rows = conn.execute(
        "SELECT t.id, t.name, t.agents, (SELECT max(created_at) FROM mailbox m WHERE m.team_id = t.id) AS last "
        "FROM teams t ORDER BY last DESC"
    ).fetchall()
    if not rows:
        sys.exit("数据库里没有团队。")
    if wanted is None:
        return rows[0]
    matches = [r for r in rows if r[0].startswith(wanted) or (r[1] or "") == wanted]
    if len(matches) != 1:
        sys.exit("找到 {} 个匹配 --team {} 的团队，请用 --list 查看后给出更长的 id 前缀。".format(len(matches), wanted))
    return matches[0]


def in_window(ms, since, until):
    return ms is not None and (since is None or ms >= since) and (until is None or ms <= until)


def load_turns(conn, agent, since, until):
    """Returns (turns, unturned_count). A turn: start, end, tool calls, team tool stats."""
    if not agent.conversation_id:
        return [], 0
    rows = conn.execute(
        "SELECT type, content, status, created_at, backend_turn_id FROM messages "
        "WHERE conversation_id = ? ORDER BY created_at, position",
        (agent.conversation_id,),
    ).fetchall()
    turns = collections.OrderedDict()
    unturned = 0
    for msg_type, content, status, created_at, turn_id in rows:
        if not in_window(created_at, since, until):
            continue
        if not turn_id:
            unturned += 1
            continue
        turn = turns.get(turn_id)
        if turn is None:
            turn = {"start": created_at, "end": created_at, "tools": 0, "tool_errors": 0, "team_tools": collections.Counter(),
                    "team_tool_errors": collections.Counter(), "refusals": collections.Counter(), "night_saved": 0}
            turns[turn_id] = turn
        turn["start"] = min(turn["start"], created_at)
        turn["end"] = max(turn["end"], created_at)
        if msg_type != "tool_call":
            continue
        call = load_json(content, {})
        if not isinstance(call, dict):
            continue
        turn["tools"] += 1
        failed = call.get("status") == "error" or status == "error"
        if failed:
            turn["tool_errors"] += 1
        name = str(call.get("name") or "").split("__")[-1]
        match = TEAM_TOOL_RE.search(name)
        if not match:
            continue
        tool = match.group(1)
        turn["team_tools"][tool] += 1
        if failed:
            turn["team_tool_errors"][tool] += 1
        output = as_text(call.get("output"))
        for label, marker in REFUSALS:
            if marker in output:
                turn["refusals"][label] += 1
        if NIGHT_SAVED_MARK in output:
            turn["night_saved"] += 1
    return sorted(turns.values(), key=lambda t: t["start"]), unturned


def classify_mail(row, by_slot):
    """Category of a mailbox row as it reaches the lead."""
    sender_kind = kind_of(row["from"], by_slot)
    if row["from"] == "user":
        return "用户消息"
    if row["from"] == "team_system":
        return "引擎通知"
    if row["type"] == "idle_notification":
        return "空闲通知"
    if DELIVERY_FAILURE_RE.match(row["content"]):
        return "投递失败通知"
    if row["from"] == "system" or sender_kind == "system":
        return "系统消息"
    if row["content"].startswith(HANDOFF_PREFIX):
        return "结构化交接"
    if sender_kind == "verifier":
        return "验证员消息"
    return "专家消息"


def is_member_report(row, by_slot):
    """A message a member itself wrote, not an idle row or an engine notice under its name."""
    return (row["from"] in by_slot and row["type"] != "idle_notification"
            and not DELIVERY_FAILURE_RE.match(row["content"]))


def assign_to_turns(rows, turns):
    """Maps each row to the one turn it was sent in (the latest turn started before it)."""
    counts = [0] * len(turns)
    for row in rows:
        best = None
        for index, turn in enumerate(turns):
            if turn["start"] - 1000 <= row["at"] <= turn["end"] + TURN_SLACK_MS:
                best = index
        if best is not None:
            counts[best] += 1
    return counts


def main():
    parser = argparse.ArgumentParser(description="团队编排统计（只读，不输出任何消息内容）")
    parser.add_argument("--db", help="aionui-backend.db 的路径；不给则在常见位置查找最近使用的")
    parser.add_argument("--team", help="团队 id 前缀或团队名；不给则取最近有消息的团队")
    parser.add_argument("--since", help="起始时间（本地时间），例如 \"2026-12-14 20:00\"")
    parser.add_argument("--until", help="结束时间（本地时间）")
    parser.add_argument("--list", action="store_true", help="只列出团队")
    parser.add_argument("--show-names", action="store_true", help="显示团队和成员名称（默认隐藏，便于带出结果）")
    args = parser.parse_args()

    if args.db:
        db_path = args.db
    else:
        candidates = default_db_candidates()
        if not candidates:
            sys.exit("没找到 aionui-backend.db，请用 --db 指定路径。")
        db_path = candidates[0]
    conn, immutable = open_db(db_path)

    if args.list:
        print("数据库：{}".format(short_path(db_path)))
        list_teams(conn, args.show_names)
        return

    since = parse_local(args.since) if args.since else None
    until = parse_local(args.until) if args.until else None
    team_id, team_name, raw_agents, _ = pick_team(conn, args.team)
    agents = label_agents(load_json(raw_agents, []), args.show_names)
    by_slot = {a.slot_id: a for a in agents}
    lead = next((a for a in agents if a.kind == "lead"), None)

    # ---- mailbox ----
    mail = []
    for row_id, to_id, from_id, msg_type, content, created_at in conn.execute(
        "SELECT id, to_agent_id, from_agent_id, type, content, created_at FROM mailbox WHERE team_id = ? ORDER BY created_at",
        (team_id,),
    ):
        if not in_window(created_at, since, until):
            continue
        text = content or ""
        mail.append({"id": row_id, "to": to_id, "from": from_id, "type": msg_type or "", "content": text,
                     "len": len(text), "at": created_at, "keys": req_keys(text)})

    # ---- turns per member ----
    turns_by_slot = {}
    unturned_by_slot = {}
    for agent in agents:
        turns_by_slot[agent.slot_id], unturned_by_slot[agent.slot_id] = load_turns(conn, agent, since, until)

    # ---- tasks ----
    tasks = []
    for task_id, subject, status, owner, metadata, created_at, updated_at in conn.execute(
        "SELECT id, subject, status, owner, metadata, created_at, updated_at FROM team_tasks WHERE team_id = ?",
        (team_id,),
    ):
        if until is not None and created_at > until:
            continue
        if since is not None and updated_at < since:
            continue
        meta = load_json(metadata, {}) or {}
        keys = set(req_keys(subject))
        if isinstance(meta, dict) and meta.get("requirement_key"):
            keys.add(str(meta["requirement_key"]).upper())
        owner_kind = kind_of(owner or "", by_slot)
        if isinstance(meta, dict) and meta.get("kind") == "evaluate":
            task_kind = "评估"
        elif owner_kind == "verifier":
            task_kind = "验证"
        else:
            task_kind = "实施"
        handoff = meta.get("handoff") if isinstance(meta, dict) else None
        tasks.append({"keys": keys, "status": status, "kind": task_kind, "handoff": handoff if isinstance(handoff, dict) else None})

    # ---- header ----
    print("== 团队编排统计（只读，不含任何消息内容）==")
    print("数据库：{}{}".format(short_path(db_path), "（以只读快照打开，未刷入的最新改动可能缺失）" if immutable else ""))
    print("团队：{}{}".format(team_id[:8], "  {}".format(team_name) if args.show_names else ""))
    span = [m["at"] for m in mail]
    print("时间范围：{} 至 {}（消息 {} 条）".format(
        args.since or fmt_time(min(span) if span else None), args.until or fmt_time(max(span) if span else None), len(mail)))
    print("成员：")
    for agent in agents:
        turns = turns_by_slot[agent.slot_id]
        tools = sum(t["tools"] for t in turns)
        errors = sum(t["tool_errors"] for t in turns)
        extra = "（另有 {} 条消息无轮次标识）".format(unturned_by_slot[agent.slot_id]) if unturned_by_slot[agent.slot_id] else ""
        print("  {:<8} 模型 {:<22} 轮次 {:>3}  工具调用 {:>4}（失败 {}）{}".format(
            agent.label, agent.model, len(turns), tools, errors, extra))

    # ---- 1. lead wakes ----
    print()
    if lead is None:
        print("一、没有找到总管。")
        lead_turns = []
    else:
        lead_turns = turns_by_slot[lead.slot_id]
        to_lead = [m for m in mail if m["to"] == lead.slot_id and m["from"] != lead.slot_id]
        causes = collections.Counter()
        trigger_rows = collections.Counter()
        turn_keys = []
        prev_start = prev_end = None
        for turn in lead_turns:
            lower = prev_end if prev_end is not None else float("-inf")
            triggers = [m for m in to_lead if lower < m["at"] <= turn["start"] + 2000]
            carried = [m for m in to_lead if prev_start is not None and prev_start <= m["at"] <= lower]
            cats = {classify_mail(m, by_slot) for m in triggers}
            for m in triggers:
                trigger_rows[classify_mail(m, by_slot)] += 1
            if cats:
                cause = next(c for c in CAUSE_ORDER if c in cats)
            elif carried:
                cause = "上一轮进行中到达"
            else:
                cause = "无邮件(引擎唤醒或其他)"
            causes[cause] += 1
            keys = set()
            for m in triggers or carried:
                keys.update(m["keys"])
            turn_keys.append(keys)
            prev_start, prev_end = turn["start"], turn["end"]
        print("一、总管被唤醒：共 {} 轮".format(len(lead_turns)))
        print("  每轮的原因（按优先级只计一次）：")
        print("    " + "  ".join("{} {}".format(c, causes[c]) for c in CAUSE_ORDER if causes[c]))
        print("  触发唤醒的邮件条数：")
        print("    " + "  ".join("{} {}".format(c, trigger_rows[c]) for c in CAUSE_ORDER if trigger_rows[c]))
        if lead_turns:
            avg_tools = sum(t["tools"] for t in lead_turns) / len(lead_turns)
            polling = sum(1 for t in lead_turns if t["team_tools"].get("team_read_messages", 0) >= 3)
            print("  总管平均每轮工具调用 {:.1f} 次；一轮内读消息 3 次以上的轮 {}".format(avg_tools, polling))

    # ---- 2. message flow ----
    print()
    print("二、消息流向（条数）")
    flow = collections.Counter()
    for m in mail:
        flow[(who(m["from"], by_slot), who(m["to"], by_slot), m["type"])] += 1
    for (src, dst, msg_type), count in sorted(flow.items(), key=lambda item: -item[1])[:20]:
        print("  {} → {}  {}  {}".format(src, dst, msg_type, count))
    if lead is not None:
        from_lead = [m for m in mail if m["from"] == lead.slot_id and m["to"] in by_slot and m["to"] != lead.slot_id]
        notices = [m for m in from_lead if m["content"].startswith(TASK_NOTICE_PREFIX)]
        others = [m for m in from_lead if not m["content"].startswith(TASK_NOTICE_PREFIX)]
        short = [m for m in others if m["len"] <= SHORT_REPLY_CHARS]
        reports = [m for m in mail if m["to"] == lead.slot_id and is_member_report(m, by_slot)]
        failures = sum(1 for m in mail if m["to"] == lead.slot_id and DELIVERY_FAILURE_RE.match(m["content"]))
        replies = 0
        for m in others:
            if any(r["from"] == m["to"] and 0 <= m["at"] - r["at"] <= REPLY_WINDOW_MS for r in reports):
                replies += 1
        print("  总管 → 成员：任务通知 {}，其他消息 {}（其中不超过 {} 字的 {}，在该成员报告后 10 分钟内发出的 {}）".format(
            len(notices), len(others), SHORT_REPLY_CHARS, len(short), replies))
        burst = collections.Counter()
        for agent in agents:
            if agent.kind == "lead":
                continue
            own = [m for m in reports if m["from"] == agent.slot_id]
            for n in assign_to_turns(own, turns_by_slot[agent.slot_id]):
                burst["3+" if n >= 3 else str(n)] += 1
        print("  成员一轮内给总管发信：0 条 {} 轮，1 条 {} 轮，2 条 {} 轮，3 条以上 {} 轮".format(
            burst["0"], burst["1"], burst["2"], burst["3+"]))
        print("  投递失败通知（成员连续投递失败被暂停）：{} 条".format(failures))

    # ---- 3. refused team tool calls ----
    print()
    print("三、团队工具调用与被拒")
    any_line = False
    for agent in agents:
        turns = turns_by_slot[agent.slot_id]
        calls = collections.Counter()
        errors = collections.Counter()
        refusals = collections.Counter()
        saved = 0
        for t in turns:
            calls.update(t["team_tools"])
            errors.update(t["team_tool_errors"])
            refusals.update(t["refusals"])
            saved += t["night_saved"]
        if not calls:
            continue
        any_line = True
        call_text = "  ".join("{} {}{}".format(k, v, "(失败 {})".format(errors[k]) if errors[k] else "") for k, v in calls.most_common())
        print("  {}：{}".format(agent.label, call_text))
        if refusals or saved:
            parts = ["{} {}".format(k, v) for k, v in refusals.most_common()]
            if saved:
                parts.append("夜间提问存到早上 {}".format(saved))
            print("    被拒或值守处理：" + "  ".join(parts))
    if not any_line:
        print("  没有团队工具调用记录。")

    # ---- 4. per requirement ----
    print()
    print("四、按需求")
    keys = set()
    for t in tasks:
        keys.update(t["keys"])
    for m in mail:
        keys.update(m["keys"])
    req_rows = {}
    for req_key, stage, rework, updated_at in conn.execute(
        "SELECT req_key, stage, rework_cycles, updated_at FROM team_requirements WHERE team_id = ? ORDER BY updated_at",
        (team_id,),
    ):
        req_rows[str(req_key).upper()] = (stage, rework)
    confirmations = {}
    for req_key, rounds, confirmed_at, accepted_at, waived, reopened_at in conn.execute(
        "SELECT req_key, rounds, confirmed_at, accepted_at, accepted_waived, reopened_at "
        "FROM team_requirement_confirmations WHERE team_id = ?",
        (team_id,),
    ):
        confirmations[str(req_key).upper()] = (rounds, confirmed_at, accepted_at, waived, reopened_at)
    keys.update(k for k in req_rows if k.startswith("R"))
    if not keys:
        print("  没有带需求编号的任务或消息。")
    for key in sorted(keys, key=lambda k: int(k[1:]) if k[1:].isdigit() else 0):
        ktasks = [t for t in tasks if key in t["keys"]]
        kinds = collections.Counter(t["kind"] for t in ktasks)
        done = sum(1 for t in ktasks if t["status"] == "completed")
        statuses = collections.Counter(t["handoff"].get("status") for t in ktasks if t["handoff"])
        stage, rework = req_rows.get(key, ("-", "-"))
        conf = confirmations.get(key)
        conf_text = "确认轮 {}{}{}{}".format(
            conf[0] if conf else "-",
            "  已验收" + ("(免验)" if conf and conf[3] else "") if conf and conf[2] else "  未验收",
            "  曾被退回" if conf and conf[4] else "",
            "" if conf and conf[1] else "  未确认",
        )
        wakes = sum(1 for ks in turn_keys if key in ks) if lead is not None else 0
        print("  {}  阶段 {}  返工轮 {}  {}".format(key, stage, rework, conf_text))
        print("      任务 实施 {} / 评估 {} / 验证 {}（已完成 {}）  结构化交接 {}  唤醒总管 {} 轮".format(
            kinds["实施"], kinds["评估"], kinds["验证"], done,
            " / ".join("{} {}".format(s, n) for s, n in statuses.most_common()) or "无", wakes))

        # Verifier → lead → expert → lead → verifier loops on this requirement.
        loops = rechecks = direct = state = 0
        kmail = [m for m in mail if key in m["keys"] and m["type"] != "idle_notification"]
        for m in kmail:
            src, dst = kind_of(m["from"], by_slot), kind_of(m["to"], by_slot)
            if {src, dst} == {"verifier", "expert"}:
                direct += 1
            if src == "verifier" and dst == "lead":
                state = 1
            elif state == 1 and src == "lead" and dst == "expert":
                loops += 1
                state = 2
            elif state == 2 and src == "expert" and dst == "lead":
                state = 3
            elif state == 3 and src == "lead" and dst == "verifier":
                rechecks += 1
                state = 0
        print("      验证员→总管→专家 {} 次，其中又回到验证员 {} 次；验证员与专家直接往来 {} 条".format(loops, rechecks, direct))

        # Report completeness: structured handoffs exactly, plain messages by words only.
        handoffs = [t for t in ktasks if t["handoff"]]
        no_evidence = sum(1 for t in handoffs if not t["handoff"].get("evidence"))
        impl_no_files = sum(1 for t in handoffs if t["kind"] == "实施" and not t["handoff"].get("files_changed"))
        reports = [m for m in kmail if is_member_report(m, by_slot) and kind_of(m["from"], by_slot) in ("expert", "verifier")
                   and kind_of(m["to"], by_slot) == "lead" and not m["content"].startswith(HANDOFF_PREFIX)
                   and m["len"] >= SUBSTANTIAL_REPORT_CHARS]
        words_no_evidence = sum(1 for m in reports if not EVIDENCE_WORDS.search(m["content"]))
        words_no_files = sum(1 for m in reports
                             if kind_of(m["from"], by_slot) == "expert" and not FILES_WORDS.search(m["content"]))
        words_no_status = sum(1 for m in reports if not STATUS_WORDS.search(m["content"]))
        print("      报告字段：结构化交接 {} 份，缺证据 {}，实施缺文件清单 {}；消息报告 {} 份（只按字样粗查）"
              "未出现证据字样 {}，专家报告未出现文件清单字样 {}，未出现状态字样 {}".format(
                  len(handoffs), no_evidence, impl_no_files, len(reports), words_no_evidence, words_no_files, words_no_status))

    # ---- 5. most back-and-forth pairs ----
    print()
    print("五、来回最多的成员对（按需求，连续同向的消息算一次）")
    beats = collections.Counter()
    last_dir = {}
    for m in mail:
        if m["type"] != "message" or m["from"] not in by_slot or m["to"] not in by_slot or m["from"] == m["to"]:
            continue
        if DELIVERY_FAILURE_RE.match(m["content"]):
            continue
        pair = tuple(sorted((m["from"], m["to"])))
        for key in (m["keys"] or ["无编号"]):
            ident = (pair, key)
            direction = (m["from"], m["to"])
            if last_dir.get(ident) != direction:
                beats[ident] += 1
                last_dir[ident] = direction
    top = beats.most_common(8)
    if not top:
        print("  没有成员之间的消息。")
    for (pair, key), count in top:
        print("  {} ↔ {}  [{}]  来回 {} 次".format(who(pair[0], by_slot), who(pair[1], by_slot), key, count - 1 if count else 0))


if __name__ == "__main__":
    main()
