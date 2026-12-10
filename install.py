#!/usr/bin/env python3
"""Deploy this repository into ~/.agents, ~/.claude, ~/.codex and ~/.vibe (Mistral Vibe).

Dry run by default; --apply writes. Text sources are symlinked so edits here are
live. The Rust binaries (rust/) are built with cargo and installed as real 0700
files; runtime state (tasks, evidence) also stays real files in ~/.agents. An
existing file, directory or link is replaced only when it already links into this
repository or has identical content; anything else is reported as a conflict.
Codex agent files are rewritten only in the exact shape this installer writes, and
only retired Omega agents (RETIRED_AGENTS) are ever removed. Vibe agent files and the
Vibe hook entry follow the same rule.
"""
import argparse
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

REPO = Path(__file__).resolve().parent
HOME = Path.home()
AGENTS = HOME / '.agents'
CLAUDE = HOME / '.claude'
CODEX = HOME / '.codex'
VIBE = HOME / '.vibe'

# Codex settings per agent: (model, reasoning effort). Codex subagents inherit the
# parent turn's sandbox and approvals; an agent file cannot narrow them, so no
# sandbox_mode is written and read-only roles rely on their instructions only.
CODEX_AGENTS = {
    'architect': ('gpt-6.1-sol', 'high'),
    'coder': ('gpt-6.1-terra', 'medium'),
    'scout': ('gpt-6-luna', 'low'),
}
# Former Omega agents; only these names are ever removed, never user agents.
RETIRED_AGENTS = {'robotics-rl'}
# Removed trusted reader: its command links and the 0700 binary this installer deployed.
RETIRED_READ = AGENTS / 'tools/robot-exec/local-read'
RETIRED_READ_LINKS = ('omega-read', 'Ω-read')
# Keys of agent files written by this installer (sandbox_mode: older versions).
CODEX_AGENT_KEYS = {'name', 'description', 'model', 'model_reasoning_effort', 'sandbox_mode',
                    'developer_instructions'}
# Cargo binary -> installed path.
BINARIES = {
    'run': AGENTS / 'tools/robot-exec/native/run',
    'shell_guard': AGENTS / 'tools/shell_guard',
    'context_guard': AGENTS / 'tools/context_guard',
    'context_budget': AGENTS / 'tools/context_budget',
    'optimize': AGENTS / 'tools/optimize',
    'contract': AGENTS / 'tools/contract',
    'session_name': CLAUDE / 'hooks/session_name',
}
# Hook scripts run from the linked skills (not built): name -> path.
HOOK_SCRIPTS = {
    'progress_answered': AGENTS / 'skills/progress-page/scripts/make_page.py',
}
HOOK_COMMANDS = {**BINARIES, **HOOK_SCRIPTS}
# Every Omega hook is registered here, never by hand. Claude: (event, matcher or None, binary,
# arguments, extra hook fields). The shell guard is a safety control, so a crash or timeout
# blocks the call (`onFailure`, Claude Code >= 2.1.295); context hooks stay fail-open.
GUARD_HOOKS = (
    ('PreToolUse', 'Bash', 'shell_guard', ' --allow-clean', {'timeout': 5, 'onFailure': 'block'}),
    # Early refusal of writes to a sealed contract and its invariants; fail-open, since Ω-gate re-checks the hashes.
    ('PreToolUse', 'Edit|Write|MultiEdit|NotebookEdit', 'contract', ' --hook', {'timeout': 5}),
    ('SessionStart', None, 'session_name', '', {'timeout': 5}),
    ('UserPromptSubmit', None, 'session_name', '', {'timeout': 5}),
    ('UserPromptSubmit', None, 'progress_answered', ' --answered', {'timeout': 5}),
    # Session activity for the progress hub (make_page.py --activity): background, never blocks the session.
    *((event, None, 'progress_answered', ' --activity', {'timeout': 10, 'async': True})
      for event in ('SessionStart', 'Stop', 'StopFailure', 'Notification', 'SessionEnd')),
)
# Codex hook groups (~/.codex/hooks.json): added when absent, never moved, because Codex keys
# hook trust by position.
CODEX_HOOKS = (
    ('PreToolUse', 'Bash', 'shell_guard', {'timeout': 5}),
)
# Vibe hook entry (~/.vibe/hooks.toml). Vibe reads replies in its own shape (--vibe) and cannot ask the
# user from a hook; background commands go through process_start, which `bash` alone does not match.
# strict: a crash or timeout denies the call, as onFailure does for Claude.
VIBE_HOOK_NAME = 'omega-shell-guard'
VIBE_HOOK = {'name': VIBE_HOOK_NAME, 'type': 'pre_tool', 'match': 're:bash|process_start', 'strict': True,
             'timeout': 5.0, 'command': f'{shlex.quote(str(BINARIES["shell_guard"]))} --allow-clean --vibe'}
# Keys of Vibe agent files written by this installer: subagents on the session model, read-only roles
# relying on their instructions as in Codex.
VIBE_AGENT_KEYS = {'description', 'agent_type', 'instructions'}
# Claude context hooks: (event, matcher or None, binary).
CONTEXT_HOOKS = (
    ('PreToolUse', 'Read', 'context_guard'),
    ('PostToolUse', 'Read|Edit|Write|MultiEdit', 'context_guard'),
    ('SessionStart', None, 'context_guard'),
    ('PostCompact', None, 'context_guard'),
    ('PostToolUse', '*', 'context_budget'),
    ('UserPromptSubmit', None, 'context_budget'),
    ('SessionStart', None, 'context_budget'),
    ('PostCompact', None, 'context_budget'),
    ('PreCompact', None, 'context_budget'),  # records the real compaction point; caps the reminder below
)
# Sessions auto-compact near 217k whatever the model setting (measured 2026-11-12). The budget
# hook never blocks (user decision: forced handoffs break the flow); it reminds once to
# checkpoint the task file so compaction loses nothing that matters.
CONTEXT_ENV = {
    'ANTHROPIC_MODEL': 'opus[1m]',
    'OMEGA_CONTEXT_SOFT': '150000',
}
# scout and architect take the names of the built-in Explore and Plan subagents in Claude Code, which a same-named
# user agent overrides: plan mode and the model's habit of calling Explore reach them. The built-in general-purpose
# duplicates coder on the session model; its listing is re-written in every session and draws delegation away from
# coder. Added to permissions.deny; a user entry is never removed.
DENIED_AGENTS = ('Agent(general-purpose)',)
COMMANDS = {
    'omega': BINARIES['optimize'],
    'omega-optimize': BINARIES['optimize'],
    'Ω-optimize': BINARIES['optimize'],
    'omega-resume': BINARIES['optimize'],
    'Ω-resume': BINARIES['optimize'],
    'omega-contract': BINARIES['contract'],
    'Ω-contract': BINARIES['contract'],
    'omega-gate': BINARIES['contract'],
    'Ω-gate': BINARIES['contract'],
    'omega-run': BINARIES['run'],
    'omega-inspect': BINARIES['run'],
    'omega-prune': BINARIES['run'],
    'Ω-run': BINARIES['run'],
    'Ω-inspect': BINARIES['run'],
    'Ω-prune': BINARIES['run'],
    'omega-progress': HOOK_SCRIPTS['progress_answered'],  # make_page.py --serve
}
# Codex and Vibe scan ~/.agents/skills natively; Claude sees only skills linked here.
CLAUDE_SKIP_SKILLS = {'orchestration'}


def response_links():
    yield CODEX / 'instructions.md', REPO / 'prompts/codex.md'
    yield CLAUDE / 'output-styles/final-only.md', REPO / 'output-styles/final-only.md'


def write_atomic(dest, text):
    """Replace dest (following a user-managed symlink) atomically, keeping its mode."""
    target = dest.resolve()
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.with_name(f'.{target.name}.install-tmp')
    with tmp.open('w', encoding='utf-8') as stream:
        os.chmod(tmp, target.stat().st_mode & 0o777 if target.exists() else 0o600)
        stream.write(text)
    os.replace(tmp, target)


def walk(root):
    """Every file under root except bytecode caches, dotfiles included."""
    return {p.relative_to(root) for p in root.rglob('*') if p.is_file() and '__pycache__' not in p.parts}


def deployable(root):
    """Sources to link: tests and golden fixtures stay in the repository."""
    for path in sorted(root.rglob('*')):
        parts = path.relative_to(root).parts
        if path.is_file() and not any(p.startswith('.') or p == '__pycache__' for p in parts) \
                and not (path.name.startswith('test_') or 'fixtures' in parts):
            yield path


def links():
    yield AGENTS / 'AGENTS.md', REPO / 'AGENTS.md'
    yield CODEX / 'AGENTS.md', AGENTS / 'AGENTS.md'
    yield VIBE / 'AGENTS.md', AGENTS / 'AGENTS.md'
    yield from response_links()
    for skill in sorted((REPO / 'skills').iterdir()):
        yield AGENTS / 'skills' / skill.name, skill
        if skill.name not in CLAUDE_SKIP_SKILLS:
            yield CLAUDE / 'skills' / skill.name, skill
    for source in deployable(REPO / 'tools'):
        yield AGENTS / 'tools' / source.relative_to(REPO / 'tools'), source
    for agent in sorted((REPO / 'agents').glob('*.md')):
        yield CLAUDE / 'agents' / agent.name, agent
    for hook in deployable(REPO / 'hooks'):
        yield CLAUDE / 'hooks' / hook.name, hook


def install_commands(apply, names=None):
    for name, target in COMMANDS.items():
        if names is not None and name not in names:
            continue
        yield HOME / '.local/bin' / name, link(HOME / '.local/bin' / name, target, apply)


def same(dest, source):
    if source.is_file():
        return dest.is_file() and dest.read_bytes() == source.read_bytes()
    if not dest.is_dir():
        return False
    ours, theirs = walk(source), walk(dest)
    return ours == theirs and all((dest / p).read_bytes() == (source / p).read_bytes() for p in ours)


def link(dest, source, apply):
    if dest.is_symlink() and Path(os.readlink(dest)) == source:
        return 'ok'
    ours = dest.is_symlink() and Path(os.readlink(dest)).is_relative_to(REPO)
    if dest.exists() and not ours and not same(dest, source):
        return 'CONFLICT (content differs, left untouched)'
    if apply:
        dest.parent.mkdir(parents=True, exist_ok=True)
        tmp = dest.with_name(f'.{dest.name}.install-tmp')
        tmp.unlink(missing_ok=True)
        tmp.symlink_to(source)
        if dest.is_dir() and not dest.is_symlink():
            old = dest.with_name(f'.{dest.name}.install-old')
            dest.rename(old)
            tmp.rename(dest)
            shutil.rmtree(old)
        else:
            os.replace(tmp, dest)  # atomic: live hooks never see a missing file
    return 'linked' if apply else 'would link'


def remove_stale_links(apply):
    """Remove our links whose repository source was deleted (removed agents or skills)."""
    for directory in (CLAUDE / 'agents', CLAUDE / 'skills', CLAUDE / 'hooks', AGENTS / 'skills',
                      AGENTS / 'tools', AGENTS / 'tools/robot-exec', AGENTS / 'tools/robot-exec/native'):
        if not directory.is_dir():
            continue
        for dest in sorted(directory.iterdir()):
            if dest.is_symlink() and not dest.exists() and Path(os.readlink(dest)).is_relative_to(REPO):
                if apply:
                    dest.unlink()
                yield dest, 'removed stale link' if apply else 'would remove stale link'


def remove_retired_read(apply):
    """Remove the former Ω-read links (only if they point at its binary) and the binary file."""
    for dest in [HOME / '.local/bin' / name for name in RETIRED_READ_LINKS] + [RETIRED_READ]:
        if dest == RETIRED_READ:
            ours = dest.is_file() and not dest.is_symlink()
        else:
            ours = dest.is_symlink() and Path(os.readlink(dest)) == RETIRED_READ
        if ours:
            if apply:
                dest.unlink()
            yield dest, 'removed retired Ω-read' if apply else 'would remove retired Ω-read'


def install_binaries(apply, names=None):
    """Build the Rust crate and install each binary atomically as a 0700 real file."""
    binaries = BINARIES if names is None else {name: BINARIES[name] for name in names}
    blocked = [dest for dest in binaries.values() if dest.is_dir() and not dest.is_symlink()]
    for dest in blocked:
        yield dest, 'CONFLICT (directory, left untouched)'
    if blocked:
        return
    if not apply:
        for dest in binaries.values():
            yield dest, 'would build and install'
        return
    command = ['cargo', 'build', '--release', '--locked']
    if names is not None:
        for name in names:
            command += ['--bin', name]
    try:
        subprocess.run(command, cwd=REPO / 'rust', check=True)
    except (OSError, subprocess.CalledProcessError) as error:
        for dest in binaries.values():
            yield dest, f'CONFLICT (cargo build failed: {error})'
        return
    for name, dest in binaries.items():
        dest.parent.mkdir(parents=True, exist_ok=True)
        tmp = dest.with_name(f'.{dest.name}.install-tmp')
        tmp.unlink(missing_ok=True)
        shutil.copyfile(REPO / 'rust/target/release' / name, tmp)
        tmp.chmod(0o700)
        os.replace(tmp, dest)
        yield dest, 'installed'


def frontmatter(path):
    head, body = path.read_text().split('\n---\n', 1)
    fields = {}
    for key, value, folded in re.findall(r'^(\w+): *(.*)\n((?:  .*\n?)*)', head + '\n', re.M):
        fields[key] = ' '.join(folded.split()) if value in ('>-', '>', '|', '|-') else value
    return fields, body.strip()


# Codex's shell_guard denies unwrapped commands (no auto-wrap), so only Codex agents get the rule.
CODEX_SHELL_RULE = ("Shell only via `'Ω-run' -- <argv>` or `'Ω-run' --shell '<script>'` (no outer operators, "
                    "redirection or cd; use --cwd).")


def codex_agent(path):
    fields, body = frontmatter(path)
    body = body.rstrip('\n') + '\n\n' + CODEX_SHELL_RULE + '\n'
    model, effort = CODEX_AGENTS[path.stem]
    lines = [f'name = "{path.stem}"',
             f'description = {json.dumps(fields["description"], ensure_ascii=False)}',
             f'model = "{model}"', f'model_reasoning_effort = "{effort}"',
             f'developer_instructions = {json.dumps(body, ensure_ascii=False)}']
    return '\n'.join(lines) + '\n'


def omega_agent(path):
    """True only for a Codex agent file in the exact shape this installer writes."""
    try:
        table = tomllib.loads(path.read_text())
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError):
        return False
    return set(table) <= CODEX_AGENT_KEYS and table.get('name', path.stem) == path.stem


def legacy_agent_tables(text, names):
    """Drop `[agents.NAME]` tables holding only description/config_file = "agents/NAME.toml".

    Standalone agent files carry their own name and description; these legacy
    registrations would duplicate or resurrect roles. Other tables are kept verbatim.
    """
    lines = text.splitlines(keepends=True)
    kept, index, removed = [], 0, []
    while index < len(lines):
        match = re.match(r'\[agents\.([\w-]+)\]\s*$', lines[index])
        end = index + 1
        while end < len(lines) and not lines[end].lstrip().startswith('['):
            end += 1
        if match and match.group(1) in names:
            table = tomllib.loads(''.join(lines[index:end]))['agents'][match.group(1)]
            if set(table) <= {'description', 'config_file'} and \
                    table.get('config_file') in (None, f'agents/{match.group(1)}.toml'):
                removed.append(match.group(1))
                index = end
                continue
        kept.extend(lines[index:end])
        index = end
    return ''.join(kept), removed


def write_codex_agents(apply):
    names = set()
    for agent in sorted((REPO / 'agents').glob('*.md')):
        names.add(agent.stem)
        dest = CODEX / 'agents' / f'{agent.stem}.toml'
        text = codex_agent(agent)
        if dest.is_file() and not dest.is_symlink() and dest.read_text() == text:
            yield dest, 'ok'
            continue
        if dest.is_symlink() or (dest.exists() and not omega_agent(dest)):
            names.discard(agent.stem)  # keep its [agents.NAME] registration too
            yield dest, 'CONFLICT (custom agent, left untouched)'
            continue
        if apply:
            dest.parent.mkdir(parents=True, exist_ok=True)
            tmp = dest.with_name(f'.{dest.name}.install-tmp')
            tmp.write_text(text)
            os.replace(tmp, dest)
        yield dest, 'written' if apply else 'would write'
    retired = set()
    for name in sorted(RETIRED_AGENTS):
        path = CODEX / 'agents' / f'{name}.toml'
        if path.is_symlink() or (path.exists() and not omega_agent(path)):
            yield path, 'unmanaged (left untouched)'
            continue
        retired.add(name)
        if path.exists():
            if apply:
                path.unlink()
            yield path, 'removed stale agent' if apply else 'would remove stale agent'
    config = CODEX / 'config.toml'
    if config.exists():
        text, removed = legacy_agent_tables(config.read_text(), names | retired)
        if removed:
            tomllib.loads(text)  # never write an unparsable config
            if apply:
                write_atomic(config, text)
            yield config, ('removed' if apply else 'would remove') + f' legacy [agents.{",".join(removed)}]'


def vibe_agent(path):
    fields, body = frontmatter(path)
    return '\n'.join([f'description = {json.dumps(fields["description"], ensure_ascii=False)}',
                      'agent_type = "subagent"',
                      f'instructions = {json.dumps(body, ensure_ascii=False)}']) + '\n'


def write_vibe_agents(apply):
    """Write Vibe subagent profiles; a file in another shape is a user agent and stays untouched."""
    for agent in sorted((REPO / 'agents').glob('*.md')):
        dest = VIBE / 'agents' / f'{agent.stem}.toml'
        text = vibe_agent(agent)
        if dest.is_file() and not dest.is_symlink() and dest.read_text() == text:
            yield dest, 'ok'
            continue
        try:
            ours = not dest.exists() or (not dest.is_symlink() and set(tomllib.loads(dest.read_text())) <= VIBE_AGENT_KEYS)
        except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError):
            ours = False
        if dest.is_symlink() or not ours:
            yield dest, 'CONFLICT (custom agent, left untouched)'
            continue
        if apply:
            write_atomic(dest, text)
        yield dest, 'written' if apply else 'would write'


def write_vibe_hooks(apply):
    """Append our hook entry to ~/.vibe/hooks.toml; other entries and comments stay verbatim."""
    dest = VIBE / 'hooks.toml'
    text = dest.read_text() if dest.exists() else ''
    hooks = tomllib.loads(text).get('hooks', [])
    current = next((hook for hook in hooks if hook.get('name') == VIBE_HOOK_NAME), None)
    if current == VIBE_HOOK:
        return
    if current is not None:
        yield dest, f'CONFLICT ({VIBE_HOOK_NAME} differs, left untouched)'
        return
    entry = '[[hooks]]\n' + ''.join(f'{key} = {json.dumps(value)}\n' for key, value in VIBE_HOOK.items())
    text = (text.rstrip('\n') + '\n\n' if text.strip() else '') + entry
    tomllib.loads(text)  # never write an unparsable config
    if apply:
        write_atomic(dest, text)
    yield dest, 'written' if apply else 'would write'


def write_response_settings(apply):
    """Select versioned response instructions without resetting user settings."""
    codex = CODEX / 'config.toml'
    codex_text = codex.read_text() if codex.exists() else ''
    config = tomllib.loads(codex_text)
    instructions = str(CODEX / 'instructions.md')
    if config.get('model_instructions_file') not in (None, instructions):
        yield codex, 'CONFLICT (model_instructions_file already configured, left untouched)'
        return
    claude = CLAUDE / 'settings.json'
    claude_text = claude.read_text() if claude.exists() else '{}\n'
    settings = json.loads(claude_text)
    updates = []
    if config.get('model_instructions_file') != instructions:
        updates.append((codex, f'model_instructions_file = {json.dumps(instructions)}\n' + codex_text))
    if settings.get('outputStyle') != 'Final only':
        settings['outputStyle'] = 'Final only'
        updates.append((claude, json.dumps(settings, indent=2, ensure_ascii=False) + '\n'))
    for dest, text in updates:
        if apply:
            write_atomic(dest, text)
        yield dest, 'written' if apply else 'would write'


def write_theme(apply):
    """Opt-in Omega desktop theme: link the plugin that colours the Claude desktop app."""
    plugin = CLAUDE / 'skills/omega-theme'
    yield plugin, link(plugin, REPO / 'themes/omega-theme', apply)


def hook_binary(hook):
    """Executable a command hook runs, with `$HOME` expanded; None when it is not a plain command."""
    command = str(hook.get('command', '')).replace('${HOME}', str(HOME)).replace('$HOME', str(HOME))
    try:
        argv = shlex.split(command)
    except ValueError:
        return None
    return argv[0] if hook.get('type') == 'command' and argv else None


def ensure_hook(groups, matcher, binary, wanted):
    """Register `wanted` exactly once: rewrite our own entry in place (hand-made or older form), else append.

    Our entry under a matcher we no longer use is retargeted when the group is ours alone; every
    other copy is removed, so a matcher change never leaves the hook registered twice.
    """
    def ours(hook):
        return hook_binary(hook) == str(binary)

    before = json.dumps(groups, sort_keys=True)
    holders = [group for group in groups if any(ours(hook) for hook in group.get('hooks', []))]
    home = next((group for group in holders if group.get('matcher', '*') in (matcher, '*')), None)
    if home is None:
        home = next((group for group in holders if all(ours(hook) for hook in group['hooks'])), None)
        if home is not None:
            home.pop('matcher', None)
            if matcher:
                home['matcher'] = matcher
    for group in holders:
        if group is not home:
            group['hooks'] = [hook for hook in group['hooks'] if not ours(hook)]
    groups[:] = [group for group in groups if group.get('hooks') or not any(group is holder for holder in holders)]
    if home is None:
        home = {'hooks': [wanted]}
        if matcher:
            home['matcher'] = matcher
        groups.append(home)
    else:
        index = next(i for i, hook in enumerate(home['hooks']) if ours(hook))
        home['hooks'] = [wanted if i == index else hook for i, hook in enumerate(home['hooks'])
                         if i == index or not ours(hook)]
    return json.dumps(groups, sort_keys=True) != before


def write_codex_hooks(apply):
    """Add our Codex hook groups when absent; existing groups keep their position and content."""
    dest = CODEX / 'hooks.json'
    config = json.loads(dest.read_text()) if dest.exists() else {}
    hooks = config.setdefault('hooks', {})
    changed = False
    for event, matcher, binary, extra in CODEX_HOOKS:
        groups = hooks.setdefault(event, [])
        if any(hook_binary(hook) == str(BINARIES[binary]) for group in groups for hook in group.get('hooks', [])):
            continue
        groups.append({'matcher': matcher, 'hooks': [{'type': 'command', 'command': str(BINARIES[binary]), **extra}]})
        changed = True
    if not changed:
        return
    if apply:
        write_atomic(dest, json.dumps(config, indent=2, ensure_ascii=False) + '\n')
    yield dest, 'written (trust the new hook in Codex)' if apply else 'would write'


def write_context_settings(apply):
    """Add only our context hooks; preserve third-party hooks, permissions and symlinks."""
    dest = CLAUDE / 'settings.json'
    settings = json.loads(dest.read_text()) if dest.exists() else {}
    hooks = settings.setdefault('hooks', {})
    changed = False
    managed = [(event, matcher, binary, '', {}) for event, matcher, binary in CONTEXT_HOOKS] + list(GUARD_HOOKS)
    for event, matcher, binary, arguments, extra in managed:
        wanted = {'type': 'command', 'command': str(HOOK_COMMANDS[binary]) + arguments, **extra}
        changed |= ensure_hook(hooks.setdefault(event, []), matcher, HOOK_COMMANDS[binary], wanted)
    # Retired: the budget hook no longer gates tools (PreToolUse) and has no hard limit.
    budget = [{'type': 'command', 'command': str(BINARIES['context_budget'])}]
    kept = [group for group in hooks.get('PreToolUse', []) if group.get('hooks') != budget]
    if len(kept) != len(hooks.get('PreToolUse', [])):
        hooks['PreToolUse'] = kept
        changed = True
    env = settings.setdefault('env', {})
    if env.pop('OMEGA_CONTEXT_HARD', None) is not None:
        changed = True
    for key, value in CONTEXT_ENV.items():
        if env.get(key) != value:
            env[key] = value
            changed = True
    deny = settings.setdefault('permissions', {}).setdefault('deny', [])
    for rule in DENIED_AGENTS:
        if rule not in deny:
            deny.append(rule)
            changed = True
    if not changed:
        return
    if apply:
        write_atomic(dest, json.dumps(settings, indent=2, ensure_ascii=False) + '\n')
    yield dest, 'written' if apply else 'would write'


def budget():
    """Bytes injected into every session before any work starts."""
    rows = [('AGENTS.md', (REPO / 'AGENTS.md').stat().st_size)]
    rows += [(str(path.relative_to(REPO)), path.stat().st_size)
             for path in (REPO / 'prompts/codex.md', REPO / 'output-styles/final-only.md')]
    for agent in sorted((REPO / 'agents').glob('*.md')):
        rows.append((f'agent {agent.stem} description', len(frontmatter(agent)[0]['description'].encode())))
    for skill in sorted((REPO / 'skills').iterdir()):
        rows.append((f'skill {skill.name} description', len(frontmatter(skill / 'SKILL.md')[0]['description'].encode())))
    for name, size in rows:
        print(f'{size:6d}  {name}')
    print(f'{sum(s for _, s in rows):6d}  total bytes (Claude omits skill: {", ".join(sorted(CLAUDE_SKIP_SKILLS))})')


def main():
    parser = argparse.ArgumentParser(description='Deploy this repository into ~/.agents, ~/.claude, ~/.codex and ~/.vibe.')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--apply', action='store_true', help='write changes (default is a dry run)')
    mode.add_argument('--budget', action='store_true', help='print always-loaded context size in bytes')
    parser.add_argument('--responses-only', action='store_true', help='deploy only response instructions and settings')
    parser.add_argument('--context-only', action='store_true', help='deploy only the hook binaries, Claude hooks and omega/optimize/resume commands')
    parser.add_argument('--omega-theme', action='store_true', help='also install the Omega theme plugin for the Claude desktop app')
    args = parser.parse_args()
    if args.context_only:
        if args.responses_only or args.budget or args.omega_theme:
            parser.error('--context-only cannot be combined with --responses-only, --budget or --omega-theme')
        # Parse settings before building/installing anything; malformed settings stay untouched.
        list(write_context_settings(False))
        results = list(install_binaries(args.apply, names=('context_guard', 'context_budget', 'optimize', 'shell_guard', 'session_name')))
        if not any(status.startswith('CONFLICT') for _, status in results):
            results += list(write_context_settings(args.apply))
            results += list(install_commands(args.apply, names=('omega', 'omega-optimize', 'Ω-optimize', 'omega-resume', 'Ω-resume')))
        for dest, status in results:
            print(f'{status:12s} {dest}')
        return int(any(status.startswith('CONFLICT') for _, status in results))
    if args.budget:
        return budget()
    sources = response_links() if args.responses_only else links()
    results = [(dest, link(dest, source, args.apply)) for dest, source in sources]
    if not any(status.startswith('CONFLICT') for _, status in results):
        results += list(write_response_settings(args.apply))
    if args.omega_theme:
        results += list(write_theme(args.apply))
    if not args.responses_only:
        results += list(remove_stale_links(args.apply))
        results += list(remove_retired_read(args.apply))
        binaries = list(install_binaries(args.apply))
        results += binaries
        if not any(status.startswith('CONFLICT') for _, status in binaries):
            results += list(write_context_settings(args.apply))
            results += list(write_codex_hooks(args.apply))
            results += list(write_vibe_hooks(args.apply))
        results += list(install_commands(args.apply))
        results += list(write_codex_agents(args.apply))
        results += list(write_vibe_agents(args.apply))
    for dest, status in results:
        if status != 'ok':
            print(f'{status:12s} {dest}')
    problems = [s for _, s in results if s.startswith('CONFLICT')]
    print(f'{len(results)} targets, {len(problems)} need attention' + ('' if args.apply else ' (dry run)'))
    return 1 if problems else 0


if __name__ == '__main__':
    sys.exit(main())
