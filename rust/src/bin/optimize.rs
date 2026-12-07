//! Repeatable local context audit; never rewrites or compacts conversations.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[path = "optimize/ingest.rs"]
mod ingest;
#[path = "optimize/prefix.rs"]
mod prefix;
#[path = "optimize/replay.rs"]
mod replay;

const HELP: &str = "\
omega --version\n\
omega resume [TASK]\n\
Read bounded task state first; never opens transcripts or logs.\n\
omega optimize prefix [--json] [--report NEW.json]\n\
Read-only per-project fixed context (min first-request context, instruction chain, skill descriptions) of Claude transcripts from the last 30 days; never loads or saves checkpoint state, never touches settings. Estimates 4 bytes/token.\n\
omega optimize replay [--sessions 1..50] [--json] [--report NEW.json] [--handoff-tokens N]\n\
Read-only counterfactual token replay of recent Claude transcripts; never loads or saves checkpoint state, never touches settings. Baseline = sum(context_i + output_i) per deduplicated request. Tool-result tokens = bytes / calibrated bytes-per-token (median over single-result context deltas, fallback 3.5). R1: fully avoidable Read re-reads become a 40-token deny. R2: sigpipe/no_match/wrapper_usage errors followed by another call of the same tool are removed with their request. R3: at context >= 130000 (or --handoff-tokens N; alias --soft-reset-tokens) an automatic handoff restarts the session at first-request context + 3000 resume tokens and charges the first post-cut Read/Edit of each file read earlier (largest earlier Read result plus one request); baseline compactions are kept.\n\
omega optimize [--sessions 1..50] [--json] [--report NEW.json] [--apply | --check] [--force] [--compare BASE.json]\n\
Analyze new Claude and Codex records since the last successful checkpoint.\n\
Always saves a private report with findings and fix statuses before advancing checkpoints.\n\
Default: enable the installed Claude Read guard when findings justify it.\n\
--check disables automatic fixes; --apply explicitly enables the guard.\n\
--force audits full sessions. --compare prints OK/KO gates against a BASE.json report produced by this version (rerun base sessions with --force); exit status stays 0.\n\
Never deletes, rewrites or compacts conversations.";

fn audit(
    path: &Path,
    provider: &str,
    start: u64,
    pending: &Value,
) -> Result<(Value, u64, Value), String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(file);
    let mut offset = start;
    let mut messages = HashMap::new();
    let mut calls = HashMap::new();
    let mut call_order = HashMap::new();
    let mut read_history: VecDeque<String> = pending["_read_fingerprints"].as_array()
        .into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).take(2048).collect();
    if let Some(previous) = pending.as_object() {
        for (id, call) in previous {
            if id == "_read_fingerprints" { continue; }
            calls.insert(id.clone(), call.clone());
        }
    }
    let carried: HashSet<_> = calls.keys().cloned().collect();
    let mut results = HashMap::new();
    let mut compactions = HashSet::new();
    let mut compaction_at = Vec::new();
    let mut malformed = 0;
    let mut nested_tool_calls = 0;
    let mut shell_only: HashMap<String, bool> = HashMap::new();
    let mut project = String::new();
    let mut index = 0;
    loop {
        let mut line = Vec::new();
        let size = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| e.to_string())?;
        if size == 0 {
            break;
        }
        // An active writer may not have finished this record. Do not consume it.
        if !line.ends_with(b"\n") {
            break;
        }
        offset += size as u64;
        index += 1;
        let raw: Value = match serde_json::from_slice(&line) {
            Ok(row) => row,
            Err(_) => {
                malformed += 1;
                continue;
            }
        };
        let row = if provider == "codex" {
            ingest::codex(raw)
        } else {
            raw
        };
        if let Some(cwd) = row["cwd"].as_str() {
            project = cwd.to_owned();
        }
        if row["subtype"]
            .as_str()
            .is_some_and(|s| s.contains("compact"))
        {
            compaction_at.push(index);
            compactions.insert(
                row["uuid"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| index.to_string()),
            );
        }
        // Code Mode: calls made by REPL code are virtual records, not requests; only the REPL
        // result reaches the context.
        if row["isVirtual"] == true {
            nested_tool_calls += row["message"]["content"].as_array().into_iter().flatten()
                .filter(|block| block["type"] == "tool_use").count();
            continue;
        }
        let mut message_id = None;
        if row["type"] == "assistant" && row["message"]["usage"].is_object() {
            let usage = &row["message"]["usage"];
            let tokens = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens"]
                .map(|k| usage[k].as_u64().unwrap_or(0));
            // The first three counters are the request context; output is not part of it.
            let context: u64 = tokens[..3].iter().sum();
            let id = row["message"]["id"]
                .as_str()
                .or_else(|| row["uuid"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| index.to_string());
            // Transcripts repeat assistant records per message id: the last record wins, counted once.
            messages.insert(id.clone(), (index, context, row["timestamp"].clone(), tokens));
            message_id = Some(id);
        }
        if !matches!(row["type"].as_str(), Some("assistant" | "user")) {
            continue;
        }
        if let Some(blocks) = row["message"]["content"].as_array() {
            for block in blocks {
                if block["type"] == "tool_use" {
                    // Codex records calls apart from usage, so only Claude requests are classified.
                    if let Some(message) = &message_id {
                        *shell_only.entry(message.clone()).or_insert(true) &= block["name"] == "Bash";
                    }
                    if let Some(id) = block["id"].as_str() {
                        calls.insert(id.to_owned(), block.clone());
                        call_order.entry(id.to_owned()).or_insert(index);
                    }
                } else if block["type"] == "tool_result"
                    && let Some(id) = block["tool_use_id"].as_str()
                {
                    results.insert(id.to_owned(), block.clone());
                }
            }
        }
    }
    let mut ordered: Vec<_> = messages.values().collect();
    ordered.sort_by_key(|v| v.0);
    // Round trips one script could save: requests in runs of at least 3 consecutive Bash-only requests.
    let mut shell_flags: Vec<_> = messages.iter().map(|(id, v)| (v.0, shell_only.get(id) == Some(&true))).collect();
    shell_flags.sort();
    let (mut shell_run_requests, mut run) = (0, 0);
    for shell in shell_flags.iter().map(|flag| flag.1).chain([false]) {
        if shell {
            run += 1;
            continue;
        }
        if run >= 3 {
            shell_run_requests += run;
        }
        run = 0;
    }
    let mut signatures = HashSet::new();
    let mut repeated = 0;
    let mut large_unbounded_reads = 0;
    let mut large_evidence_reads = 0;
    let mut large_tool_outputs = 0;
    // Carried fingerprints have unknown origin, so overlaps with them are never excused.
    let mut seen_reads: HashMap<String, (Option<usize>, Option<String>)> =
        read_history.iter().map(|f| (f.clone(), (None, None))).collect();
    let (mut read_calls, mut overlapping_read_calls, mut repeated_read_lines, mut novel_read_lines) = (0, 0, 0, 0);
    let mut legit_reread_lines = 0;
    let edits = ingest::edit_orders(&calls, &results, &call_order);
    let mut error_classes = [("guard", 0u64), ("wrapper_usage", 0), ("sigpipe", 0), ("no_match", 0), ("data_loss", 0), ("timeout", 0), ("real", 0)];
    for (id, result) in &results {
        if result["is_error"] == true {
            let class = ingest::error_class(calls.get(id).unwrap_or(&Value::Null), result);
            if let Some(slot) = error_classes.iter_mut().find(|(name, _)| *name == class) { slot.1 += 1; }
        }
    }
    let mut sorted_calls: Vec<_> = calls.iter().collect();
    sorted_calls.sort_by_key(|(id, _)| (call_order.get(*id).copied().unwrap_or(0), *id));
    for (id, call) in sorted_calls {
        let signature = hex(&Sha256::digest(format!("{}:{}", call["name"], call["input"]).as_bytes()));
        if !carried.contains(id) && !signatures.insert(signature) {
            repeated += 1;
        }
        let Some(result) = results.get(id) else {
            continue;
        };
        let order = call_order.get(id).copied().unwrap_or(0);
        let path = call["input"]["file_path"].as_str().map(str::to_owned);
        let this_read = ingest::read_fingerprints(call, result);
        if !this_read.is_empty() {
            read_calls += 1;
            let mut overlap = 0;
            for fingerprint in &this_read {
                let Some((earlier, source)) = seen_reads.get(fingerprint) else { continue };
                overlap += 1;
                // Legitimate: the file was changed, or a compaction dropped the earlier read, in between.
                let legit = ingest::legit_reread(*earlier, source.as_deref(), path.as_deref(), order, &compaction_at, &edits);
                if legit { legit_reread_lines += 1; }
            }
            repeated_read_lines += overlap;
            novel_read_lines += this_read.len() - overlap;
            if overlap > 0 { overlapping_read_calls += 1; }
            let mut fingerprints: Vec<_> = this_read.into_iter().collect();
            fingerprints.sort();
            for fingerprint in fingerprints {
                // The newest read is the origin for the next overlap.
                if seen_reads.insert(fingerprint.clone(), (Some(order), path.clone())).is_none() {
                    read_history.push_back(fingerprint);
                }
                if read_history.len() > 2048
                    && let Some(old) = read_history.pop_front()
                {
                    seen_reads.remove(&old);
                }
            }
        }
        // Images are not text: never turn their serialized bytes into a token estimate.
        if ingest::result_bytes(result) > 8192 {
            large_tool_outputs += 1;
            if call["name"] != "Read" {
                continue;
            }
            if call["input"]["limit"].is_null() {
                large_unbounded_reads += 1;
            }
            if call["input"]["file_path"]
                .as_str()
                .is_some_and(|p| p.contains("/.agents/tasks/evidence/"))
            {
                large_evidence_reads += 1;
            }
        }
    }
    // Carry only unfinished tool metadata across the checkpoint, never tool output or commands.
    let mut next_pending = json!({});
    if !read_history.is_empty() {
        next_pending["_read_fingerprints"] = json!(read_history);
    }
    for (id, call) in &calls {
        if !results.contains_key(id) {
            next_pending[id] = json!({"name": call["name"], "read": ingest::is_read(call), "input": {
                "file_path": call["input"]["file_path"], "limit": call["input"]["limit"]}});
        }
    }
    let new_calls = calls.keys().filter(|id| !carried.contains(*id)).count();
    let token_sum = |i: usize| ordered.iter().map(|v| v.3[i]).sum::<u64>();
    let tokens_total = (0..4).map(token_sum).sum::<u64>();
    Ok((
        json!({
            "provider": provider,
            "transcript": path,
            "start_offset": start,
            "end_offset": offset,
            "session": path.file_stem().and_then(|p| p.to_str()).unwrap_or("?"),
            "project": project,
            "last_assistant_utc": ordered.last().map(|v| &v.2),
            "requests": ordered.len(),
            "context_first": ordered.first().map(|v| v.1).unwrap_or(0),
            "context_last": ordered.last().map(|v| v.1).unwrap_or(0),
            "context_peak": ordered.iter().map(|v| v.1).max().unwrap_or(0),
            "compactions": compactions.len(),
            "tool_calls": new_calls,
            // Batching: every request re-reads the whole context, so ~1.0 means no parallel calls.
            "tool_calls_per_request": new_calls as f64 / ordered.len().max(1) as f64,
            "shell_run_requests": shell_run_requests,
            "nested_tool_calls": nested_tool_calls,
            "tool_errors": results.values().filter(|r| r["is_error"] == true).count(),
            "error_classes": error_classes.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
            "workflow_errors": error_classes[..4].iter().map(|(_, v)| v).sum::<u64>(),
            "tokens_input": token_sum(0),
            "tokens_cache_creation": token_sum(1),
            "tokens_cache_read": token_sum(2),
            "tokens_output": token_sum(3),
            "tokens_total": tokens_total,
            "tokens_per_request": tokens_total / (ordered.len() as u64).max(1),
            "repeated_exact_calls_extra": repeated,
            "read_calls": read_calls,
            "overlapping_read_calls": overlapping_read_calls,
            "repeated_read_lines": repeated_read_lines,
            "novel_read_lines": novel_read_lines,
            "legit_reread_lines": legit_reread_lines,
            "avoidable_reread_lines": repeated_read_lines - legit_reread_lines,
            "large_unbounded_text_reads": large_unbounded_reads,
            "large_evidence_text_reads": large_evidence_reads,
            "large_tool_outputs": large_tool_outputs,
            "malformed_records": malformed,
        }),
        offset,
        next_pending,
    ))
}

fn prefix_digest(path: &Path, length: u64) -> Result<String, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut input = file.take(length);
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let size = input.read(&mut buffer).map_err(|e| e.to_string())?;
        if size == 0 {
            break;
        }
        digest.update(&buffer[..size]);
    }
    Ok(hex(&digest.finalize()))
}

/// Lowercase hex of a digest (sha2 0.11 digests no longer implement `LowerHex`).
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn timestamp() -> Result<u64, String> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(|e| e.to_string())
}

fn fingerprint(path: &Path) -> Result<Value, String> {
    let m = path.metadata().map_err(|e| e.to_string())?;
    Ok(
        json!({"size": m.len(), "mtime_seconds": m.mtime(), "mtime_nanoseconds": m.mtime_nsec(),
        "ctime_seconds": m.ctime(), "ctime_nanoseconds": m.ctime_nsec(), "device": m.dev(), "inode": m.ino()}),
    )
}

fn load_state(home: &Path) -> Result<(File, PathBuf, Value), String> {
    let directory = home.join(".agents/tasks/state");
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(directory.join("omega-optimize.lock"))
        .map_err(|e| e.to_string())?;
    // The OS releases this lock even on interruption; no stale-lock cleanup is needed.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("Another omega optimize run holds the state lock; retry later".to_owned());
    }
    let path = directory.join("omega-optimize.json");
    let state = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .map_err(|e| format!("Invalid optimize state: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"version": 1, "sessions": {}}),
        Err(e) => return Err(e.to_string()),
    };
    if state["version"] != 1 || !state["sessions"].is_object() {
        return Err("Unsupported optimize state schema; existing state preserved".to_owned());
    }
    Ok((lock, path, state))
}

fn save_state(path: &Path, state: &Value) -> Result<(), String> {
    let target = if fs::symlink_metadata(path).is_ok() {
        path.canonicalize().map_err(|e| e.to_string())?
    } else {
        path.to_owned()
    };
    let temp = target.with_file_name(format!(".omega-optimize-{}.tmp", std::process::id()));
    let mut file = ingest::create_new(&temp)?;
    (|| -> Result<(), String> {
        ingest::write_json(&mut file, state)?;
        fs::rename(&temp, &target).map_err(|e| e.to_string())
    })()
    .inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

struct SessionBatch {
    rows: Vec<Value>,
    unchanged: usize,
    unstable: usize,
    recorded: usize,
}

fn sessions(
    home: &Path,
    limit: usize,
    state: &mut Value,
    force: bool,
) -> Result<SessionBatch, String> {
    let mut batch = SessionBatch {
        rows: Vec::new(),
        unchanged: 0,
        unstable: 0,
        recorded: 0,
    };
    let mut files = Vec::new();
    for (provider, root) in [
        ("claude", home.join(".claude/projects")),
        ("codex", home.join(".codex/sessions")),
    ] {
        let paths = if provider == "claude" {
            ingest::claude_transcripts(home)?
        } else {
            let mut paths = Vec::new();
            ingest::discover(&root, true, &mut paths)?;
            paths
        };
        for path in paths {
            let relative = path
                .strip_prefix(&root)
                .map_err(|e| e.to_string())?
                .to_string_lossy();
            // Retain legacy Claude keys; namespace Codex to avoid cross-provider collisions.
            let key = if provider == "claude" {
                relative.into_owned()
            } else {
                format!("codex/{relative}")
            };
            let modified = path
                .metadata()
                .and_then(|m| m.modified())
                .map_err(|e| e.to_string())?;
            files.push((modified, path, key, provider));
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, path, key, provider) in files {
        let before = fingerprint(&path)?;
        if !force && state["sessions"][&key]["fingerprint"] == before {
            batch.unchanged += 1;
            continue;
        }
        // Unchanged files must not consume the changed-session budget.
        if batch.rows.len() >= limit {
            continue;
        }
        let previous = &state["sessions"][&key];
        let previous_offset = previous["offset"].as_u64().unwrap_or(0);
        // Under --force the prefix is discarded, so it is not hashed.
        let append_only = !force
            && previous_offset <= before["size"].as_u64().unwrap_or(0)
            && previous["fingerprint"]["device"] == before["device"]
            && previous["fingerprint"]["inode"] == before["inode"]
            && previous["prefix_sha256"].as_str().is_some()
            && previous["prefix_sha256"] == prefix_digest(&path, previous_offset)?;
        let start = if append_only {
            previous_offset
        } else {
            0
        };
        let pending = if start > 0 {
            previous["pending_calls"].clone()
        } else {
            Value::Null
        };
        let (mut row, offset, pending) = audit(&path, provider, start, &pending)?;
        if row["project"] == "" {
            row["project"] = previous["project"].clone();
        }
        row["since_unix_seconds"] = if start > 0 {
            previous["last_analyzed_unix_seconds"].clone()
        } else {
            Value::Null
        };
        row["analysis_scope"] = json!(if start > 0 {
            "since previous checkpoint"
        } else {
            "full baseline"
        });
        let project = row["project"].clone();
        batch.rows.push(row);
        let digest = prefix_digest(&path, offset)?;
        if fingerprint(&path)? == before {
            state["sessions"][&key] = json!({"fingerprint": before, "last_analyzed_unix_seconds": timestamp()?,
                    "offset": offset, "prefix_sha256": digest, "pending_calls": pending, "project": project});
            batch.recorded += 1;
        } else {
            batch.unstable += 1;
        }
    }
    Ok(batch)
}

fn hook_enabled(settings: &Value, command: &str) -> bool {
    settings["hooks"]["PreToolUse"]
        .as_array()
        .is_some_and(|groups| {
            groups.iter().any(|g| {
                matches!(g["matcher"].as_str(), Some("Read" | "*"))
                    && g["hooks"].as_array().is_some_and(|hooks| {
                        hooks
                            .iter()
                            .any(|h| h["type"] == "command" && h["command"] == command)
                    })
            })
        })
}

fn configure(home: &Path, apply: bool) -> Result<&'static str, String> {
    let command = home.join(".agents/tools/context_guard");
    let command_text = command.to_str().ok_or("Invalid HOME path")?;
    let dest = home.join(".claude/settings.json");
    let original = match fs::read(&dest) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => b"{}".to_vec(),
        Err(e) => return Err(e.to_string()),
    };
    let mut settings: Value =
        serde_json::from_slice(&original).map_err(|e| format!("Invalid Claude settings: {e}"))?;
    if !settings.is_object() {
        return Err("Claude settings must be an object".to_owned());
    }
    if settings["disableAllHooks"] == true {
        return if apply {
            Err("Claude hooks are globally disabled; preference preserved".to_owned())
        } else {
            Ok("disabled globally; preference preserved")
        };
    }
    let installed = command
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if !installed {
        return if apply {
            Err(
                "Read guard missing or not executable; run install.py --context-only --apply first"
                    .to_owned(),
            )
        } else {
            Ok("not installed; run install.py --context-only --apply")
        };
    }
    if hook_enabled(&settings, command_text) {
        return Ok("enabled");
    }
    if !apply {
        return Ok("missing; use --apply to enable the installed Read guard");
    }
    let object = settings
        .as_object_mut()
        .ok_or("Claude settings must be an object")?;
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("hooks must be an object")?;
    let groups = hooks
        .entry("PreToolUse")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or("PreToolUse must be an array")?;
    groups
        .push(json!({"matcher": "Read", "hooks": [{"type": "command", "command": command_text}]}));
    let target = if fs::symlink_metadata(&dest).is_ok() {
        dest.canonicalize().map_err(|e| e.to_string())?
    } else {
        dest.clone()
    };
    fs::create_dir_all(target.parent().ok_or("Invalid settings path")?)
        .map_err(|e| e.to_string())?;
    let temp = target.with_file_name(format!(".settings.optimize-{}.tmp", std::process::id()));
    let mode = target
        .metadata()
        .map(|m| m.permissions().mode() & 0o777)
        .unwrap_or(0o600);
    // create_new avoids clobbering another invocation; only clean up our own temp file.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)
        .map_err(|e| e.to_string())?;
    (|| -> Result<(), String> {
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|e| e.to_string())?;
        ingest::write_json(&mut file, &settings)?;
        let current = match fs::read(&dest) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => b"{}".to_vec(),
            Err(e) => return Err(e.to_string()),
        };
        if current != original {
            return Err("Claude settings changed concurrently; retry the audit".to_owned());
        }
        fs::rename(&temp, &target).map_err(|e| e.to_string())
    })()
    .inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })?;
    Ok("enabled (updated)")
}

fn is_task_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 128
        && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Current state and latest decisions of a task file, read as the progress page reads them
/// (skills/progress-page/scripts/make_page.py `task_state`): a `Key: value` line, optionally a bullet or
/// bold, inside the "## State" / "## État" section (up to the next level-1 or level-2 heading), the last one
/// wins; without that section the history gives no current state. Bullets under a "Decisions" heading.
/// Each value is cut to 400 bytes (the response budget is in bytes), on a character boundary.
fn task_state(text: &str) -> Value {
    let cut = |s: &str| {
        let mut used = 0;
        s.chars().take_while(|c| { used += c.len_utf8(); used <= 400 }).collect::<String>()
    };
    let (mut fields, mut decisions, mut section) = (serde_json::Map::new(), Vec::new(), String::new());
    let mut in_state = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            section = trimmed.trim_start_matches('#').trim().to_lowercase();
            if trimmed.len() - trimmed.trim_start_matches('#').len() <= 2 {
                in_state = section == "state" || section == "état";
            }
            continue;
        }
        let item = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")).map(str::trim);
        if let Some(item) = item.filter(|_| section.starts_with("decision") || section.starts_with("décision")) {
            decisions.push(cut(item));
        }
        if !in_state { continue; }
        let Some((key, value)) = item.unwrap_or(trimmed).split_once(':') else { continue };
        let name = match key.trim().trim_matches('*').trim().to_lowercase().as_str() {
            "status" | "statut" | "state" | "état" => "status",
            "last verified" | "dernier résultat vérifié" => "last_verified",
            "next action" | "prochaine action" => "next_action",
            "blocker" | "blockers" | "blocage" => "blocker",
            _ => continue,
        };
        fields.insert(name.into(), json!(cut(value.trim().trim_start_matches('*').trim())));
    }
    let none = ["", "none", "aucun", "aucune", "-", "—", "n/a", "néant"];
    if fields.get("blocker").and_then(Value::as_str)
        .is_some_and(|b| none.contains(&b.trim_end_matches('.').to_lowercase().as_str())) {
        fields.remove("blocker");
    }
    let skip = decisions.len().saturating_sub(3);
    json!({"current": fields, "decisions": decisions.split_off(skip)})
}

/// Task-only entry point: never opens transcripts, evidence logs or task-supplied paths.
fn resume(args: Vec<String>) -> Result<(), String> {
    if args.len() > 1 { return Err("usage: omega resume [TASK]".into()); }
    if args.first().is_some_and(|s| s == "--help" || s == "-h") {
        println!("omega resume [TASK]\nRead active/ then completed/ task state before transcripts or logs.");
        return Ok(());
    }
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is required")?);
    let root = home.join(".agents/tasks");
    let Some(task) = args.first() else {
        let mut tasks = Vec::new();
        for state in ["active", "completed"] {
            let dir = root.join(state);
            if !dir.exists() { continue; }
            for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if entry.file_type().map_err(|e| e.to_string())?.is_file()
                    && name.strip_suffix(".md").is_some_and(is_task_slug) {
                    let modified = entry.metadata().and_then(|m| m.modified())
                        .map_err(|e| e.to_string())?;
                    tasks.push((modified, state, name));
                }
            }
        }
        tasks.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| (&a.1, &a.2).cmp(&(&b.1, &b.2))));
        let total = tasks.len();
        // Active tasks untouched for 5+ days: candidates to close, so old cautions stop piling up.
        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(5 * 86400);
        let mut stale: Vec<&String> = tasks.iter()
            .filter(|(modified, state, _)| *state == "active" && *modified < cutoff)
            .map(|(_, _, name)| name).collect();
        stale.sort();
        stale.truncate(20);
        let mut next = String::from("Select the matching task with omega resume TASK; inspect Git and referenced evidence before transcripts.");
        if !stale.is_empty() {
            next.push_str(" Stale active tasks: ask the user whether to move them to completed/.");
        }
        let stale = json!(stale);
        tasks.truncate(20);
        let tasks: Vec<_> = tasks.into_iter().map(|(_, state, name)| (state, name)).collect();
        println!("{}", json!({"tasks": tasks, "total": total, "truncated": total > 20,
            "stale": stale, "next": next}));
        return Ok(());
    };
    let slug = task.strip_suffix(".md").unwrap_or(task);
    if !is_task_slug(slug) {
        return Err("TASK must be a task basename (letters, digits, hyphens, underscores)".into());
    }
    for state in ["active", "completed"] {
        let path = root.join(state).join(format!("{slug}.md"));
        let mut file = match OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
        };
        if !file.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err("Task must be a regular file".into());
        }
        let mut bytes = Vec::new();
        (&mut file).take(1 << 20).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        // Parsed from the whole file (up to 1 MiB) so a truncated content still gives the current state.
        let parsed = task_state(&String::from_utf8_lossy(&bytes));
        let mut truncated = bytes.len() > 6000;
        bytes.truncate(6000);
        loop {
            let result = json!({"task": path, "state": state,
                "content": String::from_utf8_lossy(&bytes), "truncated": truncated,
                "current": parsed["current"], "decisions": parsed["decisions"],
                "next": "Check current Git and task evidence; do not infer completion from state alone. Read transcripts only for a specific remaining gap."}).to_string();
            if result.len() <= 7600 {
                println!("{result}");
                break;
            }
            if bytes.is_empty() { return Err("Task path exceeds response budget".into()); }
            // Drop only the excess (at least 64 bytes): state and decisions must not halve the content.
            bytes.truncate(bytes.len().saturating_sub((result.len() - 7600).max(64)));
            truncated = true;
        }
        return Ok(());
    }
    Err(format!("Task not found in active/ or completed/: {slug}"))
}

/// Only reads data already in the base report; older reports lack tokens_total.
fn base_median_tokens(path: &Path) -> Result<f64, String> {
    let base: Value = serde_json::from_slice(&fs::read(path).map_err(|e| format!("--compare: {e}"))?)
        .map_err(|e| format!("--compare: invalid JSON: {e}"))?;
    let rows = base["sessions"].as_array().filter(|rows| !rows.is_empty())
        .ok_or("--compare: base report has no sessions")?;
    let tokens: Option<Vec<f64>> = rows.iter().map(|r| r["tokens_total"].as_u64().map(|t| t as f64)).collect();
    tokens.map(ingest::median).ok_or_else(|| "--compare: base lacks tokens_total; rerun the base sessions with --force using this version".to_owned())
}

fn gates(rows: &[Value], base_median: f64) -> Value {
    let sum = |key: &str| rows.iter().map(|r| r[key].as_u64().unwrap_or(0)).sum::<u64>();
    let peak = rows.iter().map(|r| r["context_peak"].as_u64().unwrap_or(0)).max().unwrap_or(0);
    let calls = sum("tool_calls");
    let ratio = if calls == 0 { 0.0 } else { sum("workflow_errors") as f64 / calls as f64 };
    let tokens = ingest::median(rows.iter().map(|r| r["tokens_total"].as_u64().unwrap_or(0) as f64).collect());
    let compactions = sum("compactions");
    let avoidable = sum("avoidable_reread_lines");
    let repeated = sum("repeated_exact_calls_extra");
    let data_loss = rows.iter().map(|r| r["error_classes"]["data_loss"].as_u64().unwrap_or(0)).sum::<u64>();
    json!({
        "avoidable_reread_lines": {"value": avoidable, "limit": "== 0", "ok": avoidable == 0},
        "compactions": {"value": compactions, "limit": "== 0", "ok": compactions == 0},
        "context_peak": {"value": peak, "limit": "< 180000", "ok": peak < 180_000},
        "data_loss": {"value": data_loss, "limit": "== 0", "ok": data_loss == 0},
        "repeated_exact_calls": {"value": repeated, "limit": "== 0", "ok": repeated == 0},
        "workflow_error_ratio": {"value": ratio, "limit": "< 0.02", "ok": ratio < 0.02},
        "median_tokens_per_session": {"value": tokens, "limit": base_median / 3.0, "ok": tokens <= base_median / 3.0},
    })
}

/// `Ω-resume` / `omega-resume` links run `omega resume` directly.
fn invoked_as_resume() -> bool {
    std::env::args_os()
        .next()
        .and_then(|a| std::path::Path::new(&a).file_name().map(|n| n.to_string_lossy().ends_with("-resume")))
        .unwrap_or(false)
}

fn run() -> Result<(), String> {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string().map_err(|_| "Invalid UTF-8 argument".to_owned()))
        .collect::<Result<Vec<String>, String>>()?;
    let mut args = args.into_iter().peekable();
    if invoked_as_resume() {
        return resume(args.collect());
    }
    if args.peek().is_some_and(|a| a == "--version" || a == "version") {
        println!("omega {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.next_if_eq("resume").is_some() {
        return resume(args.collect());
    }
    args.next_if_eq("optimize");
    if args.next_if_eq("prefix").is_some() {
        return prefix::run(args.collect());
    }
    if args.next_if_eq("replay").is_some() {
        return replay::run(args.collect());
    }
    let mut apply = false;
    let mut limit = 12;
    let mut report = None;
    let mut json_output = false;
    let mut force = false;
    let mut check = false;
    let mut compare = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--apply" => apply = true,
            "--json" => json_output = true,
            "--force" => force = true,
            "--check" => check = true,
            "--sessions" => {
                limit = args
                    .next()
                    .ok_or("--sessions requires 1..50")?
                    .parse::<usize>()
                    .map_err(|_| "--sessions requires 1..50")?;
                if !(1..=50).contains(&limit) {
                    return Err("--sessions requires 1..50".to_owned());
                }
            }
            "--compare" => {
                compare = Some(PathBuf::from(args.next().ok_or("--compare requires BASE.json")?))
            }
            "--report" => {
                report = Some(PathBuf::from(
                    args.next()
                        .ok_or("--report requires a new JSON file path")?,
                ))
            }
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            _ => return Err(format!("Unknown argument: {arg}")),
        }
    }
    if check && apply {
        return Err("--check and --apply are mutually exclusive".to_owned());
    }
    // Validate the base before any checkpoint can advance.
    let base_median = compare.as_deref().map(base_median_tokens).transpose()?;
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is required")?);
    let (_lock, state_path, mut state) = load_state(&home)?;
    let batch = sessions(&home, limit, &mut state, force)?;
    let report_path = match report {
        Some(path) => path,
        None => {
            let directory = home.join(".agents/tasks/reports/omega-optimize");
            fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
            directory.join(format!("{}-{}.json", timestamp()?, std::process::id()))
        }
    };
    let current_guard = configure(&home, false)?;
    let needs_guard = batch.rows.iter().any(|row| {
        row["provider"] == "claude" && row["large_unbounded_text_reads"].as_u64().unwrap_or(0) > 0
    });
    let auto_fix = !check && needs_guard && current_guard.starts_with("missing;");
    let gates = base_median.map(|base| gates(&batch.rows, base));
    // Reserve the report before changing configuration; never overwrite existing evidence.
    let mut report_file = ingest::create_new(&report_path)?;
    let (guard, output) = (|| -> Result<(&str, Value), String> {
        let guard = configure(&home, apply || auto_fix)?;
        let findings = ingest::findings(&batch.rows, guard);
        let mut output = json!({
            "snapshot_unix_seconds": timestamp()?,
            "selection": "most recently modified top-level transcripts; not proof of live sessions",
            "context_measure": "Claude: input + cache creation + cache read; Codex: last_token_usage.input_tokens (cached tokens already included); never byte estimates or cumulative cost",
            "read_guard": guard,
            "report_file": report_path,
            "findings": findings,
            "fixes_applied": if guard == "enabled (updated)" { 1 } else { 0 },
            "automatic_fixes": !check,
            "state_file": state_path,
            "sessions_skipped_unchanged": batch.unchanged,
            "sessions_changed_during_audit": batch.unstable,
            "sessions": batch.rows,
        });
        if let Some(gates) = &gates {
            output["gates"] = gates.clone();
        }
        ingest::write_json(&mut report_file, &output)?;
        Ok((guard, output))
    })()
    .inspect_err(|_| {
        // A failed run must not leave an empty or partial report that blocks the retry.
        let _ = fs::remove_file(&report_path);
    })?;
    state["last_report"] = json!(report_path);
    if json_output {
        println!("{output}");
    } else {
        println!(
            "Claude + Codex incremental context analysis (not live-process detection)\nRead guard: {guard}\nPROVIDER SESSION   CONTEXT    PEAK       COMPACT  ERRORS/CALLS  LARGE OUTPUTS  UNBOUNDED/EVIDENCE READS  TOKENS     TOK/REQ    WORKFLOW-ERR  REREAD AVOID/LEGIT"
        );
        for row in output["sessions"].as_array().unwrap() {
            let stem = row["session"].as_str().unwrap_or("?");
            // Codex stems are rollout-<timestamp>-<uuid>; the uuid identifies the session.
            let stem = match stem.strip_prefix("rollout-") {
                Some(rest) if rest.len() >= 36 && rest.is_char_boundary(rest.len() - 36) => {
                    &rest[rest.len() - 36..]
                }
                _ => stem,
            };
            let id: String = stem.chars().take(8).collect();
            // serde_json::Value ignores width specifiers; format plain integers.
            let n = |key: &str| row[key].as_u64().unwrap_or(0);
            println!(
                "{:8} {id:8}  {:<9}  {:<9}  {:<7}  {:<12}  {:<13}  {:<25} {:<10} {:<10} {:<13} {}/{}",
                row["provider"].as_str().unwrap_or("?"),
                n("context_last"),
                n("context_peak"),
                n("compactions"),
                format!("{}/{}", n("tool_errors"), n("tool_calls")),
                n("large_tool_outputs"),
                format!("{}/{}", n("large_unbounded_text_reads"), n("large_evidence_text_reads")),
                n("tokens_total"),
                n("tokens_per_request"),
                n("workflow_errors"),
                n("avoidable_reread_lines"),
                n("legit_reread_lines")
            );
        }
        if let Some(gates) = &gates {
            println!("GATE                      VALUE        LIMIT        STATUS");
            for (name, gate) in gates.as_object().unwrap() {
                let limit = gate["limit"].as_str().map_or_else(|| gate["limit"].to_string(), str::to_owned);
                println!("{name:25} {:<12} {limit:<12} {}", gate["value"].to_string(), if gate["ok"] == true { "OK" } else { "KO" });
            }
        }
        println!(
            "Unchanged skipped: {}; changed during audit (not marked): {}.\nPriorities: inspect evidence slices; bound code reads; checkpoint at phase changes.\nCounts indicate review targets, not proof of context rot. No transcript was modified.",
            batch.unchanged, batch.unstable
        );
        println!(
            "Report: {}\nFindings: {}; fixes applied: {}.",
            report_path.display(),
            output["findings"].as_array().unwrap().len(),
            output["fixes_applied"]
        );
    }
    // A failed audit/configuration/report/output must not hide sessions on the next run.
    if batch.recorded > 0 {
        save_state(&state_path, &state)?;
    }
    Ok(())
}

fn main() {
    // Rust ignores SIGPIPE; restore the default so `| head` ends quietly instead of panicking.
    // SAFETY: restoring the default handler is always valid.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    if let Err(error) = run() {
        let resume = invoked_as_resume() || std::env::args_os().nth(1).is_some_and(|arg| arg == "resume");
        let command = if resume { "omega resume" } else { "omega optimize" };
        eprintln!("{command}: {error}");
        std::process::exit(1);
    }
}
