//! Freestanding ARMv7E-M lowering with base and VFP AAPCS32 calling conventions.
//!
//! Each SSA value has a word in the current frame. Only temporary values live
//! in r0-r4 and s0-s15, so a call cannot clobber a value needed by a later instruction.
//! See Arm IHI 0042, sections 6.1, 6.2, 6.5 and 7.1.
use keel_ir::{
    ArgExt, BinaryOp, BlockCall, CallConv, ConvertOp, DataItem, DataLayout, DataObject, EntityRef,
    FloatCC, Function, InstData, IntCC, Module, Purpose, Signature, Type, UnaryOp, Value,
};

/// Emit unified Thumb assembly from a freestanding ILP32 module.
///
/// # Errors
/// Returns a diagnostic for invalid IR, unsupported operations and ABI
/// boundaries, or frames outside the narrow SP-relative instruction range.
pub fn compile(module: &Module) -> Result<String, String> {
    compile_with_abi(module, FloatAbi::Soft)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FloatAbi {
    /// Base AAPCS32. Software floating-point helpers are unavailable.
    Soft,
    /// AAPCS32 VFP variant with scalar FPv5-D16 instructions.
    Hard,
}

/// Emit Thumb assembly using the selected calling convention.
///
/// # Errors
/// As for [`compile`], including FP operations unavailable under this ABI.
pub fn compile_with_abi(module: &Module, abi: FloatAbi) -> Result<String, String> {
    keel_ir::verify_module_with_layout(module, DataLayout::ILP32)
        .map_err(|e| format!("Thumb IR verification failed: {e:?}"))?;
    if !module.assembly.is_empty() || module.x86_target_feature_request().is_some() {
        return Err("unsupported Thumb module assembly or target features".into());
    }
    let mut lines = vec![".syntax unified".into(), ".thumb".into()];
    if abi == FloatAbi::Hard {
        lines.push(".eabi_attribute 28, 1".into());
    }
    for decl in &module.decls {
        signature(&decl.name, &decl.sig, abi)?;
    }
    for data in &module.data {
        emit_data(&mut lines, data)?;
    }
    if !module.functions.is_empty() {
        lines.push(".text".into());
    }
    for (index, f) in module.functions.iter().enumerate() {
        signature(&f.name, &f.sig, abi)?;
        if abi == FloatAbi::Soft && f.value_types().any(|ty| ty == Type::F32) {
            return Err(format!("Thumb f32 in {} requires -mfloat-abi=hard", f.name));
        }
        if f.weak_odr || f.attrs.weak || f.hidden || f.personality.is_some() {
            return Err(format!("unsupported Thumb linkage for {}", f.name));
        }
        let mut function = Emitter::new(f, index, &mut lines, abi)?;
        function
            .emit()
            .map_err(|e| format!("Thumb function {}: {e}", f.name))?;
    }
    lines.push(String::new());
    Ok(lines.join("\n"))
}

fn signature(name: &str, sig: &Signature, abi: FloatAbi) -> Result<(), String> {
    if sig.cc != CallConv::C
        || sig.variadic
        || sig.returns_twice
        || (abi == FloatAbi::Soft && sig.params.len() > 8)
        || sig.returns.len() > 1
    {
        return Err(format!(
            "unsupported Thumb signature for {name} under the {abi:?} ABI"
        ));
    }
    for p in sig.params.iter().chain(&sig.returns) {
        if p.ty == Type::F32 && abi == FloatAbi::Soft {
            return Err(format!(
                "Thumb signature for {name} uses f32, which requires -mfloat-abi=hard"
            ));
        }
        if p.purpose != Purpose::Normal
            || !matches!(
                (p.ty, p.ext),
                (Type::I32 | Type::Ptr | Type::F32, ArgExt::None)
                    | (Type::I8 | Type::I16, ArgExt::Sext | ArgExt::Uext)
            )
        {
            return Err(format!(
                "unsupported Thumb signature for {name}: {} ({:?}, {:?})",
                p.ty, p.ext, p.purpose
            ));
        }
    }
    Ok(())
}

fn emit_data(lines: &mut Vec<String>, data: &DataObject) -> Result<(), String> {
    if data.weak
        || data.weak_odr
        || data.thread_local
        || data.hidden
        || data.section.is_some()
        || data.retain
    {
        return Err(format!("unsupported Thumb storage for {}", data.name));
    }
    let Some(init) = &data.init else {
        return Ok(());
    };
    let size = init
        .checked_size_with_layout(DataLayout::ILP32)
        .ok_or("Thumb initializer size overflow")?;
    if size == 0 || size > u32::MAX.into() {
        return Err(format!("invalid Thumb object size for {}", data.name));
    }
    let zero = init.is_zero();
    lines.push(if zero { ".bss" } else { ".data" }.into());
    lines.push(format!(".balign {}", init.align));
    if !data.local {
        lines.push(format!(".global {}", data.name));
    }
    lines.push(format!(".type {}, %object", data.name));
    lines.push(format!("{}:", data.name));
    if zero {
        lines.push(format!("    .zero {size}"));
        return Ok(());
    }
    for item in &init.items {
        match item {
            DataItem::Zero(0) => {}
            DataItem::Zero(size) => lines.push(format!("    .zero {size}")),
            DataItem::Bytes(bytes) => emit_bytes(lines, bytes),
            DataItem::Int {
                ty: Type::I8 | Type::I16 | Type::I32 | Type::I64,
                value,
            } => {
                let width = item.size_with_layout(DataLayout::ILP32) as usize;
                emit_bytes(lines, &value.to_le_bytes()[..width]);
            }
            DataItem::Ptr { symbol, addend } => {
                let offset =
                    i32::try_from(*addend).map_err(|_| "Thumb pointer addend exceeds i32")?;
                if offset == 0 {
                    lines.push(format!("    .word {symbol}"));
                } else {
                    lines.push(format!("    .word {symbol}{offset:+}"));
                }
            }
            _ => return Err(format!("unsupported Thumb initializer for {}", data.name)),
        }
    }
    Ok(())
}

fn emit_bytes(lines: &mut Vec<String>, bytes: &[u8]) {
    for chunk in bytes.chunks(16) {
        let values: Vec<_> = chunk.iter().map(u8::to_string).collect();
        lines.push(format!("    .byte {}", values.join(", ")));
    }
}

enum Location {
    Core(usize),
    Single(usize),
    Stack(usize),
}

// AAPCS32 §7.1.2.1. Core and VFP registers exhaust independently.
// Both classes spill into one argument area in source order.
fn arguments(sig: &Signature) -> impl Iterator<Item = Location> + '_ {
    let (mut core, mut single, mut stack) = (0, 0, 0);
    sig.params.iter().map(move |p| {
        if p.ty == Type::F32 && single < 16 {
            single += 1;
            Location::Single(single - 1)
        } else if p.ty != Type::F32 && core < 4 {
            core += 1;
            Location::Core(core - 1)
        } else {
            stack += 4;
            Location::Stack(stack - 4)
        }
    })
}

struct Emitter<'a> {
    f: &'a Function,
    index: usize,
    lines: &'a mut Vec<String>,
    frame: usize,
    values: usize,
    copies: usize,
    locals: Vec<usize>,
}

impl<'a> Emitter<'a> {
    fn new(
        f: &'a Function,
        index: usize,
        lines: &'a mut Vec<String>,
        abi: FloatAbi,
    ) -> Result<Self, String> {
        let mut outgoing = 0;
        for (_, callee) in f.callees() {
            signature(&callee.name, &callee.sig, abi)?;
            outgoing = outgoing.max(
                arguments(&callee.sig)
                    .filter(|loc| matches!(loc, Location::Stack(_)))
                    .count(),
            );
        }
        let values = outgoing * 4;
        let copies = values + 4 * f.num_values();
        let params = f
            .blocks()
            .skip(1)
            .map(|b| f.block_params(b).len())
            .max()
            .unwrap_or(0);
        let mut frame = copies + 4 * params;
        let mut locals = Vec::new();
        for (_, slot) in f.stack_slots() {
            if slot.align > 8 || slot.size > 504 {
                return Err(format!(
                    "unsupported stack slot in Thumb function {}",
                    f.name
                ));
            }
            frame = frame.next_multiple_of(slot.align as usize);
            locals.push(frame);
            frame += slot.size as usize;
        }
        // Saving r4 and LR keeps SP eight-byte aligned. The 7-bit immediate
        // for SUB SP counts words, so the largest aligned frame is 504 bytes.
        frame = frame.next_multiple_of(8);
        if frame > 504 {
            return Err(format!("Thumb frame for {} exceeds 504 bytes", f.name));
        }
        Ok(Self {
            f,
            index,
            lines,
            frame,
            values,
            copies,
            locals,
        })
    }

    fn op(&mut self, text: impl std::fmt::Display) {
        self.lines.push(format!("    {text}"));
    }

    fn offset(&self, value: Value) -> usize {
        self.values + 4 * self.f.resolve(value).index()
    }

    fn load(&mut self, reg: usize, value: Value) {
        self.op(format!("ldr r{reg}, [sp, #{}]", self.offset(value)));
    }

    fn save(&mut self, reg: usize, value: Value) {
        self.op(format!("str r{reg}, [sp, #{}]", self.offset(value)));
    }

    // DDI 0403, VLDR/VSTR T2. D holds the low bit of Sd, imm8 counts words.
    fn fp_slot(&mut self, load: bool, reg: usize, value: Value) {
        let offset = self.offset(value);
        let (base, op) = if load {
            (0xed9d_0a00, "vldr")
        } else {
            (0xed8d_0a00, "vstr")
        };
        let bits = base | ((reg & 1) << 22) | ((reg >> 1) << 12) | (offset >> 2);
        self.op(format!(
            ".inst.w 0x{bits:08x} @ {op} s{reg}, [sp, #{offset}]"
        ));
    }

    fn fp_result(&mut self) {
        self.op(".inst.w 0xee100a10 @ vmov r0, s0");
    }

    fn edge(&mut self, edge: &BlockCall) {
        // Snapshot every source before writing any destination. Loop backedges
        // can swap block parameters or carry the same value into several slots.
        for (i, &src) in edge.args.iter().enumerate() {
            self.load(0, src);
            self.op(format!("str r0, [sp, #{}]", self.copies + i * 4));
        }
        for (i, &dest) in self.f.block_params(edge.block).iter().enumerate() {
            self.op(format!("ldr r0, [sp, #{}]", self.copies + i * 4));
            self.save(0, dest);
        }
        self.op(format!("b .Lthumb_{}_{}", self.index, edge.block));
    }

    fn emit(&mut self) -> Result<(), String> {
        let f = self.f;
        if !f.local {
            self.lines.push(format!(".global {}", f.name));
        }
        self.lines.push(".thumb_func".into());
        self.lines.push(format!("{}:", f.name));
        self.op("push {r4, lr}");
        if self.frame != 0 {
            self.op(format!("sub sp, #{}", self.frame));
        }
        let entry = f.entry_block().ok_or("missing entry")?;
        for (loc, &v) in arguments(&f.sig).zip(f.block_params(entry)) {
            let reg = match loc {
                Location::Single(s) => {
                    self.fp_slot(false, s, v);
                    continue;
                }
                Location::Core(r) => r,
                Location::Stack(offset) => {
                    self.op(format!("ldr r4, [sp, #{}]", self.frame + 8 + offset));
                    4
                }
            };
            self.narrow(reg, f.value_type(v));
            self.save(reg, v);
        }
        for block in f.blocks() {
            self.lines.push(format!(".Lthumb_{}_{block}:", self.index));
            for &inst in f.block_insts(block) {
                let results = f.inst_results(inst);
                self.instruction(f.inst_data(inst), inst.index())?;
                if let Some(&result) = results.first() {
                    match f.value_type(result) {
                        ty @ (Type::I8 | Type::I16) => self.narrow(0, ty),
                        Type::I32 | Type::Ptr | Type::I64 | Type::F32 => {}
                        ty => return Err(format!("unsupported Thumb result {ty}")),
                    }
                    self.save(0, result);
                }
            }
        }
        Ok(())
    }

    fn word(&self, value: Value) -> Result<(), String> {
        match self.f.value_type(value) {
            Type::I8 | Type::I16 | Type::I32 | Type::Ptr => Ok(()),
            ty => Err(format!("unsupported Thumb operand {ty}")),
        }
    }

    fn constant(&mut self, n: u32) {
        if n <= 255 {
            self.op(format!("movs r0, #{n}"));
        } else {
            self.op(format!("movw r0, #{}", n as u16));
            if n >> 16 != 0 {
                self.op(format!("movt r0, #{}", n >> 16));
            }
        }
    }

    fn boolean(&mut self, yes: &str, no: &str) {
        self.op(format!("ite {yes}"));
        self.op(format!("mov{yes} r0, #1"));
        self.op(format!("mov{no} r0, #0"));
    }

    fn instruction(&mut self, data: &InstData, id: usize) -> Result<(), String> {
        let f = self.f;
        match data {
            InstData::Iconst { imm, .. } => self.constant(*imm as u32),
            InstData::Fconst {
                ty: Type::F32,
                bits,
            } => self.constant(*bits as u32),
            InstData::SymbolAddr { symbol } => {
                let name = f.symbol_name(*symbol);
                self.op(format!("movw r0, #:lower16:{name}"));
                self.op(format!("movt r0, #:upper16:{name}"));
            }
            InstData::StackAddr { slot } => {
                // The Thumb ADD (SP plus immediate) T1 encoding counts words.
                // Packed byte and halfword locals can start partway through a word.
                let offset = self.locals[slot.index()];
                self.op(format!("add r0, sp, #{}", offset & !3));
                if offset & 3 != 0 {
                    self.op(format!("adds r0, #{}", offset & 3));
                }
            }
            InstData::Load { ty, addr, .. } => {
                self.load(1, *addr);
                self.op(format!("ldr{} r0, [r1]", suffix(*ty)?));
            }
            InstData::Store { value, addr, .. } => {
                self.load(0, *value);
                self.load(1, *addr);
                self.op(format!("str{} r0, [r1]", suffix(f.value_type(*value))?));
            }
            InstData::Binary { op, args: [a, b] } if f.value_type(*a) == Type::F32 => {
                self.fp_slot(true, 0, *a);
                self.fp_slot(true, 1, *b);
                self.op(match op {
                    BinaryOp::Fadd => ".inst.w 0xee300a20 @ vadd.f32 s0, s0, s1",
                    BinaryOp::Fsub => ".inst.w 0xee300a60 @ vsub.f32 s0, s0, s1",
                    BinaryOp::Fmul => ".inst.w 0xee200a20 @ vmul.f32 s0, s0, s1",
                    BinaryOp::Fdiv => ".inst.w 0xee800a20 @ vdiv.f32 s0, s0, s1",
                    _ => return Err(format!("unsupported Thumb f32 operation {op}")),
                });
                self.fp_result();
            }
            InstData::Unary { op, arg } if f.value_type(*arg) == Type::F32 => {
                self.fp_slot(true, 0, *arg);
                self.op(match op {
                    UnaryOp::Fneg => ".inst.w 0xeeb10a40 @ vneg.f32 s0, s0",
                    UnaryOp::Fabs => ".inst.w 0xeeb00ac0 @ vabs.f32 s0, s0",
                    UnaryOp::Fsqrt => ".inst.w 0xeeb10ac0 @ vsqrt.f32 s0, s0",
                    _ => return Err(format!("unsupported Thumb f32 operation {op}")),
                });
                self.fp_result();
            }
            InstData::Convert { op, arg, ty }
                if matches!(
                    (f.value_type(*arg), *ty),
                    (Type::I32, Type::F32) | (Type::F32, Type::I32)
                ) =>
            {
                if *op == ConvertOp::Bitcast {
                    self.load(0, *arg);
                } else {
                    self.fp_slot(true, 0, *arg);
                    // VCVT truncates toward zero, saturates overflow and returns zero for NaN.
                    self.op(match op {
                        ConvertOp::Fptosi => ".inst.w 0xeebd0ac0 @ vcvt.s32.f32 s0, s0",
                        ConvertOp::Fptoui => ".inst.w 0xeebc0ac0 @ vcvt.u32.f32 s0, s0",
                        ConvertOp::Sitofp => ".inst.w 0xeeb80ac0 @ vcvt.f32.s32 s0, s0",
                        ConvertOp::Uitofp => ".inst.w 0xeeb80a40 @ vcvt.f32.u32 s0, s0",
                        _ => return Err(format!("unsupported Thumb conversion {op}")),
                    });
                    self.fp_result();
                }
            }
            InstData::Binary { op, args: [a, b] } => {
                self.load(0, *a);
                self.load(1, *b);
                // IR pointer offsets are i64. Addition, multiplication and
                // bitwise operations preserve their low word modulo 2^32.
                let mnemonic = match op {
                    BinaryOp::Iadd | BinaryOp::Ptradd => "adds r0, r0, r1",
                    BinaryOp::Isub => "subs r0, r0, r1",
                    BinaryOp::Imul => "muls r0, r1, r0",
                    BinaryOp::Sdiv if f.value_type(*a) == Type::I32 => "sdiv r0, r0, r1",
                    BinaryOp::Udiv if f.value_type(*a) == Type::I32 => "udiv r0, r0, r1",
                    BinaryOp::Srem | BinaryOp::Urem if f.value_type(*a) == Type::I32 => {
                        self.op(if *op == BinaryOp::Srem {
                            "sdiv r2, r0, r1"
                        } else {
                            "udiv r2, r0, r1"
                        });
                        self.op("muls r2, r1, r2");
                        "subs r0, r0, r2"
                    }
                    BinaryOp::And => "ands r0, r1",
                    BinaryOp::Or => "orrs r0, r1",
                    BinaryOp::Xor => "eors r0, r1",
                    BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr
                        if f.value_type(*a) == Type::I32 =>
                    {
                        self.op("movs r2, #31");
                        self.op("ands r1, r2");
                        match op {
                            BinaryOp::Shl => "lsls r0, r1",
                            BinaryOp::Ushr => "lsrs r0, r1",
                            _ => "asrs r0, r1",
                        }
                    }
                    _ => return Err(format!("unsupported Thumb binary operation {op}")),
                };
                self.op(mnemonic);
            }
            InstData::Unary { op, arg } => {
                self.load(0, *arg);
                self.op("movs r1, #0");
                match op {
                    UnaryOp::Ineg => self.op("subs r0, r1, r0"),
                    UnaryOp::Bnot => {
                        self.op("subs r1, #1");
                        self.op("eors r0, r1");
                    }
                    _ => return Err(format!("unsupported Thumb unary operation {op}")),
                }
            }
            InstData::Convert { op, arg, ty } => {
                self.load(0, *arg);
                match op {
                    ConvertOp::Sext => self.sign_extend(0, f.value_type(*arg))?,
                    ConvertOp::Uext
                    | ConvertOp::Trunc
                    | ConvertOp::PtrToInt
                    | ConvertOp::IntToPtr
                        if matches!(
                            ty,
                            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
                        ) => {}
                    _ => return Err(format!("unsupported Thumb conversion {op}")),
                }
            }
            InstData::Icmp { cond, args: [a, b] } => {
                self.word(*a)?;
                self.load(0, *a);
                self.load(1, *b);
                if matches!(cond, IntCC::Slt | IntCC::Sle | IntCC::Sgt | IntCC::Sge) {
                    self.sign_extend(0, f.value_type(*a))?;
                    self.sign_extend(1, f.value_type(*b))?;
                }
                self.op("cmp r0, r1");
                self.boolean(condition(*cond), condition(cond.inverted()));
            }
            InstData::Fcmp { cond, args: [a, b] } if f.value_type(*a) == Type::F32 => {
                self.fp_slot(true, 0, *a);
                self.fp_slot(true, 1, *b);
                self.op(".inst.w 0xeeb40a60 @ vcmp.f32 s0, s1");
                self.op(".inst.w 0xeef1fa10 @ vmrs APSR_nzcv, FPSCR");
                // Unordered sets C and V. Signed LT/LE would accept NaNs.
                let (yes, no) = match cond {
                    FloatCC::Eq => ("eq", "ne"),
                    FloatCC::Ne => ("ne", "eq"),
                    FloatCC::Lt => ("lo", "hs"),
                    FloatCC::Le => ("ls", "hi"),
                    FloatCC::Gt => ("gt", "le"),
                    FloatCC::Ge => ("ge", "lt"),
                    FloatCC::Ord => ("vc", "vs"),
                    FloatCC::Uno => ("vs", "vc"),
                };
                self.boolean(yes, no);
            }
            InstData::Select { args: [test, a, b] } => {
                self.word(*test)?;
                self.load(0, *a);
                self.load(1, *b);
                self.load(2, *test);
                self.op("cmp r2, #0");
                self.op("it eq");
                self.op("moveq r0, r1");
            }
            InstData::Call { func, args } => {
                let callee = f.callee(*func);
                for ((loc, param), &arg) in arguments(&callee.sig).zip(&callee.sig.params).zip(args)
                {
                    let reg = match loc {
                        Location::Single(s) => {
                            self.fp_slot(true, s, arg);
                            continue;
                        }
                        Location::Core(r) => r,
                        Location::Stack(_) => 4,
                    };
                    self.load(reg, arg);
                    if param.ext == ArgExt::Sext {
                        self.sign_extend(reg, f.value_type(arg))?;
                    }
                    if let Location::Stack(offset) = loc {
                        self.op(format!("str r4, [sp, #{offset}]"));
                    }
                }
                self.op(format!("bl {}", callee.name));
                if callee
                    .sig
                    .returns
                    .first()
                    .is_some_and(|p| p.ty == Type::F32)
                {
                    self.fp_result();
                }
            }
            InstData::Jump { dest } => self.edge(dest),
            InstData::Brif { cond, dests } => {
                self.word(*cond)?;
                self.load(0, *cond);
                self.op("cmp r0, #0");
                let no = format!(".Lthumb_{}_else_{id}", self.index);
                self.op(format!("beq {no}"));
                self.edge(&dests[0]);
                self.lines.push(format!("{no}:"));
                self.edge(&dests[1]);
            }
            InstData::Return { args } => {
                if let Some(&result) = args.first() {
                    if f.value_type(result) == Type::F32 {
                        self.fp_slot(true, 0, result);
                    } else {
                        self.load(0, result);
                    }
                    if f.sig.returns[0].ext == ArgExt::Sext {
                        self.sign_extend(0, f.value_type(result))?;
                    }
                }
                if self.frame != 0 {
                    self.op(format!("add sp, #{}", self.frame));
                }
                self.op("pop {r4, pc}");
            }
            _ => return Err(format!("unsupported Thumb instruction {data:?}")),
        }
        Ok(())
    }

    // In the frame, narrow values always have zero high bits. Extend
    // signed values at ABI boundaries and before signed operations.
    fn narrow(&mut self, reg: usize, ty: Type) {
        match ty {
            Type::I8 => self.op(format!("uxtb r{reg}, r{reg}")),
            Type::I16 => self.op(format!("uxth r{reg}, r{reg}")),
            _ => {}
        }
    }

    fn sign_extend(&mut self, reg: usize, ty: Type) -> Result<(), String> {
        match ty {
            Type::I8 => self.op(format!("sxtb r{reg}, r{reg}")),
            Type::I16 => self.op(format!("sxth r{reg}, r{reg}")),
            Type::I32 => {}
            _ => return Err(format!("cannot sign-extend {ty} on Thumb")),
        }
        Ok(())
    }
}

fn suffix(ty: Type) -> Result<&'static str, String> {
    match ty {
        Type::I8 => Ok("b"),
        Type::I16 => Ok("h"),
        Type::I32 | Type::Ptr | Type::F32 => Ok(""),
        _ => Err(format!("unsupported Thumb memory access {ty}")),
    }
}

fn condition(cond: IntCC) -> &'static str {
    match cond {
        IntCC::Eq => "eq",
        IntCC::Ne => "ne",
        IntCC::Slt => "lt",
        IntCC::Sle => "le",
        IntCC::Sgt => "gt",
        IntCC::Sge => "ge",
        IntCC::Ult => "lo",
        IntCC::Ule => "ls",
        IntCC::Ugt => "hi",
        IntCC::Uge => "hs",
    }
}
