import copy
import json
import re
import unittest
from pathlib import Path

import intrinsic_registry
import query_bindings
import system_intrinsics

ROOT = Path(__file__).resolve().parent


class IntrinsicRegistryTests(unittest.TestCase):
    def setUp(self):
        self.schema = json.loads((ROOT / 'intrinsic-registry.json').read_text())
        self.families = {family: json.loads((ROOT / file).read_text())['intrinsics']
                         for family, file in intrinsic_registry.FAMILIES.items()}

    def test_ids_and_inventory_match_independent_frozen_fixture(self):
        rows = intrinsic_registry.validate(self.schema)
        fixture = ROOT.parents[1] / 'crates/keel-ir/tests/fixtures/intrinsic-inventory.txt'
        expected = [line.split('|') for line in fixture.read_text().splitlines()
                    if not line.startswith('#')]
        self.assertEqual([r['variant'] for r in rows[:len(expected)]], [r[0] for r in expected])
        self.assertEqual(len(rows), len(expected))
        self.assertEqual([r['variant'] for r in sorted(rows, key=lambda r: r['inventory'])[:len(expected)]],
                         [r[1] for r in expected])
        source = intrinsic_registry.generate(self.schema, self.families)
        self.assertIn(f'ALL: [Intrinsic; {len(expected)}]', source)
        self.assertIn('X86Lgdt = 774,', source)
        self.assertIn('X86Swapgs = 818,', source)
        self.assertIn('X86CpuXcr0 = 821,', source)
        self.assertEqual(len(re.findall(r'^    [A-Z][A-Za-z0-9]* = [0-9]+,$', source, re.M)), len(expected))

    def test_x86_pattern_matches_frozen_inventory_and_excludes_portable_entries(self):
        source = intrinsic_registry.generate(self.schema, self.families)
        pattern = source.split('macro_rules! x86_intrinsics {', 1)[1].split('\n}\n', 1)[0]
        arms = dict(re.findall(r'^    \((\w*)\) => \{\n(.*?)^    \};$', pattern, re.M | re.S))
        combined = re.findall(r'\$crate::x86_intrinsics!\((\w+)\)', arms.pop(''))
        self.assertCountEqual(combined, arms.keys())
        assigned = {}
        for row in self.schema['intrinsics']:
            if 'family' in row:
                assigned.setdefault(row['family'], []).append(row['variant'])
        actual = {family: re.findall(r'\$crate::Intrinsic::(\w+)', arm)
                  for family, arm in arms.items()}
        self.assertEqual(actual, assigned)
        fixture = ROOT.parents[1] / 'crates/keel-ir/tests/fixtures/intrinsic-inventory.txt'
        expected = [line.split('|')[0] for line in fixture.read_text().splitlines()
                    if not line.startswith('#') and line.startswith('X86')]
        self.assertCountEqual([variant for family in combined for variant in actual[family]], expected)

    def test_invalid_global_ids_and_inventory_fail(self):
        for field, values in [('id', [-1, 1, True, '0']),
                              ('inventory', [-1, len(self.schema['intrinsics']), True, '0', self.schema['intrinsics'][1]['inventory']])]:
            for value in values:
                schema = copy.deepcopy(self.schema)
                schema['intrinsics'][0][field] = value
                with self.subTest(field=field, value=value), self.assertRaises(ValueError):
                    intrinsic_registry.generate(schema, self.families)

    def test_invalid_registry_shapes_and_variants_fail(self):
        for change in [lambda r: r.update(extra=0), lambda r: r.pop('id'),
                       lambda r: r.update(variant='bad-name'), lambda r: r.update(variant=[]),
                       lambda r: r.update(variant=self.schema['intrinsics'][1]['variant']),
                       lambda r: r.update(metadata='missing'), lambda r: r.update(doc='')]:
            schema = copy.deepcopy(self.schema)
            change(schema['intrinsics'][0])
            with self.assertRaises(ValueError):
                intrinsic_registry.generate(schema, self.families)
        for schema in [{}, {'intrinsics': []}, dict(self.schema, first_id=0)]:
            with self.assertRaises(ValueError):
                intrinsic_registry.generate(schema, self.families)

    def test_family_membership_and_ids_are_checked_in_both_directions(self):
        for change in [lambda fs: fs['x86_system'].pop(),
                       lambda fs: fs['x86_system'][0].update(id=0),
                       lambda fs: fs['x86_system'][0].update(id=True),
                       lambda fs: fs['x86_system'].append(dict(fs['x86_system'][0], variant='X86Missing')),
                       lambda fs: fs['x86_query'].append(fs['x86_system'][0]),
                       lambda fs: fs['x86_query'][0].update(name=fs['x86_system'][0]['name']),
                       lambda fs: fs.pop('x86_query')]:
            families = copy.deepcopy(self.families)
            change(families)
            with self.assertRaises(ValueError):
                intrinsic_registry.generate(self.schema, families)
        schema = copy.deepcopy(self.schema)
        schema['intrinsics'][774]['metadata'] = 'x86_query'
        with self.assertRaisesRegex(ValueError, 'owner'):
            intrinsic_registry.generate(schema, self.families)
        schema['intrinsics'][774].update(metadata='handwritten', effects='Barrier')
        with self.assertRaisesRegex(ValueError, 'membership'):
            intrinsic_registry.generate(schema, self.families)

    def test_family_docs_have_one_owner(self):
        schema = copy.deepcopy(self.schema)
        schema['intrinsics'][774]['doc'] = 'Duplicated contract'
        with self.assertRaisesRegex(ValueError, 'documentation'):
            intrinsic_registry.generate(schema, self.families)
        source = intrinsic_registry.generate(self.schema, self.families)
        self.assertIn(json.dumps(self.families['x86_system'][0]['doc']), source)
        for row in self.schema['intrinsics']:
            if 'doc' in row:
                self.assertIn(json.dumps(row['doc']), source)

    def test_interleaved_families_do_not_require_a_contiguous_tail(self):
        schema, families = copy.deepcopy(self.schema), copy.deepcopy(self.families)
        start = len(schema['intrinsics'])
        for offset, family, template in [(0, 'handwritten', None),
                                          (1, 'x86_system', self.families['x86_system'][-1]),
                                          (2, 'x86_query', self.families['x86_query'][-1]),
                                          (3, 'x86_system', self.families['x86_system'][-1])]:
            id_ = start + offset
            variant = f'X86Example{id_}'
            row = dict(id=id_, variant=variant, inventory=id_, metadata=family, trap=True, inline=False,
                       family=intrinsic_registry.owned_family(family, template) if template else 'example')
            if not template:
                row['effects'] = 'Barrier'
            schema['intrinsics'].append(row)
            if template:
                families[family].append(dict(template, id=id_, variant=variant, name=f'x86_example{id_}'))
        system_intrinsics.validate({'intrinsics': families['x86_system']})
        query_bindings.validate({'intrinsics': families['x86_query']}, ROOT)
        source = intrinsic_registry.generate(schema, families)
        self.assertIn(f'ALL: [Intrinsic; {start + 4}]', source)
        for id_ in range(start, start + 4):
            self.assertIn(f'X86Example{id_} = {id_},', source)
        self.assertIn(f'Self::X86Example{start + 3} => IntrinsicInfo',
                      system_intrinsics.generate({'intrinsics': families['x86_system']}))

        self.assertIn('Example,', source)

    def test_fact_table_follows_registry_and_owner_metadata(self):
        source = intrinsic_registry.generate(self.schema, self.families)
        table = source.split('static FACTS:', 1)[1]
        self.assertEqual(len(re.findall(r'^    f\(', table, re.M)), len(self.schema['intrinsics']))
        self.assertIn('f(M::None, false, true, Some(F::SignBlend)), // X86Sse41Blendvps128', table)
        self.assertIn('f(M::Barrier, true, false, Some(F::System)), // X86Lgdt', table)
        self.assertIn('f(M::ReadWrite, true, true, None), // Memcpy', table)

    def test_invalid_facts_fail(self):
        lgdt, memcpy = 774, next(i for i, r in enumerate(self.schema['intrinsics']) if r['variant'] == 'Memcpy')
        for index, change, message in [
                (0, lambda r: r.pop('trap'), 'fields'),
                (0, lambda r: r.update(inline=1), 'booleans'),
                (0, lambda r: r.pop('family'), 'family'),
                (0, lambda r: r.update(family='Bad-Name'), 'family'),
                (memcpy, lambda r: r.update(family='example'), 'family'),
                (0, lambda r: r.pop('effects'), 'effects'),
                (0, lambda r: r.update(effects='Relaxed'), 'effects'),
                (lgdt, lambda r: r.update(effects='Barrier'), 'effects'),
                (lgdt, lambda r: r.update(family='port_io'), 'lowering family')]:
            schema = copy.deepcopy(self.schema)
            change(schema['intrinsics'][index])
            with self.subTest(index=index, message=message), self.assertRaisesRegex(ValueError, message):
                intrinsic_registry.generate(schema, self.families)


if __name__ == '__main__':
    unittest.main()
