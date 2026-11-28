#!/usr/bin/env python3
"""Measure and check small -Os kernels with Clang and Keel."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import platform
import shutil
import statistics
import subprocess

SOURCE = Path(__file__).resolve().parent
KERNELS = (
    "parser_action", "copy_payload", "first_free", "update_page",
    "token_prefix", "find_entry", "count_status",
)
TARGETS = ("aarch64-apple-darwin", "aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu")
TEXT = {".text", "__text"}
CONSTANTS = ("__const", "__literal", ".rodata")


def run(*command):
    return subprocess.check_output(command, text=True, timeout=120)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def native_target():
    machine = platform.machine()
    if platform.system() == "Darwin" and machine == "arm64":
        return "aarch64-apple-darwin"
    if platform.system() == "Linux":
        return {"aarch64": TARGETS[1], "x86_64": TARGETS[2]}.get(machine)
    return None


def sizes(size_tool, obj):
    text = constants = 0
    for line in run(size_tool, "-A", obj).splitlines():
        fields = line.split()
        if len(fields) != 3:
            continue
        name, size, _ = fields
        if name in TEXT:
            text += int(size)
        elif name.startswith(CONSTANTS):
            constants += int(size)
    if text == 0:
        raise ValueError(f"{obj} has no executable text")
    return {"text": text, "text_and_constants": text + constants}


def time_native(clang, directory, objects, iterations, rounds):
    driver = directory / "driver.o"
    run(clang, "-O2", "-c", SOURCE / "driver.c", "-o", driver)
    executables = {}
    for label, paths in objects.items():
        exe = directory / label
        run(clang, driver, *paths, "-o", exe)
        run(exe)
        executables[label] = exe

    samples = {label: {kernel: [] for kernel in KERNELS} for label in objects}
    checksums = {}
    order = list(objects)
    for round_index in range(rounds):
        start = round_index % len(order)
        for label in order[start:] + order[:start]:
            rows = [line.split() for line in
                    run(executables[label], str(iterations)).splitlines()]
            if [row[0] for row in rows] != list(KERNELS):
                raise ValueError(f"{label} returned an unexpected timing workload")
            for kernel, ns, checksum in rows:
                if checksums.setdefault(kernel, checksum) != checksum:
                    raise ValueError(f"{label} disagrees on {kernel}'s checksum")
                samples[label][kernel].append(int(ns) / iterations)
    return {
        "iterations": iterations,
        "checksums": checksums,
        "ns_per_call": samples,
        "median_ns_per_call": {
            label: {kernel: statistics.median(values) for kernel, values in kernels.items()}
            for label, kernels in samples.items() if rounds
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--keel", type=Path, required=True)
    parser.add_argument("--baseline", type=Path, help="also compare an earlier Keel binary")
    parser.add_argument("--clang", default="clang")
    parser.add_argument("--size-tool", default="llvm-size")
    parser.add_argument("--target", choices=TARGETS, action="append")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=5, help="use 0 for native correctness only")
    parser.add_argument("--iterations", type=int, default=20000)
    parser.add_argument("--max-ratio", type=float, help="fail above this aggregate size ratio")
    parser.add_argument("--size-metric", choices=("text", "text_and_constants"), default="text",
                        help="section totals used by --max-ratio (default: text)")
    args = parser.parse_args()
    if args.rounds < 0 or args.iterations < 1:
        parser.error("rounds must be nonnegative and iterations must be positive")
    if args.max_ratio is not None and not (math.isfinite(args.max_ratio) and args.max_ratio > 0):
        parser.error("max ratio must be finite and positive")
    native = native_target()
    targets = args.target or [native or TARGETS[2]]
    args.out.mkdir(parents=True, exist_ok=True)
    clang = shutil.which(args.clang) or args.clang
    compilers = {
        "clang": [clang, "-Os", "-S"],
        "keel": [args.keel.resolve(), "cc", "--link-intent", "executable", "-Os"],
    }
    if args.baseline:
        compilers["baseline"] = [args.baseline.resolve(), *compilers["keel"][1:]]
    report = {
        "host": platform.platform(),
        "clang": run(clang, "--version").strip(),
        "size_tool": run(args.size_tool, "--version").strip(),
        "compilers": {label: list(map(str, command)) for label, command in compilers.items()},
        "keel_sha256": {label: digest(command[0]) for label, command in compilers.items()
                        if label != "clang"},
        "source_sha256": {name: digest(SOURCE / name) for name in
                          (*(kernel + ".c" for kernel in KERNELS),
                           "driver.c", "kernels.h", "run.py")},
        "targets": {},
    }
    exceeded = []
    for target in targets:
        directory = args.out / target
        directory.mkdir(exist_ok=True)
        objects = {label: [] for label in compilers}
        kernels = {}
        for kernel in KERNELS:
            preprocessed = directory / f"{kernel}.i"
            run(clang, f"--target={target}", "-Os", "-E", "-P", SOURCE / f"{kernel}.c",
                "-o", preprocessed)
            kernels[kernel] = {}
            for label, command in compilers.items():
                assembly = directory / f"{kernel}.{label}.s"
                obj = assembly.with_suffix(".o")
                run(*command, f"--target={target}", preprocessed, "-o", assembly)
                run(clang, f"--target={target}", "-c", assembly, "-o", obj)
                objects[label].append(obj)
                kernels[kernel][label] = sizes(args.size_tool, obj)
        totals = {
            label: {metric: sum(row[label][metric] for row in kernels.values())
                    for metric in ("text", "text_and_constants")}
            for label in compilers
        }
        ratios = {label: {metric: count / totals["clang"][metric]
                          for metric, count in row.items()} for label, row in totals.items()}
        row = {"kernels": kernels, "totals": totals, "ratios": ratios,
               "native": time_native(clang, directory, objects, args.iterations, args.rounds)
               if target == native else None}
        report["targets"][target] = row
        print(target, json.dumps(ratios))
        if args.max_ratio is not None and ratios["keel"][args.size_metric] > args.max_ratio:
            exceeded.append(target)
    (args.out / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if exceeded:
        raise SystemExit(f"aggregate {args.size_metric} exceeded {args.max_ratio}× Clang "
                         f"on {', '.join(exceeded)}")


if __name__ == "__main__":
    main()
