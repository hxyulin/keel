"""Tests for the `cargo suite ab` timing loop, without real benchmarks."""
import hashlib
import json
from pathlib import Path
import random
import subprocess
import sys
import tempfile
import unittest

import ab_timing


def script(text):
    return ('#!/bin/sh\n' + text + '\n').encode()


class Blocks(unittest.TestCase):
    def test_every_arm_runs_twice_at_the_same_mean_position(self):
        rng = random.Random(3)
        arms = ['baseline', 'candidate', 'control']
        for _ in range(20):
            order = ab_timing.block_order(rng, arms)
            self.assertEqual(order, order[::-1])
            for arm in arms:
                positions = [i for i, a in enumerate(order) if a == arm]
                self.assertEqual(len(positions), 2)
                self.assertEqual(sum(positions), len(order) - 1)

    def test_linux_children_disable_aslr_and_pin(self):
        plan = {'platform': 'linux', 'cpu': 8,
                'counter': ['perf', 'stat', '-o', ab_timing.COUNTERS, '--']}
        argv = ab_timing.child_argv(plan, ['@BIN@', '@BIN@.lua'], '/slot', '/c.txt')
        self.assertEqual(argv[:4], ['taskset', '-c', '8', 'setarch'])
        self.assertEqual(argv[5:], ['-R', 'perf', 'stat', '-o', '/c.txt', '--', '/slot', '/slot.lua'])
        plan = {'platform': 'macos', 'cpu': None, 'counter': []}
        self.assertEqual(ab_timing.child_argv(plan, ['@BIN@'], '/copy', '/c.txt'), ['/copy'])

    def test_stack_shifts_keep_alignment_and_spread_over_the_page(self):
        shifts = [ab_timing.stack_shift(block) for block in range(256)]
        self.assertEqual(sorted(shifts), list(range(0, ab_timing.PAGE, 16)))
        # Four placements by five rounds: a 128-byte band of slow stack
        # positions, wherever it lies in the page, meets at most one block.
        for first in range(0, 256, 20):
            run = sorted(shifts[first:first + 20])
            gaps = [b - a for a, b in zip(run, run[1:] + [run[0] + ab_timing.PAGE])]
            self.assertGreater(min(gaps), 128)

    def test_child_environment_adds_only_the_padding(self):
        env = ab_timing.child_env(48)
        self.assertEqual(env.pop(ab_timing.STACK_VARIABLE), 'x' * 48)
        base = dict(ab_timing.os.environ)
        base.pop(ab_timing.STACK_VARIABLE, None)
        self.assertEqual(env, base)


class Loop(unittest.TestCase):
    """Runs the whole loop with small programs in place of benchmark images."""

    def run_plan(self, temporary, copies, stdout=b'same\n'):
        root = Path(temporary)
        sources = {'baseline': script('echo same'), 'candidate': script('echo same  # other')}
        images = {}
        for arm, data in sources.items():
            images[arm] = root / arm
            images[arm].write_bytes(data)
            images[arm].chmod(0o755)
        images['control'] = images['baseline']
        expected = {'status': 0, 'stdout_sha256': hashlib.sha256(stdout).hexdigest(),
                    'stderr_sha256': hashlib.sha256(b'').hexdigest()}
        plan = {'schema': 2, 'platform': sys.platform, 'copies': copies, 'cpu': None,
                'controller_cpu': None, 'counter': [], 'rounds': 2, 'warmup': 1, 'seed': 5,
                'work': str(root / 'work'), 'arms': ['baseline', 'candidate', 'control'],
                'apps': [{'suite': 'app',
                          'placements': [{a: str(p) for a, p in images.items()}] * 2,
                          'benches': [{'name': 'b', 'argv': ['@BIN@'], 'cwd': str(root),
                                       'stdin': None, 'expected': expected}]}]}
        (root / 'plan.json').write_text(json.dumps(plan))
        return subprocess.run([sys.executable, ab_timing.__file__, str(root / 'plan.json'),
                               str(root / 'runs.json')], capture_output=True, text=True, timeout=60)

    def check_runs(self, copies):
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_plan(temporary, copies)
            self.assertEqual(result.returncode, 0, result.stderr)
            report = json.loads((Path(temporary) / 'runs.json').read_text())
            runs = report['runs']
            self.assertEqual(len(runs), 2 * 2 * 6)
            for arm in ['baseline', 'candidate', 'control']:
                self.assertEqual(len([r for r in runs if r['arm'] == arm]), 8)
            self.assertEqual({r['round'] for r in runs}, {0, 1})
            # Every arm of a block runs at one stack position, and the blocks
            # after the warmup round continue the sequence.
            blocks = {}
            for run in runs:
                blocks.setdefault((run['round'], run['placement']), set()).add(run['stack_shift'])
            self.assertTrue(all(len(shifts) == 1 for shifts in blocks.values()))
            self.assertEqual(sorted(shift for shifts in blocks.values() for shift in shifts),
                             [ab_timing.stack_shift(block) for block in range(2, 6)])
            self.assertEqual(list((Path(temporary) / 'work').glob('app-*')), [])
            return runs

    def test_one_copy_per_placement_serves_all_rounds(self):
        runs = self.check_runs('placement')
        self.assertEqual(len({r['executable'] for r in runs}), 2 * 3)

    def test_every_run_has_its_own_copy_at_an_equal_length_path(self):
        runs = self.check_runs('run')
        names = {r['executable'] for r in runs}
        self.assertEqual(len(names), len(runs))
        self.assertEqual(len({len(name) for name in names}), 1)

    def test_changed_output_stops_the_run(self):
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_plan(temporary, 'run', stdout=b'other\n')
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('printed differently', result.stderr)
            self.assertFalse((Path(temporary) / 'runs.json').exists())


if __name__ == '__main__':
    unittest.main()
