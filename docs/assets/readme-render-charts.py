#!/usr/bin/env python3
"""Render the README results table and runtime chart from readme-benchmarks.json.

  python3 docs/assets/readme-render-charts.py                    # write outputs
  python3 docs/assets/readme-render-charts.py --check --verify-evidence

The table replaces the README block between the results markers. The chart is
docs/assets/readme-runtime.svg. --check fails if either is out of date.
--verify-evidence checks the evidence file hashes and that every value matches
its JSON pointer. Standard library only.
"""
import argparse
import hashlib
import html
import json
import math
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
README = ROOT / 'README.md'
BEGIN, END = '<!-- results:begin -->', '<!-- results:end -->'

STYLE = """<style>
svg{--surface:#fff;--ink:#191919;--ink-2:#666;--grid:#e7e7e7;--axis:#c2c2c2;--keel:#257de0}
@media (prefers-color-scheme:dark){svg{--surface:#191919;--ink:#efefef;--ink-2:#9c9c9c;--grid:#303030;--axis:#474747;--keel:#338ced}}
text{font-family:system-ui,-apple-system,'Segoe UI',sans-serif;fill:var(--ink)}
.muted{fill:var(--ink-2)}
.num{font-variant-numeric:tabular-nums}
</style>"""


def cell_values(cell):
    return [cell] if 'value' in cell else [cell['keel'], cell['other']]


def fmt_ms(ms):
    return f'{ms:.2f} ms' if ms < 10 else f'{ms:.1f} ms'


def fmt_cell(row, cell):
    if cell is None:
        return '—'
    if row['kind'] == 'ratio':
        return f'**{cell["value"]:.2f}×**'
    keel, other = cell['keel']['value'], cell['other']['value']
    return f'**{fmt_ms(keel)}** vs {fmt_ms(other)}'


def render_table(data):
    hosts = data['hosts']
    lines = ['| | ' + ' | '.join(h['label'] for h in hosts) + ' |',
             '| --- |' + ' ---: |' * len(hosts)]
    for row in data['table']:
        cells = [fmt_cell(row, row['cells'].get(h['id'])) for h in hosts]
        lines.append(f'| {row["label"]} | ' + ' | '.join(cells) + ' |')
    return '\n'.join(lines)


def geomean(values):
    return math.exp(sum(math.log(v) for v in values) / len(values))


def render_runtime(data):
    esc = html.escape
    chart, hosts = data['runtime'], data['hosts']
    hosts_ids = [h['id'] for h in hosts]
    overall = {h: geomean([a['values'][h]['value'] for a in chart['apps']]) for h in hosts_ids}
    # The last row is the overall geometric mean, set apart by a hairline.
    apps = chart['apps'] + [{'label': 'Overall', 'values': {h: {'value': overall[h]} for h in hosts_ids}}]
    width, pad, label_w, gap = 720, 24, 92, 28
    row_h, top = 30, 112
    panel_w = (width - 2 * pad - label_w - gap) / len(hosts)
    values = [app['values'][h['id']]['value'] for app in apps for h in hosts]
    lo = math.floor(min(1, *values) * 10 - 0.5) / 10
    hi = math.ceil(max(1, *values) * 10 + 0.5) / 10
    base = top + row_h * len(apps) + 8
    height = base + 34

    def row_y(i):
        return top + i * row_h + row_h / 2 + (8 if i == len(apps) - 1 else 0)

    def x_at(panel, value):
        x0 = pad + label_w + panel * (panel_w + gap)
        return x0 + 10 + (panel_w - 20) * (value - lo) / (hi - lo)

    desc = '. '.join(
        f'{h["label"]}: ' + ', '.join(f'{a["label"]} {a["values"][h["id"]]["value"]:.2f}×' for a in apps[:-1])
        + f'; overall geometric mean {overall[h["id"]]:.2f}×' for h in hosts)
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
           f'viewBox="0 0 {width} {height}" role="img" aria-labelledby="runtime-t runtime-d">',
           STYLE,
           f'<title id="runtime-t">{esc(chart["title"])}</title>',
           f'<desc id="runtime-d">{esc(desc)}.</desc>',
           f'<rect width="{width}" height="{height}" fill="var(--surface)"/>',
           f'<text x="{pad}" y="34" font-size="18" font-weight="650">{esc(chart["title"])}</text>',
           f'<text class="muted" x="{pad}" y="56" font-size="13">{esc(chart["subtitle"])}</text>']
    for i, app in enumerate(apps):
        weight = ' font-weight="600"' if i == len(apps) - 1 else ''
        out.append(f'<text x="{pad}" y="{row_y(i) + 5:g}" font-size="14"{weight}>{esc(app["label"])}</text>')
    sep = top + row_h * (len(apps) - 1) + 4
    out.append(f'<path d="M{pad} {sep}H{width - pad}" stroke="var(--axis)"/>')
    for p, host in enumerate(hosts):
        x0 = pad + label_w + p * (panel_w + gap)
        out.append(f'<text x="{x0:.1f}" y="88" font-size="14" font-weight="600">{esc(host["label"])}</text>')
        for k in range(round((hi - lo) * 10) + 1):
            v = lo + k / 10
            x = x_at(p, v)
            out.append(f'<path d="M{x:.1f} {top}V{base}" stroke="var(--grid)"/>')
            out.append(f'<text class="muted num" x="{x:.1f}" y="{base + 18}" font-size="11" '
                       f'text-anchor="middle">{v:.1f}×</text>')
        ref = x_at(p, 1)
        out.append(f'<path d="M{ref:.1f} {top - 6}V{base}" stroke="var(--axis)" stroke-width="1.5"/>')
        out.append(f'<text class="muted" x="{ref:.1f}" y="{top - 10}" font-size="11" '
                   f'text-anchor="middle">{esc(chart["reference"])}</text>')
        for i, app in enumerate(apps):
            v = app['values'][host['id']]['value']
            y = row_y(i)
            x = x_at(p, v)
            right = v >= 1
            weight = ' font-weight="600"' if i == len(apps) - 1 else ''
            out.append(f'<path d="M{ref:.1f} {y:g}H{x:.1f}" stroke="var(--keel)" stroke-width="2"/>')
            out.append(f'<circle cx="{x:.1f}" cy="{y:g}" r="4.5" fill="var(--keel)" stroke="var(--surface)" '
                       f'stroke-width="2"><title>{esc(app["label"])}, {esc(host["label"])}: {v:.2f}×</title></circle>')
            out.append(f'<text class="num" x="{x + (9 if right else -9):.1f}" y="{y + 4:g}" font-size="12" '
                       f'text-anchor="{"start" if right else "end"}"{weight}>{v:.2f}×</text>')
    out.append('</svg>\n')
    return '\n'.join(out)


def all_cells(data):
    for app in data['runtime']['apps']:
        yield app['label'], list(app['values'].values())
    for row in data['table']:
        for cell in row['cells'].values():
            yield row['label'], cell_values(cell)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true')
    parser.add_argument('--verify-evidence', action='store_true')
    args = parser.parse_args()
    data = json.loads((HERE / 'readme-benchmarks.json').read_text())
    if args.verify_evidence:
        evidence = {}
        for key, source in data['sources'].items():
            raw = (ROOT / source['path']).read_bytes()
            assert hashlib.sha256(raw).hexdigest() == source['sha256'], source['path']
            evidence[key] = json.loads(raw)
        for label, cells in all_cells(data):
            for cell in cells:
                value = evidence[cell['source']]
                for part in cell['pointer']:
                    value = value[part]
                assert value == cell['value'], label

    svg_path = HERE / 'readme-runtime.svg'
    svg = render_runtime(data)
    readme = README.read_text()
    head, rest = readme.split(BEGIN, 1)
    _, tail = rest.split(END, 1)
    table = f'{BEGIN}\n{render_table(data)}\n{END}'
    if args.check:
        assert svg_path.read_text() == svg, f'Outdated chart: {svg_path}'
        assert f'{BEGIN}{rest.split(END, 1)[0]}{END}' == table, 'Outdated README results table'
    else:
        svg_path.write_text(svg)
        README.write_text(head + table + tail)
    print('README results are up to date' + (' and match the evidence' if args.verify_evidence else ''))


if __name__ == '__main__':
    main()
