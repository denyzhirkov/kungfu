#!/usr/bin/env python3
"""Derive candidate benchmark cases from local Claude Code transcripts.

For each session, every ask_context query is paired with the project files
edited (Edit/Write) after it and before the next ask_context call. Output goes
to research/cases-local/ (gitignored) in the research/cases schema; review
before promoting anything to research/cases.

    scripts/transcript-cases.py [project_root] [--transcripts DIR] [--out DIR]
    scripts/transcript-cases.py --self-test
"""
import argparse
import hashlib
import json
import os
import sys
import tempfile
from pathlib import Path

VALID_BUDGETS = {"tiny", "small", "medium", "full"}
EDIT_TOOLS = {"Edit", "Write"}
ID_FIRST, ID_LAST = 500, 999  # committed cases count up from 001; stay clear of them
STAT_KEYS = ["sessions", "queries", "malformed", "skip_no_query", "skip_no_edits",
             "skip_outside_root", "skip_missing_file", "skip_failed_edit",
             "skip_duplicate", "overflow"]


def load_session(path, stats):
    """Return (tool_uses, error_ids): assistant tool_use blocks in file order
    as (id, name, input), and the ids of tool_results flagged is_error."""
    uses, errors = [], set()
    with open(path, encoding="utf-8", errors="replace") as fh:
        for line in fh:
            if not line.strip():
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                obj = None
            if not isinstance(obj, dict):
                stats["malformed"] += 1
                continue
            msg = obj.get("message")
            content = msg.get("content") if isinstance(msg, dict) else None
            if not isinstance(content, list):
                continue
            for block in content:
                if not isinstance(block, dict):
                    continue
                if obj.get("type") == "assistant" and block.get("type") == "tool_use":
                    inp = block.get("input")
                    uses.append((block.get("id"), block.get("name") or "",
                                 inp if isinstance(inp, dict) else {}))
                elif block.get("type") == "tool_result" and block.get("is_error"):
                    errors.add(block.get("tool_use_id"))
    return uses, errors


def relativize(file_path, root):
    """Project-relative path, or None when it escapes the (resolved) root.
    Agent worktrees map back to the project; `..` and symlink escapes are rejected."""
    if not os.path.isabs(file_path):
        return None
    p = Path(os.path.normpath(file_path))
    try:
        parts = p.relative_to(root / ".claude" / "worktrees").parts
        rel = Path(*parts[1:]) if len(parts) > 1 else None
    except ValueError:
        try:
            rel = p.relative_to(root)
        except ValueError:
            rel = None
    if rel is None:
        return None
    try:
        (root / rel).resolve().relative_to(root)
    except ValueError:
        return None
    return rel.as_posix()


def session_pairs(path, root, stats):
    """Return [(query, budget, sorted files)] for one transcript file."""
    uses, errors = load_session(path, stats)
    pairs, cur = [], None
    for use_id, name, inp in uses:
        if name.endswith("ask_context"):
            stats["queries"] += 1
            if cur:
                pairs.append(cur)
            q = inp.get("query")
            if isinstance(q, str) and q.strip():
                cur = (q.strip(), inp.get("budget"), set())
            else:
                cur = None
                stats["skip_no_query"] += 1
        elif name in EDIT_TOOLS and cur is not None:
            fp = inp.get("file_path")
            if not isinstance(fp, str):
                continue
            if use_id in errors:
                stats["skip_failed_edit"] += 1
                continue
            rel = relativize(fp, root)
            if rel is None:
                stats["skip_outside_root"] += 1
            elif not (root / rel).is_file():
                stats["skip_missing_file"] += 1
            else:
                cur[2].add(rel)
    if cur:
        pairs.append(cur)
    out = []
    for q, budget, files in pairs:
        if files:
            out.append((q, budget if budget in VALID_BUDGETS else "small", sorted(files)))
        else:
            stats["skip_no_edits"] += 1
    return out


def is_ours(path):
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError):
        return False
    return isinstance(data, dict) and data.get("source") == "transcript"


def run(root, tdir, out, project):
    """Scan tdir, write cases into out. Returns (stats, written)."""
    stats = dict.fromkeys(STAT_KEYS, 0)
    seen = {}
    # subagent transcripts sit in sibling directories; each file is one session
    for f in sorted(tdir.rglob("*.jsonl")):
        stats["sessions"] += 1
        for q, budget, files in session_pairs(f, root, stats):
            key = json.dumps([q, files])
            if key in seen:
                stats["skip_duplicate"] += 1
            else:
                seen[key] = (q, budget, files)

    out.mkdir(parents=True, exist_ok=True)
    for old in out.glob("case-*.json"):  # regenerate so a rerun is idempotent
        if is_ours(old):
            old.unlink()

    used, written = set(), 0
    span = ID_LAST - ID_FIRST + 1
    for key in sorted(seen):
        q, budget, files = seen[key]
        start = int(hashlib.sha1(key.encode()).hexdigest(), 16) % span
        n = next((ID_FIRST + (start + i) % span for i in range(span)
                  if ID_FIRST + (start + i) % span not in used
                  and not (out / f"case-{ID_FIRST + (start + i) % span:03d}.json").exists()),
                 None)
        if n is None:
            stats["overflow"] += 1
            continue
        used.add(n)
        case = {
            "id": f"case-{n:03d}",
            "category": "file-discovery",
            "project": project,
            "task": "Transcript-derived: " + (q if len(q) <= 120 else q[:117] + "..."),
            "input": {"query": q, "command": "ask-context", "budget": budget},
            "expected": {"must_include": files},
            "source": "transcript",
        }
        (out / f"case-{n:03d}.json").write_text(json.dumps(case, indent=2) + "\n")
        written += 1
    return stats, written


def print_summary(stats, written, out):
    print(f"sessions scanned:    {stats['sessions']}")
    print(f"queries seen:        {stats['queries']}")
    print(f"cases written:       {written}  -> {out}")
    print(f"skipped queries:     no edits {stats['skip_no_edits']}, "
          f"empty query {stats['skip_no_query']}, duplicate {stats['skip_duplicate']}")
    print(f"skipped edit paths:  outside root {stats['skip_outside_root']}, "
          f"missing in tree {stats['skip_missing_file']}, failed edit {stats['skip_failed_edit']}")
    print(f"malformed lines:     {stats['malformed']}")
    print(f"id range overflow:   {stats['overflow']} cases not written "
          f"(ids case-{ID_FIRST}..case-{ID_LAST})")


def _line(i, name, inp):
    return json.dumps({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": f"t{i}", "name": name, "input": inp}]}})


def self_test():
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp).resolve()
        root, outside, tdir = tmp / "proj", tmp / "outside", tmp / "tr"
        for d in (root, outside, tdir):
            d.mkdir()
        for name in ("a.py", "b.py", "c.py"):
            (root / name).write_text("x")
        (outside / "x.py").write_text("x")
        (root / "link").symlink_to(outside)
        edit = lambda i, p: _line(i, "Edit", {"file_path": str(p)})  # noqa: E731
        ask = lambda i, q, n="mcp__plugin_kungfu_kungfu__ask_context": _line(i, n, {"query": q})  # noqa: E731
        failed = json.dumps({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "t5", "is_error": True}]}})
        (tdir / "s.jsonl").write_text("\n".join([
            "[1,2]", "not json", ask(1, "q one"),
            edit(2, root / "a.py"), edit(3, root / ".." / "outside" / "x.py"),
            edit(4, root / "link" / "x.py"), edit(5, root / "b.py"),
            edit(6, root / "gone.py"), failed,
        ]) + "\n")
        out = tmp / "out"
        (out).mkdir()
        (out / "case-501.json").write_text("[]")  # non-dict file must not crash cleanup
        stats, written = run(root, tdir, out, "kungfu")
        case_file = next(p for p in sorted(out.glob("case-*.json")) if p.name != "case-501.json")
        case = json.loads(case_file.read_text())
        assert written == 1 and case["expected"]["must_include"] == ["a.py"], case
        assert stats["malformed"] == 2 and stats["queries"] == 1, stats
        assert stats["skip_outside_root"] == 2, stats
        assert stats["skip_failed_edit"] == 1 and stats["skip_missing_file"] == 1, stats

        # overflow: more distinct pairs than ids must terminate and be counted
        many = ID_LAST - ID_FIRST + 2
        lines = []
        for i in range(many):
            lines += [ask(10 * i, f"q{i}"), edit(10 * i + 1, root / "a.py")]
        (tdir / "s.jsonl").write_text("\n".join(lines) + "\n")
        stats, written = run(root, tdir, tmp / "out2", "kungfu")
        assert written == many - 1 and stats["overflow"] == 1, (written, stats)
    print("self-test: ok")


def main():
    repo = Path(__file__).resolve().parent.parent
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("project_root", nargs="?", default=str(repo))
    ap.add_argument("--transcripts", help="transcript dir (default: ~/.claude/projects/<slug>)")
    ap.add_argument("--out", default=str(repo / "research" / "cases-local"))
    ap.add_argument("--self-test", action="store_true", help="run the built-in fixture test")
    args = ap.parse_args()
    if args.self_test:
        self_test()
        return

    root = Path(args.project_root).resolve()
    slug = str(root).replace("/", "-")
    tdir = Path(args.transcripts or Path.home() / ".claude" / "projects" / slug).expanduser()
    if not tdir.is_dir():
        sys.exit(f"ERROR: transcript dir not found: {tdir} (use --transcripts)")
    project = "kungfu" if (root / "crates" / "kungfu-core").is_dir() else root.name
    out = Path(args.out)
    stats, written = run(root, tdir, out, project)
    print_summary(stats, written, out)


if __name__ == "__main__":
    main()
