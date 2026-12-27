//! Late IR instrumentation and loading for native profile-guided layout.
mod file;

use file::Record;
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::function::FunctionProfile;
use keel_ir::{
    BinaryOp, Block, BlockCall, DataInit, DataItem, DataObject, EntityRef, Function, InsertPoint,
    Inst, InstData, Module, Ordering, RmwOp, Symbol, Target, Type,
};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

/// Check support before starting a hosted native profile build.
pub fn target_supported(target: Target) -> Result<(), String> {
    file::target_supported(target)
}

/// Counts from one or more executions, bound to the training target.
#[derive(Debug)]
pub struct Profile {
    target: Target,
    counts: file::Profile,
}

impl Profile {
    /// Read a profile shard or the output of `keel profile merge`.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let (target, counts) = file::Profile::decode(bytes)?;
        Ok(Self { target, counts })
    }

    /// Return a profile in the same format as the training runtime writes.
    pub fn encode(&self) -> Result<Vec<u8>, String> {
        self.counts.encode(self.target)
    }

    /// Add counts from another execution of the same target.
    pub fn merge(&mut self, other: Self) -> Result<(), String> {
        if self.target != other.target {
            return Err(format!(
                "profile target {} differs from {}",
                other.target.triple(),
                self.target.triple()
            ));
        }
        self.counts.merge(other.counts)
    }

    /// Verify a profile before processing any compilation units.
    pub fn validate_target(&self, target: Target) -> Result<(), String> {
        if self.target != target {
            return Err(format!(
                "profile target {} differs from compilation target {}",
                self.target.triple(),
                target.triple()
            ));
        }
        Ok(())
    }

    /// Attach counts to optimized IR before native code generation. Use the
    /// same unit identifier as in [`generate`] to disambiguate local symbols.
    /// Missing, stale and unexecuted functions retain static placement.
    /// Returns the first stale function name for a caller-controlled warning.
    pub fn apply(
        &self,
        module: &mut Module,
        target: Target,
        unit: &str,
    ) -> Result<Option<String>, String> {
        self.validate_target(target)?;
        let mut stale = None;
        for f in &mut module.functions {
            f.profile = None;
            let Some(variants) = self.counts.records.get(&key(f, unit)) else {
                continue;
            };
            let Some(plan) = CounterPlan::for_function(f) else {
                continue;
            };
            match variants
                .get(&plan.hash)
                .filter(|counts| counts.len() == plan.count)
            {
                Some(counts) if counts[..f.num_blocks()].iter().any(|&count| count != 0) => {
                    plan.attach(f, counts)
                }
                Some(_) => (),
                None => {
                    stale.get_or_insert_with(|| f.name.clone());
                }
            }
        }
        Ok(stale)
    }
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
                    cold: false,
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

/// Instrument a hosted native module after optimization. At normal exit the
/// program writes a unique shard in `directory`, which the caller creates.
/// The unit identifier must be stable across training and use, and unique
/// for local definitions.
pub fn generate(
    module: &mut Module,
    target: Target,
    unit: &str,
    directory: &Path,
) -> Result<(), String> {
    target_supported(target)?;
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
        Target::Thumbv7emNoneEabi | Target::Wasm32UnknownUnknown => {
            unreachable!("validated PGO target")
        }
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
    let source = include_str!("writer.c").replace("PROFILE_ERRNO_FN", errno_fn);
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
    WRITER_COMPILES[slot].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
    fn only_executed_matching_functions_override_static_placement() {
        let target = Target::X86_64LinuxGnu;
        let mut module = keel_c::compile(
            "int f(int x) { return x ? 1 : 2; }",
            "test.c",
            keel_c::Options {
                target,
                ..Default::default()
            },
        )
        .unwrap();
        let f = &mut module.functions[0];
        f.local = true;
        let plan = CounterPlan::for_function(f).unwrap();
        let name = f.name.clone();
        let mut counts = file::Profile::default();
        let local = key(f, "a");
        counts
            .records
            .entry(local.clone())
            .or_default()
            .insert(plan.hash, vec![1; plan.count]);
        let mut profile = Profile { target, counts };
        assert!(
            profile
                .apply(&mut module, Target::Aarch64AppleDarwin, "a")
                .is_err()
        );
        assert_eq!(profile.apply(&mut module, target, "a").unwrap(), None);
        assert!(module.functions[0].profile.is_some());
        assert_eq!(profile.apply(&mut module, target, "b").unwrap(), None);
        assert!(module.functions[0].profile.is_none());
        profile
            .counts
            .records
            .get_mut(&local)
            .unwrap()
            .get_mut(&plan.hash)
            .unwrap()
            .fill(0);
        assert_eq!(profile.apply(&mut module, target, "a").unwrap(), None);
        assert!(module.functions[0].profile.is_none());
        profile
            .counts
            .records
            .get_mut(&local)
            .unwrap()
            .insert(plan.hash, vec![1; plan.count + 1]);
        assert_eq!(profile.apply(&mut module, target, "a").unwrap(), Some(name));
        assert!(module.functions[0].profile.is_none());
    }

    #[test]
    fn generate_binds_target_errno() {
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
            generate(&mut module, target, "test.c", Path::new("profiles")).unwrap();
            assert!(
                module.decls.iter().any(|d| d.name == expected_errno),
                "missing {expected_errno} for {target:?}"
            );
        }
    }

    #[test]
    fn multi_tu_pgo_generation_reuses_cached_writer_template() {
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
            let out_dir = Path::new("profiles").join(format!("dir_{idx}"));
            generate(&mut module, target, name, &out_dir).unwrap();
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
            let count = WRITER_COMPILES[slot].load(std::sync::atomic::Ordering::SeqCst);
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
