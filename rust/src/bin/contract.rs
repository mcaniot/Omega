//! Mission contracts: `Ω-contract check|seal|unseal TASK`, `Ω-gate TASK [MILESTONE]`, and the
//! `--hook` mode that denies Edit/Write on the files of a sealed contract.
//!
//! The contract is `~/.agents/tasks/active/<task>.contract.json`. Sealing records its hash and
//! the hash of every invariant file under `~/.agents/state/contracts/`. The gate refuses to run a
//! milestone when either changed, so a score is always tied to one frozen evaluation. The hook is
//! an early refusal only: the hashes checked by the gate are what holds.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[path = "../state/ledger.rs"]
mod ledger;

const SUFFIX: &str = ".contract.json";
/// Evaluation results carry per-episode records: far larger than state files, still bounded.
const MAX_RESULT_BYTES: u64 = 256 << 20;
const USAGE: &str = "usage: Ω-contract check|seal|unseal TASK | Ω-gate TASK [MILESTONE]";

struct Contract {
    task: String,
    file: PathBuf,
    raw: Vec<u8>,
    value: Value,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha_file(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|bytes| hex(&Sha256::digest(&bytes)))
}

fn active_dir(home: &Path) -> PathBuf {
    home.join(".agents/tasks/active")
}

fn seal_file(home: &Path, task: &str) -> Option<PathBuf> {
    ledger::state_file(home, "contracts", task)
}

/// Non-empty trimmed string field.
fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

impl Contract {
    /// TASK is a task name or the path of its contract file.
    fn load(home: &Path, arg: &str) -> Result<Self, String> {
        let file = if arg.ends_with(SUFFIX) { PathBuf::from(arg) } else { active_dir(home).join(format!("{arg}{SUFFIX}")) };
        let task = file.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(SUFFIX)).unwrap_or_default().to_string();
        if seal_file(home, &task).is_none() {
            return Err(format!("unsafe task name: {task:?} (letters, digits, '-' and '_' only)"));
        }
        let raw = ledger::read_bounded(&file).ok_or_else(|| format!("cannot read {}", file.display()))?;
        let value = serde_json::from_slice(&raw).map_err(|e| format!("{}: invalid JSON: {e}", file.display()))?;
        Ok(Self { task, file, raw, value })
    }

    fn root(&self) -> PathBuf {
        PathBuf::from(text(&self.value, "root").unwrap_or_default())
    }

    /// (path as written, absolute path) of each invariant.
    fn invariants(&self) -> Vec<(String, PathBuf)> {
        let root = self.root();
        items(&self.value, "invariants").iter().filter_map(Value::as_str).map(|p| (p.to_string(), root.join(p))).collect()
    }

    fn milestones(&self) -> &[Value] {
        items(&self.value, "milestones")
    }

    /// Every reason the contract cannot start a mission; empty when valid.
    fn problems(&self) -> Vec<String> {
        let c = &self.value;
        let mut out = Vec::new();
        if text(c, "deliverable").is_none() {
            out.push("deliverable: missing".into());
        }
        let root = self.root();
        if !root.is_absolute() || !root.is_dir() {
            out.push("root: must be an existing absolute directory".into());
        }
        if self.milestones().is_empty() {
            out.push("milestones: at least one is required".into());
        }
        let mut ids = Vec::new();
        for (index, m) in self.milestones().iter().enumerate() {
            let id = text(m, "id").map_or_else(|| format!("#{index}"), str::to_string);
            if text(m, "id").is_none() || ids.contains(&id) {
                out.push(format!("milestone {id}: id missing or duplicated"));
            }
            if text(m, "cmd").is_none() {
                out.push(format!("milestone {id}: cmd missing (a milestone is a command, not a sentence)"));
            }
            match (text(m, "result"), text(m, "metric"), text(m, "threshold")) {
                (None, None, None) => {} // pass = exit status 0
                (Some(_), Some(_), Some(t)) if threshold(t).is_some() => {}
                (Some(_), Some(_), Some(t)) => out.push(format!("milestone {id}: threshold {t:?} is not '<op> <number>' (>=, <=, >, <, ==)")),
                _ => out.push(format!("milestone {id}: result, metric and threshold go together")),
            }
            ids.push(id);
        }
        for key in ["stop", "forbidden"] {
            if items(c, key).is_empty() {
                out.push(format!("{key}: non-empty list required"));
            }
        }
        if !c.get("budget").and_then(Value::as_object).is_some_and(|b| !b.is_empty()) {
            out.push("budget: non-empty object required".into());
        }
        for (written, path) in self.invariants() {
            if !path.is_file() {
                out.push(format!("invariant {written}: not a file under root"));
            }
        }
        if items(c, "invariants").iter().any(|p| !p.is_string()) {
            out.push("invariants: list of paths".into());
        }
        if let Some(seeds) = c.get("seeds") {
            let (dev, val) = (items(seeds, "dev"), items(seeds, "val"));
            if dev.is_empty() || val.is_empty() {
                out.push("seeds: dev and val must be non-empty lists".into());
            }
            if dev.iter().any(|seed| val.contains(seed)) {
                out.push("seeds: dev and val overlap".into());
            }
            if text(seeds, "test").is_none() {
                out.push("seeds: test must say where the held-out seeds live (outside the workspace)".into());
            }
            if self.invariants().is_empty() {
                out.push("invariants: required when seeds are declared (evaluation script, success predicate, start bank)".into());
            }
        }
        for (index, s) in items(c, "stress").iter().enumerate() {
            if ["name", "range", "source"].iter().any(|key| text(s, key).is_none()) || !s.get("max_drop").is_some_and(Value::is_number) {
                out.push(format!("stress #{index}: name, range, source and numeric max_drop required"));
            }
        }
        out
    }

    /// What changed since the seal; `None` when the contract is not sealed.
    fn drift(&self, home: &Path) -> Option<Vec<String>> {
        let seal: Value = serde_json::from_slice(&ledger::read_bounded(&seal_file(home, &self.task)?)?).ok()?;
        let mut out = Vec::new();
        if seal["contract"].as_str() != Some(&hex(&Sha256::digest(&self.raw))) {
            out.push(format!("contract changed since seal: {}", self.file.display()));
        }
        for (written, path) in self.invariants() {
            if seal["invariants"][&written].as_str().is_none_or(|sealed| sha_file(&path).as_deref() != Some(sealed)) {
                out.push(format!("invariant changed since seal: {written}"));
            }
        }
        Some(out)
    }
}

/// `'>= 0.9'` → comparison of a measured value against the bound.
fn threshold(text: &str) -> Option<(&'static str, f64)> {
    let text = text.trim();
    let op = [">=", "<=", "==", ">", "<"].into_iter().find(|op| text.starts_with(op))?;
    text[op.len()..].trim().parse().ok().filter(|bound: &f64| bound.is_finite()).map(|bound| (op, bound))
}

fn holds(value: f64, (op, bound): (&str, f64)) -> bool {
    match op {
        ">=" => value >= bound,
        "<=" => value <= bound,
        ">" => value > bound,
        "<" => value < bound,
        _ => value == bound,
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn seal(home: &Path, contract: &Contract) -> Result<(), String> {
    let problems = contract.problems();
    if !problems.is_empty() {
        return Err(format!("contract is not valid:\n  {}", problems.join("\n  ")));
    }
    let invariants: serde_json::Map<String, Value> =
        contract.invariants().into_iter().filter_map(|(written, path)| Some((written, json!(sha_file(&path)?)))).collect();
    let seal = json!({"contract": hex(&Sha256::digest(&contract.raw)), "invariants": invariants, "sealed_at": now()});
    let path = seal_file(home, &contract.task).ok_or("unsafe task name")?;
    ledger::write_private(&path, seal.to_string().as_bytes()).map_err(|e| format!("cannot write seal: {e}"))
}

/// Run one milestone. Outcome: `pass`, `fail` (ran, criterion not met) or `blocked` (no valid measurement).
fn measure(contract: &Contract, milestone: &Value) -> (&'static str, Value) {
    let root = contract.root();
    let started = SystemTime::now();
    let status = std::process::Command::new("sh").arg("-c").arg(text(milestone, "cmd").unwrap_or("false")).current_dir(&root).status();
    let exit = match status {
        Ok(status) => status.code(),
        Err(error) => return ("blocked", json!({"reason": format!("cannot run cmd: {error}")})),
    };
    if exit != Some(0) {
        return ("fail", json!({"exit": exit, "reason": "cmd failed"}));
    }
    let (Some(result), Some(metric), Some(bound)) = (text(milestone, "result"), text(milestone, "metric"), text(milestone, "threshold")) else {
        return ("pass", json!({"exit": 0}));
    };
    let path = root.join(result);
    // A result left by an earlier run must never count for this one.
    let fresh = path.metadata().and_then(|m| m.modified()).is_ok_and(|at| at + Duration::from_secs(2) >= started);
    if !fresh {
        return ("blocked", json!({"exit": 0, "reason": format!("{result} was not written by this run")}));
    }
    let value = path.metadata().ok().filter(|m| m.len() <= MAX_RESULT_BYTES).and_then(|_| std::fs::read(&path).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|json| json.pointer(&format!("/{}", metric.replace('.', "/"))).and_then(Value::as_f64));
    match (value, threshold(bound)) {
        (Some(value), Some(parsed)) => {
            (if holds(value, parsed) { "pass" } else { "fail" }, json!({"exit": 0, "metric": metric, "value": value, "threshold": bound}))
        }
        _ => ("blocked", json!({"exit": 0, "reason": format!("no number at {metric:?} in {result}")})),
    }
}

/// Append the verdict to `~/.agents/state/gates/<task>.jsonl` and print it.
fn record(home: &Path, contract: &Contract, milestone: &str, outcome: &str, mut detail: Value) {
    detail["task"] = json!(contract.task);
    detail["milestone"] = json!(milestone);
    detail["outcome"] = json!(outcome);
    detail["time"] = json!(now());
    detail["contract"] = json!(hex(&Sha256::digest(&contract.raw)));
    let dir = home.join(".agents/state/gates");
    let _ = std::fs::DirBuilder::new().recursive(true).create(&dir);
    let log = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(dir.join(format!("{}.jsonl", contract.task)));
    if let Ok(mut log) = log {
        let _ = writeln!(log, "{detail}");
    }
    println!("{detail}");
}

/// Exit status: 0 every milestone passed, 1 one failed, 2 no valid measurement.
fn gate(home: &Path, contract: &Contract, only: Option<&str>) -> i32 {
    let blocked = |reasons: Vec<String>| {
        record(home, contract, only.unwrap_or("*"), "blocked", json!({"reason": reasons.join("; ")}));
        2
    };
    let problems = contract.problems();
    if !problems.is_empty() {
        return blocked(problems);
    }
    match contract.drift(home) {
        None => return blocked(vec!["contract is not sealed: the user runs Ω-contract seal".into()]),
        Some(changes) if !changes.is_empty() => return blocked(changes),
        Some(_) => {}
    }
    let chosen: Vec<&Value> = contract.milestones().iter().filter(|m| only.is_none_or(|id| text(m, "id") == Some(id))).collect();
    if chosen.is_empty() {
        return blocked(vec![format!("no milestone {:?}", only.unwrap_or_default())]);
    }
    let mut worst = 0;
    for milestone in chosen {
        let (mut outcome, mut detail) = measure(contract, milestone);
        // The command itself may have rewritten an invariant.
        if let Some(changes) = contract.drift(home).filter(|changes| !changes.is_empty()) {
            (outcome, detail) = ("blocked", json!({"reason": changes.join("; ")}));
        }
        record(home, contract, text(milestone, "id").unwrap_or_default(), outcome, detail);
        worst = worst.max(match outcome {
            "pass" => 0,
            "fail" => 1,
            _ => 2,
        });
    }
    worst
}

fn canonical(path: &Path) -> PathBuf {
    // A file about to be created has no canonical form yet: resolve its directory.
    path.canonicalize().unwrap_or_else(|_| match (path.parent().and_then(|p| p.canonicalize().ok()), path.file_name()) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => path.to_path_buf(),
    })
}

/// PreToolUse on Edit/Write/MultiEdit/NotebookEdit: deny a write to a sealed contract, one of its
/// invariants, or the seal and gate records. Fails open: the gate re-checks every hash.
fn hook(home: &Path, payload: &Value) -> Option<String> {
    let input = &payload["tool_input"];
    let target = canonical(Path::new(input["file_path"].as_str().or_else(|| input["notebook_path"].as_str())?));
    for kind in ["contracts", "gates"] {
        if target.starts_with(canonical(&home.join(".agents/state").join(kind))) {
            return Some(format!("{} is a seal or gate record: only Ω-contract and Ω-gate write it.", target.display()));
        }
    }
    for entry in std::fs::read_dir(active_dir(home)).ok()?.flatten() {
        let path = entry.path();
        if !path.to_str().is_some_and(|p| p.ends_with(SUFFIX)) {
            continue;
        }
        let Ok(contract) = Contract::load(home, path.to_str()?) else { continue };
        if !seal_file(home, &contract.task).is_some_and(|seal| seal.exists()) {
            continue; // Unsealed: the agent may still draft it.
        }
        let frozen = std::iter::once(contract.file.clone()).chain(contract.invariants().into_iter().map(|(_, path)| path));
        if frozen.into_iter().any(|path| canonical(&path) == target) {
            return Some(format!(
                "{} is frozen by the sealed contract of task {}. Do not work around it: report why it must change; the user runs Ω-contract unseal.",
                target.display(),
                contract.task
            ));
        }
    }
    None
}

fn run() -> Result<i32, String> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let mut args: Vec<String> = std::env::args().collect();
    let name = Path::new(&args.remove(0)).file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
    if args.first().is_some_and(|arg| arg == "--hook") {
        let mut input = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut input);
        let denial = serde_json::from_slice::<Value>(&input).ok().and_then(|payload| hook(&home, &payload));
        println!("{}", denial.map_or_else(|| json!({}), |reason| json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason,
        }})));
        return Ok(0);
    }
    if name.ends_with("-gate") {
        args.insert(0, "gate".into());
    }
    let (Some(command), Some(task)) = (args.first(), args.get(1)) else { return Err(USAGE.into()) };
    let contract = Contract::load(&home, task)?;
    match command.as_str() {
        "check" => {
            let mut problems = contract.problems();
            let drift = contract.drift(&home);
            problems.extend(drift.clone().unwrap_or_default());
            let state = if drift.is_some() { "sealed" } else { "not sealed" };
            println!("{}", json!({"task": contract.task, "valid": problems.is_empty(), "state": state, "problems": problems}));
            Ok(i32::from(!problems.is_empty()))
        }
        "seal" => seal(&home, &contract).map(|()| {
            println!("sealed {} ({} invariants)", contract.task, contract.invariants().len());
            0
        }),
        "unseal" => {
            if let Some(path) = seal_file(&home, &contract.task) {
                ledger::remove(&path);
            }
            println!("unsealed {}", contract.task);
            Ok(0)
        }
        "gate" => Ok(gate(&home, &contract, args.get(2).map(String::as_str))),
        _ => Err(USAGE.into()),
    }
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
}
