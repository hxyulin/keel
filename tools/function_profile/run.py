#!/usr/bin/env python3
"""Build a standalone Rust microbenchmark and optionally model its AArch64 trace."""

import argparse
from bisect import bisect_right
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
from zipfile import BadZipFile, ZipFile

if __package__:
    from . import hardware
else:
    import hardware

HERE = Path(__file__).resolve().parent


def build(args):
    if not re.fullmatch(r"(?:[a-zA-Z_]\w*::)*[a-zA-Z_]\w*", args.function):
        raise ValueError("expected a Rust path, use --focus for a compiled symbol")
    cargo = str(Path(args.cargo).resolve()) if "/" in args.cargo else args.cargo
    driver = args.flux or cargo
    if "/" in driver:
        driver = str(Path(driver).resolve())
    manifest = """[package]
name = "keel_probe"
version = "0.0.0"
edition = "2024"
[workspace]
[profile.release]
panic = "abort"
strip = false
[dependencies]
""" + "\n".join(args.dep) + "\n"
    harness = (HERE / "harness.rs").read_text().replace("__profile_target", args.function)
    source = args.fixture.read_text() + "\n" + harness
    key = hashlib.sha256((source + manifest + driver).encode()).hexdigest()[:16]
    project = HERE.parents[1] / "target" / "function-profile" / key
    (project / "src").mkdir(exist_ok=True, parents=True)
    for file, text in (("Cargo.toml", manifest), ("src/main.rs", source)):
        path = project / file
        if not path.exists() or path.read_text() != text:
            path.write_text(text)
    if args.flux and not (project / "Cargo.lock").exists():
        subprocess.run([cargo, "generate-lockfile", "--offline"], cwd=project, check=True,
                       stdout=sys.stderr)
    subprocess.run([driver, "build", "--release", "--offline"], cwd=project, check=True,
                   stdout=sys.stderr)
    return project / "target" / ("flux" if args.flux else "") / "release" / "keel_probe"


def symbols(binary):
    output = subprocess.check_output(["nm", "-n", binary], text=True)
    rows = [(int(addr, 16), name) for addr, name in
            re.findall(r"^([0-9a-fA-F]+) [tT] (\S+)$", output, re.M)]
    if not rows:
        raise ValueError("no text symbols in benchmark")
    names = [raw.removeprefix("_") for _, raw in rows]
    if shutil.which("rustfilt"):
        names = subprocess.check_output(["rustfilt"], input="\n".join(names) + "\n",
                                        text=True).splitlines()
    return [(addr, raw, re.sub(r"::h[a-z0-9]{16,26}$", "", name))
            for (addr, raw), name in zip(rows, names, strict=True)]


def resolve(rows, query):
    matches = [(addr, raw) for addr, raw, name in rows
               if query in (raw, raw.removeprefix("_"), name)]
    if not matches:
        for addr, raw, name in rows:
            # rustfilt retains the type arguments on rustc monomorphizations.
            path, sep, types = name.rpartition("::<")
            if sep and types.endswith(">") and types.count(">") == types.count("<") + 1:
                name = path
            if name == query or name.endswith("::" + query):
                matches.append((addr, raw))
    if not matches:
        raise ValueError(f"symbol {query!r} not found (inlined or stripped? inspect nm or install rustfilt)")
    if len({addr for addr, _ in matches}) != 1:
        choices = "\n".join(f"  {name}\n    {raw}" for addr, raw, name in rows
                            if (addr, raw) in matches[:5])
        raise ValueError(f"ambiguous symbol {query!r}, use a full name or mangled symbol\n{choices}")
    start = matches[0][0]
    end = next((addr for addr, _, _ in rows if addr > start), 1 << 64)
    return start, end


DEFAULTS = dict(cache_bytes=131072, line=128, ways=8, page=16384, tlb_entries=128, counters=4096)


def settings(args, base=DEFAULTS):
    params = {key: getattr(args, key) or base[key] for key in DEFAULTS}
    if any(type(v) is not int or v <= 0 for v in params.values()):
        raise ValueError("invalid model geometry")
    if params["cache_bytes"] % (params["line"] * params["ways"]):
        raise ValueError("--cache-bytes must be a multiple of --line times --ways")
    for key in ("history_bits", "fill_window"):
        value = getattr(args, key)
        params[key] = base.get(key, 0) if value is None else value
    return params


def record(path, report, args):
    binary = Path(report["binary"])
    rows = symbols(binary)
    if args.focus:
        resolve(rows, args.focus)
    config = dict(main=resolve(rows, "_main")[0], entry=resolve(rows, "_keel_profile_call")[0],
                  result=str(path))
    subprocess.run(["uv", "run", "--no-project", "--python", "3.12", "--with",
                    "pyqbdi==0.12.1", "python", "-m", "pyqbdipreload",
                    HERE / "capture.py", binary, "0"],
                   env=dict(os.environ, KEEL_PROFILE=json.dumps(config)), check=True)
    if args.calibrate:
        report["hardware"] = hardware.measure(binary, report["native"]["median_ns"], path.parent)
    meta = dict(version=1, report=report, symbols=rows, settings=settings(args), focus=args.focus)
    with ZipFile(path, "a") as archive:
        archive.writestr("metadata.json", json.dumps(meta))


def replay(path, args):
    with ZipFile(path) as archive:
        meta = json.loads(archive.read("metadata.json"))
        if meta.get("version") != 1:
            raise ValueError("unsupported profile trace version")
        report = meta["report"]
        rows = meta["symbols"]
        addresses = [row[0] for row in rows]
        params = settings(args, meta["settings"])
        focus = args.focus if args.focus is not None else meta["focus"]
        model = dict(cache=[params[k] for k in ("cache_bytes", "line", "ways")],
                     page=params["page"], tlb_entries=params["tlb_entries"],
                     counters=params["counters"], history_bits=params["history_bits"],
                     fill_window=params["fill_window"], focus=resolve(rows, focus) if focus else None)
        assembly = json.loads(archive.read("assembly.json"))
    grid = set()
    if "hardware" in report and not focus:
        grid = {(count, bits) for count in (4096, 65536) for bits in (0, 8, 16, 24, 32)}
        grid.add((model["counters"], model["history_bits"]))
    candidates = sorted(grid)
    config = json.dumps(dict(model, candidates=candidates))
    command = [args.cargo, "run", "--quiet", "--release", "--locked",
               "--manifest-path", HERE / "Cargo.toml", "--", path, config]
    result = subprocess.run(command, text=True, capture_output=True)
    if result.returncode:
        raise ValueError(result.stderr.strip() or f"replay exited with {result.returncode}")
    replayed = json.loads(result.stdout)
    rounds = replayed["rounds"]
    if focus and not any(data["total"] for row in rounds for data in row.values()):
        raise ValueError("selected symbol had no traced memory or conditional branch events")
    for row in rounds:
        for data in row.values():
            top = []
            for pc, misses in data["top"]:
                addr, _, name = rows[bisect_right(addresses, pc) - 1]
                top.append(dict(pc=hex(pc), site=f"{name}+{pc - addr:#x}",
                                asm=assembly[str(pc)], misses=misses))
            data["top"] = top
            total = data["total"]
            data["hit_percent"] = round(100 * (1 - data["misses"] / total), 3) if total else None
    report["simulation"] = dict(model=model, symbol=focus, cold=rounds[0], repeat=rounds[1])
    if "hardware" in report and not focus:
        report["calibration"] = hardware.compare(report["hardware"], rounds[1])
        if "l1d" in report["calibration"] and rounds[1]["l1d"]["fills"]:
            observed = report["calibration"]["l1d"]["observed"]
            windows = dict(replayed["windows"])
            windows[model["fill_window"]] = rounds[1]["l1d"]["misses"]
            sweep = [dict(fill_window=w, predicted=n) for w, n in sorted(windows.items())]
            best = min(sweep, key=lambda item: abs(item["predicted"] - observed))
            report["l1d_fit"] = dict(**best, sweep=sweep)
        if rounds[1]["branch"]["total"] and "branch" in report["calibration"]:
            observed = report["calibration"]["branch"]["observed"]
            sweep = [dict(counters=n, history_bits=bits, predicted=misses)
                     for (n, bits), misses in zip(candidates, replayed["branches"], strict=True)]
            best = min(sweep, key=lambda item: abs(item["predicted"] - observed))
            report["branch_fit"] = dict(**best, sweep=sweep)
    return report


def profile(args):
    settings(args)
    tracing = args.trace or args.focus or args.save_trace or args.calibrate
    if tracing and (platform.system(), platform.machine()) != ("Darwin", "arm64"):
        raise ValueError("tracing requires Apple Silicon macOS")
    binary = build(args)
    samples = subprocess.check_output([binary, str(args.iterations)], text=True).splitlines()
    if len(samples) != 9:
        raise ValueError("expected nine timing samples, keep fixture stdout empty")
    times = [int(sample) / args.iterations for sample in samples]
    report = dict(function=args.function, binary=str(binary), iterations=args.iterations,
                  native=dict(median_ns=statistics.median(times), samples_ns=times))
    if not tracing:
        return report
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "events.zip"
        record(path, report, args)
        report = replay(path, args)
        if args.save_trace:
            with path.open("rb") as source, args.save_trace.open("xb") as dest:
                shutil.copyfileobj(source, dest)
        return report


def summarize(report):
    print(report["binary"])
    print(f'{report["function"]}  {report["native"]["median_ns"]:.2f} ns/call '
          f'(median of 9 batches of {report["iterations"]})')
    sim = report.get("simulation")
    if not sim:
        return
    model = sim["model"]
    size, line, ways = model["cache"]
    print(f'\nSimulated for {sim["symbol"] or "the full call"}')
    print(f'L1D {size} B, {line} B lines, {ways} ways   '
          f'DTLB {model["tlb_entries"]} × {model["page"]} B   '
          f'Branches {model["counters"]} counters, {model["history_bits"]} history bits')
    print(f'L1D fill window {model["fill_window"]} subsequent memory accesses')
    print("Call     Model      Events   Misses      Hit    Top miss sites")
    for phase in ("cold", "repeat"):
        for name in ("l1d", "dtlb", "branch"):
            event = sim[phase][name]
            rate = event["hit_percent"]
            hit = f"{rate:.2f}%" if rate is not None else "n/a"
            print(f'{phase:8} {name:7} {event["total"]:9} {event["misses"]:8} {hit:>8}')
            if name == "l1d":
                print(f'    {event["fills"]} line requests, {event["merged"]} accesses while pending')
            for item in event["top"][:2]:
                print(f'    {item["misses"]:8}  {item["asm"]:<30}  {item["site"]}')

    if "calibration" in report:
        print(f'\n{report["hardware"]["cpu"]}  Events per call, native process vs. repeat simulation')
        print("Event                               Native    Predicted    Error")
        for kind, label in (("l1d", "Speculative L1D load/store misses"),
                            ("dtlb", "Speculative DTLB fills"),
                            ("branch", "Conditional branch mispredictions")):
            row = report["calibration"][kind]
            print(f'{label:34} {row["observed"]:8.3f} {row["predicted"]:10} {row["error"]:+9.3f}')
        if fit := report.get("l1d_fit"):
            print(f'Closest fit on this trace: --fill-window {fit["fill_window"]} '
                  f'({fit["predicted"]} L1D misses)')
        if fit := report.get("branch_fit"):
            print(f'Closest fit on this trace: --counters {fit["counters"]} --history-bits {fit["history_bits"]} '
                  f'({fit["predicted"]} conditional branch misses)')


def positive(text):
    value = int(text)
    if value < 1:
        raise argparse.ArgumentTypeError("expected a positive integer")
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("function", nargs="?", help="Rust path of a function taking &Input and returning Output")
    parser.add_argument("fixture", nargs="?", type=Path, help="Rust source defining Input, Output, fixture() and check(&Output)")
    parser.add_argument("--dep", action="append", default=[], help="Cargo dependency line (repeatable)")
    parser.add_argument("--cargo", help="Cargo command")
    parser.add_argument("--flux", help="build with Flux instead of Cargo")
    parser.add_argument("--json", action="store_true", help="include all samples and the top five sites")
    parser.add_argument("--iterations", type=positive, help="calls per native sample (default 1000)")
    parser.add_argument("--trace", action="store_true", help="also simulate two checked calls")
    parser.add_argument("--save-trace", type=Path, help="record both calls for offline replay")
    parser.add_argument("--replay", type=Path, help="simulate a saved trace without running the fixture")
    parser.add_argument("--calibrate", action="store_true", help="compare with Instruments CPU counters")
    parser.add_argument("--fill-window", type=int,
                        help="subsequent memory accesses before a line becomes available (0 to 512)")
    parser.add_argument("--history-bits", type=int, help="global branch history length, 0 to 64 (default 0)")
    scope = parser.add_mutually_exclusive_group()
    scope.add_argument("--focus", help="trace a mangled or demangled symbol within the call")
    scope.add_argument("--full-call", action="store_const", const="", dest="focus",
                       help="remove a saved focus on replay")
    for key, default in DEFAULTS.items():
        parser.add_argument("--" + key.replace("_", "-"), type=positive, help=f"default {default}")
    args = parser.parse_args()
    if args.fill_window is not None and not 0 <= args.fill_window <= 512:
        parser.error("--fill-window must be between 0 and 512")
    if args.history_bits is not None and not 0 <= args.history_bits <= 64:
        parser.error("--history-bits must be between 0 and 64")
    if args.replay:
        if (args.function or args.fixture or args.save_trace or args.calibrate or args.flux
                or args.dep or args.trace or args.iterations):
            parser.error("--replay accepts only model and reporting options")
    elif not args.function or not args.fixture:
        parser.error("provide a function and fixture, or --replay TRACE")
    if args.calibrate and args.focus:
        parser.error("hardware counters cover the full process, use --focus during replay")
    if args.save_trace and args.save_trace.exists():
        parser.error(f"trace already exists: {args.save_trace}")
    args.cargo = args.cargo or "cargo"
    args.iterations = args.iterations or 1000
    try:
        report = replay(args.replay, args) if args.replay else profile(args)
        if args.json:
            print(json.dumps(report, indent=2))
        else:
            if args.replay:
                print("Replayed trace. Native measurements are from the recorded run.")
            summarize(report)
    except (OSError, ValueError, KeyError, BadZipFile, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
