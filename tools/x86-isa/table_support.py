"""Shared Rust representations for the legacy/VEX and EVEX catalogues."""

OPERAND_SIZE_RULES = {
    'default': 'Default',
    'byteop': 'Byte',
    'default64': 'Default64',
    'force64': 'Force64',
    'force32_or_64': 'Force32Or64',
    'force32_or_rexw': 'Force32OrRexW',
    'ignore66': 'Ignore66',
    'rexw32': 'RexW32',
}

OPERAND_KINDS = {
    'abs': 'Abs',
    'agen': 'Agen',
    'agen_norel': 'AgenNoRel',
    'bnd': 'Bnd',
    'cr': 'Cr',
    'dr': 'Dr',
    'fpr': 'Fpr',
    'gpr8': 'Gpr8',
    'gpr16': 'Gpr16',
    'gpr32': 'Gpr32',
    'gpr64': 'Gpr64',
    'gpr16_32_32': 'Gpr16_32_32',
    'gpr16_32_64': 'Gpr16_32_64',
    'gpr32_32_64': 'Gpr32_32_64',
    'gpr_asz': 'GprAsz',
    'imm': 'Imm',
    'implicit_imm1': 'ImplicitImm1',
    'implicit_reg': 'ImplicitReg',
    'mask': 'Mask',
    'mem': 'Mem',
    'mem_vsibx': 'MemVsibX',
    'mem_vsiby': 'MemVsibY',
    'mem_vsibz': 'MemVsibZ',
    'mib': 'Mib',
    'mmx': 'Mmx',
    'moffs': 'Moffs',
    'rel': 'Rel',
    'sreg': 'Sreg',
    'tmm': 'Tmm',
    'xmm': 'Xmm',
    'ymm': 'Ymm',
    'zmm': 'Zmm',
}

OPERAND_ENCODINGS = {
    '': 'None',
    'disp16_32_64': 'Disp16_32_64',
    'is4': 'Is4',
    'jimm8': 'Jimm8',
    'jimm16_32_32': 'Jimm16_32_32',
    'jimm32': 'Jimm32',
    'jimm64': 'Jimm64',
    'mask': 'Mask',
    'modrm_reg': 'ModrmReg',
    'modrm_rm': 'ModrmRm',
    'ndsndd': 'NdsNdd',
    'opcode': 'Opcode',
    'simm8': 'Simm8',
    'simm16_32_32': 'Simm16_32_32',
    'simm16_32_64': 'Simm16_32_64',
    'uimm8': 'Uimm8',
    'uimm16': 'Uimm16',
}

IMPLICIT_REGISTERS = {
    '': 'None',
    'al': 'Al',
    'ax': 'Ax',
    'eax': 'Eax',
    'rax': 'Rax',
    'cl': 'Cl',
    'ecx': 'Ecx',
    'rcx': 'Rcx',
    'dx': 'Dx',
    'edx': 'Edx',
    'rdx': 'Rdx',
    'osz_ax': 'OszAx',
    'asz_ax': 'AszAx',
    'st0': 'St0',
    'fs': 'Fs',
    'gs': 'Gs',
}

EVEX_FUNCTIONALITIES = {
    '': 'None',
    'bc': 'Broadcast',
    'rc': 'Rounding',
    'sae': 'Sae',
}

EVEX_TUPLES = {
    '': 'None',
    'fv': 'Fv',
    'hv': 'Hv',
    'fvm': 'Fvm',
    'hvm': 'Hvm',
    'quarter': 'Quarter', 'qvm': 'Qvm',
    'ovm': 'Ovm',
    't1s': 'T1s',
    't1f': 'T1f',
    't2': 'T2',
    't4': 'T4',
    't8': 'T8',
    'm128': 'M128',
    'dup': 'Dup',
    'gscat': 'Gscat',
}

EVEX_MASK_MODES = {
    'forbidden': 'Forbidden',
    'allowed': 'Allowed',
    'required': 'Required',
}


def operand_size_rule(name):
    try:
        return 'OperandSizeRule::' + OPERAND_SIZE_RULES[name]
    except KeyError:
        raise ValueError(f'unsupported operand-size rule: {name}') from None


def operand_kind(name):
    try:
        return 'OperandKind::' + OPERAND_KINDS[name]
    except KeyError:
        raise ValueError(f'unsupported operand kind: {name}') from None


def operand_encoding(name):
    try:
        return 'OperandEncoding::' + OPERAND_ENCODINGS[name]
    except KeyError:
        raise ValueError(f'unsupported operand encoding: {name}') from None


def implicit_register(name):
    try:
        return 'ImplicitRegister::' + IMPLICIT_REGISTERS[name]
    except KeyError:
        raise ValueError(f'unsupported implicit register: {name}') from None


def evex_functionality(name):
    try:
        return 'EvexFunctionality::' + EVEX_FUNCTIONALITIES[name]
    except KeyError:
        raise ValueError(f'unsupported EVEX functionality: {name}') from None


def evex_tuple(name):
    try:
        return 'EvexTuple::' + EVEX_TUPLES[name]
    except KeyError:
        raise ValueError(f'unsupported EVEX tuple: {name}') from None


def evex_mask_mode(name):
    try:
        return 'EvexMaskMode::' + EVEX_MASK_MODES[name]
    except KeyError:
        raise ValueError(f'unsupported EVEX mask mode: {name}') from None


class OperandLists:
    """Emit each distinct operand slice once, in first-use order."""

    def __init__(self):
        self._names = {}

    def reference(self, operands):
        key = tuple(operands)
        if not key:
            return '&[]'
        if key not in self._names:
            self._names[key] = f'OPERANDS_{len(self._names)}'
        return self._names[key]

    def declarations(self):
        lines = []
        for operands, name in self._names.items():
            lines += ['#[rustfmt::skip]',
                      f'static {name}: &[IsaOperand] = &[',
                      *[operand + ',' for operand in operands], '];']
        return lines
