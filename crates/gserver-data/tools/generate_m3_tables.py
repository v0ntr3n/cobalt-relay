#!/usr/bin/env python3
"""
Generate `crates/gserver-data/src/generated_m3_tables.rs` from decrypted client SQLite `.db` files:
1. `monster.db` (`monster` + `monster_tmpl`) cross-validated against `skill.db` -> `MONSTER_SKILL_PAIRS` + `MONSTER_SKILL_INDEX`
2. `copy.db` (`strongh`) + `fightBaseData.db` (`battle_dialog`, `battle_event`) -> `STAGE_EXTRA_MONSTERS`
3. `function_node.db` + `timeMachine_function_node.db` -> `FUNCTION_NODE_RULES` + `TM_FUNCTION_NODE_RULES`
"""

from __future__ import annotations

import argparse
import os
import sqlite3
import sys
import tempfile
from pathlib import Path
from typing import Dict, List, Optional, Set, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))
import export_db_to_json as exp


def read_db_table(db_path: Path, table_name: str) -> Tuple[List[str], List[dict]]:
    raw = db_path.read_bytes()
    was_enc = exp.is_bt_encrypted(raw)
    sqlite_bytes = exp.bt_decrypt(raw) if was_enc else raw
    tmp_path: Optional[Path] = None
    target = db_path
    if was_enc:
        fd, name = tempfile.mkstemp(prefix="m3_gen_", suffix=".db")
        os.close(fd)
        tmp_path = Path(name)
        tmp_path.write_bytes(sqlite_bytes)
        target = tmp_path

    try:
        conn = sqlite3.connect(f"file:{target}?mode=ro", uri=True)
        cur = conn.cursor()
        cur.execute(f'SELECT * FROM "{table_name}"')
        sql_cols = [d[0] for d in (cur.description or [])]
        rows = cur.fetchall()
        has_bt = bool(sql_cols and sql_cols[-1] == "babeltime")
        scols: List[str] = []
        recs: List[dict] = []
        for r in rows:
            rid = str(r[0]) if r[0] is not None else ""
            last = exp.decrypt_cell_value(r[-1], is_last_col=True) if has_bt else ""
            if has_bt and rid == "0":
                parts = last.split("\\~")
                scols = parts[0].split(",") if parts and parts[0] else []
                continue
            rec: dict = {"id": exp.coerce_scalar(rid)}
            if has_bt:
                for i, scol in enumerate(sql_cols[1:-1], start=1):
                    val = r[i]
                    rec[scol] = val if isinstance(val, int) else exp.coerce_scalar(str(val or ""))
                vals = last.split(",")
                for i, cname in enumerate(scols):
                    if cname:
                        rec[cname] = exp.coerce_scalar(vals[i] if i < len(vals) else "")
            else:
                for i, scol in enumerate(sql_cols[1:], start=1):
                    val = r[i]
                    rec[scol] = val if isinstance(val, int) else exp.coerce_scalar(str(val or ""))
            recs.append(rec)
        conn.close()
        return sql_cols, recs
    finally:
        if tmp_path is not None and tmp_path.exists():
            tmp_path.unlink()


def pos_u32(val: object) -> int:
    if isinstance(val, int) and not isinstance(val, bool) and val > 0:
        return val
    if isinstance(val, str) and val.isdigit():
        v = int(val)
        return v if v > 0 else 0
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--db-dir",
        type=Path,
        default=Path(r"D:\AI\OMG3Q\Resources_Axmol_Converted\Resources\res\database"),
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "src" / "generated_m3_tables.rs",
    )
    args = parser.parse_args()

    # 1. Valid skill IDs from skill.db
    _, skill_rows = read_db_table(args.db_dir / "skill.db", "skill")
    valid_skills: Set[int] = {pos_u32(r.get("id")) for r in skill_rows if pos_u32(r.get("id")) > 0}

    # 2. Monster skill index (`monster` -> fallback `monster_tmpl[prototype_id]`)
    _, monster_rows = read_db_table(args.db_dir / "monster.db", "monster")
    _, tmpl_rows = read_db_table(args.db_dir / "monster.db", "monster_tmpl")
    tmpl_by_id = {pos_u32(r.get("id")): r for r in tmpl_rows if pos_u32(r.get("id")) > 0}

    pairs: List[Tuple[int, int]] = []
    pair_to_idx: Dict[Tuple[int, int], int] = {}
    monster_index: List[Tuple[int, int]] = []

    for m in sorted(monster_rows, key=lambda r: pos_u32(r.get("id"))):
        mid = pos_u32(m.get("id"))
        if mid == 0:
            continue
        tmpl = tmpl_by_id.get(pos_u32(m.get("prototype_id")), {})
        com = pos_u32(m.get("com_atk")) or pos_u32(tmpl.get("com_atk"))
        ang = pos_u32(m.get("angry_atk")) or pos_u32(tmpl.get("angry_atk"))
        if com not in valid_skills:
            com = 0
        if ang not in valid_skills:
            ang = 0
        if com == 0 and ang == 0:
            continue
        pair = (com, ang)
        idx = pair_to_idx.get(pair)
        if idx is None:
            idx = len(pairs)
            pairs.append(pair)
            pair_to_idx[pair] = idx
        monster_index.append((mid, idx))

    # 3. Stage extraMonster IDs (`copy.db:strongh` -> `fightBaseData.db:battle_dialog` -> `battle_event`)
    _, strongh_rows = read_db_table(args.db_dir / "copy.db", "strongh")
    _, bdialog_rows = read_db_table(args.db_dir / "fightBaseData.db", "battle_dialog")
    _, bevent_rows = read_db_table(args.db_dir / "fightBaseData.db", "battle_event")
    bdialog_by_id = {pos_u32(r.get("id")): r for r in bdialog_rows}
    bevent_by_id = {pos_u32(r.get("id")): r for r in bevent_rows}

    stage_extras: List[Tuple[int, List[int]]] = []
    for s in sorted(strongh_rows, key=lambda r: pos_u32(r.get("id"))):
        sid = pos_u32(s.get("id"))
        if sid == 0:
            continue
        dialog_ids: List[int] = []
        for col in ("first_battle_dialog_ids", "battle_dialog_ids"):
            val = s.get(col)
            if val is not None:
                for p in str(val).split("\\~"):
                    for sub in p.split("|"):
                        if sub.isdigit():
                            dialog_ids.append(int(sub))
        extras: List[int] = []
        for did in dialog_ids:
            bd = bdialog_by_id.get(did)
            if not bd:
                continue
            for ecol in ("begin_events", "round_events", "end_events", "pre_skill_events", "after_skill_events"):
                ev_val = bd.get(ecol)
                if ev_val is None:
                    continue
                for chunk in str(ev_val).split("\\~"):
                    for part in chunk.split("|"):
                        if part.isdigit():
                            be = bevent_by_id.get(int(part))
                            mc = be.get("monster_change") if be else None
                            if mc is not None:
                                for mc_part in str(mc).split("\\~"):
                                    fields = mc_part.split("|")
                                    if len(fields) >= 3 and fields[2].isdigit():
                                        mid = int(fields[2])
                                        if mid not in extras:
                                            extras.append(mid)
        if extras:
            stage_extras.append((sid, extras))

    # 3b. Stronghold daily attack limits (`copy.db:strongh.default_limit` & `timeMachine_copy.db:timeMachine_strongh.default_limit`)
    def extract_daily_limits(rows: List[dict]) -> List[Tuple[int, int]]:
        out: List[Tuple[int, int]] = []
        for r in sorted(rows, key=lambda row: pos_u32(row.get("id"))):
            sid = pos_u32(r.get("id"))
            lim = pos_u32(r.get("default_limit"))
            if sid > 0 and lim > 0:
                out.append((sid, lim))
        return out

    strongh_daily_limits = extract_daily_limits(strongh_rows)
    _, tm_strongh_rows = read_db_table(args.db_dir / "timeMachine_copy.db", "timeMachine_strongh")
    tm_strongh_daily_limits = extract_daily_limits(tm_strongh_rows)

    # 4. Function node rules (`function_node.db` & `timeMachine_function_node.db`)
    def extract_switch_rules(db_name: str, table_name: str) -> List[Tuple[int, int, int]]:
        _, rows = read_db_table(args.db_dir / f"{db_name}.db", table_name)
        out: List[Tuple[int, int, int]] = []
        for r in sorted(rows, key=lambda row: pos_u32(row.get("id"))):
            nid = pos_u32(r.get("id"))
            if nid == 0:
                continue
            req_lv = pos_u32(r.get("require_lv"))
            req_st = pos_u32(r.get("require_strongh_id"))
            out.append((nid, req_lv, req_st))
        return out

    fn_rules = extract_switch_rules("function_node", "function_node")
    tm_fn_rules = extract_switch_rules("timeMachine_function_node", "timeMachine_function_node")

    lines: List[str] = [
        "// Auto-generated from decrypted client `.db` tables (`monster.db`, `skill.db`,",
        "// `copy.db`, `fightBaseData.db`, `function_node.db`, `timeMachine_function_node.db`).",
        "// Regenerate with `python crates/gserver-data/tools/generate_m3_tables.py`.",
        "",
        f"/// Deduplicated authentic `(com_atk, angry_atk)` skill pairs ({len(pairs)} entries).",
        "#[rustfmt::skip]",
        "pub const MONSTER_SKILL_PAIRS: &[(u32, u32)] = &[",
    ]
    for com, ang in pairs:
        lines.append(f"    ({com}, {ang}),")
    lines.append("];")
    lines.append("")
    lines.append(f"/// Sorted `(monster_id, pair_idx)` lookup table ({len(monster_index)} monsters from `monster.db`).")
    lines.append("#[rustfmt::skip]")
    lines.append("pub const MONSTER_SKILL_INDEX: &[(u64, u16)] = &[")
    chunk_size = 6
    for i in range(0, len(monster_index), chunk_size):
        chunk = ", ".join(f"({mid}, {idx})" for mid, idx in monster_index[i : i + chunk_size])
        lines.append(f"    {chunk},")
    lines.append("];")
    lines.append("")
    lines.append(f"/// Stage `(strongh_id, &[monster_id_or_1_for_protagonist])` from `battle_event.monster_change` ({len(stage_extras)} stages).")
    lines.append("#[rustfmt::skip]")
    lines.append("pub const STAGE_EXTRA_MONSTERS: &[(u32, &[u32])] = &[")
    for sid, mids in stage_extras:
        mids_str = ", ".join(str(x) for x in mids)
        lines.append(f"    ({sid}, &[{mids_str}]),")
    lines.append("];")
    lines.append("")
    lines.append(f"/// Base `(node_id, require_lv, require_strongh_id)` from `function_node.db` ({len(fn_rules)} nodes).")
    lines.append("#[rustfmt::skip]")
    lines.append("pub const FUNCTION_NODE_RULES: &[(u32, u32, u32)] = &[")
    for nid, lv, st in fn_rules:
        lines.append(f"    ({nid}, {lv}, {st}),")
    lines.append("];")
    lines.append("")
    lines.append(f"/// Time Machine `(node_id, require_lv, require_strongh_id)` from `timeMachine_function_node.db` ({len(tm_fn_rules)} nodes).")
    lines.append("#[rustfmt::skip]")
    lines.append("pub const TM_FUNCTION_NODE_RULES: &[(u32, u32, u32)] = &[")
    for nid, lv, st in tm_fn_rules:
        lines.append(f"    ({nid}, {lv}, {st}),")
    lines.append("];")
    lines.append("")
    lines.append(f"/// Sorted `(strongh_id, default_limit)` from `copy.db:strongh` ({len(strongh_daily_limits)} entries).")
    lines.append("#[rustfmt::skip]")
    lines.append("pub const STRONGH_DAILY_LIMITS: &[(u32, u32)] = &[")
    for i in range(0, len(strongh_daily_limits), chunk_size):
        chunk = ", ".join(f"({sid}, {lim})" for sid, lim in strongh_daily_limits[i : i + chunk_size])
        lines.append(f"    {chunk},")
    lines.append("];")
    lines.append("")
    lines.append(f"/// Sorted `(strongh_id, default_limit)` from `timeMachine_copy.db:timeMachine_strongh` ({len(tm_strongh_daily_limits)} entries).")
    lines.append("#[rustfmt::skip]")
    lines.append("pub const TM_STRONGH_DAILY_LIMITS: &[(u32, u32)] = &[")
    for i in range(0, len(tm_strongh_daily_limits), chunk_size):
        chunk = ", ".join(f"({sid}, {lim})" for sid, lim in tm_strongh_daily_limits[i : i + chunk_size])
        lines.append(f"    {chunk},")
    lines.append("];")
    lines.append("")

    args.out.write_text("\n".join(lines), encoding="utf-8")
    print(f"Wrote {args.out}: {len(pairs)} pairs, {len(monster_index)} monsters, {len(stage_extras)} stages, {len(fn_rules)}/{len(tm_fn_rules)} switch nodes, {len(strongh_daily_limits)}/{len(tm_strongh_daily_limits)} daily limits")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
