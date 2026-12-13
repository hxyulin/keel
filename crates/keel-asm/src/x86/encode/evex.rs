//! Generic EVEX prefix and operand emission from reviewed imported forms.
use super::*;
use keel_asm_ir::x86::{
    evex,
    isa::{OperandEncoding, OperandKind},
};

pub(super) fn encode(i: &Instruction) -> Result<Encoding<'_>, String> {
    let f = evex::form(i).ok_or_else(|| {
        format!(
            "unsupported AVX-512F operands or decorators for {}",
            i.opcode
        )
    })?;
    let Evex(op) = i.opcode else { unreachable!() };
    let mut out = Encoding::default();
    let mut field = f.form.reg_mask.trailing_zeros() as u8;
    let mut source = None;
    let mut rm = None;
    for (spec, operand) in f.form.operands.iter().zip(&i.operands) {
        match spec.encoding {
            OperandEncoding::ModrmReg => {
                let R(r) = operand else {
                    return Err("ModRM.reg requires a register".into());
                };
                field = r.number;
            }
            OperandEncoding::ModrmRm => rm = Some(operand),
            OperandEncoding::NdsNdd => {
                let R(r) = operand else {
                    return Err("vvvv requires a register".into());
                };
                source = Some(r.number);
            }
            _ => {}
        }
    }
    let rm = rm.ok_or("AVX-512F form requires ModRM")?;
    let pp = mandatory_prefix_bits(f.form.prefix);
    if f.form.vex {
        out.vex(
            VexPrefix {
                map: f.form.map,
                pp,
                field,
                source,
                vector256: f.form.vector == 256,
                wide: f.form.w == 1,
                force_sib: false,
            },
            f.form.byte,
            Some(rm),
            op.options.address32 || matches!(rm, M(m) if address32(m)),
        )?;
    } else {
        let rm = ModRm::from_operand(rm).ok_or("EVEX r/m requires a register or memory")?;
        let (b, mut x) = rm.extensions();
        let mut v_high = source.map_or(0, |r| r >> 4);
        match rm {
            ModRm::Register(r) => x = r.number >> 4,
            ModRm::Memory(m) => {
                rm.address_prefix(&mut out, op.options.address32 || address32(m));
                if f.form
                    .operands
                    .iter()
                    .any(|s| s.vsib_index_kind().is_some())
                {
                    v_high = m.index.map_or(0, |r| r.number >> 4);
                }
            }
        }
        let ll = op.options.rounding.map_or(
            match f.form.vector {
                512 => 2,
                256 => 1,
                _ => 0,
            },
            |r| r.bits(),
        );
        out.bytes.extend([
            0x62,
            ((!field >> 3) & 1) << 7
                | ((!x & 1) << 6)
                | ((!b & 1) << 5)
                | (((!field >> 4) & 1) << 4)
                | f.form.map,
            (u8::from(f.form.w == 1) << 7) | (source.map_or(15, |r| !r & 15) << 3) | 4 | pp,
            (u8::from(op.options.zero) << 7)
                | (ll << 5)
                | (u8::from(op.options.broadcast != 0 || op.options.rounding.is_some()) << 4)
                | ((!v_high & 1) << 3)
                | op.options.mask.unwrap_or(0),
            f.form.byte,
        ]);
        rm.emit(
            &mut out,
            field,
            f.displacement_scale(op.options.broadcast != 0),
            op.options.address32,
            false,
        )?;
    }
    for (spec, operand) in f.form.operands.iter().zip(&i.operands) {
        if spec.kind == OperandKind::Imm {
            let I(a) = operand else {
                return Err("immediate required".into());
            };
            out.imm(a, spec.bytes(32) as u8, false)?;
        }
    }
    out.finish()?;
    Ok(out)
}
