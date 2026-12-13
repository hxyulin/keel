//! Late IR instrumentation and loading for native profile-guided layout.
mod file;

use file::{Profile, Record};
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::function::FunctionProfile;
use keel_ir::{
    BinaryOp, Block, BlockCall, DataInit, DataItem, DataObject, EntityRef, Function, InsertPoint,
    Inst, InstData, Module, Ordering, RmwOp, Symbol, Target, Type,
};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering as AtomicOrdering},
};

#[derive(Clone, Default)]
pub(crate) enum Mode {
    #[default]
    Off,
    Generate(PathBuf),
    Use {
        profile: Arc<Profile>,
        target: Target,
        warned: Arc<AtomicBool>,
    },
}

impl Mode {
    pub(crate) fn set(&mut self, flag: &str, value: Option<&str>) -> Result<(), String> {
        if !matches!(self, Self::Off) {
            return Err("specify only one profile option".into());
        }
        if value == Some("") {
            return Err(format!("{flag} needs a nonempty path"));
        }
        *self = if flag == "-fprofile-generate" {
            Self::Generate(PathBuf::from(value.unwrap_or(".")))
        } else {
            let path = value.ok_or("-fprofile-use requires -fprofile-use=file")?;
            let (target, profile) = read(Path::new(path))?;
            Self::Use {
                profile: Arc::new(profile),
                target,
                warned: Arc::default(),
            }
        };
        Ok(())
    }

    pub(crate) fn validate(&self, opts: &crate::Options) -> Result<(), String> {
        if matches!(self, Self::Off) {
            return Ok(());
        }
        if opts.freestanding || opts.emit_wasm || opts.preprocess_only || opts.emit_ir || opts.lto {
            return Err("PGO requires hosted native code generation without -flto".into());
        }
        let target = opts.target()?;
        file::target_supported(target)?;
        if let Self::Use {
            target: trained, ..
        } = self
            && *trained != target
        {
            return Err(format!(
                "profile target {} differs from compilation target {}",
                trained.triple(),
                target.triple()
            ));
        }
        Ok(())
    }
}

fn read(path: &Path) -> Result<(Target, Profile), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Profile::decode(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn command(args: &[String]) -> Result<(), String> {
    let [subcommand, output_flag, output, inputs @ ..] = args else {
        return Err("usage: keel profile merge -o <profile> <input>...".into());
    };
    if subcommand != "merge" || output_flag != "-o" || inputs.is_empty() {
        return Err("usage: keel profile merge -o <profile> <input>...".into());
    }
    let (target, mut merged) = read(Path::new(&inputs[0]))?;
    for input in &inputs[1..] {
        let (source_target, profile) = read(Path::new(input))?;
        if source_target != target {
            return Err(format!(
                "{input}: profile target {} differs from {}",
                source_target.triple(),
                target.triple()
            ));
        }
        merged.merge(profile)?;
    }
    std::fs::write(output, merged.encode(target)?).map_err(|e| format!("{output}: {e}"))
}

struct Edge {
    term: Inst,
    index: usize,
    slot: usize,
    split: bool,
}

struct CounterPlan {
    reachable: Vec<Block>,
    edges: Vec<Vec<Edge>>,
    count: usize,
    hash: u64,
}

impl CounterPlan {
    fn for_function(f: &Function) -> Option<Self> {
        if f.attrs.naked || f.attrs.interrupt || f.personality.is_some() {
            return None;
        }
        let cfg = ControlFlowGraph::compute(f);
        let reachable = cfg.reverse_postorder(f);
        let entry = reachable.first().copied()?;
        let mut edges = (0..f.num_blocks()).map(|_| Vec::new()).collect::<Vec<_>>();
        let mut count = f.num_blocks();
        let mut hash = keel_ir::fxhash::FxHasher::default();
        f.num_blocks().hash(&mut hash);
        for &block in &reachable {
            block.index().hash(&mut hash);
            let Some(&term) = f.block_insts(block).last() else {
                continue;
            };
            let terminator = f.inst_data(term);
            std::mem::discriminant(terminator).hash(&mut hash);
            if let InstData::Switch { cases, .. } = terminator {
                cases.hash(&mut hash);
            }
            let destinations = terminator.branch_dests();
            destinations.len().hash(&mut hash);
            for (index, dest) in destinations.iter().enumerate() {
                dest.block.index().hash(&mut hash);
                let single_target = cfg.preds(dest.block).len() == 1 && dest.block != entry;
                let (slot, split) = if destinations.len() == 1 {
                    (block.index(), false)
                } else if single_target {
                    (dest.block.index(), false)
                } else {
                    let slot = count;
                    count += 1;
                    (slot, true)
                };
                slot.hash(&mut hash);
                edges[block.index()].push(Edge {
                    term,
                    index,
                    slot,
                    split,
                });
            }
        }
        Some(Self {
            reachable,
            edges,
            count,
            hash: hash.finish(),
        })
    }

    fn instrument(self, f: &mut Function, name: &str, offset: usize) {
        let data = Symbol::Data(f.import_data(name));
        for block in self.reachable {
            increment(f, block, data, offset + block.index());
        }
        for edge in self.edges.into_iter().flatten().filter(|edge| edge.split) {
            let dest = f.inst_data(edge.term).branch_dests()[edge.index].clone();
            let block = f.create_block();
            f.replace_branch_dest(
                edge.term,
                edge.index,
                BlockCall {
                    block,
                    args: Vec::new(),
                },
            );
            increment(f, block, data, offset + edge.slot);
            f.append_inst(block, InstData::Jump { dest });
        }
    }

    fn attach(self, f: &mut Function, counters: &[u64]) {
        let blocks = counters[..f.num_blocks()].to_vec();
        let edges = self
            .edges
            .iter()
            .map(|edges| edges.iter().map(|edge| counters[edge.slot]).collect())
            .collect();
        f.profile = Some(Box::new(FunctionProfile { blocks, edges }));
    }
}

fn increment(f: &mut Function, block: Block, data: Symbol, counter: usize) {
    let at = f
        .block_insts(block)
        .first()
        .copied()
        .map_or(InsertPoint::End(block), InsertPoint::Before);
    let base = f.insert_inst(at, InstData::SymbolAddr { symbol: data });
    let offset = f.insert_inst(at, InstData::iconst(Type::I64, (counter * 8) as i64));
    let addr = f.insert_inst(
        at,
        InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [f.first_result(base), f.first_result(offset)],
        },
    );
    let one = f.insert_inst(at, InstData::iconst(Type::I64, 1));
    f.insert_inst(
        at,
        InstData::AtomicRmw {
            op: RmwOp::Add,
            ordering: Ordering::Relaxed,
            args: [f.first_result(addr), f.first_result(one)],
        },
    );
}

fn key(f: &Function, unit: &str) -> String {
    if f.local {
        format!("{unit}\0{}", f.name)
    } else {
        f.name.clone()
    }
}

pub(crate) fn configure(
    module: &mut Module,
    mode: &Mode,
    target: Target,
    input: Option<&str>,
) -> Result<(), String> {
    if matches!(mode, Mode::Off) {
        return Ok(());
    }
    let unit = input.and_then(|path| std::fs::canonicalize(path).ok());
    let unit = unit
        .as_deref()
        .and_then(Path::to_str)
        .or(input)
        .unwrap_or("<stdin>");
    match mode {
        Mode::Off => Ok(()),
        Mode::Generate(directory) => generate(module, target, unit, directory),
        Mode::Use {
            profile, warned, ..
        } => {
            for f in &mut module.functions {
                let Some(variants) = profile.records.get(&key(f, unit)) else {
                    continue;
                };
                let Some(plan) = CounterPlan::for_function(f) else {
                    continue;
                };
                let matching = variants
                    .get(&plan.hash)
                    .filter(|counts| counts.len() == plan.count);
                if let Some(counts) = matching {
                    plan.attach(f, counts);
                } else if !warned.swap(true, AtomicOrdering::Relaxed) {
                    crate::batch_objects::diagnostic(format_args!(
                        "keel: warning: ignoring stale PGO records, starting with {}",
                        f.name
                    ));
                }
            }
            Ok(())
        }
    }
}

fn generate(
    module: &mut Module,
    target: Target,
    unit: &str,
    directory: &Path,
) -> Result<(), String> {
    let plans: Vec<_> = module
        .functions
        .iter()
        .enumerate()
        .filter_map(|(index, f)| {
            CounterPlan::for_function(f).map(|plan| (index, key(f, unit), plan))
        })
        .collect();
    if plans.is_empty() {
        return Ok(());
    }
    let count = plans.iter().try_fold(0usize, |acc, (_, _, plan)| {
        acc.checked_add(plan.count)
            .ok_or("too many profile counters")
    })?;
    let bytes = count
        .checked_mul(8)
        .and_then(|count| u32::try_from(count).ok())
        .ok_or("too many profile counters")?;
    let header = file::header(
        target,
        plans.iter().map(|(_, name, plan)| Record {
            name,
            hash: plan.hash,
            counters: plan.count,
        }),
    )?;
    let path = directory.join("keel-XXXXXX");
    let path = path.to_str().ok_or("profile path must be UTF-8")?;
    if path.as_bytes().contains(&0) || path.len() > 4095 {
        return Err("invalid profile output path".into());
    }
    std::fs::create_dir_all(directory).map_err(|e| {
        format!(
            "{}: cannot create profile directory: {e}",
            directory.display()
        )
    })?;
    let mut path = path.as_bytes().to_vec();
    path.push(0);
    let path_len = path.len();
    let header_len = header.len();
    let prefix = writer_prefix(module);
    let counts = format!("{prefix}counts");
    let mut offset = 0;
    for (index, _, plan) in plans {
        let count = plan.count;
        plan.instrument(&mut module.functions[index], &counts, offset);
        offset += count;
    }
    let writer = writer_template(target)?;
    for decl in &writer.decls {
        if !module.has_symbol(&decl.name) {
            module.decls.push(decl.clone());
        }
    }
    debug_assert!(writer.data.iter().all(|data| data.init.is_none()));
    module.data.extend([
        object(counts, false, 8, vec![DataItem::Zero(bytes)]),
        object(
            format!("{prefix}header"),
            true,
            1,
            vec![DataItem::Bytes(header)],
        ),
        object(
            format!("{prefix}path"),
            true,
            1,
            vec![DataItem::Bytes(path)],
        ),
        object(
            format!("{prefix}meta"),
            true,
            8,
            vec![
                DataItem::Int {
                    ty: Type::I64,
                    value: path_len as i64,
                },
                DataItem::Int {
                    ty: Type::I64,
                    value: header_len as i64,
                },
                DataItem::Int {
                    ty: Type::I64,
                    value: count as i64,
                },
            ],
        ),
    ]);
    for template in &writer.functions {
        let mut function = template.clone();
        if let Some(suffix) = function.name.strip_prefix(TEMPLATE_PREFIX) {
            function.name = format!("{prefix}{suffix}");
        }
        function.rename_symbols(|name| {
            name.strip_prefix(TEMPLATE_PREFIX)
                .map(|suffix| format!("{prefix}{suffix}"))
        });
        module.functions.push(function);
    }
    Ok(())
}

const TEMPLATE_PREFIX: &str = "KEEL_PGO_";

fn target_slot(target: Target) -> (usize, &'static str) {
    match target {
        Target::Aarch64AppleDarwin => (0, "__error"),
        Target::Aarch64LinuxGnu => (1, "__errno_location"),
        Target::X86_64LinuxGnu => (2, "__errno_location"),
        Target::Wasm32UnknownUnknown => unreachable!("validated PGO target"),
    }
}

#[cfg(test)]
static WRITER_COMPILES: [std::sync::atomic::AtomicUsize; 3] = [
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
    std::sync::atomic::AtomicUsize::new(0),
];

fn writer_template(target: Target) -> Result<Arc<Module>, String> {
    static CACHE: [OnceLock<Arc<Module>>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    static INIT: Mutex<()> = Mutex::new(());

    let (slot, errno_fn) = target_slot(target);
    if let Some(module) = CACHE[slot].get() {
        return Ok(Arc::clone(module));
    }
    let _guard = INIT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(module) = CACHE[slot].get() {
        return Ok(Arc::clone(module));
    }
    let source = include_str!("pgo/writer.c").replace("PROFILE_ERRNO_FN", errno_fn);
    let compiled = keel_c::compile(
        &source,
        "<profile writer>",
        keel_c::Options {
            target,
            ..Default::default()
        },
    )
    .map_err(|error| format!("profile writer: {error}"))?;
    debug_assert!(compiled.data.iter().all(|data| data.init.is_none()));
    #[cfg(test)]
    WRITER_COMPILES[slot].fetch_add(1, AtomicOrdering::SeqCst);
    let module = Arc::new(compiled);
    let _ = CACHE[slot].set(Arc::clone(&module));
    Ok(module)
}

fn object(name: String, constant: bool, align: u32, items: Vec<DataItem>) -> DataObject {
    DataObject {
        name,
        local: true,
        init: Some(DataInit {
            constant,
            align,
            items,
        }),
        ..Default::default()
    }
}

fn writer_prefix(module: &Module) -> String {
    for index in 0.. {
        let prefix = format!("__keel_pgo_{index}_");
        let reserved = [
            "counts",
            "header",
            "path",
            "meta",
            "write_all",
            "dump",
            "register",
        ];
        if reserved
            .iter()
            .all(|suffix| !module.has_symbol(&format!("{prefix}{suffix}")))
        {
            return prefix;
        }
    }
    unreachable!("a translation unit cannot name every prefix")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_creates_missing_profile_directory_and_binds_target_errno() {
        let dir = keel_test_support::TempDir::new("pgo-mkdir");
        let nested = dir.join("missing").join("profiles");
        assert!(!nested.exists());
        for (target, expected_errno) in [
            (Target::Aarch64AppleDarwin, "__error"),
            (Target::X86_64LinuxGnu, "__errno_location"),
        ] {
            let mut module = keel_c::compile(
                "int branch(int x) { return x > 0 ? 1 : 2; }",
                "test.c",
                keel_c::Options {
                    target,
                    ..Default::default()
                },
            )
            .unwrap();
            configure(
                &mut module,
                &Mode::Generate(nested.clone()),
                target,
                Some("test.c"),
            )
            .unwrap();
            assert!(nested.is_dir());
            assert!(
                module.decls.iter().any(|d| d.name == expected_errno),
                "missing {expected_errno} for {target:?}"
            );
        }
    }

    #[test]
    fn multi_tu_pgo_generation_reuses_cached_writer_template() {
        let dir = keel_test_support::TempDir::new("pgo-cache");
        let target = Target::X86_64LinuxGnu;
        let sources = [
            ("tu_a.c", "int f(int x) { return x > 0 ? 1 : 2; }"),
            (
                "tu_b.c",
                "int g(int x, int y) { if (x) return y + 1; else if (y) return 2; return 3; }",
            ),
            (
                "tu_collide.c",
                "int __keel_pgo_0_counts = 7; int h(int x) { return x ? __keel_pgo_0_counts : 0; }",
            ),
        ];

        let mut compiles_after_first = None;
        for (idx, (name, src)) in sources.iter().enumerate() {
            let mut module = keel_c::compile(
                src,
                name,
                keel_c::Options {
                    target,
                    ..Default::default()
                },
            )
            .unwrap();
            let out_dir = dir.join(format!("dir_{idx}"));
            configure(&mut module, &Mode::Generate(out_dir), target, Some(name)).unwrap();
            keel_ir::verifier::verify_module(&module).unwrap();

            let expected_prefix = if idx == 2 {
                "__keel_pgo_1_"
            } else {
                "__keel_pgo_0_"
            };
            assert!(
                module
                    .functions
                    .iter()
                    .any(|f| f.name == format!("{expected_prefix}dump")),
                "missing {expected_prefix}dump in {name}"
            );
            assert!(
                module
                    .data
                    .iter()
                    .any(|d| d.name == format!("{expected_prefix}meta")),
                "missing {expected_prefix}meta in {name}"
            );

            let (slot, _) = target_slot(target);
            let count = WRITER_COMPILES[slot].load(AtomicOrdering::SeqCst);
            if let Some(first) = compiles_after_first {
                assert_eq!(
                    count, first,
                    "writer.c was recompiled for TU {name} instead of reusing cached template"
                );
            } else {
                assert_eq!(count, 1);
                compiles_after_first = Some(count);
            }
        }
    }
}
