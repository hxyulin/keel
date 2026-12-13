import copy
import json
import unittest

import generate
import mnemonic_lookup
import op_constants


class GeneratorTests(unittest.TestCase):
    def test_mnemonic_groups_follow_catalogue_order(self):
        self.assertEqual(mnemonic_lookup.groups([
            {'mnemonic': 'mov'}, {'mnemonic': 'add'}, {'mnemonic': 'add'},
        ]), [('add', 0, 2), ('mov', 2, 1)])
        with self.assertRaisesRegex(ValueError, 'empty mnemonic'):
            mnemonic_lookup.groups([])
        with self.assertRaisesRegex(ValueError, 'u16 form indices'):
            mnemonic_lookup.groups([{'mnemonic': 'add'}] * 65536)

    def test_mnemonic_hash_has_one_verified_range_per_name(self):
        data = [row for row in self.data if generate.enabled(row)]
        entries = mnemonic_lookup.groups(data)
        displacements, slots = mnemonic_lookup.perfect_hash(entries)
        bits = len(displacements).bit_length() - 1
        targets = set()
        for name, start, count in entries:
            value = mnemonic_lookup.name_hash(name)
            displacement = displacements[value & (len(displacements) - 1)]
            target = ((displacement & 32767) if displacement & 32768 else
                      ((value >> 32) + displacement * ((value >> bits) | 1)) & (len(slots) - 1))
            self.assertNotIn(target, targets, name)
            targets.add(target)
            self.assertEqual(slots[target], (start, count), name)

    def test_opcode_groups_keep_operand_dependent_int_on_fallback(self):
        identities, _, _ = generate.extension_adapters(self.data, self.adapters['extensions'])
        data = self.data + json.loads((generate.ROOT / 'keel-extensions.json').read_text())
        mapping = mnemonic_lookup.opcode_groups(
            mnemonic_lookup.groups([row for row in data if generate.enabled(row)]),
            json.loads((generate.ROOT / 'api-identities.json').read_text()),
            json.loads((generate.ROOT / 'core-identities.json').read_text()),
            self.adapters, identities,
            json.loads((generate.ROOT / 'condition-codes.json').read_text()))
        self.assertNotIn('Opcode::Core(CoreOpcode::Int)', mapping)
        self.assertEqual(mapping['Opcode::Mov'], mapping['Opcode::Movabs'])

    def test_op_constants_skip_spellings_an_earlier_table_claims(self):
        rows = [(['movsd'], None, None), (['movsd'], 'movsd', 'Opcode::V2(V2Opcode::Movsd)'),
                (['fwait', 'wait'], 'fwait', 'Opcode::Fixed(FixedOpcode::Fwait)'),
                (['wait'], 'wait', 'Opcode::V3(V3Opcode::Wait)')]
        self.assertEqual(op_constants.constants(rows),
                         [('FWAIT', 'fwait', 'Opcode::Fixed(FixedOpcode::Fwait)')])
        with self.assertRaisesRegex(ValueError, 'no constant name'):
            op_constants.const_name('9bad')

    def test_fixed_width_names_reject_ambiguous_source_size(self):
        rows = [copy.deepcopy(next(r for r in self.adapters['fixed']
                                   if r['variant'] == 'Sysexitq'))]
        rows.append(dict(variant='ConflictingSysexit', mnemonic='other',
                         source_mnemonic='sysexit', size=64, wait=False))
        with self.assertRaisesRegex(ValueError, 'ambiguous fixed width'):
            generate.fixed_adapters(self.data, rows)

    @classmethod
    def setUpClass(cls):
        cls.data = json.loads((generate.ROOT / 'zydis.json').read_text())
        cls.adapters = json.loads((generate.ROOT / 'keel-adapters.json').read_text())
        cls.policy = json.loads((generate.ROOT / 'feature-policy.json').read_text())

    def test_unknown_filter_fails_closed(self):
        row = copy.deepcopy(next(r for r in self.data if r['mnemonic'] == 'lgdt'))
        row['filters']['new_constraint'] = '1'
        with self.assertRaises(ValueError):
            generate.generate([row])

    def test_unknown_operand_size_rule_fails_closed(self):
        row = copy.deepcopy(next(r for r in self.data if r['mnemonic'] == 'lgdt'))
        row['opsize_map'] = 'new_size_rule'
        with self.assertRaisesRegex(ValueError, 'unsupported operand-size rule'):
            generate.generate([row])

    def test_unknown_operand_enum_fields_fail_closed(self):
        row = copy.deepcopy(next(r for r in self.data if r['mnemonic'] == 'add' and r.get('operands')))
        for field, pattern in [('operand_type', 'unsupported operand kind'),
                               ('encoding', 'unsupported operand encoding'),
                               ('register', 'unsupported implicit register')]:
            bad = copy.deepcopy(row)
            bad['operands'][0][field] = 'unknown_value'
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, pattern):
                generate.generate([bad])

    def test_unclassified_feature_set_requires_policy(self):
        row = copy.deepcopy(next(r for r in self.data if r['mnemonic'] == 'aesenc'))
        row['meta_info']['isa_set'] = 'NEW_FEATURE'
        with self.assertRaisesRegex(ValueError, 'unclassified ISA'):
            generate.feature_adapters([row], [{'opcode': 'Opcode::Example',
                                               'source_mnemonic': 'aesenc'}], self.policy)

    def test_explicit_pextrw_form_retains_its_feature_requirement(self):
        text = generate.feature_adapters(self.data, self.adapters['feature_opcodes'], self.policy)
        self.assertIn('Opcode::V2(V2Opcode::PextrwSse4) => Features { sse41: true', text)
        self.assertNotIn('Opcode::Pextrw =>', text)

    def test_legacy_and_vex_api_adapters_cover_the_existing_inventory(self):
        v2 = generate.v2_adapters(self.data, self.adapters['v2'])
        v3 = generate.v3_adapters(self.data, self.adapters['v3'])
        self.assertEqual(v2.count('=> V2Spec'), 93)
        self.assertEqual(v3.count('V3Form { opcode:'), 1202)
        self.assertIn('isa: "AVX2GATHER"', v3)
        self.assertIn('vsib: 256', v3)
        self.assertIn('pub fn forms(opcode: Opcode)', v3)
        self.assertIn('pub const fn has_vsib(opcode: Opcode)', v3)
        self.assertIn('Opcode::V3(V3Opcode::Vgatherdps)', v3)

    def test_duplicate_public_spellings_are_rejected(self):
        with self.assertRaisesRegex(ValueError, 'duplicate'):
            generate.opcode_identities('Example', [dict(variant='A', mnemonic='a'),
                                                   dict(variant='B', mnemonic='b', aliases=['a'])])

    def test_extension_exposure_requires_source_forms_and_feature_policy(self):
        with self.assertRaisesRegex(ValueError, 'no imported forms'):
            generate.extension_adapters(self.data, ['nonexistent'])
        identities, features, vex = generate.extension_adapters(self.data, self.adapters['extensions'])
        self.assertEqual(len(identities), 42)
        self.assertEqual([i['mnemonic'] for i in identities if i['scalar_suffix']],
                         ['adcx', 'adox', 'rdfsbase', 'rdgsbase', 'wrfsbase', 'wrgsbase', 'rdrand', 'rdseed', 'pushp', 'popp'])
        non_scalar, _, _ = generate.extension_adapters(self.data, ['serialize', 'clwb', 'tpause'])
        self.assertFalse(any(i['scalar_suffix'] for i in non_scalar))
        source = generate.feature_adapters(self.data, features, self.policy)
        self.assertIn('ExtensionOpcode::Adcx) => Features { adx: true', source)
        self.assertIn('ExtensionOpcode::Prefetchw) => Features { prefetchw: true', source)
        source = generate.v3_adapters(self.data, vex)
        self.assertIn('isa: "AVX_PCLMULQDQ"', source)
        self.assertIn('isa: "VPCLMULQDQ"', source)

    def test_generated_identities_retain_legacy_aliases(self):
        for group, alias in [('v2', 'pcmpestriq'), ('v3', 'vpcmpestriq')]:
            source = generate.opcode_identities(group.upper() + 'Opcode', self.adapters['identities'][group])
            self.assertIn(f'"{alias}" => Self::', source)


if __name__ == '__main__':
    unittest.main()
