"""Compare whole-call repeat predictions to Apple Instruments CPU Counters."""

from collections import Counter
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import xml.etree.ElementTree as ET

# Use separate launches so Instruments need not multiplex the counters.
MODES = {
    "l1d": ("metrics", "l1d_metrics", "L1D Cache Metrics",
            ("l1d_miss_ld_spec", "l1d_miss_st_spec")),
    "dtlb": ("metrics", "data_address_translation_metrics", "Data Address Translation Metrics",
             ("l1d_tlb_fill_spec",)),
    "branch": ("bottleneck", "discarded_sampling", "Discarded Sampling",
               ("discarded_cond_branch",)),
}


def counters(xml, events, elapsed_ns):
    try:
        root = ET.fromstring(xml)
    except ET.ParseError as error:
        raise ValueError(f"invalid Instruments export: {error}") from error
    refs = {elem.get("id"): elem for elem in root.iter() if "id" in elem.attrib}

    def deref(elem):
        return refs[elem.attrib["ref"]] if "ref" in elem.attrib else elem

    totals = Counter()
    durations = Counter()
    cores = Counter()
    threads = set()
    for node in root.findall("node"):
        columns = [col.findtext("mnemonic") for col in node.findall("schema/col")]
        for row in node.findall("row"):
            fields = dict(zip(columns, row, strict=True))
            name = deref(fields["pmi-event"]).text
            if name not in events:
                continue
            thread = deref(fields["thread"])
            if not thread.get("fmt", "").startswith("Main Thread "):
                continue
            threads.add(thread.get("id"))
            duration = int(deref(fields["duration"]).text)
            value = float(deref(fields["metric-value"]).text)
            if not math.isfinite(value) or value < 0 or duration <= 0:
                raise ValueError(f"invalid counter interval for {name}")
            totals[name] += value
            durations[name] += duration
            if name == events[0]:
                cores[deref(fields["core"]).get("fmt")] += duration
    if len(threads) != 1 or any(event not in totals for event in events):
        raise ValueError(f"expected one main thread with counters {events}")
    if len(set(durations.values())) != 1 or durations[events[0]] < 0.9 * elapsed_ns:
        raise ValueError(f"incomplete counter coverage for {events}")
    return dict(counts=dict(totals), core_ns=dict(cores), batch_ns=elapsed_ns)


def measure(binary, median_ns, folder):
    env = os.environ.copy()
    xcode = Path("/Applications/Xcode.app/Contents/Developer")
    if xcode.exists():
        env.setdefault("DEVELOPER_DIR", str(xcode))

    def xctrace(*args):
        try:
            return subprocess.check_output(["xcrun", "xctrace", *args], env=env)
        except subprocess.CalledProcessError as error:
            if error.output:
                print(error.output.decode(errors="replace")[-1000:], file=sys.stderr)
            raise

    options = json.loads(xctrace("record", "--template", "CPU Counters", "--show-recording-options"))
    # Target about half a second per process, keeping startup small relative to the loop.
    iterations = max(1, math.ceil(500_000_000 / (9 * max(median_ns, 1))))
    result = {}
    for kind, (analysis, mode, title, events) in MODES.items():
        print(f"Recording {title}...", file=sys.stderr)
        options["CPU Counters"].update(
            selectedCountingMode=dict(analysisMode=analysis, countingMode=mode),
            selectedCountingModeDisplayName=title, countingLevel="EL0")
        settings = folder / "options.json"
        settings.write_text(json.dumps(options))
        trace = folder / f"{kind}.trace"
        stdout = folder / f"{kind}.out"
        xctrace("record", "--template", "CPU Counters", "--recording-options", settings,
                "--output", trace, "--time-limit", "30s", "--target-stdout", stdout,
                "--launch", "--", binary, str(iterations))
        batches = [int(line) for line in stdout.read_text().splitlines()]
        if len(batches) != 9 or min(batches) <= 0:
            raise ValueError(f"incomplete native benchmark for {title}")
        xml = xctrace("export", "--input", trace, "--xpath",
                      '/trace-toc/run/data/table[@schema="MetricTable"]')
        result[kind] = counters(xml, events, sum(batches))
    cpu = subprocess.check_output(["sysctl", "-n", "machdep.cpu.brand_string"], text=True).strip()
    return dict(cpu=cpu, calls=iterations * 9 + 2, recordings=result)


def compare(hardware, repeat):
    comparison = {}
    for kind, recording in hardware["recordings"].items():
        observed = sum(recording["counts"].values()) / hardware["calls"]
        predicted = repeat[kind]["misses"]
        comparison[kind] = dict(observed=observed, predicted=predicted, error=predicted - observed)
    return comparison
