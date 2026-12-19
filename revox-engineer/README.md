# REVOX AI Engineer

A Rust-first autonomous software-engineering agent. It plans a task with a configurable planner model, edits a project workspace with a coder model, runs an allowlisted set of Cargo checks, and persists a checkpoint after every iteration.

## Current MVP capabilities

- OpenAI-compatible model endpoints (separate planner and coder model names/endpoints).
- Agent loop that chooses one structured action at a time.
- Safe relative-path file writes inside a selected workspace.
- Allowlisted checks only: `cargo fmt --check`, `cargo check`, `cargo test`, and `cargo clippy -- -D warnings`.
- Per-workspace checkpoint at `.revox/checkpoint.json`; rerunning the same task resumes it.
- No arbitrary shell tool, no automatic Git push, and no secret access.

## Requirements

- Rust stable (1.78+ recommended).
- A reachable OpenAI-compatible chat-completions endpoint and API key.
- A Rust project in the workspace directory.

## Configure

Set environment variables:

```bash
export REVOX_API_KEY="your-key"
export REVOX_CODER_MODEL="your-coding-model"
export REVOX_PLANNER_MODEL="your-planning-model"
# Optional; defaults to https://api.openai.com/v1
export REVOX_CODER_BASE_URL="https://provider.example/v1"
export REVOX_PLANNER_BASE_URL="https://provider.example/v1"
```

The MVP accepts any provider that implements `POST /chat/completions` with the OpenAI-compatible request/response shape. Use provider-specific base URLs and model IDs. Do not commit API keys.

## Run

```bash
cargo run --release -- --workspace ./my-rust-project --task "Fix the failing tests and implement the missing parser cases"
```

Resume by running the same command with the same workspace and task. The checkpoint is saved after each action. To start a fresh task, use a different task description or remove `.revox/checkpoint.json`.

Useful options:

```bash
cargo run -- --help
```

## Safety model

- The model cannot execute arbitrary shell commands.
- File writes must use relative paths and cannot target `.git` or `.revox`.
- Only fixed Cargo checks can be launched.
- Each action and result is written to the checkpoint.
- Review changes before committing or deploying them.
- Run this agent in a disposable cloud workspace/container for untrusted repositories.

This is an engineering MVP, not a guarantee of autonomous completion. Model quality, provider limits, test coverage, and project complexity affect results.

## GitHub-hosted cloud execution

A manual workflow is provided at `.github/workflows/revox-cloud-engineer.yml`. After this branch is merged into the repository's default branch, open **Actions → REVOX AI Engineer - Cloud Run → Run workflow**.

Configure these repository Actions secrets first:

- `REVOX_API_KEY` (or separate coder/planner API keys)
- `REVOX_CODER_MODEL`
- `REVOX_PLANNER_MODEL` (optional; defaults to the coder model)
- `REVOX_CODER_BASE_URL` and `REVOX_PLANNER_BASE_URL` (optional; defaults to OpenAI-compatible `/v1`)
- `REVOX_TARGET_REPO_TOKEN` only when the target repository is private or requires a separate read token.

The workflow checks out the selected target repository into an ephemeral GitHub-hosted runner, runs the agent, then uploads the workspace and checkpoint as a 14-day artifact. Supply a previous run ID in `resume_run_id` to restore that workspace and continue. The workflow does not push or merge changes automatically; inspect the artifact and create a reviewed commit/PR yourself.

Cloud compute is provided by GitHub Actions and is subject to GitHub's current usage limits. Model API usage may incur provider charges. Never use this workflow on untrusted repositories: Cargo build scripts are executable code. Model API credentials are removed from the environment before Cargo checks, but the runner is not a hardened multi-tenant sandbox.
