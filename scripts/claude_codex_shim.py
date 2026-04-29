#!/Users/iandeherdt/projects/symphony/scripts/.venv/bin/python
"""
Symphony ↔ Anthropic API shim.

Speaks Symphony's Codex-app-server JSON-RPC 2.0 dialect on stdio (see
src/agent/codex.rs) and runs an agentic coding loop against the Anthropic
API. The agent works in the workspace directory Symphony spawns us in.

Requires:
  - python3 with the `anthropic` package (`pip3 install anthropic`)
  - ANTHROPIC_API_KEY in the environment

Optional env:
  - SYMPHONY_AGENT_MODEL    (default: claude-opus-4-7)
  - SYMPHONY_AGENT_EFFORT   (default: high; values: low|medium|high|xhigh|max)
  - SYMPHONY_AGENT_MAX_ITERS (default: 60)
"""

import json
import os
import subprocess
import sys
import threading
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from queue import Queue, Empty
from typing import Any, Optional

try:
    from anthropic import Anthropic, APIError
except ImportError:
    print(
        "claude_codex_shim: missing dependency `anthropic`. "
        "Install with `pip3 install anthropic`.",
        file=sys.stderr,
    )
    sys.exit(127)


MODEL = os.environ.get("SYMPHONY_AGENT_MODEL", "claude-opus-4-7")
EFFORT = os.environ.get("SYMPHONY_AGENT_EFFORT", "high")
MAX_ITERATIONS = int(os.environ.get("SYMPHONY_AGENT_MAX_ITERS", "60"))
MAX_TOOL_OUTPUT = 50_000  # bytes; tool results truncated past this
BASH_DEFAULT_TIMEOUT = 120  # seconds


# ---- JSON-RPC frame I/O ----------------------------------------------------

_stdout_lock = threading.Lock()


def write_frame(frame: dict) -> None:
    line = json.dumps(frame, ensure_ascii=False)
    with _stdout_lock:
        sys.stdout.write(line + "\n")
        sys.stdout.flush()


def log(*args: Any) -> None:
    print("[shim]", *args, file=sys.stderr, flush=True)


def send_response(req_id: int, result: dict) -> None:
    write_frame({"jsonrpc": "2.0", "id": req_id, "result": result})


def send_error(req_id: int, code: int, message: str) -> None:
    write_frame({"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}})


def send_notification(method: str, params: dict) -> None:
    write_frame({"jsonrpc": "2.0", "method": method, "params": params})


# ---- Stdin reader ----------------------------------------------------------

_request_queue: "Queue[dict]" = Queue()
_cancel_event = threading.Event()
_shutdown_event = threading.Event()


def stdin_reader() -> None:
    for raw in sys.stdin:
        line = raw.strip()
        if not line:
            continue
        try:
            frame = json.loads(line)
        except json.JSONDecodeError as e:
            log(f"malformed frame: {e}: {line[:200]!r}")
            continue
        method = frame.get("method")
        if "id" in frame and method:
            _request_queue.put(frame)
        elif method == "cancel":
            log("cancel notification received")
            _cancel_event.set()
        elif method == "shutdown":
            log("shutdown notification received")
            _shutdown_event.set()
            _request_queue.put({"_shutdown": True})
        else:
            log(f"ignored frame: {frame}")
    _shutdown_event.set()
    _request_queue.put({"_shutdown": True})


# ---- Tools -----------------------------------------------------------------

def _resolve(workspace: Path, p: str) -> Path:
    if os.path.isabs(p):
        return Path(p).resolve()
    return (workspace / p).resolve()


def tool_read_file(workspace: Path, args: dict) -> dict:
    path = args["path"]
    target = _resolve(workspace, path)
    try:
        data = target.read_bytes()
    except FileNotFoundError:
        return {"error": f"file not found: {path}"}
    except IsADirectoryError:
        return {"error": f"is a directory: {path}"}
    except OSError as e:
        return {"error": f"read failed: {e}"}
    if len(data) > MAX_TOOL_OUTPUT:
        head = data[:MAX_TOOL_OUTPUT].decode("utf-8", errors="replace")
        return {"content": head, "truncated": True, "size_bytes": len(data)}
    try:
        return {"content": data.decode("utf-8")}
    except UnicodeDecodeError:
        return {"error": "binary file (non-UTF-8); read aborted"}


def tool_write_file(workspace: Path, args: dict) -> dict:
    path = args["path"]
    content = args["content"]
    target = _resolve(workspace, path)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content)
    return {"ok": True, "bytes_written": len(content.encode("utf-8"))}


def tool_edit_file(workspace: Path, args: dict) -> dict:
    path = args["path"]
    old = args["old_string"]
    new = args["new_string"]
    replace_all = bool(args.get("replace_all", False))
    target = _resolve(workspace, path)
    try:
        original = target.read_text()
    except FileNotFoundError:
        return {"error": f"file not found: {path}"}
    occurrences = original.count(old)
    if occurrences == 0:
        return {"error": "old_string not found in file"}
    if occurrences > 1 and not replace_all:
        return {"error": f"old_string is not unique ({occurrences} matches); pass replace_all=true or expand context to make it unique"}
    if replace_all:
        new_content = original.replace(old, new)
        n = occurrences
    else:
        new_content = original.replace(old, new, 1)
        n = 1
    target.write_text(new_content)
    return {"ok": True, "replacements": n}


def tool_list_dir(workspace: Path, args: dict) -> dict:
    path = args.get("path", ".")
    target = _resolve(workspace, path)
    try:
        entries = sorted(target.iterdir(), key=lambda p: p.name)
    except FileNotFoundError:
        return {"error": f"not found: {path}"}
    except NotADirectoryError:
        return {"error": f"not a directory: {path}"}
    items = []
    for e in entries[:200]:
        items.append({"name": e.name, "type": "dir" if e.is_dir() else "file"})
    return {"entries": items, "truncated": len(entries) > 200, "count": len(entries)}


_linear_key_cache: Optional[str] = None
_linear_key_loaded = False


def _load_linear_key() -> Optional[str]:
    global _linear_key_cache, _linear_key_loaded
    if _linear_key_loaded:
        return _linear_key_cache
    _linear_key_loaded = True
    key = os.environ.get("LINEAR_API_KEY")
    if key:
        _linear_key_cache = key
        return key
    keyfile = Path.home() / ".linear_api_key"
    if keyfile.is_file():
        try:
            content = keyfile.read_text().strip()
            if content:
                _linear_key_cache = content
                log(f"loaded LINEAR_API_KEY from {keyfile}")
                return content
        except OSError as e:
            log(f"failed to read {keyfile}: {e}")
    return None


def _linear_request(api_key: str, query: str, variables: dict) -> dict:
    body = json.dumps({"query": query, "variables": variables}).encode("utf-8")
    req = urllib.request.Request(
        "https://api.linear.app/graphql",
        data=body,
        headers={"Content-Type": "application/json", "Authorization": api_key},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        payload = json.loads(resp.read().decode("utf-8"))
    if payload.get("errors"):
        raise RuntimeError(f"linear graphql errors: {payload['errors']}")
    return payload.get("data") or {}


def tool_set_linear_state(workspace: Path, args: dict) -> dict:
    api_key = _load_linear_key()
    if not api_key:
        return {"error": "LINEAR_API_KEY not set and ~/.linear_api_key not readable"}

    issue_ref = args["issue_identifier"]
    state_name = args["state_name"]
    comment = args.get("comment")

    try:
        data = _linear_request(
            api_key,
            "query GetIssue($id: String!) { issue(id: $id) { id identifier state { name } team { states { nodes { id name } } } } }",
            {"id": issue_ref},
        )
        issue = data.get("issue")
        if not issue:
            return {"error": f"issue not found: {issue_ref}"}

        states = issue["team"]["states"]["nodes"]
        target = next((s for s in states if s["name"].lower() == state_name.lower()), None)
        if target is None:
            return {
                "error": f"state '{state_name}' not found on issue's team",
                "available_states": [s["name"] for s in states],
            }

        result = _linear_request(
            api_key,
            "mutation UpdateState($id: String!, $stateId: String!) { issueUpdate(id: $id, input: {stateId: $stateId}) { success issue { identifier state { name } } } }",
            {"id": issue["id"], "stateId": target["id"]},
        )
        update = result.get("issueUpdate") or {}
        if not update.get("success"):
            return {"error": "issueUpdate returned success=false"}

        if comment:
            _linear_request(
                api_key,
                "mutation AddComment($issueId: String!, $body: String!) { commentCreate(input: {issueId: $issueId, body: $body}) { success } }",
                {"issueId": issue["id"], "body": comment},
            )

        return {
            "ok": True,
            "issue": update["issue"]["identifier"],
            "previous_state": issue["state"]["name"],
            "new_state": update["issue"]["state"]["name"],
            "comment_added": bool(comment),
        }

    except urllib.error.HTTPError as e:
        return {"error": f"linear http {e.code}: {e.reason}"}
    except urllib.error.URLError as e:
        return {"error": f"linear network error: {e.reason}"}
    except Exception as e:
        return {"error": f"linear request failed: {e!r}"}


def tool_bash(workspace: Path, args: dict) -> dict:
    command = args["command"]
    timeout = min(int(args.get("timeout_sec", BASH_DEFAULT_TIMEOUT)), 600)
    try:
        proc = subprocess.run(
            ["bash", "-lc", command],
            cwd=str(workspace),
            capture_output=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return {"error": f"command timed out after {timeout}s"}
    except FileNotFoundError:
        return {"error": "bash not found on PATH"}
    stdout = proc.stdout.decode("utf-8", errors="replace")
    stderr = proc.stderr.decode("utf-8", errors="replace")
    truncated = False
    if len(stdout) > MAX_TOOL_OUTPUT:
        stdout = stdout[:MAX_TOOL_OUTPUT] + "\n[...truncated...]"
        truncated = True
    if len(stderr) > MAX_TOOL_OUTPUT:
        stderr = stderr[:MAX_TOOL_OUTPUT] + "\n[...truncated...]"
        truncated = True
    return {"exit_code": proc.returncode, "stdout": stdout, "stderr": stderr, "truncated": truncated}


TOOLS = [
    {
        "name": "read_file",
        "description": "Read a UTF-8 text file. Path is relative to the workspace, or absolute. Truncates at ~50KB.",
        "input_schema": {
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
        },
    },
    {
        "name": "write_file",
        "description": "Write a UTF-8 text file. Creates parent directories. Overwrites existing content.",
        "input_schema": {
            "type": "object",
            "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
            "required": ["path", "content"],
        },
    },
    {
        "name": "edit_file",
        "description": "Replace exact text in a file. Errors if old_string is not unique unless replace_all is true. Use this for surgical edits — preserve indentation exactly.",
        "input_schema": {
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "old_string": {"type": "string"},
                "new_string": {"type": "string"},
                "replace_all": {"type": "boolean", "default": False},
            },
            "required": ["path", "old_string", "new_string"],
        },
    },
    {
        "name": "list_dir",
        "description": "List entries in a directory (relative to workspace, or absolute). Returns up to 200 entries.",
        "input_schema": {
            "type": "object",
            "properties": {"path": {"type": "string", "default": "."}},
        },
    },
    {
        "name": "bash",
        "description": "Run a shell command in the workspace via `bash -lc`. Returns exit_code, stdout, stderr. Default timeout 120s, max 600s. Use for git, build, test, grep, find, etc.",
        "input_schema": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_sec": {"type": "integer", "default": BASH_DEFAULT_TIMEOUT},
            },
            "required": ["command"],
        },
    },
    {
        "name": "set_linear_state",
        "description": "Transition a Linear issue to a different workflow state. Use this when the work is complete to close the ticket (typically state_name='Done'), or to mark blocked/cancelled. Optionally adds a comment. The issue identifier is in your task prompt (e.g. ABC-123).",
        "input_schema": {
            "type": "object",
            "properties": {
                "issue_identifier": {"type": "string", "description": "The issue identifier like 'ABC-123' (or its UUID)."},
                "state_name": {"type": "string", "description": "Target workflow state name, case-insensitive (e.g. 'Done', 'In Review', 'Cancelled'). If wrong, the error response lists valid states."},
                "comment": {"type": "string", "description": "Optional comment to post on the issue (e.g. summary of changes, PR link)."},
            },
            "required": ["issue_identifier", "state_name"],
        },
    },
]


TOOL_FNS = {
    "read_file": tool_read_file,
    "write_file": tool_write_file,
    "edit_file": tool_edit_file,
    "list_dir": tool_list_dir,
    "bash": tool_bash,
    "set_linear_state": tool_set_linear_state,
}


# ---- Agent loop ------------------------------------------------------------

SYSTEM_PROMPT = """You are an autonomous coding agent working headless on behalf of a ticket-orchestration daemon. You have been spawned in a workspace directory (your cwd) to complete one ticket.

You have file tools (read_file, write_file, edit_file, list_dir) and a bash tool. The workspace is typically a git working tree.

Approach:
- Investigate before changing — read relevant files, run grep/find/git log to orient.
- Make minimal, targeted edits. Don't refactor unrelated code.
- Verify with the project's own commands when sensible (cargo check / cargo test / npm test / etc.).
- Commit with `git add` + `git commit` once the work is solid.

When the work is complete, call `set_linear_state` to transition the ticket to a terminal state (typically `"Done"`) and include a short comment summarizing what you did. Then write one short final message and stop calling tools.

If the work cannot be completed (blocked, ambiguous, or out of scope), call `set_linear_state` with an appropriate state name (e.g. `"Cancelled"` or whatever your team uses for blocked) and a comment explaining why."""


class TurnAborted(Exception):
    pass


def run_agent_turn(
    client: Anthropic,
    workspace: Path,
    user_prompt: str,
    thread_id: str,
    turn_id: str,
    cumulative: dict,
) -> str:
    system = [{"type": "text", "text": SYSTEM_PROMPT, "cache_control": {"type": "ephemeral"}}]
    messages = [{"role": "user", "content": user_prompt}]
    final_text = ""

    for iter_num in range(MAX_ITERATIONS):
        if _cancel_event.is_set():
            raise TurnAborted()

        send_notification("progress", {
            "thread_id": thread_id,
            "turn_id": turn_id,
            "iteration": iter_num + 1,
            "phase": "model_call_start",
        })

        try:
            with client.messages.stream(
                model=MODEL,
                max_tokens=16000,
                system=system,
                tools=TOOLS,
                messages=messages,
                thinking={"type": "adaptive"},
                output_config={"effort": EFFORT},
            ) as stream:
                response = stream.get_final_message()
        except APIError as e:
            log(f"API error on iteration {iter_num + 1}: {e}")
            raise

        u = response.usage
        cumulative["input_tokens"] += getattr(u, "input_tokens", 0) or 0
        cumulative["output_tokens"] += getattr(u, "output_tokens", 0) or 0
        cumulative["cache_creation_input_tokens"] += getattr(u, "cache_creation_input_tokens", 0) or 0
        cumulative["cache_read_input_tokens"] += getattr(u, "cache_read_input_tokens", 0) or 0
        cumulative["total_tokens"] = cumulative["input_tokens"] + cumulative["output_tokens"]

        send_notification("progress", {
            "thread_id": thread_id,
            "turn_id": turn_id,
            "iteration": iter_num + 1,
            "phase": "model_call_end",
            "stop_reason": response.stop_reason,
            "total_token_usage": {
                "input_tokens": cumulative["input_tokens"],
                "output_tokens": cumulative["output_tokens"],
                "total_tokens": cumulative["total_tokens"],
            },
            "cache_read_input_tokens": cumulative["cache_read_input_tokens"],
            "cache_creation_input_tokens": cumulative["cache_creation_input_tokens"],
        })

        text_parts = [b.text for b in response.content if b.type == "text"]
        if text_parts:
            final_text = "\n".join(text_parts).strip()

        if response.stop_reason == "end_turn":
            return final_text

        if response.stop_reason != "tool_use":
            log(f"unexpected stop_reason: {response.stop_reason}")
            return final_text or f"agent stopped: {response.stop_reason}"

        messages.append({"role": "assistant", "content": response.content})

        tool_results = []
        for block in response.content:
            if block.type != "tool_use":
                continue
            if _cancel_event.is_set():
                raise TurnAborted()

            name = block.name
            inp = block.input
            log(f"tool: {name} {json.dumps(inp)[:200]}")
            fn = TOOL_FNS.get(name)
            if fn is None:
                result = {"error": f"unknown tool: {name}"}
                is_error = True
            else:
                try:
                    result = fn(workspace, inp)
                    is_error = "error" in result
                except Exception as e:
                    log(f"tool {name} crashed: {e!r}")
                    result = {"error": f"tool crashed: {e!r}"}
                    is_error = True

            tool_results.append({
                "type": "tool_result",
                "tool_use_id": block.id,
                "content": json.dumps(result),
                "is_error": is_error,
            })

            send_notification("progress", {
                "thread_id": thread_id,
                "turn_id": turn_id,
                "tool": name,
                "is_error": is_error,
            })

        messages.append({"role": "user", "content": tool_results})

    log(f"hit MAX_ITERATIONS={MAX_ITERATIONS}")
    return final_text or "agent reached iteration limit without finishing"


# ---- Main dispatch ---------------------------------------------------------

def _load_api_key() -> Optional[str]:
    key = os.environ.get("ANTHROPIC_API_KEY")
    if key:
        return key
    keyfile = Path.home() / ".anthropic_api_key"
    if keyfile.is_file():
        try:
            content = keyfile.read_text().strip()
            if content:
                log(f"loaded ANTHROPIC_API_KEY from {keyfile}")
                return content
        except OSError as e:
            log(f"failed to read {keyfile}: {e}")
    return None


def main() -> int:
    api_key = _load_api_key()
    if not api_key:
        log("ANTHROPIC_API_KEY not in env and ~/.anthropic_api_key not readable; aborting")
        return 1

    log(f"shim starting; model={MODEL} effort={EFFORT} cwd={os.getcwd()}")

    client = Anthropic(api_key=api_key)
    workspace = Path(os.getcwd()).resolve()
    thread_id: Optional[str] = None

    reader = threading.Thread(target=stdin_reader, daemon=True)
    reader.start()

    while not _shutdown_event.is_set():
        try:
            frame = _request_queue.get(timeout=0.5)
        except Empty:
            continue
        if frame.get("_shutdown"):
            break

        method = frame.get("method")
        req_id = frame.get("id")
        params = frame.get("params") or {}

        if method == "initialize":
            thread_id = "thr_" + uuid.uuid4().hex[:16]
            send_response(req_id, {"thread_id": thread_id, "client": "claude_codex_shim/0.1"})
            log(f"initialized thread {thread_id}")

        elif method == "start_turn":
            turn_id = "tur_" + uuid.uuid4().hex[:16]
            tid = params.get("thread_id") or thread_id or "thr_unknown"
            send_response(req_id, {"turn_id": turn_id})

            prompt = params.get("prompt") or ""
            cumulative = {
                "input_tokens": 0,
                "output_tokens": 0,
                "total_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
            }
            _cancel_event.clear()
            try:
                final = run_agent_turn(client, workspace, prompt, tid, turn_id, cumulative)
                send_notification("turn_completed", {
                    "thread_id": tid,
                    "turn_id": turn_id,
                    "message": (final or "")[:4000],
                    "total_token_usage": {
                        "input_tokens": cumulative["input_tokens"],
                        "output_tokens": cumulative["output_tokens"],
                        "total_tokens": cumulative["total_tokens"],
                    },
                })
            except TurnAborted:
                send_notification("turn_cancelled", {
                    "thread_id": tid,
                    "turn_id": turn_id,
                    "message": "cancelled by orchestrator",
                })
            except Exception as e:
                log(f"turn failed: {e!r}")
                send_notification("turn_failed", {
                    "thread_id": tid,
                    "turn_id": turn_id,
                    "error": str(e),
                })

        else:
            log(f"unknown request method: {method}")
            send_error(req_id, -32601, f"unknown method: {method}")

    log("shim exiting")
    return 0


if __name__ == "__main__":
    sys.exit(main())
