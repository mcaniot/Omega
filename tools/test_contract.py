"""Mission contracts: validation, seal, gate verdicts and the write-refusal hook."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.environ.get('OMEGA_CONTRACT_BINARY', ROOT / 'rust/target/release/contract'))


class ContractTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name)
        self.repo = self.home / 'repo'
        self.repo.mkdir()
        (self.repo / 'evaluate.py').write_text('SUCCESS = 0.92\n')
        self.file = self.home / '.agents/tasks/active/grasp.contract.json'
        self.file.parent.mkdir(parents=True)
        self.contract = {
            'deliverable': 'policy that reaches the target',
            'root': str(self.repo),
            'milestones': [{
                'id': 'G1',
                # Stands for the evaluation: it reads the invariant and writes the result file.
                'cmd': "sed 's/.*= //' evaluate.py | { read v; echo \"{\\\"success\\\": {\\\"low\\\": $v}}\" > out.json; }",
                'result': 'out.json', 'metric': 'success.low', 'threshold': '>= 0.90',
            }],
            'invariants': ['evaluate.py'],
            'seeds': {'dev': [0], 'val': [101, 102, 103], 'test': 'kept by the user, outside the workspace'},
            'stress': [{'name': 'camera bias', 'range': '±2 cm', 'source': 'not measured', 'max_drop': 3}],
            'budget': {'trials': 10},
            'stop': ['milestone reached', 'budget spent'],
            'forbidden': ['robot network', 'commit'],
        }
        self.write()

    def write(self):
        self.file.write_text(json.dumps(self.contract))

    def run_binary(self, *argv, name='contract', stdin=None):
        link = self.home / name
        if not link.exists():
            link.symlink_to(BINARY)
        return subprocess.run([link, *argv], input=stdin, text=True, capture_output=True,
                              env=dict(os.environ, HOME=str(self.home)))

    def check(self):
        return json.loads(self.run_binary('check', 'grasp').stdout)

    def gate(self, *argv):
        result = self.run_binary('grasp', *argv, name='omega-gate')
        return result.returncode, json.loads(result.stdout.splitlines()[-1])

    def seal(self):
        result = self.run_binary('seal', 'grasp')
        self.assertEqual(result.returncode, 0, result.stderr)

    def hook(self, path, key='file_path'):
        result = self.run_binary('--hook', stdin=json.dumps({'tool_name': 'Edit', 'tool_input': {key: str(path)}}))
        return json.loads(result.stdout).get('hookSpecificOutput', {}).get('permissionDecision')

    def test_valid_contract_and_each_blocking_field(self):
        self.assertEqual(self.check(), {'task': 'grasp', 'valid': True, 'state': 'not sealed', 'problems': []})
        for change, expected in [
            (lambda c: c.pop('deliverable'), 'deliverable'),
            (lambda c: c.update(root='relative'), 'root'),
            (lambda c: c.update(milestones=[]), 'milestones'),
            (lambda c: c['milestones'][0].pop('cmd'), 'cmd missing'),
            (lambda c: c['milestones'][0].pop('threshold'), 'go together'),
            (lambda c: c['milestones'][0].update(threshold='about 90 %'), 'threshold'),
            (lambda c: c.update(stop=[]), 'stop'),
            (lambda c: c.pop('budget'), 'budget'),
            (lambda c: c.update(invariants=['missing.py']), 'not a file'),
            (lambda c: c.update(invariants=[]), 'required when seeds'),
            (lambda c: c['seeds'].update(val=[0]), 'overlap'),
            (lambda c: c['seeds'].pop('test'), 'held-out'),
            (lambda c: c['stress'][0].pop('source'), 'stress #0'),
        ]:
            with self.subTest(expected=expected):
                saved = json.dumps(self.contract)
                change(self.contract)
                self.write()
                report = self.check()
                self.assertFalse(report['valid'])
                self.assertTrue(any(expected in problem for problem in report['problems']), report)
                self.contract = json.loads(saved)
        self.write()
        self.assertNotEqual(self.run_binary('seal', '../escape').returncode, 0)

    def test_invalid_contract_cannot_be_sealed(self):
        self.contract['milestones'][0].pop('cmd')
        self.write()
        self.assertEqual(self.run_binary('seal', 'grasp').returncode, 2)
        self.assertEqual(self.gate()[1]['outcome'], 'blocked')

    def test_gate_needs_a_seal_then_passes_and_records(self):
        code, verdict = self.gate()
        self.assertEqual((code, verdict['outcome']), (2, 'blocked'))
        self.assertIn('not sealed', verdict['reason'])
        self.seal()
        self.assertEqual(self.check()['state'], 'sealed')
        code, verdict = self.gate('G1')
        self.assertEqual((code, verdict['outcome'], verdict['value'], verdict['milestone']), (0, 'pass', 0.92, 'G1'))
        log = (self.home / '.agents/state/gates/grasp.jsonl').read_text().splitlines()
        self.assertEqual([json.loads(line)['outcome'] for line in log], ['blocked', 'pass'])
        self.assertEqual(self.gate('G9')[1]['outcome'], 'blocked')

    def test_result_with_per_episode_records_over_one_mebibyte_is_read(self):
        self.contract['milestones'][0]['cmd'] = "python3 -c 'import json; json.dump({\"success\": 1600, \"episodes\": [0] * 700000}, open(\"out.json\", \"w\"))'"
        self.contract['milestones'][0].update(metric='success', threshold='>= 1600')
        self.write()
        self.seal()
        self.assertGreater((self.repo / 'out.json').stat().st_size if self.gate()[0] == 0 else 0, 1 << 20)

    def test_gate_fails_below_threshold_and_on_command_failure(self):
        self.contract['milestones'][0]['threshold'] = '>= 0.95'
        self.contract['milestones'].append({'id': 'lint', 'cmd': 'exit 3'})
        self.write()
        self.seal()
        self.assertEqual(self.gate('G1'), (1, self.gate('G1')[1] | {'outcome': 'fail', 'value': 0.92}))
        code, verdict = self.gate('lint')
        self.assertEqual((code, verdict['outcome'], verdict['exit']), (1, 'fail', 3))

    def test_changed_invariant_or_contract_blocks_the_gate(self):
        self.seal()
        (self.repo / 'evaluate.py').write_text('SUCCESS = 0.99\n')
        code, verdict = self.gate()
        self.assertEqual((code, verdict['outcome']), (2, 'blocked'))
        self.assertIn('invariant changed since seal: evaluate.py', verdict['reason'])
        (self.repo / 'evaluate.py').write_text('SUCCESS = 0.92\n')
        self.assertEqual(self.gate()[0], 0)
        self.contract['milestones'][0]['threshold'] = '>= 0.10'
        self.write()
        self.assertIn('contract changed since seal', self.gate()[1]['reason'])
        self.assertFalse(self.check()['valid'])

    def test_command_that_rewrites_an_invariant_is_blocked(self):
        self.contract['milestones'][0]['cmd'] = "echo 'SUCCESS = 1.0' > evaluate.py; echo '{\"success\": {\"low\": 1.0}}' > out.json"
        self.write()
        self.seal()
        self.assertEqual(self.gate()[1]['outcome'], 'blocked')

    def test_stale_or_unreadable_result_is_not_a_measurement(self):
        self.contract['milestones'][0]['cmd'] = 'true'
        self.write()
        self.seal()
        result = self.repo / 'out.json'
        result.write_text('{"success": {"low": 0.99}}')
        os.utime(result, (1, 1))
        code, verdict = self.gate()
        self.assertEqual((code, verdict['outcome']), (2, 'blocked'))
        self.assertIn('not written by this run', verdict['reason'])
        self.run_binary('unseal', 'grasp')
        self.contract['milestones'][0]['cmd'] = "echo '{\"success\": \"high\"}' > out.json"
        self.write()
        self.seal()
        self.assertIn('no number', self.gate()[1]['reason'])

    def test_hook_denies_frozen_files_only_once_sealed(self):
        other = self.repo / 'train.py'
        self.assertIsNone(self.hook(self.repo / 'evaluate.py'))
        self.assertIsNone(self.hook(self.file))
        self.seal()
        self.assertEqual(self.hook(self.repo / 'evaluate.py'), 'deny')
        self.assertEqual(self.hook(self.repo / 'evaluate.py', key='notebook_path'), 'deny')
        self.assertEqual(self.hook(self.repo / '../repo/./evaluate.py'), 'deny')
        self.assertEqual(self.hook(self.file), 'deny')
        self.assertEqual(self.hook(self.home / '.agents/state/contracts/grasp.json'), 'deny')
        self.assertEqual(self.hook(self.home / '.agents/state/gates/grasp.jsonl'), 'deny')
        self.assertIsNone(self.hook(other))
        self.assertIsNone(self.hook(self.repo / 'new_eval.py'))
        self.run_binary('unseal', 'grasp')
        self.assertIsNone(self.hook(self.repo / 'evaluate.py'))

    def test_hook_fails_open_on_bad_input_or_bad_contract(self):
        self.seal()
        self.file.write_text('not json')
        self.assertIsNone(self.hook(self.repo / 'evaluate.py'))
        self.assertEqual(json.loads(self.run_binary('--hook', stdin='garbage').stdout), {})


if __name__ == '__main__':
    unittest.main()
