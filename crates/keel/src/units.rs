//! `-flto-partition=balanced`: optimizes a merged program in units.
//!
//! [`split`] deals the definitions out to a fixed number of units and gives
//! each unit copies of the small functions it calls, for the inliner. The
//! units are then optimized side by side, and [`recombine`] puts them back
//! into one module, which code generation treats like any other. The option
//! therefore changes neither the number of output files nor their symbols.
//!
//! What goes into a unit depends on names, input file names and sizes, never
//! on threads or on the position of an input on the command line. An edit
//! leaves the units that do not contain or copy the edited function alone,
//! except when a file outgrows its share of the program.

use crate::Options;
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    DataItem, DataObject, FuncDecl, Function, FunctionAttrs, InstData, Module, Origins,
    ProgramCycle, Symbol, UnitRole,
};
use std::hash::Hasher;
use std::num::NonZeroUsize;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

const UNITS: usize = 8;
/// The largest function copied into the units that call it, in instructions.
const COPY_LIMIT: usize = 96;
/// How many calls deep the copies go. Full inlines at most four times, and
/// calls that arrive with a copied body wait for the next time.
const COPY_DEPTH: usize = 3;
/// The largest function that a unit may keep a private copy of. Units that
/// copy a larger one can only inline it.
const PRIVATE_LIMIT: usize = 16;
/// These passes need every caller and run before the split. A dead function
/// would keep what it refers to alive, and units cannot agree on a new
/// signature.
const PROGRAM_PASSES: [&str; 3] = [
    "unused-functions",
    "word-pairs",
    "private-aggregate-cleanup",
];

/// One unit's module and its inlining allowance.
struct Unit {
    module: Module,
    allowance: usize,
}

/// What the split changed about an exported function, to change back.
struct Linkage {
    hidden: bool,
    noninterposable: bool,
}

/// What the units leave out of the merged program, and what has to be undone.
#[derive(Default)]
struct Program {
    /// The place of each definition in the program.
    functions: FxHashMap<String, usize>,
    data: FxHashMap<String, usize>,
    /// The local definitions that units export to each other.
    exported: FxHashMap<String, Linkage>,
    exported_data: FxHashSet<String>,
    /// The unit that owns each other local function with private copies.
    owners: FxHashMap<String, usize>,
    assembly: Vec<String>,
    imports: Vec<FuncDecl>,
    data_imports: Vec<DataObject>,
}

/// Whether `module` can be compiled in units. The others are optimized whole.
fn splittable(opts: &Options, module: &Module) -> bool {
    // Assembly that builds names out of fragments may use any symbol.
    opts.optimizes()
        && module.files.is_empty()
        && module.debug_types.is_empty()
        && module.debug_globals.is_empty()
        && !keel_opt::AssemblyNames::of(module).opaque()
}

/// Optimizes a merged module in units, or whole if it cannot be split.
/// `inputs` are the paths that `origins` counts.
pub(super) fn optimize(
    opts: &Options,
    module: &mut Module,
    origins: &Origins,
    inputs: &[String],
) -> Result<(), String> {
    for (flag, used) in [
        ("--opt-report", opts.opt_report.is_some()),
        ("--opt-bisect-limit", opts.optimizer.bisect_limit.is_some()),
        ("--opt-bisect-verbose", opts.optimizer.bisect_verbose),
        ("--print-changed", opts.optimizer.print_changed),
    ] {
        if used {
            return Err(format!(
                "`{flag}` follows one pass pipeline; use `-flto-partition=none`"
            ));
        }
    }
    if !splittable(opts, module) {
        return opts.optimize(module);
    }
    let mut files = files(module, origins, inputs);
    name_constants_by_content(module, &mut files);
    let pipeline: Vec<&str> = match &opts.passes {
        Some(names) => names.iter().map(String::as_str).collect(),
        None => opts.optimization.pipeline().to_vec(),
    };
    let passes = PROGRAM_PASSES.map(|pass| pipeline.contains(&pass).then_some(pass));
    let passes: Vec<&str> = passes.into_iter().flatten().collect();
    opts.run_optimization(module, &passes, opts.vector_target(), None)?;
    // Without an inliner, copies would only make the program larger.
    let copies = pipeline.iter().any(|pass| pass.starts_with("inline"));
    let (units, program) = split(std::mem::take(module), &files, copies);
    let modules = optimize_units(opts, units)?;
    *module = recombine(modules, program)?;
    if cfg!(debug_assertions) || opts.optimizer.verification.enabled() {
        crate::verify("recombined module", module)?;
    }
    Ok(())
}

/// Optimizes the units, the largest first, on up to one thread each.
fn optimize_units(opts: &Options, units: Vec<Unit>) -> Result<Vec<Module>, String> {
    let count = units.len();
    let available = opts
        .opt_threads
        .unwrap_or_else(|| std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN))
        .get();
    let wanted = available.min(count).max(1);
    // The calling thread works too, and needs no job token.
    let reservation = opts.jobserver.as_ref().map(|js| js.reserve(wanted - 1));
    let runners = reservation.as_ref().map_or(wanted, |slots| 1 + slots.count);
    let threads = NonZeroUsize::new(available / wanted);

    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by_key(|&i| {
        let weight: usize = units[i].module.functions.iter().map(size).sum();
        std::cmp::Reverse(weight)
    });
    // Balanced limits the growth of a whole program, whatever its size. The
    // units share that.
    let growth = keel_opt::InlineBudget::round_growth(opts.inline_allowance) / count.max(1);
    let units: Vec<_> = units
        .into_iter()
        .map(|unit| Mutex::new(Some(unit)))
        .collect();
    let results: Vec<_> = (0..count).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let run = || {
        while let Some(&index) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
            let unit = units[index].lock().unwrap().take().expect("taken once");
            let mut module = unit.module;
            let mut opts = opts.clone();
            opts.inline_allowance = unit.allowance;
            opts.inline_round_growth = Some(growth);
            opts.opt_threads = threads;
            // Whether a function keeps its signature depends on its definition,
            // which its callers in other units do not see.
            opts.optimizer.disabled.push("word-pairs".to_owned());
            let result = opts.optimize(&mut module).map(|()| {
                // Only the full pipeline has a pass for this.
                keel_opt::discard_inline_only(&mut module);
                module
            });
            *results[index].lock().unwrap() = Some(result);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..runners {
            // The other runners do the work of one that does not start.
            let _ = std::thread::Builder::new()
                .stack_size(16 << 20)
                .spawn_scoped(scope, run);
        }
        run();
    });
    results
        .into_iter()
        .map(|result| result.into_inner().unwrap().expect("every unit ran"))
        .collect()
}

fn size(function: &Function) -> usize {
    function.layout_insts().count()
}

fn hash(text: &str) -> usize {
    let mut state = keel_ir::fxhash::FxHasher::default();
    state.write(text.as_bytes());
    // The low bits of an FxHash are weak.
    let mixed = state.finish().wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (mixed >> 32) as usize
}

fn direct_callees(function: &Function) -> impl Iterator<Item = &str> {
    function.callees().map(|(_, callee)| callee.name.as_str())
}

fn data_references(function: &Function) -> impl Iterator<Item = &str> {
    function
        .data_symbols()
        .map(|(_, name)| name)
        .chain(function.personality.as_deref())
}

fn pointers(object: &DataObject) -> impl Iterator<Item = &str> {
    let items = object.init.as_ref().map_or(&[][..], |init| &init.items);
    items.iter().filter_map(|item| match item {
        DataItem::Ptr { symbol, .. } | DataItem::RttiName { symbol } => Some(symbol.as_str()),
        _ => None,
    })
}

/// The file name a definition came from, and its name in that file. Merging
/// renames a local by the position of its file, which other files can change.
#[derive(Clone)]
struct Source {
    file: String,
    name: String,
}

fn files(module: &Module, origins: &Origins, inputs: &[String]) -> FxHashMap<String, Source> {
    // The directory may differ from build to build.
    let base = |path: &String| {
        let name = std::path::Path::new(path).file_name();
        name.map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned())
    };
    let inputs: Vec<String> = inputs.iter().map(base).collect();
    let functions = module.functions.iter().map(|f| &f.name);
    let data = module.data.iter().map(|d| &d.name);
    (functions.zip(&origins.functions))
        .chain(data.zip(&origins.data))
        .map(|(name, &file)| {
            let source = Source {
                file: inputs[file].clone(),
                name: origins.renamed.get(name).unwrap_or(name).clone(),
            };
            (name.clone(), source)
        })
        .collect()
}

/// Names string literals and initializer bytes after their file and contents.
/// The frontend numbers them, so a new one would rename all later ones.
fn name_constants_by_content(module: &mut Module, files: &mut FxHashMap<String, Source>) {
    let mut seen: FxHashMap<String, usize> = FxHashMap::default();
    let mut names: FxHashMap<String, String> = FxHashMap::default();
    for object in &module.data {
        let generated = object.literal || object.name.starts_with(".init.");
        let (true, true, Some(init)) = (generated, object.local, &object.init) else {
            continue;
        };
        let mut text = init.align.to_string();
        for item in &init.items {
            text.push_str(&item.to_string());
        }
        let file = files.get(&object.name).map_or("", |source| &source.file);
        let stem = format!(".Lconst.{:08x}.{:08x}", hash(file), hash(&text));
        let count = seen.entry(stem.clone()).or_default();
        names.insert(object.name.clone(), format!("{stem}.{count}"));
        *count += 1;
    }
    for (old, new) in &names {
        if let Some(mut source) = files.remove(old) {
            source.name.clone_from(new);
            files.insert(new.clone(), source);
        }
    }
    keel_ir::rename_symbols(module, |name| names.get(name).cloned());
}

/// The references between the definitions of a module. Functions come first,
/// then data, in module order.
struct Graph {
    functions: usize,
    calls: Vec<Vec<usize>>,
    references: Vec<Vec<usize>>,
    users: Vec<Vec<usize>>,
    /// Something other than a direct call refers to it.
    addressed: Vec<bool>,
}

impl Graph {
    fn new(module: &Module) -> Self {
        let functions = module.functions.len();
        let names = module.functions.iter().map(|f| f.name.as_str());
        let names = names.chain(module.data.iter().map(|d| d.name.as_str()));
        let indices: FxHashMap<&str, usize> = names.zip(0..).collect();
        let symbols = indices.len();
        let resolve = |names: &mut dyn Iterator<Item = &str>| {
            let mut found: Vec<usize> = names.filter_map(|n| indices.get(n).copied()).collect();
            found.sort_unstable();
            found.dedup();
            found
        };
        let mut addressed = vec![false; symbols];
        let mut calls = Vec::with_capacity(functions);
        let mut references = Vec::with_capacity(symbols);
        for f in &module.functions {
            // The callee table also holds functions whose address is taken.
            let mut taken = f.layout_insts().filter_map(|(_, i)| match f.inst_data(i) {
                InstData::SymbolAddr {
                    symbol: Symbol::Func(callee),
                } => Some(f.callee(*callee).name.as_str()),
                _ => None,
            });
            for target in resolve(&mut taken) {
                addressed[target] = true;
            }
            let data = resolve(&mut data_references(f));
            for &target in &data {
                addressed[target] = true;
            }
            let called = resolve(&mut direct_callees(f));
            let mut all = [data, called.clone()].concat();
            all.sort_unstable();
            all.dedup();
            calls.push(called);
            references.push(all);
        }
        for object in &module.data {
            let targets = resolve(&mut pointers(object));
            for &target in &targets {
                addressed[target] = true;
            }
            references.push(targets);
        }
        let mut users: Vec<Vec<usize>> = vec![Vec::new(); symbols];
        for (symbol, targets) in references.iter().enumerate() {
            for &target in targets.iter().filter(|&&target| target != symbol) {
                users[target].push(symbol);
            }
        }
        Self {
            functions,
            calls,
            references,
            users,
            addressed,
        }
    }
}

/// The unit that owns each definition. Small files stay whole, and the
/// functions of a large one are dealt out by name.
fn homes(module: &Module, graph: &Graph, files: &FxHashMap<String, Source>) -> Vec<usize> {
    let functions = graph.functions;
    let name = |symbol: usize| match symbol.checked_sub(functions) {
        None => module.functions[symbol].name.as_str(),
        Some(data) => module.data[data].name.as_str(),
    };
    let is_local = |symbol: usize| match symbol.checked_sub(functions) {
        None => module.functions[symbol].local,
        Some(data) => module.data[data].local,
    };
    // A pass before the split may have added a definition.
    let source = |symbol: usize| match files.get(name(symbol)) {
        Some(source) => (source.file.as_str(), source.name.as_str()),
        None => ("", name(symbol)),
    };
    let mut file_sizes: FxHashMap<&str, usize> = FxHashMap::default();
    let mut total = 0;
    for (symbol, function) in module.functions.iter().enumerate() {
        let size = size(function);
        *file_sizes.entry(source(symbol).0).or_default() += size;
        total += size;
    }
    let share = total.div_ceil(UNITS).max(1);
    let by_name = |symbol: usize| {
        let (file, name) = source(symbol);
        let size = file_sizes.get(file).copied().unwrap_or(0);
        let parts = size.div_ceil(share).clamp(1, UNITS);
        (hash(file) + hash(name) % parts) % UNITS
    };
    let mut home: Vec<usize> = (0..graph.users.len())
        .map(|start| {
            let mut symbol = start;
            // A private callee or object with one user follows it. The bound
            // only matters for cycles.
            for _ in 0..64 {
                match graph.users[symbol][..] {
                    [user] if user < functions && is_local(symbol) => symbol = user,
                    _ => break,
                }
            }
            by_name(symbol)
        })
        .collect();
    // Private data joins its users if they share a unit. Data can use data.
    for _ in 0..4 {
        for symbol in (functions..home.len()).filter(|&symbol| is_local(symbol)) {
            if let Some((&first, rest)) = graph.users[symbol].split_first()
                && rest.iter().all(|&user| home[user] == home[first])
            {
                home[symbol] = home[first];
            }
        }
    }
    home
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Owned,
    Copied,
    Declared,
}

/// Whether the inliner could use a copy of `function`. It must stay within
/// what the merged build may inline: a public function that another image
/// can replace is not copied.
fn copyable(function: &Function, size: usize) -> bool {
    let attrs = &function.attrs;
    (function.local || attrs.noninterposable || attrs.no_semantic_interposition)
        && !attrs.weak
        && !function.weak_odr
        && !attrs.noinline
        && !attrs.optnone
        && !attrs.cold
        && !attrs.naked
        && !attrs.interrupt
        && !attrs.used
        && !attrs.retain
        && !function.sig.variadic
        && !function.sig.returns_twice
        && (attrs.alwaysinline || size <= COPY_LIMIT)
}

/// Whether a second body of `function` would do more than run: assembly can
/// define symbols, and a section can be a table.
fn has_identity(function: &Function) -> bool {
    function.attrs.section.is_some()
        || function
            .layout_insts()
            .any(|(_, i)| matches!(function.inst_data(i), InstData::InlineAsm { .. }))
}

/// Splits a merged and verified module into units, without the empty ones.
fn split(
    mut module: Module,
    files: &FxHashMap<String, Source>,
    copies: bool,
) -> (Vec<Unit>, Program) {
    for function in &mut module.functions {
        // A call that is gone is no user.
        function.compact_callees();
    }
    keel_opt::mark_program_cycles(&mut module);
    let graph = Graph::new(&module);
    let home = homes(&module, &graph, files);
    let functions = graph.functions;
    let symbols = home.len();
    let assembly = keel_opt::AssemblyNames::of(&module);
    let named: Vec<bool> = (module.functions.iter().map(|f| &f.name))
        .chain(module.data.iter().map(|d| &d.name))
        .map(|name| assembly.may_use(name))
        .collect();
    drop(assembly);
    let is_import = |symbol: usize| {
        let data = symbol.checked_sub(functions);
        data.is_some_and(|data| module.data[data].init.is_none())
    };

    let mut copied = Vec::with_capacity(functions);
    let mut private = Vec::with_capacity(functions);
    for (symbol, function) in module.functions.iter().enumerate() {
        let size = size(function);
        copied.push(copies && copyable(function, size));
        // Direct calls cannot tell which copy they reach: the data a body
        // refers to still has one owner.
        private.push(
            size <= PRIVATE_LIMIT
                && function.local
                && !graph.addressed[symbol]
                && !named[symbol]
                && !has_identity(function),
        );
    }

    let mut roles: Vec<FxHashMap<usize, Role>> = vec![FxHashMap::default(); UNITS];
    // Other units, and assembly in any unit, refer to these.
    let mut exported = named.clone();
    for (unit, roles) in roles.iter_mut().enumerate() {
        let mut level: Vec<usize> = (0..symbols)
            .filter(|&symbol| home[symbol] == unit && !is_import(symbol))
            .collect();
        roles.extend(level.iter().map(|&symbol| (symbol, Role::Owned)));
        for depth in 0.. {
            let mut next = Vec::new();
            for &symbol in &level {
                if symbol < functions && depth < COPY_DEPTH {
                    for &target in graph.calls[symbol].iter().filter(|&&t| t < functions) {
                        if copied[target]
                            && matches!(roles.get(&target), None | Some(Role::Declared))
                        {
                            roles.insert(target, Role::Copied);
                            next.push(target);
                        }
                    }
                }
                for &target in &graph.references[symbol] {
                    roles.entry(target).or_insert(Role::Declared);
                }
            }
            if next.is_empty() {
                break;
            }
            level = next;
        }
        for (&symbol, &role) in &*roles {
            exported[symbol] |= match role {
                Role::Owned => false,
                Role::Copied => !private[symbol],
                Role::Declared => !is_import(symbol),
            };
        }
    }
    drop(graph);

    let mut program = Program {
        assembly: std::mem::take(&mut module.assembly),
        ..Program::default()
    };
    // Some passes hold back when there is any.
    let assembly = &program.assembly;
    let owns = |roles: &FxHashMap<usize, Role>| roles.values().any(|&role| role == Role::Owned);
    roles.retain(owns);
    let mut units: Vec<Module> = roles
        .iter()
        .map(|_| Module {
            assembly: assembly.clone(),
            debug_language: module.debug_language,
            ..Module::default()
        })
        .collect();
    // Sizes by unit and file, from which each unit gets the allowance that
    // the merged module gets for the same functions.
    let mut sizes: Vec<FxHashMap<&str, usize>> = vec![FxHashMap::default(); units.len()];
    for (symbol, mut function) in module.functions.into_iter().enumerate() {
        program.functions.insert(function.name.clone(), symbol);
        let file = files.get(&function.name).map_or("", |s| s.file.as_str());
        if private[symbol] {
            for (unit, roles) in units.iter_mut().zip(&roles) {
                if roles.get(&symbol) == Some(&Role::Copied) {
                    unit.functions.push(function.clone());
                }
            }
        }
        if exported[symbol] && function.local {
            let linkage = Linkage {
                hidden: function.hidden,
                noninterposable: function.attrs.noninterposable,
            };
            program.exported.insert(function.name.clone(), linkage);
            function.local = false;
            function.hidden = true;
            function.attrs.noninterposable = true;
            function.unit_role = UnitRole::Exported;
        }
        let mut owner = None;
        let mut shared = false;
        for (index, roles) in roles.iter().enumerate() {
            match roles.get(&symbol) {
                Some(Role::Owned) => owner = Some(index),
                Some(Role::Copied) if private[symbol] => shared = true,
                Some(Role::Copied) => {
                    let mut copy = function.clone();
                    copy.unit_role = UnitRole::InlineOnly;
                    units[index].functions.push(copy);
                }
                Some(Role::Declared) => units[index].decls.push(declare(&function)),
                _ => {}
            }
        }
        let owner = owner.expect("every function has an owner");
        if shared && function.local {
            program.owners.insert(function.name.clone(), owner);
        }
        *sizes[owner].entry(file).or_default() += size(&function);
        units[owner].functions.push(function);
    }
    for (data, mut object) in module.data.into_iter().enumerate() {
        let symbol = functions + data;
        program.data.insert(object.name.clone(), data);
        let mut owner = None;
        for (index, roles) in roles.iter().enumerate() {
            match roles.get(&symbol) {
                Some(Role::Owned) => owner = Some(index),
                Some(_) => units[index].data.push(DataObject {
                    name: object.name.clone(),
                    thread_local: object.thread_local,
                    weak: object.weak && object.init.is_none(),
                    ..DataObject::default()
                }),
                None => {}
            }
        }
        if object.init.is_none() {
            program.data_imports.push(object);
            continue;
        }
        if exported[symbol] && object.local {
            program.exported_data.insert(object.name.clone());
            // Assembly in another unit may use it. Passes may see the others
            // as local, but merging must not.
            object.local = !named[symbol];
        }
        let owner = owner.expect("every object has an owner");
        units[owner].data.push(object);
    }
    program.imports = module.decls;
    for unit in &mut units {
        let used: FxHashSet<&str> = unit.functions.iter().flat_map(direct_callees).collect();
        let addresses = unit.functions.iter().flat_map(data_references);
        let addresses: FxHashSet<&str> = addresses
            .chain(unit.data.iter().flat_map(pointers))
            .collect();
        let imports = program.imports.iter().filter(|decl| {
            let name = decl.name.as_str();
            !program.functions.contains_key(name)
                && (used.contains(name) || addresses.contains(name))
        });
        let imports: Vec<FuncDecl> = imports.cloned().collect();
        unit.decls.extend(imports);
        unit.decls.sort_by(|a, b| a.name.cmp(&b.name));
        unit.sync_function_attrs();
        debug_assert!(
            keel_ir::verify_module(unit).is_ok(),
            "{:?}",
            keel_ir::verify_module(unit)
        );
    }
    let floor = keel_opt::InlineBudget::allowance(&Module::default());
    let units = units
        .into_iter()
        .zip(sizes)
        .map(|(module, sizes)| Unit {
            module,
            allowance: sizes.values().map(|size| floor.max(size / 2)).sum(),
        })
        .collect();
    (units, program)
}

/// The declaration of `function` for a unit that does not define it.
fn declare(function: &Function) -> FuncDecl {
    FuncDecl {
        name: function.name.clone(),
        sig: function.sig.clone(),
        attrs: FunctionAttrs {
            used: false,
            retain: false,
            section: None,
            constructor: false,
            destructor: false,
            ..function.attrs.clone()
        },
    }
}

/// Makes one module of the optimized units again. Definitions return to their
/// place in the merged program and get their linkage back, and what a pass
/// added follows them.
fn recombine(mut units: Vec<Module>, program: Program) -> Result<Module, String> {
    // Merging gives every local a new name if another unit uses its name.
    for (index, unit) in units.iter_mut().enumerate() {
        unit.assembly.clear();
        for object in &mut unit.data {
            object.local &= !program.exported_data.contains(&object.name);
        }
        for function in &mut unit.functions {
            function.local &= program.owners.get(&function.name) != Some(&index);
        }
    }
    // Something that no unit refers to is still declared.
    let imports = Module {
        decls: program.imports,
        data: program.data_imports,
        ..Module::default()
    };
    units.push(imports);
    let (mut module, origins) = keel_ir::merge_modules_with_origins(units)
        .map_err(|e| format!("recombining units: {e}"))?;
    module.assembly = program.assembly;
    // A copy that other units have too was renamed. It belongs beside the
    // original.
    let place = |places: &FxHashMap<String, usize>, name: &str| {
        let name = origins.renamed.get(name).map_or(name, String::as_str);
        places.get(name).copied().unwrap_or(usize::MAX)
    };
    module
        .functions
        .sort_by_cached_key(|f| place(&program.functions, &f.name));
    module
        .data
        .sort_by_cached_key(|d| place(&program.data, &d.name));
    for function in &mut module.functions {
        if let Some(linkage) = program.exported.get(&function.name) {
            function.local = true;
            function.hidden = linkage.hidden;
            function.attrs.noninterposable = linkage.noninterposable;
        }
        function.local |= program.owners.contains_key(&function.name);
        function.unit_role = UnitRole::Whole;
        function.program_cycle = ProgramCycle::None;
        function.compact_callees();
    }
    for object in &mut module.data {
        object.local |= program.exported_data.contains(&object.name);
    }
    drop_unused(&mut module);
    module.sync_function_attrs();
    Ok(module)
}

/// Deletes the functions whose last caller was in another unit, with the
/// helpers that passes split off from them.
fn drop_unused(module: &mut Module) {
    let assembly = keel_opt::AssemblyNames::of(module);
    let indices: FxHashMap<&str, usize> = module
        .functions
        .iter()
        .zip(0..)
        .map(|(f, i)| (f.name.as_str(), i))
        .collect();
    let mut live: Vec<bool> = module
        .functions
        .iter()
        .map(|f| {
            let attrs = &f.attrs;
            !f.local
                || attrs.used
                || attrs.retain
                || attrs.constructor
                || attrs.destructor
                || assembly.may_use(&f.name)
        })
        .collect();
    let mut work: Vec<usize> = (0..live.len()).filter(|&i| live[i]).collect();
    let mut mark = |name: &str, work: &mut Vec<usize>| {
        if let Some(&index) = indices.get(name)
            && !std::mem::replace(&mut live[index], true)
        {
            work.push(index);
        }
    };
    for name in module.data.iter().flat_map(pointers) {
        mark(name, &mut work);
    }
    while let Some(index) = work.pop() {
        let f = &module.functions[index];
        for name in direct_callees(f).chain(data_references(f)) {
            mark(name, &mut work);
        }
    }
    drop(indices);
    let mut live = live.into_iter();
    module.functions.retain(|_| live.next() == Some(true));
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: usize = 6;
    const PER_FILE: usize = 12;

    /// Files of functions that call into each other, each with its own
    /// private `helper` and a literal. `edited` gets one more statement.
    fn program(edited: Option<(usize, usize)>, extra: bool) -> Vec<Unit> {
        let mut texts = Vec::new();
        let mut inputs = Vec::new();
        if extra {
            texts.push("func @extra() local {\nblock0:\n    return\n}\ndata @helper = local align 4 { i32 1 }\n".to_owned());
            inputs.push("dir/extra.c".to_owned());
        }
        for file in 0..FILES {
            let other = (file + 1) % FILES;
            let mut text = format!(
                "data @.L.str.0 = local literal const align 1 {{ b\"file {file}\\0\\0\" }}\n\
                 func @helper(i64) -> i64 noinline local {{\nblock0(v0: i64):\n    \
                 v1 = symbol_addr @.L.str.0\n    v2 = load.i64 align 1 v1\n    \
                 v3 = iadd v0, v2\n    return v3\n}}\n"
            );
            for i in 0..PER_FILE {
                let edit = if edited == Some((file, i)) { 9 } else { 1 };
                text.push_str(&format!(
                    "decl @f{other}_{i}(i64) -> i64\n\
                     func @f{file}_{i}(i64) -> i64 {{\nblock0(v0: i64):\n    \
                     v1 = call @f{other}_{i}(v0)\n    v2 = call @helper(v1)\n    \
                     v3 = iconst.i64 {edit}\n    v4 = iadd v2, v3\n    return v4\n}}\n"
                ));
            }
            texts.push(text);
            inputs.push(format!("dir/file{file}.c"));
        }
        texts.push("decl @f0_0(i64) -> i64\nfunc @main(i64) -> i64 {\nblock0(v0: i64):\n    v1 = call @f0_0(v0)\n    return v1\n}\n".into());
        inputs.push("dir/main.c".into());
        let modules = texts.iter().map(|t| keel_ir::parse(t).unwrap()).collect();
        let (mut module, origins) = keel_ir::merge_modules_with_origins(modules).unwrap();
        keel_ir::internalize(&mut module, |name| name == "main");
        let mut files = files(&module, &origins, &inputs);
        name_constants_by_content(&mut module, &mut files);
        split(module, &files, true).0
    }

    fn owned(unit: &Unit) -> impl Iterator<Item = &Function> {
        let copy = |f: &&Function| !f.is_inline_only();
        unit.module.functions.iter().filter(copy)
    }

    #[test]
    fn every_name_has_one_exported_definition() {
        let units = program(None, false);
        assert!(units.len() > 2);
        let mut exported = FxHashSet::default();
        for f in units.iter().flat_map(owned).filter(|f| !f.local) {
            assert!(exported.insert(f.name.clone()), "{}", f.name);
        }
        let mut copies = 0;
        for unit in &units {
            for f in unit.module.functions.iter().filter(|f| f.is_inline_only()) {
                assert!(!f.local && f.attrs.noninterposable);
                assert!(exported.contains(&f.name), "{}", f.name);
                copies += 1;
            }
            for f in owned(unit) {
                for callee in direct_callees(f) {
                    let here = unit.module.functions.iter().any(|f| f.name == callee);
                    assert!(here || exported.contains(callee), "{callee}");
                }
            }
        }
        assert_eq!(copies, 0, "every function here is small enough to keep");
    }

    /// The contents of each unit, by what it owns.
    fn contents(units: &[Unit]) -> FxHashMap<String, String> {
        let first = |unit: &Unit| {
            let mut names: Vec<_> = owned(unit).map(|f| f.name.clone()).collect();
            names.extend(unit.module.data.iter().map(|d| d.name.clone()));
            names.sort();
            names.join(" ")
        };
        let text = |unit: &Unit| format!("{} {}", unit.allowance, unit.module);
        units.iter().map(|unit| (first(unit), text(unit))).collect()
    }

    #[test]
    fn an_edit_changes_the_units_that_hold_the_function() {
        let before = contents(&program(None, false));
        let mut whole = 0;
        for (file, i) in [(0, 3), (2, 7), (5, 11)] {
            let after = contents(&program(Some((file, i)), false));
            let name = format!("@f{file}_{i}(");
            for (key, text) in &before {
                let holds = text.contains(&format!("func {name}"));
                assert_eq!(after[key] == *text, !holds, "{name} {key}");
                whole += usize::from(!holds);
            }
        }
        assert!(whole > 0);
    }

    #[test]
    fn another_input_does_not_move_functions() {
        let homes = |units: &[Unit]| {
            let mut sets: Vec<Vec<String>> = units
                .iter()
                .map(|unit| {
                    let names = owned(unit).filter(|f| f.name.starts_with('f'));
                    names.map(|f| f.name.clone()).collect()
                })
                .filter(|names: &Vec<String>| !names.is_empty())
                .collect();
            sets.sort();
            sets
        };
        // The new file comes first and shares the name of the helpers.
        assert_eq!(homes(&program(None, false)), homes(&program(None, true)));
    }
}
