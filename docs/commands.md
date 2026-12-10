# Commands

Reference for the native commands installed in `~/.local/bin`.

| Command | Purpose |
| --- | --- |
| [`Ω-run`](#ω-run) | Run a command; keep the full output as evidence, return bounded JSON |
| [`Ω-inspect`](#ω-inspect) | Read a slice of an evidence file |
| [`Ω-prune`](#ω-prune) | Clean up old evidence |
| [`Ω-resume`](#ω-resume) | Resume a task from its task file |
| [`Ω-contract`](#ω-contract-and-ω-gate) | Validate, seal or unseal a mission contract |
| [`Ω-gate`](#ω-contract-and-ω-gate) | Run a milestone of a sealed contract and record the verdict |
| [`Ω-optimize`](optimize.md) | Audit recent sessions for context waste |
| `omega --version` | Print the installed version |

Each `Ω-*` command also exists under an ASCII name (`omega-run`, `omega-inspect`, `omega-prune`,
`omega-optimize`, `omega-resume`, `omega-contract`, `omega-gate`), `Ω-optimize` and `Ω-resume` also as `omega optimize`
and `omega resume`; the original absolute paths remain supported. Write the `Ω-*`
names quoted, as below, to match the shell guard's canonical `shlex.join` quoting. The guard
checks command resolution on `PATH` and preserves native sandbox and approval checks.

## `Ω-run`

```sh
'Ω-run' --timeout 120 -- python3 -m pytest tools hooks      # one command (argv)
'Ω-run' --shell 'git status --short && git diff --stat'     # a shell script
'Ω-run' --validation -- cargo test --locked                 # a required check
```

The full stdout/stderr goes to `~/.agents/tasks/evidence/`; the reply is bounded JSON with
`status`, `exit_code` and the `evidence` path. A clean `PASS` (exit 0, no note) whose output fits
inline prints that output as is, stdout then stderr, like the plain Bash tool
(`OMEGA_RUN_JSON=1` restores the JSON).

- **Large output** includes a bounded `preview` (beginning/end and prioritized errors). Complete
  logs and failure `diagnostics` remain intact. `--inline-bytes 0` disables successful previews.
  Up to 30000 bytes of combined stdout/stderr are returned inline by default (`--inline-bytes N`).
- **`--shell` runs every command** with pipefail, like a plain shell: one failed exploration step
  does not stop the batch. `--fail-fast` adds errexit (Bash inherits it in substitutions) for
  scripts whose steps are all required. `--shell-keep-going` also drops pipefail (legacy).
  Conditionals, `||`, `!` and background jobs can still swallow errors.
- **`--validation`** is for required checks: one per check, standalone argv. It rejects `--shell`
  before execution; it does not inspect arbitrary executables or scripts. PASS only means that
  child exited zero.

All options and exit codes: [native executor usage](../tools/robot-exec/native/README.md).

## `Ω-inspect`

```sh
'Ω-inspect' EVIDENCE --stream stderr --search 'error|panic' --lines 20
'Ω-inspect' EVIDENCE --offset 4096 --lines 50
```

Reads only the requested slice of an evidence file instead of the whole log: 100 lines or 16000
bytes by default, at most 200 lines and 30000 bytes per call. `--search` is a regex with smart case
(case-insensitive unless it contains an uppercase letter; text that is not a valid regex is
searched literally) and returns each matching line whole.

## `Ω-prune`

```sh
'Ω-prune' --days 14          # preview
'Ω-prune' --days 14 --apply  # delete (needs approval)
```

Targets evidence older than `--days` (default 14) that no active or completed task cites.

## `Ω-resume`

```sh
'Ω-resume' TASK   # bounded task state, active/ first, then completed/
'Ω-resume'        # the 20 most recently modified tasks (ties: state, then name)
```

With TASK, `current` holds the `Status:`, `Last verified:`, `Next action:` and `Blocker:` lines
(the last of each) of the task's `## State` (or `## État`) section, empty for an older task without it, and `decisions` its latest three `## Decisions` bullets, read from the
whole file as the progress page reads them, so they survive a truncated `content`.

Never opens transcripts or logs. After resuming, check current Git and the referenced evidence
before opening a transcript for a specific missing detail. A task's location alone does not prove
it is complete.

## `Ω-contract` and `Ω-gate`

A mission contract makes the acceptance criteria executable and freezes what measures them.
It lives next to the task file, as `~/.agents/tasks/active/<task>.contract.json`:

```json
{
  "deliverable": "policy that reaches the target",
  "root": "/abs/path/to/repo",
  "milestones": [
    {"id": "G1", "cmd": "python3 eval.py --seeds 101 102 103 --json out/G1.json",
     "result": "out/G1.json", "metric": "success.low", "threshold": ">= 0.90"}
  ],
  "invariants": ["eval.py", "eval/val_starts.npz"],
  "seeds": {"dev": [0], "val": [101, 102, 103], "test": "kept by the user, outside the workspace"},
  "stress": [{"name": "sensor noise", "range": "±2 cm", "source": "not measured", "max_drop": 3}],
  "budget": {"trials": 10, "minutes_per_trial": 45},
  "stop": ["milestone reached", "budget spent", "3 trials without gain"],
  "forbidden": ["robot network", "commit", "push"]
}
```

```sh
'Ω-contract' check TASK     # list what blocks the start; exit 1 when invalid or changed since the seal
'Ω-contract' seal TASK      # the user's signature: records the hash of the contract and of each invariant
'Ω-contract' unseal TASK    # reopen the contract for editing
'Ω-gate' TASK [MILESTONE]   # run the milestone command(s) from `root` and record the verdict
```

- **Blocking fields**: `deliverable`, `root`, at least one milestone with an `id` and a `cmd`,
  `budget`, `stop`, `forbidden`. `result`, `metric` (dotted path in the result JSON) and `threshold`
  (`>=`, `<=`, `>`, `<`, `==` and a number) go together; without them a milestone passes on exit
  status 0. Declaring `seeds` requires `dev` and `val` lists that do not overlap, a `test` note and
  at least one invariant. Each `stress` entry needs `name`, `range`, `source` and `max_drop`.
- **Seal**: the agent drafts the contract, the user seals it. The shell guard asks for approval on
  `seal` and `unseal`. Once sealed, the `contract --hook` guard denies Edit and Write on the contract,
  its invariants and the seal and gate records.
- **Verdicts**: `pass` (exit 0), `fail` (exit 1: the command failed or the metric misses the
  threshold) and `blocked` (exit 2: no valid measurement — contract not sealed or invalid, contract or
  invariant changed since the seal, result file not written by this run, over 256 MiB, or metric not a number).
  Every verdict is appended to `~/.agents/state/gates/<task>.jsonl` with the contract hash.
- **Limits**: the agent runs as the same user, so nothing here resists a deliberate bypass through
  a script. The hook is an early refusal; what holds is that `Ω-gate` re-hashes the contract and
  every invariant before and after each run. Held-out test seeds and start banks belong outside
  the workspace and are run by the user.
