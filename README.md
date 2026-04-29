# Symphony

Long-running daemon that orchestrates coding agents against a Linear-backed issue tracker. Symphony polls a Linear project, provisions an isolated workspace per ticket, and dispatches a coding agent against each one.

The daemon is Rust. The agent is whatever you wire up to its JSON-RPC stdio protocol — this repo ships a Python shim that bridges the protocol to the Anthropic API with file/bash/Linear tools.

See `SPEC.md` for the full design.

## How it works

1. **Poll** — query Linear on a fixed interval for issues in active states (e.g. `Todo`, `In Progress`).
2. **Dispatch** — for each eligible issue, create a per-issue workspace directory and spawn a coding-agent subprocess in it.
3. **Run** — the agent receives a prompt rendered from the issue (identifier, title, description, labels) and works in the workspace, talking to Symphony over stdin/stdout.
4. **Reconcile** — Symphony continuously re-checks tracker state, retries failed runs with backoff, and stops runs whose tickets are no longer active.

The protocol is modeled on the Codex app-server JSON-RPC dialect. Any binary that speaks it works as the agent.

## Prerequisites

- Rust 1.75+
- Python 3.10+ (for the bundled shim) — `uv` recommended
- A Linear API key with access to your project
- An Anthropic API key with credit balance

## Setup

```bash
# Clone and pin the project root
git clone git@github.com:iandeherdt/claude-rust-symphony.git symphony
cd symphony
export SYMPHONY_HOME=$(pwd)        # add to your shell profile to persist

# Build the daemon
cargo build --release

# Set up the shim's Python venv
uv venv --python 3.11 scripts/.venv
uv pip install --python scripts/.venv/bin/python anthropic

# Save credentials (file-based; env vars also work)
echo 'lin_api_...' > ~/.linear_api_key   && chmod 600 ~/.linear_api_key
echo 'sk-ant-...' > ~/.anthropic_api_key && chmod 600 ~/.anthropic_api_key
```

The shim reads `LINEAR_API_KEY` / `ANTHROPIC_API_KEY` from the environment first and falls back to `~/.linear_api_key` / `~/.anthropic_api_key`.

## Configure

Edit `WORKFLOW.md` — the YAML frontmatter is the runtime config; the body is a Liquid template rendered into the agent's first prompt:

```yaml
tracker:
  kind: linear
  api_key: $LINEAR_API_KEY
  project_slug: <your-linear-project-slug>
  active_states: ["Todo", "In Progress"]
agent:
  max_concurrent_agents: 2
  max_turns: 4
codex:
  command: "$SYMPHONY_HOME/scripts/.venv/bin/python $SYMPHONY_HOME/scripts/claude_codex_shim.py"
  read_timeout_ms: 5000
  turn_timeout_ms: 1800000
  stall_timeout_ms: 600000
```

`{{ issue.identifier }}`, `{{ issue.title }}`, `{{ issue.labels }}`, etc. are available in the prompt body.

## Run

```bash
cargo run --release
```

Symphony watches `WORKFLOW.md` and hot-reloads on changes.

## Tuning the agent

The shim reads a few environment variables:

| Var | Default | Notes |
|---|---|---|
| `SYMPHONY_AGENT_MODEL` | `claude-opus-4-7` | Any Anthropic model ID |
| `SYMPHONY_AGENT_EFFORT` | `high` | `low` \| `medium` \| `high` \| `xhigh` \| `max` |
| `SYMPHONY_AGENT_MAX_ITERS` | `60` | Max tool-loop iterations per turn |

The agent has six tools: `read_file`, `write_file`, `edit_file`, `list_dir`, `bash`, `set_linear_state`. Workflow state transitions go through `set_linear_state` (the agent calls it when the work is done, transitioning the ticket to `Done` or whatever terminal state your team uses).

## License

Apache-2.0
