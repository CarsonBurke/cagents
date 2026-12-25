"""The past of a store that somebody has used for months, for scripts/prove-update.

A service reads its store when it starts, so a switch takes as long as that is large. What is
added are closed agents and their finished runs, copies of ones the run itself has finished,
under names and IDs of their own.
"""

from __future__ import annotations

import json
import sqlite3
import uuid

RUNS_EACH = 4.5  # As in a store after a few months of daily use.
RESULT_BYTES = 1500


def add_past(store, agents):
    """Adds `agents` closed agents with their runs. The service may be running. Returns both counts."""
    db = sqlite3.connect(store, timeout=30.0, isolation_level=None)
    try:
        db.execute("PRAGMA foreign_keys = ON")
        db.execute("BEGIN IMMEDIATE")
        patterns = db.execute("""
            SELECT a.origin, a.record, a.workspace_visible, r.request, r.revision, r.record
            FROM agents a JOIN agent_runs r ON r.agent = a.id
            WHERE r.state = 'succeeded' GROUP BY a.id ORDER BY a.id""").fetchall()
        if not patterns:
            raise RuntimeError("no agent has finished anything yet")
        runs = 0
        for number in range(agents):
            origin, record, visible, request, revision, run = patterns[number % len(patterns)]
            agent = _closed(json.loads(record), number)
            columns = {"id": agent["id"], "origin": origin, "record": _text(agent),
                       "session_id": agent["session"]["Chat"]["id"] if agent["session"] else None,
                       "closed": 1, "workspace_visible": visible}
            _insert(db, "agents", columns)
            while runs < (number + 1) * RUNS_EACH:
                past = {**json.loads(run), "id": str(uuid.uuid4()), "agent": agent["id"]}
                past["result"] = {**(past.get("result") or {}), "text": _words(runs)}
                past["provider_key"] = f"past:{past['id']}"
                _insert(db, "agent_runs", {"id": past["id"], "agent": agent["id"], "origin": origin,
                                           "idempotency_key": f"past-{past['id']}", "request": request,
                                           "state": "succeeded", "revision": revision, "record": _text(past)})
                runs += 1
        db.execute("COMMIT")
        return agents, runs
    finally:
        db.close()


def count_past(store):
    """How many agents and runs of the past there are now."""
    db = sqlite3.connect(store, timeout=30.0)
    try:
        return tuple(db.execute(f"SELECT count(*) FROM {what}").fetchone()[0] for what in (
            "agents WHERE closed AND record ->> 'name' LIKE 'past-%'",
            "agent_runs WHERE idempotency_key LIKE 'past-%'"))
    finally:
        db.close()


def _closed(agent, number):
    agent.update(id=str(uuid.uuid4()), name=f"past-{number}", closed=True)
    chat = (agent.get("session") or {}).get("Chat")
    if chat is None:
        agent["session"] = None
        return agent
    chat["id"] = str(uuid.uuid4())
    if (chat.get("launch") or {}).get("session_id"):
        chat["launch"]["session_id"] = str(uuid.uuid4())
    return agent


def _insert(db, table, columns):
    db.execute(f"INSERT INTO {table} ({', '.join(columns)}) VALUES ({', '.join('?' * len(columns))})",
               tuple(columns.values()))


def _text(record):
    return json.dumps(record, separators=(",", ":"), sort_keys=True)


def _words(number):
    line = f"Finished part {number} of the work long ago. "
    return (line * (RESULT_BYTES // len(line) + 1))[:RESULT_BYTES]
