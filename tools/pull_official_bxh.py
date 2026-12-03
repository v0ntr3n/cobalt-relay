#!/usr/bin/env python3
"""Pull official OMG3Q BXH leaderboards, Arena ladder, and top player formations
into `official_bxh_snapshot.json` for `cobalt-relay` (`crates/gserver/src/bxh_snapshot.rs`).

Usage examples:
  1) Using an existing official TCP game session (host/port/pid/token):
     python pull_official_bxh.py --host <GAME_HOST> --port <GAME_PORT> --pid <PID> --token <TOKEN>

  2) Using a compatible HTTP mapi login (e.g. local gserver smoke test):
     python pull_official_bxh.py --mapi-url http://127.0.0.1:12412 --username <USER> --password <PASS> --group-id 2900162

  3) Merging/normalizing a previously captured JSON file:
     python pull_official_bxh.py --from-capture raw_bxh.json --out D:\\AI\\OMG3Q\\gserver\\official_bxh_snapshot.json
"""

from __future__ import annotations

import argparse
import json
import sys
import time
from pathlib import Path
from typing import Any, Dict, Iterable, List, Optional, Set

# Locate e2e_tests/lib for the exact OMG3Q AMF3/TCP RPC client
_HERE = Path(__file__).resolve()
for _cand in [
    _HERE.parents[2] / "e2e_tests",
    _HERE.parents[3] / "e2e_tests",
    Path(r"D:\AI\OMG3Q\e2e_tests"),
]:
    if (_cand / "lib" / "rpc_client.py").exists():
        if str(_cand) not in sys.path:
            sys.path.insert(0, str(_cand))
        break

from lib.mapi_client import MapiClient  # type: ignore  # noqa: E402
from lib.rpc_client import Amf3RpcClient  # type: ignore  # noqa: E402

# Official `top.get` tabs from `RanklistConst.lua:268` (`NET_RANK_ARRAY[1]`)
OFFICIAL_TOP_TABS: List[str] = [
    "fight_force_max",
    "level",
    "guild_fight_force",
    "star_normal",
    "arena",
    "tower",
    "passCity",
]

DEFAULT_OUT = Path(r"D:\AI\OMG3Q\gserver\official_bxh_snapshot.json")


def _to_json_safe(obj: Any) -> Any:
    """Convert AMF3-decoded Python objects (including int-keyed dicts & bytes) into JSON-safe values."""
    if obj is None or isinstance(obj, (bool, int, float, str)):
        return obj
    if isinstance(obj, (bytes, bytearray)):
        return obj.decode("utf-8", errors="replace")
    if isinstance(obj, dict):
        return {str(k): _to_json_safe(v) for k, v in obj.items()}
    if isinstance(obj, (list, tuple)):
        return [_to_json_safe(v) for v in obj]
    return str(obj)


def _iter_rank_entries(tab_val: Any) -> Iterable[Dict[str, Any]]:
    if not isinstance(tab_val, dict):
        return
    rank_obj = tab_val.get("rank")
    if isinstance(rank_obj, dict):
        for entry in rank_obj.values():
            if isinstance(entry, dict):
                yield entry
    elif isinstance(rank_obj, list):
        for entry in rank_obj:
            if isinstance(entry, dict):
                yield entry


def _extract_top_uids(snapshot: Dict[str, Any], limit: int) -> List[int]:
    uids: List[int] = []
    seen: Set[int] = set()

    def _add(raw_uid: Any) -> None:
        try:
            u = int(raw_uid)
        except (TypeError, ValueError):
            return
        if u > 0 and u not in seen:
            seen.add(u)
            uids.append(u)

    # Prioritize fight_force_max, arena, level, then remaining tabs
    top_map = snapshot.get("top") or {}
    ordered_tabs = ["fight_force_max", "arena", "level"] + [
        t for t in top_map.keys() if t not in {"fight_force_max", "arena", "level"}
    ]
    for tab in ordered_tabs:
        for entry in _iter_rank_entries(top_map.get(tab)):
            _add(entry.get("uid"))
            if len(uids) >= limit:
                return uids

    wf = snapshot.get("world_fight_force")
    for entry in _iter_rank_entries(wf):
        _add(entry.get("uid"))
        if len(uids) >= limit:
            return uids

    arena = snapshot.get("arena")
    if isinstance(arena, dict):
        res = arena.get("res")
        if isinstance(res, dict):
            for key in ("top10", "opponents"):
                arr = res.get(key)
                if isinstance(arr, list):
                    for entry in arr:
                        if isinstance(entry, dict):
                            _add(entry.get("uid"))
                            if len(uids) >= limit:
                                return uids
    return uids


def pull_via_rpc(
    rpc: Amf3RpcClient,
    tabs: List[str],
    world_limit: int,
    max_formations: int,
    delay_sec: float,
) -> Dict[str, Any]:
    snapshot: Dict[str, Any] = {
        "top": {},
        "world_fight_force": None,
        "arena": None,
        "formations": {},
    }

    for tab in tabs:
        print(f"[BXH] Fetching top.get({tab!r}) ...", flush=True)
        resp = rpc.call("top.get", [tab])
        if resp.err == "ok" and resp.ret is not None:
            snapshot["top"][tab] = _to_json_safe(resp.ret)
            n = len(list(_iter_rank_entries(snapshot["top"][tab])))
            print(f"      -> ok ({n} rank rows)", flush=True)
        else:
            print(f"      -> skipped (err={resp.err!r})", flush=True)
        if delay_sec > 0:
            time.sleep(delay_sec)

    print(f"[BXH] Fetching top.getWorldFightForceRank([0, {world_limit}]) ...", flush=True)
    wf_resp = rpc.call("top.getWorldFightForceRank", [0, world_limit])
    if wf_resp.err == "ok" and wf_resp.ret is not None:
        snapshot["world_fight_force"] = _to_json_safe(wf_resp.ret)
        n = len(list(_iter_rank_entries(snapshot["world_fight_force"])))
        print(f"      -> ok ({n} rows)", flush=True)
    else:
        print(f"      -> skipped (err={wf_resp.err!r})", flush=True)
    if delay_sec > 0:
        time.sleep(delay_sec)

    print("[BXH] Fetching arena.enterArena([]) ...", flush=True)
    ar_resp = rpc.call("arena.enterArena", [])
    if ar_resp.err == "ok" and ar_resp.ret is not None:
        snapshot["arena"] = _to_json_safe(ar_resp.ret)
        print("      -> ok", flush=True)
    else:
        print(f"      -> skipped (err={ar_resp.err!r})", flush=True)
    if delay_sec > 0:
        time.sleep(delay_sec)

    uids = _extract_top_uids(snapshot, max_formations)
    print(f"[BXH] Fetching formations for {len(uids)} top players ...", flush=True)
    for idx, uid in enumerate(uids, 1):
        f_resp = rpc.call("formation.getOtherPositionInfo", [uid])
        if f_resp.err == "ok" and isinstance(f_resp.ret, dict):
            snapshot["formations"][str(uid)] = _to_json_safe(f_resp.ret)
            print(f"      [{idx}/{len(uids)}] uid={uid} -> ok", flush=True)
        else:
            print(f"      [{idx}/{len(uids)}] uid={uid} -> skipped (err={f_resp.err!r})", flush=True)
        if delay_sec > 0:
            time.sleep(delay_sec)

    return snapshot


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Pull OMG3Q official BXH tabs, Arena ladder, and top player formations into official_bxh_snapshot.json"
    )
    ap.add_argument("--out", type=Path, default=DEFAULT_OUT, help=f"Output JSON path (default: {DEFAULT_OUT})")
    ap.add_argument("--tabs", default=",".join(OFFICIAL_TOP_TABS), help="Comma-separated top.get tab keys")
    ap.add_argument("--world-limit", type=int, default=50, help="Limit for top.getWorldFightForceRank (default: 50)")
    ap.add_argument("--max-formations", type=int, default=25, help="Max top-player formations to pull (default: 25)")
    ap.add_argument("--delay", type=float, default=0.15, help="Delay (seconds) between RPC calls (default: 0.15)")

    # Mode 1: Direct TCP session
    ap.add_argument("--host", help="Game TCP server host")
    ap.add_argument("--port", type=int, help="Game TCP server port")
    ap.add_argument("--pid", help="Account PID (used for user.login if provided)")
    ap.add_argument("--token", help="Authenticated session token / login hash")
    ap.add_argument("--uid", type=int, help="Optional character UID for user.userLogin")

    # Mode 2: HTTP mapi login
    ap.add_argument("--mapi-url", help="HTTP mapi base URL (e.g. http://127.0.0.1:12412)")
    ap.add_argument("--username", help="Account username for --mapi-url login")
    ap.add_argument("--password", help="Account password for --mapi-url login")
    ap.add_argument("--group-id", default="2900162", help="Server group_id (default: 2900162)")

    # Mode 3: Normalize existing capture JSON
    ap.add_argument("--from-capture", type=Path, help="Import/normalize an existing raw BXH capture JSON")

    args = ap.parse_args()
    tabs = [t.strip() for t in args.tabs.split(",") if t.strip()]

    if args.from_capture:
        raw = json.loads(args.from_capture.read_text(encoding="utf-8"))
        snapshot = {
            "top": raw.get("top", {}),
            "world_fight_force": raw.get("world_fight_force"),
            "arena": raw.get("arena"),
            "formations": raw.get("formations", {}),
        }
    elif args.mapi_url:
        if not args.username or not args.password:
            ap.error("--mapi-url requires --username and --password")
        mapi = MapiClient(args.mapi_url)
        auth = mapi.account_auth(args.username, args.password)
        pid = str(auth.get("pid") or auth.get("userID") or args.username)
        session_id = str(auth.get("sessionID") or auth.get("token") or "")
        hash_info = mapi.get_hash(args.group_id, pid, session_id)
        host = args.host or str(hash_info.get("host") or "127.0.0.1")
        port = args.port or int(hash_info.get("port") or 8160)
        rpc = Amf3RpcClient(host, port)
        rpc.connect()
        try:
            rpc.login_from_hash_info(hash_info)
            users = rpc.call("user.getUsers", [])
            if users.err == "ok" and isinstance(users.ret, list) and users.ret:
                uid = int(users.ret[0]["uid"])
                rpc.call("user.userLogin", [uid])
            snapshot = pull_via_rpc(rpc, tabs, args.world_limit, args.max_formations, args.delay)
        finally:
            rpc.close()
            mapi.close()
    elif args.host and args.port and args.token:
        rpc = Amf3RpcClient(args.host, args.port)
        rpc.connect()
        try:
            if args.pid:
                rpc.call("user.login", [{"pid": args.pid, "token": args.token}])
            else:
                rpc.token = str(args.token)
            if args.uid:
                rpc.call("user.userLogin", [args.uid])
            snapshot = pull_via_rpc(rpc, tabs, args.world_limit, args.max_formations, args.delay)
        finally:
            rpc.close()
    else:
        ap.error("Provide either (--host, --port, --token), (--mapi-url, --username, --password), or --from-capture")
        return 2

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(snapshot, ensure_ascii=False, indent=2), encoding="utf-8")
    print(
        f"[BXH] Saved {args.out} "
        f"(tabs={len(snapshot['top'])}, formations={len(snapshot['formations'])}, "
        f"world_ff={'yes' if snapshot['world_fight_force'] else 'no'}, "
        f"arena={'yes' if snapshot['arena'] else 'no'})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
