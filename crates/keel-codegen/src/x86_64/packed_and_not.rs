//! A complement whose only use is an AND in the same block, as one PANDN.
use super::*;
use keel_ir::VectorBinaryOp;

/// Claims each such AND and gives its operands: the value to complement, then
/// the other one.
pub(super) fn select(
    facts: &crate::kinds::FunctionFacts<'_>,
    plan: &mut crate::select::Selection,
) -> HashMap<Inst, [Value; 2]> {
    let func = facts.func;
    let mut result = HashMap::default();
    if facts.kinds.inline_asm || !facts.kinds.vector_bnot {
        return result;
    }
    let uses = facts.raw_uses();
    for (block, root) in func.layout_insts() {
        let InstData::VectorBinary {
            op: VectorBinaryOp::And,
            args,
        } = *func.inst_data(root)
        else {
            continue;
        };
        if !plan.is_free(root) || func.value_type(func.first_result(root)).bytes() > Some(32) {
            continue;
        }
        let args = args.map(|v| func.resolve(v));
        for [complement, other] in [args, [args[1], args[0]]] {
            let ValueDef::Result(bnot, _) = func.value_def(complement) else {
                continue;
            };
            let InstData::VectorUnary {
                op: UnaryOp::Bnot,
                arg,
            } = *func.inst_data(bnot)
            else {
                continue;
            };
            if uses[complement.index()] == 1 && plan.is_free(bnot) && func.inst_block(bnot) == block
            {
                let operands = [func.resolve(arg), other];
                plan.claim(crate::cover::Cover::X86PackedAndNot, root);
                plan.cover(bnot);
                plan.set_operands(root, operands.to_vec());
                result.insert(root, operands);
                break;
            }
        }
    }
    result
}

impl FunctionCompiler<'_> {
    pub(super) fn vector_and_not(&mut self, [a, b]: [Value; 2], result: Option<Value>) {
        let ty = self.ty(a);
        let a = self.use_freg(a, FS0);
        let b = self.use_freg(b, FS1);
        let d = self.def_freg(result);
        if self.features.avx {
            self.emit(
                op::VANDNPS,
                [
                    asm_arg(simd(d, ty)),
                    asm_arg(simd(a, ty)),
                    asm_arg(simd(b, ty)),
                ],
            );
        } else {
            self.packed_two_address(Opcode::Andnps, d, a, b);
        }
        self.def_done(result, d);
    }

    /// `d = a op b` for a legacy instruction that overwrites its first source.
    pub(super) fn packed_two_address(&mut self, opcode: Opcode, d: u8, a: u8, b: u8) {
        // Preserve the second source if writing d would overwrite it.
        let dst = if d == b && a != d { FS2 } else { d };
        if dst != a {
            self.emit(Opcode::Movaps, [asm_arg(xmm(dst)), asm_arg(xmm(a))]);
        }
        self.emit(opcode, [asm_arg(xmm(dst)), asm_arg(xmm(b))]);
        if dst != d {
            self.emit(Opcode::Movaps, [asm_arg(xmm(d)), asm_arg(xmm(dst))]);
        }
    }
}
