---
tracker:
  kind: linear
  api_key: $LINEAR_API_KEY
  project_slug: create-a-new-cms-website-for-an-ai-powered-agency-667d054805c3
  active_states: ["Todo", "In Progress"]
polling:
  interval_ms: 3000
workspace:
  root: /tmp/symphony_workspaces_demo
agent:
  max_concurrent_agents: 2
  max_turns: 4
  max_retry_backoff_ms: 60000
codex:
  command: "$SYMPHONY_HOME/scripts/.venv/bin/python $SYMPHONY_HOME/scripts/claude_codex_shim.py"
  read_timeout_ms: 5000
  turn_timeout_ms: 1800000
  stall_timeout_ms: 600000
hooks:
  timeout_ms: 5000
  after_create: |
    echo "[after_create] $(pwd)"
---
You are working on Linear issue {{ issue.identifier }} ({{ issue.state }}).

Title: {{ issue.title }}

{% if attempt %}This is retry/continuation attempt #{{ attempt }}.{% endif %}

Please complete the issue and update its state when done.

<!-- reload trigger at 1777493771 -->
