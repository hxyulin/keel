//! Masked broadcasts and lane transfers retain their encoded operand widths.
use super::*;
use keel_ir::X86Family as F;
use keel_ir::intrinsic::{X86Avx512DqLaneKind as Dq, X86Avx512VlLaneKind as Vl};

enum Source {
    Gpr { scratch: u8, view: Type },
    Xmm,
    Vector,
    Block,
    Immediate,
    Insert,
    SharedCount,
}

fn register_source(id: Intrinsic, args: &[Value], input: Type) -> Source {
    if let Some(d) = id.x86_avx512_dq_lane() {
        return match d.kind {
            Dq::Register => Source::Vector,
            Dq::Memory => Source::Block,
            Dq::Extract => Source::Immediate,
            Dq::Insert => Source::Insert,
        };
    }
    if let Some(d) = id.x86_avx512_vl_lane() {
        return match d.kind {
            Vl::ScalarInt => Source::Gpr {
                scratch: S0,
                view: if input == Type::I64 {
                    Type::I64
                } else {
                    Type::I32
                },
            },
            Vl::ScalarFloat => Source::Xmm,
            Vl::BroadcastBlock => Source::Block,
            Vl::ExtractBlock => Source::Immediate,
            Vl::InsertBlock => Source::Insert,
        };
    }
    match id.x86_avx512_lane_control() {
        Some((4, _)) => Source::Insert,
        Some((3, _)) => Source::Immediate,
        None if args.len() == 4 => Source::SharedCount,
        None if input.is_vector() => Source::Block,
        None if input.is_int() => Source::Gpr {
            scratch: S1,
            view: input,
        },
        None => Source::Xmm,
        _ => unreachable!("lane control metadata"),
    }
}

impl FunctionCompiler<'_> {
    pub(super) fn native_avx512_lane(
        &mut self,
        id: Intrinsic,
        args: &[Value],
        result: Option<Value>,
    ) {
        let name = match id.x86_family() {
            Some(F::Avx512DqLane) => id.x86_avx512_dq_lane().expect("DQ lane descriptor").opcode,
            Some(F::Avx512VlLane) => id.x86_avx512_vl_lane().expect("VL lane descriptor").opcode,
            _ => id.x86_avx512_lane_opcode().expect("lane opcode"),
        };
        let opcode = avx512_mask::opcode(name, true);
        if id.is_x86_avx512_lane_store() {
            self.avx512_stage_vector(args[1], FS1);
            self.avx512_stage_mask(args[2]);
            let base = self.use_reg(args[0], S1);
            let width = id.x86_avx512_lane_memory_bytes().expect("short lane store") * 8;
            self.emit(
                opcode,
                [
                    asm_arg(sized(memory(r64(base), 0), width)),
                    asm_arg(simd_width(FS1, 512)),
                    asm_arg(iconst(self.func, args[3]).expect("extract lane")),
                ],
            );
            return;
        }
        if id.is_x86_avx512_lane_load() {
            self.avx512_stage_vector(args[1], FS0);
            if args.len() == 5 {
                self.avx512_stage_vector(args[3], FS1);
            }
            self.avx512_stage_mask(args[2]);
            let base = self.use_reg(args[0], S1);
            let width = id.x86_avx512_lane_memory_bytes().expect("short lane load") * 8;
            let address = asm_arg(sized(memory(r64(base), 0), width));
            let dest = asm_arg(simd_width(FS0, 512));
            if args.len() == 5 {
                self.emit(
                    opcode,
                    [
                        dest,
                        asm_arg(simd_width(FS1, 512)),
                        address,
                        asm_arg(iconst(self.func, args[4]).expect("insert lane")),
                    ],
                );
            } else {
                self.emit(opcode, [dest, address]);
            }
        } else {
            let input = self.ty(args[2]);
            self.avx512_register_lane(opcode, args, register_source(id, args, input));
        }
        let ty = self.ty(result.expect("lane result"));
        self.def_vector_from_fs0(result, ty);
    }

    fn avx512_register_lane(&mut self, opcode: Opcode, args: &[Value], source: Source) {
        let output = self.ty(args[0]);
        let input = self.ty(args[2]);
        let dest = asm_arg(simd(FS0, output));
        self.avx512_stage_vector(args[0], FS0);
        if let Source::Gpr { scratch, view } = source {
            // Mask staging can reload into the same GP scratch.
            self.avx512_stage_mask(args[1]);
            let scalar = self.use_reg(args[2], scratch);
            self.emit(opcode, [dest, asm_arg(reg(scalar, view))]);
            return;
        }
        self.avx512_stage_vector(args[2], FS1);
        if matches!(source, Source::Insert | Source::SharedCount) {
            self.avx512_stage_vector(args[3], FS2);
        }
        let register = asm_arg(simd(FS1, input));
        let operand = if matches!(source, Source::Block) {
            // Block broadcasts accept memory only. Capture the exact SSA width
            // in the compiler-owned staging home before loading the mask.
            let home = sized(
                self.copy_slot(self.copy_temp.expect("block broadcast staging")),
                ptr(input),
            );
            self.emit(movs(input), [asm_arg(home.clone()), register]);
            asm_arg(home)
        } else if matches!(source, Source::Xmm) {
            asm_arg(xmm(FS1))
        } else {
            register
        };
        self.avx512_stage_mask(args[1]);
        match source {
            Source::Xmm | Source::Vector | Source::Block => self.emit(opcode, [dest, operand]),
            Source::Immediate => {
                let imm = iconst(self.func, args[3]).expect("validated lane");
                self.emit(opcode, [dest, operand, asm_arg(imm)]);
            }
            Source::Insert | Source::SharedCount => {
                let a = asm_arg(simd(FS1, output));
                if matches!(source, Source::Insert) {
                    let b = asm_arg(simd(FS2, self.ty(args[3])));
                    let imm = iconst(self.func, args[4]).expect("validated lane");
                    self.emit(opcode, [dest, a, b, asm_arg(imm)]);
                } else {
                    self.emit(opcode, [dest, a, asm_arg(xmm(FS2))]);
                }
            }
            Source::Gpr { .. } => unreachable!(),
        }
    }
}
