//! Core WebAssembly output with opt-in fixed wasm32 memory. Signatures follow the
//! wasm32 C ABI, and undefined functions are imported from `env`. Runtime
//! placement is a separate opt-in.
mod runtime;
use keel_ir::{
    AbiParam, ArgExt, BinaryOp, Block, BlockCall, CallConv, ConvertOp, DataItem, DataLayout,
    EntityRef, FloatCC, Function, FunctionAttrs, Inst, InstData, IntCC, Intrinsic, Module, Purpose,
    Signature, Symbol, Type, UnaryOp, Value,
};
pub use runtime::Wasm32RuntimeOptions;
use std::collections::{HashMap, HashSet};
use wasm_encoder::{
    BlockType, CodeSection, ConstExpr, ElementSection, Elements, EntityType, ExportKind,
    ExportSection, FunctionSection, GlobalSection, GlobalType, Ieee32, Ieee64, ImportSection,
    Instruction as W, MemArg, MemorySection, MemoryType, RefType, TableSection, TableType,
    TypeSection, ValType,
};

/// WebAssembly 1.0 plus non-trapping float-to-int conversions, which match the
/// IR's saturating `fptosi`/`fptoui`, and bulk memory for `memcpy`, `memmove`
/// and `memset`. Both proposals are part of WebAssembly 2.0.
const FEATURES: wasmparser::WasmFeatures = wasmparser::WasmFeatures::WASM1
    .union(wasmparser::WasmFeatures::SATURATING_FLOAT_TO_INT)
    .union(wasmparser::WasmFeatures::BULK_MEMORY);

/// One explicitly requested function export; names are exact UTF-8 strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Export {
    pub name: String,
    pub function: String,
}

/// No implicit exports or host imports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub exports: Vec<Export>,
}

/// Explicit opt-in to one owned, unshared, exported wasm32 memory.
/// Initial and maximum size are both `pages` (64 KiB each, 0..=65536).
/// `export_name` must be nonempty and distinct from all function export names.
/// Function signatures may also pass pointers as i32.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wasm32MemoryOptions {
    pub scalar: Options,
    pub pages: u32,
    pub export_name: String,
}

/// A verifier, unsupported-contract, or binary-validation failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic(pub String);
impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Diagnostic {}
fn reject(message: impl Into<String>) -> Diagnostic {
    Diagnostic(message.into())
}
fn wide(t: Type) -> bool {
    matches!(t, Type::I32 | Type::I64)
}
/// i8 and i16 values live zero-extended in i32 locals.
fn narrow(t: Type) -> bool {
    matches!(t, Type::I8 | Type::I16)
}
fn local_type(t: Type) -> Result<ValType, Diagnostic> {
    match t {
        Type::I8 | Type::I16 | Type::I32 | Type::Ptr => Ok(ValType::I32),
        Type::I64 => Ok(ValType::I64),
        Type::F32 => Ok(ValType::F32),
        Type::F64 => Ok(ValType::F64),
        _ => Err(reject(format!("unsupported value type {t}"))),
    }
}
fn check_value_type(t: Type, memory: bool) -> Result<(), Diagnostic> {
    if !memory && matches!(t, Type::I16 | Type::Ptr) {
        return Err(reject(format!("unsupported value type {t}")));
    }
    local_type(t).map(|_| ())
}
fn memory_bytes(t: Type) -> Option<u64> {
    match t {
        Type::Ptr => Some(DataLayout::WASM32.pointer_bytes()),
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::F32 | Type::F64 => {
            t.bytes().map(u64::from)
        }
        _ => None,
    }
}
fn float(t: Type) -> bool {
    matches!(t, Type::F32 | Type::F64)
}
/// The instruction for a conversion that involves a float. Narrow integer
/// sources are first widened to i32. Float-to-integer conversions saturate and
/// map NaN to zero, as the IR defines them.
fn float_conversion(op: ConvertOp, from: Type, to: Type) -> Option<W<'static>> {
    use ConvertOp::*;
    use Type::{F32, F64, I32, I64};
    let from = if matches!(op, Sitofp | Uitofp) && narrow(from) {
        I32
    } else {
        from
    };
    Some(match (op, from, to) {
        (Fpext, F32, F64) => W::F64PromoteF32,
        (Fptrunc, F64, F32) => W::F32DemoteF64,
        (Fptosi, F32, I32) => W::I32TruncSatF32S,
        (Fptosi, F64, I32) => W::I32TruncSatF64S,
        (Fptosi, F32, I64) => W::I64TruncSatF32S,
        (Fptosi, F64, I64) => W::I64TruncSatF64S,
        (Fptoui, F32, I32) => W::I32TruncSatF32U,
        (Fptoui, F64, I32) => W::I32TruncSatF64U,
        (Fptoui, F32, I64) => W::I64TruncSatF32U,
        (Fptoui, F64, I64) => W::I64TruncSatF64U,
        (Sitofp, I32, F32) => W::F32ConvertI32S,
        (Sitofp, I64, F32) => W::F32ConvertI64S,
        (Sitofp, I32, F64) => W::F64ConvertI32S,
        (Sitofp, I64, F64) => W::F64ConvertI64S,
        (Uitofp, I32, F32) => W::F32ConvertI32U,
        (Uitofp, I64, F32) => W::F32ConvertI64U,
        (Uitofp, I32, F64) => W::F64ConvertI32U,
        (Uitofp, I64, F64) => W::F64ConvertI64U,
        (Bitcast, I32, F32) => W::F32ReinterpretI32,
        (Bitcast, F32, I32) => W::I32ReinterpretF32,
        (Bitcast, I64, F64) => W::F64ReinterpretI64,
        (Bitcast, F64, I64) => W::I64ReinterpretF64,
        _ => return None,
    })
}
fn float_unary(op: UnaryOp, t: Type) -> Option<W<'static>> {
    use UnaryOp::*;
    Some(match (op, t) {
        (Fneg, Type::F32) => W::F32Neg,
        (Fneg, Type::F64) => W::F64Neg,
        (Fabs, Type::F32) => W::F32Abs,
        (Fabs, Type::F64) => W::F64Abs,
        (Fsqrt, Type::F32) => W::F32Sqrt,
        (Fsqrt, Type::F64) => W::F64Sqrt,
        (Fceil, Type::F32) => W::F32Ceil,
        (Fceil, Type::F64) => W::F64Ceil,
        (Ffloor, Type::F32) => W::F32Floor,
        (Ffloor, Type::F64) => W::F64Floor,
        (Ftrunc, Type::F32) => W::F32Trunc,
        (Ftrunc, Type::F64) => W::F64Trunc,
        (Fnearest, Type::F32) => W::F32Nearest,
        (Fnearest, Type::F64) => W::F64Nearest,
        _ => return None,
    })
}
/// `ord` and `uno` have no single instruction, so they return `None`; the
/// emitter tests each operand against itself.
fn float_comparison(cc: FloatCC, t: Type) -> Option<W<'static>> {
    use FloatCC::*;
    Some(match (cc, t) {
        (Eq, Type::F32) => W::F32Eq,
        (Eq, Type::F64) => W::F64Eq,
        (Ne, Type::F32) => W::F32Ne,
        (Ne, Type::F64) => W::F64Ne,
        (Lt, Type::F32) => W::F32Lt,
        (Lt, Type::F64) => W::F64Lt,
        (Le, Type::F32) => W::F32Le,
        (Le, Type::F64) => W::F64Le,
        (Gt, Type::F32) => W::F32Gt,
        (Gt, Type::F64) => W::F64Gt,
        (Ge, Type::F32) => W::F32Ge,
        (Ge, Type::F64) => W::F64Ge,
        _ => return None,
    })
}
fn conversion(op: ConvertOp, from: Type, to: Type) -> bool {
    match op {
        ConvertOp::IntToPtr => (from, to) == (Type::I64, Type::Ptr),
        ConvertOp::PtrToInt => (from, to) == (Type::Ptr, Type::I64),
        ConvertOp::Sext | ConvertOp::Uext | ConvertOp::Trunc => {
            matches!(from, Type::I8 | Type::I16 | Type::I32 | Type::I64)
                && matches!(to, Type::I8 | Type::I16 | Type::I32 | Type::I64)
        }
        _ => false,
    }
}
/// The wasm32 C ABI (BasicCABI): pointers and i8/i16 cross as i32. A narrow
/// value's `ext` says how the caller widens it; the callee masks it again.
fn signature(sig: &Signature, memory: bool) -> Result<(), Diagnostic> {
    let param = |p: &keel_ir::AbiParam| {
        p.purpose == Purpose::Normal
            && check_value_type(p.ty, memory).is_ok()
            && (p.ext == ArgExt::None || narrow(p.ty))
    };
    if sig.variadic
        || sig.returns_twice
        || sig.cc != CallConv::C
        || sig.x86_vector_abi.is_some()
        || sig.returns.len() > 1
        || !sig.params.iter().chain(&sig.returns).all(param)
    {
        return Err(reject(format!("unsupported signature {sig}")));
    }
    Ok(())
}
fn attrs(a: &FunctionAttrs) -> Result<(), Diagnostic> {
    if a.align.is_some() {
        return Err(reject("native function alignment is unavailable on wasm32"));
    }
    if a.weak || a.constructor || a.destructor || a.used || a.retain || a.section.is_some() {
        return Err(reject("unsupported linkage/lifecycle/section attributes"));
    }
    Ok(())
}
fn binary(op: BinaryOp, t: Type) -> Option<W<'static>> {
    use BinaryOp::*;
    if narrow(t) {
        return matches!(op, Iadd | Isub | Imul | And | Or | Xor)
            .then(|| binary(op, Type::I32).unwrap());
    }
    Some(match (op, t) {
        (Iadd, Type::I32) => W::I32Add,
        (Iadd, Type::I64) => W::I64Add,
        (Isub, Type::I32) => W::I32Sub,
        (Isub, Type::I64) => W::I64Sub,
        (Imul, Type::I32) => W::I32Mul,
        (Imul, Type::I64) => W::I64Mul,
        (Udiv, Type::I32) => W::I32DivU,
        (Udiv, Type::I64) => W::I64DivU,
        (Sdiv, Type::I32) => W::I32DivS,
        (Sdiv, Type::I64) => W::I64DivS,
        (Urem, Type::I32) => W::I32RemU,
        (Urem, Type::I64) => W::I64RemU,
        (Srem, Type::I32) => W::I32RemS,
        (Srem, Type::I64) => W::I64RemS,
        (And, Type::I32) => W::I32And,
        (And, Type::I64) => W::I64And,
        (Or, Type::I32) => W::I32Or,
        (Or, Type::I64) => W::I64Or,
        (Xor, Type::I32) => W::I32Xor,
        (Xor, Type::I64) => W::I64Xor,
        (Shl, Type::I32) => W::I32Shl,
        (Shl, Type::I64) => W::I64Shl,
        (Ushr, Type::I32) => W::I32ShrU,
        (Ushr, Type::I64) => W::I64ShrU,
        (Sshr, Type::I32) => W::I32ShrS,
        (Sshr, Type::I64) => W::I64ShrS,
        (Rotl, Type::I32) => W::I32Rotl,
        (Rotl, Type::I64) => W::I64Rotl,
        (Rotr, Type::I32) => W::I32Rotr,
        (Rotr, Type::I64) => W::I64Rotr,
        (Fadd, Type::F32) => W::F32Add,
        (Fadd, Type::F64) => W::F64Add,
        (Fsub, Type::F32) => W::F32Sub,
        (Fsub, Type::F64) => W::F64Sub,
        (Fmul, Type::F32) => W::F32Mul,
        (Fmul, Type::F64) => W::F64Mul,
        (Fdiv, Type::F32) => W::F32Div,
        (Fdiv, Type::F64) => W::F64Div,
        // Wasm min/max propagate NaN and order -0 below +0, like the IR.
        (Fmin, Type::F32) => W::F32Min,
        (Fmin, Type::F64) => W::F64Min,
        (Fmax, Type::F32) => W::F32Max,
        (Fmax, Type::F64) => W::F64Max,
        (Fcopysign, Type::F32) => W::F32Copysign,
        (Fcopysign, Type::F64) => W::F64Copysign,
        _ => return None,
    })
}
fn comparison(cc: IntCC, t: Type) -> Option<W<'static>> {
    use IntCC::*;
    // Pointer relations use normalized unsigned wasm32 address bits. Signed
    // pointer predicates have no accepted contract in this profile.
    if t == Type::Ptr {
        return matches!(cc, Eq | Ne | Ult | Ule | Ugt | Uge)
            .then(|| comparison(cc, Type::I32).unwrap());
    }
    if narrow(t) {
        return comparison(cc, Type::I32);
    }
    Some(match (cc, t) {
        (Eq, Type::I32) => W::I32Eq,
        (Eq, Type::I64) => W::I64Eq,
        (Ne, Type::I32) => W::I32Ne,
        (Ne, Type::I64) => W::I64Ne,
        (Slt, Type::I32) => W::I32LtS,
        (Slt, Type::I64) => W::I64LtS,
        (Sle, Type::I32) => W::I32LeS,
        (Sle, Type::I64) => W::I64LeS,
        (Sgt, Type::I32) => W::I32GtS,
        (Sgt, Type::I64) => W::I64GtS,
        (Sge, Type::I32) => W::I32GeS,
        (Sge, Type::I64) => W::I64GeS,
        (Ult, Type::I32) => W::I32LtU,
        (Ult, Type::I64) => W::I64LtU,
        (Ule, Type::I32) => W::I32LeU,
        (Ule, Type::I64) => W::I64LeU,
        (Ugt, Type::I32) => W::I32GtU,
        (Ugt, Type::I64) => W::I64GtU,
        (Uge, Type::I32) => W::I32GeU,
        (Uge, Type::I64) => W::I64GeU,
        _ => return None,
    })
}

/// Verify the entire input, preflight every laid-out instruction and all call
/// contracts (including unused declarations), then encode and independently
/// validate a complete core module. Errors never publish partial bytes.
pub fn emit_module(module: &Module, options: &Options) -> Result<Vec<u8>, Diagnostic> {
    emit(module, options, None, None, None)
}

/// Emit raw, unoptimized IR with fixed wasm32 memory. Pointer parameters and
/// results cross every function boundary as i32 addresses.
pub fn emit_wasm32_memory_module(
    module: &Module,
    options: &Wasm32MemoryOptions,
) -> Result<Vec<u8>, Diagnostic> {
    validate_memory_options(options)?;
    emit(module, &options.scalar, Some(options), None, None)
}

fn validate_memory_options(options: &Wasm32MemoryOptions) -> Result<(), Diagnostic> {
    // Wide arithmetic also handles the valid 4 GiB maximum on 32-bit hosts.
    let bytes = u64::from(options.pages) * 65536;
    if bytes > (1u64 << 32) {
        return Err(reject("wasm32 memory pages must be in 0..=65536"));
    }
    if options.export_name.is_empty() {
        return Err(reject("memory export name must be nonempty"));
    }
    if options
        .scalar
        .exports
        .iter()
        .any(|e| e.name == options.export_name)
    {
        return Err(reject("memory export name collides with a function export"));
    }
    Ok(())
}

/// Emit raw wasm32 IR with static data and a bounded owned-memory runtime.
/// See `Wasm32RuntimeOptions` for placement and trap lifetime requirements.
pub fn emit_wasm32_runtime_module(
    module: &Module,
    options: &Wasm32RuntimeOptions,
) -> Result<Vec<u8>, Diagnostic> {
    let (placement, prepared) = prepare_runtime(module, options)?;
    encode(
        module,
        &options.memory.scalar,
        Some(&options.memory),
        Some(&placement),
        Some(options),
        prepared,
    )
}

/// Check admission to the bounded wasm32 runtime profile without encoding.
/// This checks the real module, placement, exports, calls and static frames;
/// it neither mutates the input nor validates a generated Wasm binary.
pub fn validate_wasm32_runtime_module(
    module: &Module,
    options: &Wasm32RuntimeOptions,
) -> Result<(), Diagnostic> {
    prepare_runtime(module, options).map(|_| ())
}

struct Prepared<'a> {
    /// Function indices: imports first, then definitions.
    indices: HashMap<&'a str, u32>,
    frames: Option<Vec<runtime::Frame>>,
    table: Table<'a>,
    /// Functions imported from module `env` under their own names.
    imports: Vec<(&'a str, &'a Signature)>,
}

/// Functions whose address the module takes, in first-use order. A function
/// pointer is its slot in the module's one funcref table. Slot 0 stays null,
/// so a call through a null pointer traps.
#[derive(Default)]
pub(crate) struct Table<'a> {
    pub slots: HashMap<&'a str, u32>,
    order: Vec<&'a str>,
    /// Some function calls through a pointer.
    indirect: bool,
}
impl<'a> Table<'a> {
    fn new(module: &'a Module) -> Self {
        let mut table = Self::default();
        let data: HashSet<&str> = module.data.iter().map(|d| d.name.as_str()).collect();
        let functions: HashSet<&str> = module
            .functions
            .iter()
            .map(|f| f.name.as_str())
            .chain(module.decls.iter().map(|d| d.name.as_str()))
            .collect();
        for init in module.data.iter().filter_map(|d| d.init.as_ref()) {
            for item in &init.items {
                if let DataItem::Ptr { symbol, .. } = item
                    && !data.contains(symbol.as_str())
                    && functions.contains(symbol.as_str())
                {
                    table.add(symbol);
                }
            }
        }
        for f in &module.functions {
            for b in f.blocks() {
                for &i in f.block_insts(b) {
                    match f.inst_data(i) {
                        InstData::SymbolAddr {
                            symbol: Symbol::Func(callee),
                        } => table.add(&f.callee(*callee).name),
                        InstData::CallIndirect { .. } => table.indirect = true,
                        _ => {}
                    }
                }
            }
        }
        table
    }
    fn add(&mut self, name: &'a str) {
        if !self.slots.contains_key(name) {
            self.order.push(name);
            self.slots.insert(name, self.order.len() as u32);
        }
    }
    fn needed(&self) -> bool {
        self.indirect || !self.order.is_empty()
    }
}

/// A WebAssembly function type: parameter and result value types.
type FuncType = (Vec<ValType>, Vec<ValType>);
fn func_type(sig: &Signature) -> FuncType {
    let types = |params: &[AbiParam]| params.iter().map(|p| local_type(p.ty).unwrap()).collect();
    (types(&sig.params), types(&sig.returns))
}

/// What every function body needs from the whole module.
struct Context<'a> {
    indices: HashMap<&'a str, u32>,
    types: HashMap<FuncType, u32>,
    table: Table<'a>,
}

fn prepare_runtime<'a>(
    module: &'a Module,
    options: &Wasm32RuntimeOptions,
) -> Result<(runtime::Placement<'a>, Prepared<'a>), Diagnostic> {
    validate_memory_options(&options.memory)?;
    let table = Table::new(module);
    let placement = runtime::Placement::new(module, options, &table.slots)?;
    let prepared = prepare(module, &options.memory.scalar, true, true, true, table)?;
    Ok((placement, prepared))
}

fn emit(
    module: &Module,
    options: &Options,
    memory: Option<&Wasm32MemoryOptions>,
    placement: Option<&runtime::Placement<'_>>,
    runtime: Option<&Wasm32RuntimeOptions>,
) -> Result<Vec<u8>, Diagnostic> {
    let prepared = prepare(
        module,
        options,
        memory.is_some(),
        placement.is_some(),
        runtime.is_some(),
        Table::new(module),
    )?;
    encode(module, options, memory, placement, runtime, prepared)
}

fn prepare<'a>(
    module: &'a Module,
    options: &Options,
    has_memory: bool,
    has_placement: bool,
    has_runtime: bool,
    table: Table<'a>,
) -> Result<Prepared<'a>, Diagnostic> {
    if let Some((name, _)) = module.x86_target_feature_request() {
        return Err(reject(format!(
            "@{name}: x86 function target features require x86_64-unknown-linux-gnu"
        )));
    }
    if let Some((name, contract)) = module.special_entry_contract() {
        return Err(reject(format!(
            "@{name}: {contract} function entry/return lowering is not implemented"
        )));
    }
    let verified = if has_placement {
        keel_ir::verify_module_with_layout(module, DataLayout::WASM32)
    } else {
        keel_ir::verify_module(module)
    };
    verified.map_err(|errors| {
        reject(
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    })?;
    if !has_placement && !module.data.is_empty() {
        return Err(reject("module data is unsupported"));
    }
    if !module.assembly.is_empty() {
        return Err(reject("module assembly is unsupported by WebAssembly"));
    }
    let defined: HashMap<_, _> = module
        .functions
        .iter()
        .map(|f| (f.name.as_str(), &f.sig))
        .collect();
    // A declaration without a definition is an import if anything uses it.
    let check_decl = |d: &keel_ir::FuncDecl| -> Result<(), Diagnostic> {
        signature(&d.sig, has_memory)?;
        attrs(&d.attrs)?;
        if defined
            .get(d.name.as_str())
            .is_some_and(|&sig| *sig != d.sig)
        {
            return Err(reject(format!("incompatible signature for @{}", d.name)));
        }
        Ok(())
    };
    for d in &module.decls {
        check_decl(d)?;
    }
    let mut names = HashSet::new();
    for e in &options.exports {
        if !names.insert(&e.name) {
            return Err(reject(format!("duplicate export {:?}", e.name)));
        }
        if !defined.contains_key(e.function.as_str()) {
            return Err(reject(format!(
                "export {:?} has no defined function @{}",
                e.name, e.function
            )));
        }
    }
    for f in &module.functions {
        let check = || -> Result<(), Diagnostic> {
            signature(&f.sig, has_memory)?;
            attrs(&f.attrs)?;
            if f.weak_odr
                || f.personality.is_some()
                || (!has_runtime && f.num_stack_slots() != 0)
                || (!has_placement && f.data_symbols().next().is_some())
                || (!has_memory && f.signatures().next().is_some())
            {
                return Err(reject(
                    "unsupported linkage, exception, stack, data, or indirect-call contract",
                ));
            }
            for (_, sig) in f.signatures() {
                signature(sig, has_memory)?;
            }
            for (_, d) in f.callees() {
                check_decl(d)?;
            }
            for b in f.blocks() {
                for &v in f.block_params(b) {
                    check_value_type(f.value_type(v), has_memory)?;
                }
                for &i in f.block_insts(b) {
                    let d = f.inst_data(i);
                    let ty = |v| f.value_type(f.resolve(v));
                    for &v in f.inst_results(i) {
                        check_value_type(f.value_type(v), has_memory)?;
                    }
                    let mut bad = None;
                    d.for_each_operand(|v| {
                        if let Err(e) = check_value_type(ty(v), has_memory) {
                            bad = Some(e);
                        }
                    });
                    if let Some(e) = bad {
                        return Err(e);
                    }
                    let supported = match d {
                        InstData::Iconst { ty, .. } => {
                            matches!(ty, Type::I8 | Type::I32 | Type::I64)
                                || (has_memory && *ty == Type::I16)
                        }
                        InstData::Fconst { ty, .. } => float(*ty),
                        InstData::Unary { op, arg } => {
                            matches!(op, UnaryOp::Ineg | UnaryOp::Bnot)
                                && (wide(ty(*arg)) || narrow(ty(*arg)))
                                || float_unary(*op, ty(*arg)).is_some()
                        }
                        InstData::Binary { op, args } => {
                            binary(*op, ty(args[0])).is_some()
                                || (has_memory && *op == BinaryOp::Ptradd)
                        }
                        InstData::Icmp { cond, args } => {
                            comparison(*cond, ty(args[0])).is_some()
                                && (has_memory || ty(args[0]) != Type::Ptr)
                        }
                        InstData::Convert { op, ty: to, arg } => {
                            has_memory && conversion(*op, ty(*arg), *to)
                                || float_conversion(*op, ty(*arg), *to).is_some()
                        }
                        InstData::Fcmp { args, .. } => float(ty(args[0])),
                        InstData::Load { ty, flags, .. } => {
                            has_memory
                                && memory_bytes(*ty).is_some()
                                && flags.align.is_power_of_two()
                        }
                        InstData::Store { value, flags, .. } => {
                            has_memory
                                && memory_bytes(ty(*value)).is_some()
                                && flags.align.is_power_of_two()
                        }
                        InstData::StackAddr { .. } => has_runtime,
                        InstData::Intrinsic { id, .. } => {
                            d.is_lifetime_marker()
                                || has_memory
                                    && matches!(
                                        id,
                                        Intrinsic::Memcpy | Intrinsic::Memmove | Intrinsic::Memset
                                    )
                        }
                        InstData::SymbolAddr {
                            symbol: Symbol::Data(_),
                        } => has_placement,
                        InstData::SymbolAddr {
                            symbol: Symbol::Func(_),
                        } => has_memory,
                        InstData::CallIndirect { args, .. } => {
                            has_memory && !args.has_explicit_abi()
                        }
                        InstData::Select { .. }
                        | InstData::Jump { .. }
                        | InstData::Brif { .. }
                        | InstData::Return { .. } => true,
                        InstData::Switch { arg, .. } => wide(ty(*arg)),
                        InstData::Call { args, .. } => !args.has_explicit_abi(),
                        _ => false,
                    };
                    if !supported {
                        return Err(reject(format!("{i}: unsupported instruction {d:?}")));
                    }
                }
            }
            Ok(())
        };
        check().map_err(|e| reject(format!("@{}: {e}", f.name)))?;
    }
    // Complete frame preflight for every function before encoding any body.
    let frames = has_runtime
        .then(|| {
            module
                .functions
                .iter()
                .map(runtime::Frame::new)
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    // Undefined functions that code calls or whose address anything takes,
    // in first-use order. Unused declarations import nothing.
    let mut imports: Vec<(&str, &Signature)> = Vec::new();
    let mut import = |name: &'a str, sig: &'a Signature| -> Result<(), Diagnostic> {
        if defined.contains_key(name) {
            return Ok(());
        }
        match imports.iter().find(|(n, _)| *n == name) {
            Some((_, other)) if *other != sig => {
                Err(reject(format!("incompatible signature for @{name}")))
            }
            Some(_) => Ok(()),
            None => {
                imports.push((name, sig));
                Ok(())
            }
        }
    };
    for f in &module.functions {
        for b in f.blocks() {
            for &i in f.block_insts(b) {
                if let InstData::Call { func, .. }
                | InstData::SymbolAddr {
                    symbol: Symbol::Func(func),
                } = f.inst_data(i)
                {
                    let callee = f.callee(*func);
                    import(&callee.name, &callee.sig)?;
                }
            }
        }
    }
    for &name in &table.order {
        // Only a declaration gives a data-only reference its signature.
        let decl = module.decls.iter().find(|d| d.name == name);
        match decl {
            Some(d) => import(name, &d.sig)?,
            None if defined.contains_key(name) => {}
            None => return Err(reject(format!("address of undefined function @{name}"))),
        }
    }
    let indices = imports
        .iter()
        .map(|&(name, _)| name)
        .chain(module.functions.iter().map(|f| f.name.as_str()))
        .enumerate()
        .map(|(i, name)| (name, i as u32))
        .collect();
    Ok(Prepared {
        indices,
        frames,
        table,
        imports,
    })
}

fn encode(
    module: &Module,
    options: &Options,
    memory: Option<&Wasm32MemoryOptions>,
    placement: Option<&runtime::Placement<'_>>,
    runtime: Option<&Wasm32RuntimeOptions>,
    prepared: Prepared<'_>,
) -> Result<Vec<u8>, Diagnostic> {
    let Prepared {
        indices,
        frames,
        table,
        imports,
    } = prepared;
    // Each distinct function type once, so call_indirect can name it.
    let mut types = TypeSection::new();
    let mut type_indices = HashMap::new();
    let mut intern = |sig: &Signature| {
        let ty = func_type(sig);
        let next = type_indices.len() as u32;
        *type_indices.entry(ty.clone()).or_insert_with(|| {
            types.ty().function(ty.0, ty.1);
            next
        })
    };
    let mut import_section = ImportSection::new();
    for (name, sig) in &imports {
        import_section.import("env", name, EntityType::Function(intern(sig)));
    }
    let mut functions = FunctionSection::new();
    for f in &module.functions {
        functions.function(intern(&f.sig));
        for (_, sig) in f.signatures() {
            intern(sig);
        }
    }
    let cx = Context {
        indices,
        types: type_indices,
        table,
    };
    let mut exports = ExportSection::new();
    let mut code = CodeSection::new();
    for (i, f) in module.functions.iter().enumerate() {
        let frame = frames.as_ref().map(|frames| &frames[i]);
        code.function(&Body::new(f, &cx, placement, frame, runtime)?.emit());
    }
    for e in &options.exports {
        exports.export(&e.name, ExportKind::Func, cx.indices[e.function.as_str()]);
    }
    let mut output = wasm_encoder::Module::new();
    output.section(&types);
    if !imports.is_empty() {
        output.section(&import_section);
    }
    output.section(&functions);
    let slots = cx.table.order.len() as u64 + 1;
    if cx.table.needed() {
        let mut tables = TableSection::new();
        tables.table(TableType {
            element_type: RefType::FUNCREF,
            table64: false,
            minimum: slots,
            maximum: Some(slots),
            shared: false,
        });
        output.section(&tables);
    }
    if let Some(memory) = memory {
        let mut memories = MemorySection::new();
        memories.memory(MemoryType {
            minimum: u64::from(memory.pages),
            maximum: Some(u64::from(memory.pages)),
            memory64: false,
            shared: false,
            page_size_log2: None,
        });
        output.section(&memories);
        exports.export(&memory.export_name, ExportKind::Memory, 0);
    }
    if let Some(runtime) = runtime {
        let mut globals = GlobalSection::new();
        globals.global(
            GlobalType {
                val_type: ValType::I32,
                mutable: true,
                shared: false,
            },
            &ConstExpr::i32_const(runtime.stack_top as i32),
        );
        output.section(&globals);
    }
    output.section(&exports);
    if !cx.table.order.is_empty() {
        let functions: Vec<u32> = cx.table.order.iter().map(|f| cx.indices[f]).collect();
        let mut elements = ElementSection::new();
        elements.active(
            None,
            &ConstExpr::i32_const(1),
            Elements::Functions(functions.into()),
        );
        output.section(&elements);
    }
    output.section(&code);
    if let Some(placement) = placement {
        output.section(&placement.segments(module, u64::from(memory.unwrap().pages) * 65536));
    }
    let bytes = output.finish();
    // Keep the output contract independent of the validator's evolving defaults.
    wasmparser::Validator::new_with_features(FEATURES)
        .validate_all(&bytes)
        .map_err(|e| reject(format!("generated binary failed validation: {e}")))?;
    Ok(bytes)
}

// Buffer only a raw local.set. Every other operator is an adjacency barrier.
// No instructions move across a barrier, including structured control or traps.
struct InstructionOutput {
    function: wasm_encoder::Function,
    pending_set: Option<u32>,
}
impl InstructionOutput {
    fn new(declarations: Vec<(u32, ValType)>) -> Self {
        Self {
            function: wasm_encoder::Function::new(declarations),
            pending_set: None,
        }
    }
    fn op(&mut self, op: W<'_>) {
        if let Some(local) = self.pending_set.take() {
            if matches!(op, W::LocalGet(index) if index == local) {
                self.function.instruction(&W::LocalTee(local));
                return;
            }
            self.function.instruction(&W::LocalSet(local));
        }
        if let W::LocalSet(local) = op {
            self.pending_set = Some(local);
        } else {
            self.function.instruction(&op);
        }
    }
    fn finish(mut self) -> wasm_encoder::Function {
        if let Some(local) = self.pending_set.take() {
            self.function.instruction(&W::LocalSet(local));
        }
        self.function
    }
}

#[cfg(test)]
#[path = "../tests/support/adjacent_tee_output.rs"]
mod adjacent_tee_output_tests;

/// The structured control that carries a function's edges.
///
/// Blocks keep their layout order. A forward edge leaves the `block` that ends
/// just before its target, or falls through to the next block. If some edge goes
/// backward, one `loop` surrounds the function, and a `br_table` at its head
/// enters the block that the program counter names. No edge costs more than one
/// table jump.
struct Control {
    position: HashMap<Block, usize>,
    /// For each layout position, the number of labels that end before an earlier
    /// position. The last entry counts all labels.
    labels: Vec<u32>,
    /// Layout positions the `br_table` enters, in order, or none without a loop.
    /// The first is the entry block.
    entries: Vec<usize>,
}
impl Control {
    fn new(ir: &Function) -> Self {
        let position: HashMap<_, _> = ir.blocks().enumerate().map(|(n, b)| (b, n)).collect();
        let mut labelled = vec![false; position.len()];
        let mut entered = vec![false; position.len()];
        for (from, b) in ir.blocks().enumerate() {
            let Some(&last) = ir.block_insts(b).last() else {
                continue;
            };
            let branch = ir.inst_data(last);
            let fallthrough = last_edge(branch, &position, from);
            for (n, dest) in branch.branch_dests().iter().enumerate() {
                let to = position[&dest.block];
                if to <= from {
                    entered[to] = true;
                    entered[0] = true;
                }
                labelled[to] |= to > from + 1 || to == from + 1 && n != fallthrough;
            }
        }
        let mut labels = vec![0];
        for (label, entered) in labelled.iter().zip(&entered) {
            labels.push(labels.last().unwrap() + u32::from(label | entered));
        }
        Self {
            position,
            labels,
            entries: (0..entered.len()).filter(|&n| entered[n]).collect(),
        }
    }
    fn label(&self, at: usize) -> bool {
        self.labels[at] != self.labels[at + 1]
    }
    /// Branch depth from block `from` to the end of the label before `to`, which
    /// is later in the layout.
    fn depth(&self, from: usize, to: usize) -> u32 {
        self.labels[to] - self.labels[from + 1]
    }
    /// Branch depth from block `from` to the dispatching loop.
    fn loop_depth(&self, from: usize) -> u32 {
        self.labels.last().unwrap() - self.labels[from + 1]
    }
}
/// The edge to emit last, which needs no branch if it enters the next block.
fn last_edge(branch: &InstData, position: &HashMap<Block, usize>, from: usize) -> usize {
    let next = |dest: &BlockCall| position[&dest.block] == from + 1;
    match branch {
        InstData::Brif { dests, .. } if next(&dests[1]) || !next(&dests[0]) => 1,
        _ => 0,
    }
}

// Only adjacent, exact low-bit cast chains are represented by their i32 source.
// This is emission bookkeeping, not an IR rewrite or a native pointer identity.
#[derive(Default)]
struct LowBitCasts {
    skipped: HashSet<Inst>,
    sources: HashMap<Inst, Value>,
}
impl LowBitCasts {
    fn new(ir: &Function) -> Self {
        let mut uses = vec![0u8; ir.num_values()];
        let mut aliased = vec![false; ir.num_values()];
        for n in 0..ir.num_values() {
            let raw = Value::new(n);
            let resolved = ir.resolve(raw);
            if raw != resolved {
                aliased[n] = true;
                aliased[resolved.index()] = true;
            }
        }
        for b in ir.blocks() {
            for &i in ir.block_insts(b) {
                ir.inst_data(i).for_each_operand(|v| {
                    let count = &mut uses[ir.resolve(v).index()];
                    *count = count.saturating_add(1);
                });
            }
        }
        let mut result = Self::default();
        // Fixed patterns bound each candidate to four instructions. Adjacency
        // also prevents moving reads across calls, effects, or block edges.
        for b in ir.blocks() {
            let insts = ir.block_insts(b);
            for (start, &first) in insts.iter().enumerate() {
                let pattern: &[(ConvertOp, Type)] = match ir.inst_data(first) {
                    InstData::Convert {
                        op: ConvertOp::Uext,
                        ty: Type::I64,
                        arg,
                    } if ir.value_type(*arg) == Type::I32 => &[
                        (ConvertOp::Uext, Type::I64),
                        (ConvertOp::Trunc, Type::I32),
                        (ConvertOp::Uext, Type::I64),
                        (ConvertOp::IntToPtr, Type::Ptr),
                    ],
                    InstData::Convert {
                        op: ConvertOp::PtrToInt,
                        ty: Type::I64,
                        ..
                    } => &[
                        (ConvertOp::PtrToInt, Type::I64),
                        (ConvertOp::Trunc, Type::I32),
                    ],
                    _ => continue,
                };
                let Some(chain) = insts.get(start..start + pattern.len()) else {
                    continue;
                };
                let InstData::Convert { arg: source, .. } = ir.inst_data(first) else {
                    unreachable!()
                };
                let mut previous = *source;
                let matches =
                    chain
                        .iter()
                        .zip(pattern)
                        .enumerate()
                        .all(|(n, (&i, &(want_op, want_ty)))| {
                            let InstData::Convert { op, ty, arg } = ir.inst_data(i) else {
                                return false;
                            };
                            let values = ir.inst_results(i);
                            if *op != want_op
                                || *ty != want_ty
                                || *arg != previous
                                || values.len() != 1
                            {
                                return false;
                            }
                            let value = values[0];
                            previous = value;
                            n + 1 == pattern.len()
                                || (!aliased[value.index()] && uses[value.index()] == 1)
                        });
                if matches {
                    result
                        .skipped
                        .extend(chain[..chain.len() - 1].iter().copied());
                    result.sources.insert(*chain.last().unwrap(), *source);
                }
            }
        }
        result
    }
}

struct Body<'a> {
    ir: &'a Function,
    cx: &'a Context<'a>,
    placement: Option<&'a runtime::Placement<'a>>,
    frame: Option<&'a runtime::Frame>,
    runtime: Option<&'a Wasm32RuntimeOptions>,
    saved_sp: u32,
    frame_base: u32,
    locals: Vec<Option<u32>>,
    low_bit_casts: LowBitCasts,
    control: Control,
    pc: u32,
    out: InstructionOutput,
}
impl<'a> Body<'a> {
    fn new(
        ir: &'a Function,
        cx: &'a Context<'a>,
        placement: Option<&'a runtime::Placement<'a>>,
        frame: Option<&'a runtime::Frame>,
        runtime: Option<&'a Wasm32RuntimeOptions>,
    ) -> Result<Self, Diagnostic> {
        let mut locals = vec![None; ir.num_values()];
        let entry = ir.entry_block().unwrap();
        for (n, &v) in ir.block_params(entry).iter().enumerate() {
            locals[v.index()] = Some(n as u32);
        }
        let low_bit_casts = LowBitCasts::new(ir);
        let mut declared = Vec::new();
        let mut declare = |ty| {
            declared.push((1, ty));
            (ir.sig.params.len() + declared.len() - 1) as u32
        };
        // A value that only its own block reads gives its local back after the
        // last read. Reads resolve aliases, but definitions keep raw values: an
        // aliased producer must never overwrite its replacement's local.
        let mut home = vec![None; ir.num_values()];
        let mut last_read = vec![None; ir.num_values()];
        let mut shared = vec![false; ir.num_values()];
        let reads = |i, read: &mut dyn FnMut(Value)| {
            ir.inst_data(i).for_each_operand(|v| read(ir.resolve(v)));
            if let Some(&source) = low_bit_casts.sources.get(&i) {
                read(ir.resolve(source));
            }
        };
        for b in ir.blocks() {
            for &v in ir.block_params(b) {
                shared[v.index()] = true;
            }
            for &i in ir.block_insts(b) {
                reads(i, &mut |v| {
                    shared[v.index()] |= home[v.index()] != Some(b);
                    last_read[v.index()] = Some(i);
                });
                for &v in ir.inst_results(i) {
                    home[v.index()] = Some(b);
                }
            }
        }
        let mut free: HashMap<ValType, Vec<u32>> = HashMap::new();
        for b in ir.blocks() {
            for &v in ir.block_params(b) {
                if locals[v.index()].is_none() {
                    locals[v.index()] = Some(declare(local_type(ir.value_type(v)).unwrap()));
                }
            }
            for &i in ir.block_insts(b) {
                // Every operand is read before a result is written, so a result
                // may take an operand's local. Clearing the marker releases an
                // operand that is read twice only once.
                reads(i, &mut |v| {
                    if !shared[v.index()] && last_read[v.index()] == Some(i) {
                        last_read[v.index()] = None;
                        let ty = local_type(ir.value_type(v)).unwrap();
                        free.entry(ty).or_default().extend(locals[v.index()]);
                    }
                });
                for &v in ir.inst_results(i) {
                    let ty = local_type(ir.value_type(v)).unwrap();
                    let free = free.entry(ty).or_default();
                    let reused = free.pop_if(|_| !shared[v.index()]);
                    let local = reused.unwrap_or_else(|| declare(ty));
                    locals[v.index()] = Some(local);
                    if !shared[v.index()] && last_read[v.index()].is_none() {
                        free.push(local);
                    }
                }
            }
        }
        let control = Control::new(ir);
        let pc = if control.entries.is_empty() {
            u32::MAX
        } else {
            declare(ValType::I32)
        };
        let (saved_sp, frame_base) = if runtime.is_some() {
            (declare(ValType::I32), declare(ValType::I32))
        } else {
            (u32::MAX, u32::MAX)
        };
        // The limit of the JavaScript API, which validators apply too.
        let count = ir.sig.params.len() + declared.len();
        if count > 50_000 {
            return Err(reject(format!(
                "@{}: function needs {count} WebAssembly locals; the limit is 50000",
                ir.name
            )));
        }
        Ok(Self {
            ir,
            cx,
            placement,
            frame,
            runtime,
            saved_sp,
            frame_base,
            locals,
            low_bit_casts,
            control,
            pc,
            out: InstructionOutput::new(declared),
        })
    }
    fn op(&mut self, op: W<'_>) {
        self.out.op(op);
    }
    fn get(&mut self, v: Value) {
        self.op(W::LocalGet(
            self.locals[self.ir.resolve(v).index()].unwrap(),
        ));
    }
    /// Push an i32 that is nonzero if `v` is, or if `v` is zero with `negate`.
    fn condition(&mut self, v: Value, negate: bool) {
        self.get(v);
        let wide = self.ir.value_type(v) == Type::I64;
        if wide {
            self.op(W::I64Eqz);
        }
        if wide != negate {
            self.op(W::I32Eqz);
        }
    }
    fn constant(&mut self, t: Type, imm: i64) {
        self.op(if t == Type::I64 {
            W::I64Const(imm)
        } else {
            W::I32Const(if t == Type::I8 {
                imm as u8 as i32
            } else if t == Type::I16 {
                imm as u16 as i32
            } else {
                imm as i32
            })
        });
    }
    /// Sign-extend the narrow value on the stack to all 32 bits. MVP shifts,
    /// rather than the proposal-only extend8/extend16.
    fn sign_extend(&mut self, ty: Type) {
        let shift = if ty == Type::I8 { 24 } else { 16 };
        self.op(W::I32Const(shift));
        self.op(W::I32Shl);
        self.op(W::I32Const(shift));
        self.op(W::I32ShrS);
    }
    /// Push call arguments or return values, widened as the ABI says.
    fn abi_values(&mut self, values: &[Value], params: &[AbiParam]) {
        for (&v, p) in values.iter().zip(params) {
            self.get(v);
            if narrow(p.ty) && p.ext == ArgExt::Sext {
                self.sign_extend(p.ty);
            }
        }
    }
    /// Clear the bits above a narrow type after arithmetic.
    fn normalize(&mut self, ty: Type) {
        if narrow(ty) {
            self.constant(ty, -1);
            self.op(W::I32And);
        }
    }
    fn memarg(ty: Type, align: u32) -> MemArg {
        // Alignment is a hint, never a requirement or a widened footprint.
        // Offset zero preserves ptradd's wrap before the bounds-checked access.
        MemArg {
            offset: 0,
            align: align.ilog2().min(memory_bytes(ty).unwrap().ilog2()),
            memory_index: 0,
        }
    }
    fn convert(&mut self, op: ConvertOp, to: Type, arg: Value) {
        let from = self.ir.value_type(arg);
        self.get(arg);
        match op {
            ConvertOp::IntToPtr => self.op(W::I32WrapI64),
            ConvertOp::PtrToInt => self.op(W::I64ExtendI32U),
            ConvertOp::Trunc => {
                if from == Type::I64 {
                    self.op(W::I32WrapI64);
                }
                self.normalize(to);
            }
            ConvertOp::Sext | ConvertOp::Uext => {
                if op == ConvertOp::Sext && narrow(from) {
                    self.sign_extend(from);
                    self.normalize(to);
                }
                if to == Type::I64 {
                    self.op(if op == ConvertOp::Sext {
                        W::I64ExtendI32S
                    } else {
                        W::I64ExtendI32U
                    });
                }
            }
            _ => unreachable!("preflight"),
        }
    }
    /// Take the edge from the block at layout position `from`, inside `nested`
    /// more control instructions. Outside of them it may fall through.
    fn edge(&mut self, edge: &BlockCall, from: usize, nested: u32) {
        // Snapshot every source on the operand stack, then pop in reverse.
        // This is a parallel copy, including cycles and self-edges; the stack
        // is empty again before the branch. Only the selected edge executes.
        for &v in &edge.args {
            self.get(v);
        }
        for &v in self.ir.block_params(edge.block).iter().rev() {
            self.op(W::LocalSet(self.locals[v.index()].unwrap()));
        }
        let to = self.control.position[&edge.block];
        if to <= from {
            let entry = self.control.entries.binary_search(&to).unwrap();
            self.op(W::I32Const(entry as i32));
            self.op(W::LocalSet(self.pc));
            self.op(W::Br(nested + self.control.loop_depth(from)));
        } else if nested != 0 || to != from + 1 {
            self.op(W::Br(nested + self.control.depth(from, to)));
        }
    }
    /// Take the edge if the condition on the stack is nonzero.
    fn edge_if(&mut self, edge: &BlockCall, from: usize) {
        let to = self.control.position[&edge.block];
        if edge.args.is_empty() && to > from {
            self.op(W::BrIf(self.control.depth(from, to)));
        } else {
            self.op(W::If(BlockType::Empty));
            self.edge(edge, from, 1);
            self.op(W::End);
        }
    }
    fn emit(mut self) -> wasm_encoder::Function {
        if let Some(runtime) = self.runtime {
            let size = self.frame.unwrap().size;
            self.op(W::GlobalGet(0));
            self.op(W::LocalSet(self.saved_sp));
            // Check unsigned underflow before subtracting. Neither failure path
            // updates SP or permits any frame store/address instruction.
            self.op(W::LocalGet(self.saved_sp));
            self.op(W::I32Const(size as i32));
            self.op(W::I32LtU);
            self.op(W::If(BlockType::Empty));
            self.op(W::Unreachable);
            self.op(W::End);
            self.op(W::LocalGet(self.saved_sp));
            self.op(W::I32Const(size as i32));
            self.op(W::I32Sub);
            self.op(W::LocalTee(self.frame_base));
            self.op(W::I32Const(runtime.stack_bottom as i32));
            self.op(W::I32LtU);
            self.op(W::If(BlockType::Empty));
            self.op(W::Unreachable);
            self.op(W::End);
            self.op(W::LocalGet(self.frame_base));
            self.op(W::GlobalSet(0));
        }
        // A host or a caller that sign-extends may pass any upper bits.
        for (n, p) in self.ir.sig.params.iter().enumerate() {
            if narrow(p.ty) {
                self.op(W::LocalGet(n as u32));
                self.normalize(p.ty);
                self.op(W::LocalSet(n as u32));
            }
        }
        let dispatch = !self.control.entries.is_empty();
        if dispatch {
            self.op(W::Loop(BlockType::Empty));
        }
        for _ in 0..*self.control.labels.last().unwrap() {
            self.op(W::Block(BlockType::Empty));
        }
        if dispatch {
            // No label has ended yet, so a label's number is its depth.
            let depths: Vec<_> = self
                .control
                .entries
                .iter()
                .map(|&to| self.control.labels[to])
                .collect();
            self.op(W::LocalGet(self.pc));
            self.op(W::BrTable(depths.as_slice().into(), depths[0]));
        }
        for (from, b) in self.ir.blocks().enumerate() {
            if self.control.label(from) {
                self.op(W::End);
            }
            for &i in self.ir.block_insts(b) {
                if self.low_bit_casts.skipped.contains(&i) {
                    continue;
                }
                match self.ir.inst_data(i) {
                    InstData::StackAddr { slot } => {
                        self.op(W::LocalGet(self.frame_base));
                        self.op(W::I32Const(
                            self.frame.unwrap().offsets[slot.index()] as i32,
                        ));
                        self.op(W::I32Add);
                    }
                    InstData::SymbolAddr {
                        symbol: Symbol::Func(callee),
                    } => {
                        let name = self.ir.callee(*callee).name.as_str();
                        self.op(W::I32Const(self.cx.table.slots[name] as i32));
                    }
                    InstData::SymbolAddr { symbol } => {
                        self.op(W::I32Const(
                            self.placement.unwrap().addresses[self.ir.symbol_name(*symbol)] as i32,
                        ));
                    }
                    InstData::Iconst { ty, imm } => self.constant(*ty, *imm),
                    InstData::Fconst { ty, bits } => self.op(if *ty == Type::F32 {
                        W::F32Const(Ieee32::new(*bits as u32))
                    } else {
                        W::F64Const(Ieee64::new(*bits))
                    }),
                    InstData::Unary { op, arg } if op.is_float() => {
                        let ty = self.ir.value_type(self.ir.resolve(*arg));
                        self.get(*arg);
                        self.op(float_unary(*op, ty).unwrap());
                    }
                    InstData::Fcmp { cond, args } => {
                        let ty = self.ir.value_type(args[0]);
                        if let Some(op) = float_comparison(*cond, ty) {
                            self.get(args[0]);
                            self.get(args[1]);
                            self.op(op);
                        } else {
                            // A value is NaN exactly when it differs from itself.
                            let (test, join) = if *cond == FloatCC::Ord {
                                (FloatCC::Eq, W::I32And)
                            } else {
                                (FloatCC::Ne, W::I32Or)
                            };
                            for &v in args {
                                self.get(v);
                                self.get(v);
                                self.op(float_comparison(test, ty).unwrap());
                            }
                            self.op(join);
                        }
                    }
                    InstData::Unary {
                        op: UnaryOp::Ineg,
                        arg,
                    } => {
                        let ty = self.ir.value_type(self.ir.resolve(*arg));
                        // MVP subtraction wraps at the operand width, including
                        // INT_MIN; keep the input local live and resolve aliases.
                        self.constant(ty, 0);
                        self.get(*arg);
                        self.op(binary(BinaryOp::Isub, ty).unwrap());
                        self.normalize(ty);
                    }
                    InstData::Unary {
                        op: UnaryOp::Bnot,
                        arg,
                    } => {
                        let ty = self.ir.value_type(self.ir.resolve(*arg));
                        self.get(*arg);
                        self.constant(ty, -1);
                        self.op(binary(BinaryOp::Xor, ty).unwrap());
                    }
                    InstData::Binary {
                        op: BinaryOp::Ptradd,
                        args,
                    } => {
                        self.get(args[0]);
                        self.get(args[1]);
                        self.op(W::I32WrapI64);
                        self.op(W::I32Add);
                    }
                    InstData::Convert { op, ty, arg } => {
                        let from = self.ir.value_type(*arg);
                        if let Some(&source) = self.low_bit_casts.sources.get(&i) {
                            self.get(source);
                        } else if let Some(convert) = float_conversion(*op, from, *ty) {
                            self.get(*arg);
                            if *op == ConvertOp::Sitofp && narrow(from) {
                                self.sign_extend(from);
                            }
                            self.op(convert);
                        } else {
                            self.convert(*op, *ty, *arg);
                        }
                    }
                    InstData::Load { ty, addr, flags } => {
                        self.get(*addr);
                        let m = Self::memarg(*ty, flags.align);
                        self.op(match ty {
                            Type::I8 => W::I32Load8U(m),
                            Type::I16 => W::I32Load16U(m),
                            Type::I32 | Type::Ptr => W::I32Load(m),
                            Type::I64 => W::I64Load(m),
                            Type::F32 => W::F32Load(m),
                            Type::F64 => W::F64Load(m),
                            _ => unreachable!("preflight"),
                        });
                    }
                    InstData::Store { value, addr, flags } => {
                        self.get(*addr);
                        self.get(*value);
                        let ty = self.ir.value_type(*value);
                        let m = Self::memarg(ty, flags.align);
                        self.op(match ty {
                            Type::I8 => W::I32Store8(m),
                            Type::I16 => W::I32Store16(m),
                            Type::I32 | Type::Ptr => W::I32Store(m),
                            Type::I64 => W::I64Store(m),
                            Type::F32 => W::F32Store(m),
                            Type::F64 => W::F64Store(m),
                            _ => unreachable!("preflight"),
                        });
                    }
                    InstData::Binary { op, args } => {
                        self.get(args[0]);
                        self.get(args[1]);
                        let a = self.ir.value_type(args[0]);
                        let b = self.ir.value_type(args[1]);
                        // Shift counts may have a different integer width.
                        if a == Type::I64 && b != Type::I64 {
                            self.op(W::I64ExtendI32U);
                        }
                        if a != Type::I64 && b == Type::I64 {
                            self.op(W::I32WrapI64);
                        }
                        self.op(binary(*op, a).unwrap());
                        if matches!(op, BinaryOp::Iadd | BinaryOp::Isub | BinaryOp::Imul) {
                            self.normalize(a);
                        }
                    }
                    InstData::Icmp { cond, args } => {
                        let ty = self.ir.value_type(args[0]);
                        for &v in args {
                            self.get(v);
                            // Signed order of narrow values shows in the top bits.
                            if narrow(ty)
                                && matches!(cond, IntCC::Slt | IntCC::Sle | IntCC::Sgt | IntCC::Sge)
                            {
                                self.op(W::I32Const(if ty == Type::I8 { 24 } else { 16 }));
                                self.op(W::I32Shl);
                            }
                        }
                        self.op(comparison(*cond, ty).unwrap());
                    }
                    InstData::Select { args } => {
                        self.get(args[1]);
                        self.get(args[2]);
                        self.condition(args[0], false);
                        self.op(W::Select);
                    }
                    InstData::Call { func, args } => {
                        let callee = self.ir.callee(*func);
                        self.abi_values(args, &callee.sig.params);
                        self.op(W::Call(self.cx.indices[callee.name.as_str()]));
                        for p in &callee.sig.returns {
                            self.normalize(p.ty);
                        }
                    }
                    InstData::CallIndirect { sig, callee, args } => {
                        let sig = self.ir.signature(*sig);
                        self.abi_values(args, &sig.params);
                        self.get(*callee);
                        // The engine traps on a null or out-of-range slot and
                        // on a function whose Wasm type differs.
                        self.op(W::CallIndirect {
                            type_index: self.cx.types[&func_type(sig)],
                            table_index: 0,
                        });
                        for p in &sig.returns {
                            self.normalize(p.ty);
                        }
                    }
                    InstData::Jump { dest } => self.edge(dest, from, 0),
                    InstData::Brif { cond, dests } => {
                        let last = last_edge(self.ir.inst_data(i), &self.control.position, from);
                        self.condition(*cond, last == 0);
                        self.edge_if(&dests[1 - last], from);
                        self.edge(&dests[last], from, 0);
                    }
                    InstData::Switch { arg, dests, cases } => {
                        for (case, dest) in cases.iter().zip(&dests[1..]) {
                            self.get(*arg);
                            self.constant(self.ir.value_type(*arg), *case);
                            self.op(if self.ir.value_type(*arg) == Type::I64 {
                                W::I64Eq
                            } else {
                                W::I32Eq
                            });
                            self.edge_if(dest, from);
                        }
                        self.edge(&dests[0], from, 0);
                    }
                    InstData::Return { args } => {
                        self.abi_values(args, &self.ir.sig.returns);
                        if self.runtime.is_some() {
                            self.op(W::LocalGet(self.saved_sp));
                            self.op(W::GlobalSet(0));
                        }
                        self.op(W::Return);
                    }
                    InstData::Intrinsic {
                        id: id @ (Intrinsic::Memcpy | Intrinsic::Memmove | Intrinsic::Memset),
                        args,
                    } => {
                        // A length above 32 bits cannot fit in memory; trap
                        // rather than copy the wrapped length.
                        self.get(args[2]);
                        self.op(W::I64Const(u32::MAX.into()));
                        self.op(W::I64GtU);
                        self.op(W::If(BlockType::Empty));
                        self.op(W::Unreachable);
                        self.op(W::End);
                        for &v in args {
                            self.get(v);
                        }
                        self.op(W::I32WrapI64);
                        // memory.copy allows overlap, so it serves memcpy too.
                        self.op(if *id == Intrinsic::Memset {
                            W::MemoryFill(0)
                        } else {
                            W::MemoryCopy {
                                src_mem: 0,
                                dst_mem: 0,
                            }
                        });
                    }
                    // Lifetime markers emit nothing: each slot keeps its own
                    // frame bytes.
                    InstData::Intrinsic { .. } => {}
                    _ => unreachable!("preflight"),
                }
                for &v in self.ir.inst_results(i).iter().rev() {
                    self.op(W::LocalSet(self.locals[v.index()].unwrap()));
                }
            }
        }
        if dispatch {
            self.op(W::End);
            self.op(W::Unreachable); // A loop has no normal function exit.
        }
        self.op(W::End);
        self.out.finish()
    }
}
