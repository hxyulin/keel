#!/usr/bin/env python3
"""Timing loop for `cargo suite ab`.

keel-suite builds, checks and pads the images, then writes a plan. This script
runs every benchmark in palindromic blocks (each arm twice, in mirrored order)
and writes the raw runs. keel-suite parses the counters and computes the
statistics; this script computes none.

On Linux every run has its own copy of its image, so each run executes from
different physical pages. The speed of some programs depends on which pages
hold the executable. One file per placement would keep an image in whichever
state its pages happened to give. With separate copies an unlucky one affects
a single run, and the control shows how much the pages alone move a workload.
A file system that caches files in large contiguous blocks gives every copy
nearly the same page layout, so copies vary less there than on tmpfs. All copies of an application
exist from before its first run until after its last: a file deleted earlier
would hand its pages to the next one. Children run with ASLR disabled
(`setarch -R`) and, with a CPU in the plan, pinned (`taskset`). On macOS each
image keeps one copy per placement, because the system checks a new
executable's signature when it first runs, and ASLR and affinity stay as the
system sets them. All paths have equal length.

Every block runs with a different amount of padding in one environment
variable, which moves the initial stack by that many bytes for all arms of the
block alike. A program's speed can depend on where its stack frames fall in a
page relative to its heap data, and that position differs between two images
whose frame sizes differ. Without the shift each image would be timed at a
single stack position, so one unlucky position could decide the result.

Usage: ab_timing.py PLAN OUTPUT
"""
import hashlib
import json
import os
from pathlib import Path
import platform
import random
import subprocess
import sys
import time

PAGE = 4096
# Successive blocks step through the page in strides wider than 128 bytes, so
# a narrow band of slow stack positions meets few blocks. The stride is an odd
# multiple of 16, so 256 blocks reach every 16-byte stack position in a page.
STACK_STRIDE = 208
STACK_VARIABLE = 'KEEL_AB_STACK_SHIFT'
BIN = '@BIN@'
COUNTERS = '@COUNTERS@'


def write_copy(path, image):
    """Writes an executable and flushes it, so no write-back runs during timing."""
    with path.open('wb') as f:
        f.write(image)
        f.flush()
        os.fsync(f.fileno())
    path.chmod(0o755)


def block_order(rng, arms):
    """A shuffled order followed by its mirror: every arm runs twice, and the
    mean position of every arm is the same, which cancels linear drift."""
    order = list(arms)
    rng.shuffle(order)
    return order + order[::-1]


def child_argv(plan, argv, executable, counter_file):
    """The benchmark command with its counter wrapper, affinity and ASLR control."""
    command = [counter_file if word == COUNTERS else word for word in plan['counter']]
    command += [word.replace(BIN, executable) for word in argv]
    if plan['platform'] == 'linux':
        command = ['setarch', platform.machine(), '-R', *command]
        if plan.get('cpu') is not None:
            command = ['taskset', '-c', str(plan['cpu']), *command]
    return command


def stack_shift(block):
    """How many bytes block number `block` of a benchmark lowers the initial stack."""
    return block * STACK_STRIDE % PAGE


def child_env(shift):
    """The controller's environment with `shift` bytes of padding added."""
    env = dict(os.environ)
    env[STACK_VARIABLE] = 'x' * shift
    return env


def digest(data):
    return hashlib.sha256(data).hexdigest()


def run_once(plan, bench, executable, counter_file, env):
    argv = child_argv(plan, bench['argv'], executable, counter_file)
    stdin = Path(bench['stdin']).read_bytes() if bench.get('stdin') else None
    start = time.perf_counter_ns()
    proc = subprocess.run(argv, cwd=bench['cwd'], input=stdin, capture_output=True, timeout=600,
                          env=env)
    wall = time.perf_counter_ns() - start
    expected = bench['expected']
    got = {'status': proc.returncode, 'stdout_sha256': digest(proc.stdout),
           'stderr_sha256': digest(proc.stderr)}
    if got != expected:
        raise RuntimeError('%s printed differently from its checked output: %s instead of %s\n%s'
                           % (bench['name'], got, expected, proc.stderr.decode(errors='replace')[-2000:]))
    counters = Path(counter_file).read_text() if plan['counter'] else ''
    return wall, counters


def load_average():
    try:
        return list(os.getloadavg())
    except OSError:
        return None


def run_app(plan, app, rng, out):
    """Times every benchmark of one application over all placements."""
    work = Path(plan['work'])
    arms = plan['arms']
    # The baseline and identical control keep distinct timed paths but
    # share immutable source bytes.
    sources = {Path(p[arm]) for p in app['placements'] for arm in arms}
    originals = {path: path.read_bytes() for path in sorted(sources)}
    images = [{arm: originals[Path(p[arm])] for arm in arms} for p in app['placements']]
    rounds = range(-plan['warmup'], plan['rounds'])
    per_run = plan['copies'] == 'run'

    def copy_path(placement, arm, round_index, visit):
        """The copy an arm runs from on its first or second visit in a block."""
        copy = 2 * rounds.index(round_index) + visit if per_run else 0
        return work / ('%s-%02d-arm%d-%04d' % (app['suite'], placement, arms.index(arm), copy))

    written = {copy_path(placement, arm, round_index, visit): images[placement][arm]
               for round_index in rounds for visit in range(2)
               for placement in range(len(images)) for arm in arms}
    try:
        for path, image in written.items():
            write_copy(path, image)
        counter_file = str(work / 'counters.txt')
        for bench in app['benches']:
            block = 0
            for round_index in rounds:
                placements = list(range(len(images)))
                rng.shuffle(placements)
                for placement in placements:
                    order = block_order(rng, arms)
                    load = load_average()
                    shift = stack_shift(block)
                    env = child_env(shift)
                    block += 1
                    for position, arm in enumerate(order):
                        path = copy_path(placement, arm, round_index, position // len(arms))
                        wall, counters = run_once(plan, bench, str(path), counter_file, env)
                        if round_index >= 0:
                            out['runs'].append({
                                'suite': app['suite'], 'bench': bench['name'], 'round': round_index,
                                'placement': placement, 'arm': arm, 'position': position,
                                'executable': path.name, 'stack_shift': shift, 'wall_ns': wall,
                                'counters': counters, 'load': load})
            print('timed %s/%s' % (app['suite'], bench['name']), flush=True)
        for path, original in originals.items():
            if path.read_bytes() != original:
                raise RuntimeError(f'{path} changed during timing')
    finally:
        for path in written:
            path.unlink(missing_ok=True)


def main(argv):
    if len(argv) != 3:
        sys.exit(__doc__)
    plan = json.loads(Path(argv[1]).read_text())
    if plan.get('schema') != 2:
        sys.exit('unsupported plan schema')
    if plan['platform'] == 'linux' and plan.get('controller_cpu') is not None:
        os.sched_setaffinity(0, {plan['controller_cpu']})
    Path(plan['work']).mkdir(parents=True, exist_ok=True)
    rng = random.Random(plan['seed'])
    out = {'schema': 2, 'started_ns': time.time_ns(), 'load_before': load_average(),
           'runs': []}
    for app in plan['apps']:
        run_app(plan, app, rng, out)
    out['load_after'] = load_average()
    out['finished_ns'] = time.time_ns()
    temp = Path(argv[2] + '.tmp')
    temp.write_text(json.dumps(out) + '\n')
    temp.replace(argv[2])


if __name__ == '__main__':
    main(sys.argv)
