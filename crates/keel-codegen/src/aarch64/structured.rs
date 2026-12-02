//! Native structured SIMD memory with exact architectural footprints.
use super::*;
use keel_ir::NeonIntrinsic;

// Load then store, number of registers minus one, and log2 of the lane size.
#[rustfmt::skip]
const LANE_OPCODES: [[[Opcode; 4]; 4]; 2] = {
    use Opcode::*;
    [
        [
            [LD1_asisdlso_B1_1b, LD1_asisdlso_H1_1h, LD1_asisdlso_S1_1s, LD1_asisdlso_D1_1d],
            [LD2_asisdlso_B2_2b, LD2_asisdlso_H2_2h, LD2_asisdlso_S2_2s, LD2_asisdlso_D2_2d],
            [LD3_asisdlso_B3_3b, LD3_asisdlso_H3_3h, LD3_asisdlso_S3_3s, LD3_asisdlso_D3_3d],
            [LD4_asisdlso_B4_4b, LD4_asisdlso_H4_4h, LD4_asisdlso_S4_4s, LD4_asisdlso_D4_4d],
        ],
        [
            [ST1_asisdlso_B1_1b, ST1_asisdlso_H1_1h, ST1_asisdlso_S1_1s, ST1_asisdlso_D1_1d],
            [ST2_asisdlso_B2_2b, ST2_asisdlso_H2_2h, ST2_asisdlso_S2_2s, ST2_asisdlso_D2_2d],
            [ST3_asisdlso_B3_3b, ST3_asisdlso_H3_3h, ST3_asisdlso_S3_3s, ST3_asisdlso_D3_3d],
            [ST4_asisdlso_B4_4b, ST4_asisdlso_H4_4h, ST4_asisdlso_S4_4s, ST4_asisdlso_D4_4d],
        ],
    ]
};

// Load then store, contiguous then interleaved, and number of registers minus one.
#[rustfmt::skip]
const FULL_OPCODES: [[[Opcode; 4]; 2]; 2] = {
    use Opcode::*;
    [
        [
            [LD1_asisdlse_R1_1v, LD1_asisdlse_R2_2v, LD1_asisdlse_R3_3v, LD1_asisdlse_R4_4v],
            [LD1_asisdlse_R1_1v, LD2_asisdlse_R2, LD3_asisdlse_R3, LD4_asisdlse_R4],
        ],
        [
            [ST1_asisdlse_R1_1v, ST1_asisdlse_R2_2v, ST1_asisdlse_R3_3v, ST1_asisdlse_R4_4v],
            [ST1_asisdlse_R1_1v, ST2_asisdlse_R2, ST3_asisdlse_R3, ST4_asisdlse_R4],
        ],
    ]
};

const REPLICATE_OPCODES: [Opcode; 4] = {
    use Opcode::*;
    [
        LD1R_asisdlso_R1,
        LD2R_asisdlso_R2,
        LD3R_asisdlso_R3,
        LD4R_asisdlso_R4,
    ]
};

const TRANSFER_NAMES: [[&str; 4]; 2] = [["ld1", "ld2", "ld3", "ld4"], ["st1", "st2", "st3", "st4"]];

impl FunctionCompiler<'_> {
    pub(super) fn neon_memory(
        &mut self,
        op: NeonIntrinsic,
        ty: Type,
        args: &[Value],
        results: &[Value],
    ) {
        let m = op.memory().unwrap();
        let shape = ty.vector().unwrap();
        let size = shape.lane_type().bytes().unwrap().trailing_zeros();
        let lane = if m.lane {
            let ValueDef::Result(i, _) = self
                .func
                .value_def(self.func.resolve(*args.last().unwrap()))
            else {
                unreachable!()
            };
            let InstData::Iconst { imm, .. } = *self.func.inst_data(i) else {
                unreachable!()
            };
            imm as u32
        } else {
            0
        };
        // v0-v7 are never allocated. Capture the complete register list before
        // touching any result, including spilled or aliased source operands.
        // Using ABI scratch registers here avoids constraining allocation to a
        // consecutive list and leaves all three reserved FP reload temps free.
        if m.store || m.lane {
            for component in 0..m.count {
                let source = self.use_freg(args[1 + component as usize], FS0);
                self.move_vector(component, source);
            }
        }
        let address = self.use_reg(args[0], S0);
        // LD2/3/4 .1d is reserved. With one lane, interleaved order equals
        // contiguous-list order, so LD1/ST1 lists preserve the same footprint.
        let interleaved = m.interleaved && shape.lanes() != 1;
        let direction = usize::from(m.store);
        let count = usize::from(m.count - 1);
        let opcode = if m.lane {
            LANE_OPCODES[direction][count][size as usize]
        } else if m.replicate {
            REPLICATE_OPCODES[count]
        } else {
            FULL_OPCODES[direction][usize::from(interleaved)][count]
        };
        let name = if m.replicate {
            super::neon::mnemonic(op)
        } else {
            TRANSFER_NAMES[direction][if m.lane || interleaved { count } else { 0 }]
        };
        let fields = [
            (
                FieldId::Q,
                if m.lane {
                    (lane << size) >> 3
                } else {
                    u32::from(shape.bytes() == 16)
                },
            ),
            (FieldId::Rn, address.into()),
            (FieldId::Rt, 0),
        ];
        let element = ["b", "h", "s", "d"][size as usize];
        let arrangement = if m.lane {
            element.to_string()
        } else {
            format!("{}{element}", shape.lanes())
        };
        let list = (0..m.count)
            .map(|r| format!("v{r}.{arrangement}"))
            .collect::<Vec<_>>()
            .join(", ");
        let text = |out: &mut crate::text::Text| {
            write!(out, "{name}\t{{{list}}}")?;
            if m.lane {
                write!(out, "[{lane}]")?;
            }
            write!(out, ", [x{address}]")
        };
        if !m.lane {
            self.native(
                opcode,
                [fields[0], fields[1], fields[2], (FieldId::size, size)],
                text,
            );
        } else if size < 2 {
            let offset = lane << size;
            self.native(
                opcode,
                [
                    fields[0],
                    fields[1],
                    fields[2],
                    (FieldId::S, (offset >> 2) & 1),
                    (FieldId::size, offset & 3),
                ],
                text,
            );
        } else if size == 2 {
            self.native(
                opcode,
                [fields[0], fields[1], fields[2], (FieldId::S, lane & 1)],
                text,
            );
        } else {
            self.native(opcode, fields, text);
        }
        for (component, &result) in results.iter().enumerate() {
            let d = self.def_freg(Some(result));
            self.move_vector(d, component as u8);
            self.def_done(Some(result), d);
        }
    }
}
