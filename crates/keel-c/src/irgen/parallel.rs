//! Lower independently, then emit in the original module worklist order.

use super::*;
use rayon::prelude::*;
use std::num::NonZeroUsize;

pub(super) enum DataEmission {
    String(usize),
    Initializer(Vec<u8>),
}

#[derive(Default)]
pub(super) struct Deferred<'p> {
    // Literals and initializers share the module's data order.
    pub(super) data: Vec<DataEmission>,
    pub(super) files: Vec<u32>,
    pub(super) types: Vec<(Ty<'p>, Sugar<'p>)>,
    pub(super) needs_module: bool,
}

pub(super) struct LoweredBody<'p> {
    func: Function,
    globals: Vec<usize>,
    deferred: Deferred<'p>,
    decls: Vec<FuncDecl>,
    helpers: Vec<Function>,
    statics: HashMap<usize, (&'p str, Option<DebugScope>)>,
    warnings: Vec<Error>,
    hints: keel_opt::InlineBranchHints,
}

impl<'p> Gen<'p> {
    pub(super) fn validate_definitions(&mut self, pool: Option<&rayon::ThreadPool>) -> R<()> {
        let unit = self.p;
        if let Some(pool) = pool {
            let funcs = &mut self.funcs;
            // Indexed by definition order, even if a later error finishes first.
            return pool.install(|| {
                funcs
                    .par_iter_mut()
                    .filter_map(|def| unit.validate_definition(def.as_ref()?).err())
                    .find_first(|_| true)
                    .map_or(Ok(()), Err)
            });
        }
        self.funcs
            .iter()
            .flatten()
            .try_for_each(|def| unit.validate_definition(def))
    }

    pub(super) fn lowering_workers(&self, requested: NonZeroUsize) -> usize {
        const TREE_BYTES_PER_WORKER: usize = 1 << 20;
        if requested.get() == 1 || self.funcs.len() < 16 {
            return 0;
        }
        let tree_bytes: usize = self
            .funcs
            .iter()
            .flatten()
            .map(|def| def.nodes.used_bytes())
            .sum();
        let workers = requested.get().min(tree_bytes / TREE_BYTES_PER_WORKER);
        if workers < 2 {
            return 0;
        }
        // Local placeholder names must not alias an imported C symbol.
        if self
            .p
            .globals
            .iter()
            .any(|g| g.symbol.starts_with(".init."))
        {
            return 0;
        }
        workers
    }

    pub(super) fn lowering_pool(workers: usize) -> rayon::ThreadPoolBuilder {
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .stack_size(16 << 20)
    }

    pub(super) fn with_lowering_pool<T>(
        &mut self,
        schedule: Option<(&keel_util::workers::BorrowWorkers<'_>, usize)>,
        pool: Option<&rayon::ThreadPool>,
        run: impl FnOnce(&mut Self, Option<&rayon::ThreadPool>) -> T,
    ) -> T {
        if let Some((borrow, count)) = schedule {
            let slots = borrow(count);
            let count = count.min(slots.count());
            if count >= 2 {
                return std::thread::scope(|scope| {
                    let threads =
                        std::cell::RefCell::new(keel_util::workers::WorkerJoins::default());
                    let pool = Self::lowering_pool(count)
                        .spawn_handler(|thread| {
                            let worker = std::thread::Builder::new()
                                .stack_size(16 << 20)
                                .spawn_scoped(scope, || thread.run())?;
                            threads.borrow_mut().push(worker);
                            Ok(())
                        })
                        .build()
                        .ok();
                    run(self, pool.as_ref())
                });
            }
        }
        run(self, pool)
    }

    pub(super) fn lower_bodies(
        &mut self,
        pool: &rayon::ThreadPool,
    ) -> Vec<Option<R<LoweredBody<'p>>>> {
        let workers = pool.current_num_threads();
        let mut contexts: Vec<_> = (0..workers).map(|_| (Vec::new(), self.worker())).collect();
        let mut results: Vec<_> = (0..self.funcs.len()).map(|_| None).collect();
        let mut groups: Vec<(_, usize, Vec<_>)> = Vec::new();
        for job in self.funcs.iter_mut().zip(&mut results) {
            let body = job.0.as_ref().expect("function available for lowering");
            let group = body.nodes.group();
            let size = body.nodes.used_bytes();
            if groups.last().is_none_or(|(key, ..)| *key != group) {
                groups.push((group, 0, Vec::new()));
            }
            let (_, bytes, jobs) = groups.last_mut().expect("group just seen");
            *bytes += size;
            jobs.push(job);
        }
        groups.sort_unstable_by_key(|(_, bytes, _)| std::cmp::Reverse(*bytes));
        let mut load = vec![0; workers];
        for (_, bytes, jobs) in groups {
            let (index, assigned) = load
                .iter_mut()
                .enumerate()
                .min_by_key(|(_, load)| **load)
                .expect("at least one worker");
            *assigned += bytes;
            contexts[index].0.extend(jobs);
        }
        pool.install(|| {
            contexts.into_par_iter().for_each(|(jobs, mut worker)| {
                for (def, result) in jobs {
                    let body = def
                        .as_mut()
                        .expect("all bodies still belong to the translation unit");
                    *result = match body.x86_feature_error.take() {
                        Some(error) => Some(Err(error)),
                        None => worker.lower_body(body),
                    };
                    if result.is_some() && !worker.debug {
                        *def = None;
                    }
                }
            });
        });
        results
    }

    fn worker(&self) -> Self {
        Self {
            lines: self.lines,
            optimized_debug: self.optimized_debug,
            fast_math: self.fast_math,
            preserve_memory_faults: self.preserve_memory_faults,
            constant_query_marker: self.constant_query_marker,
            share_inline_regions: self.share_inline_regions,
            definition_order: self.definition_order,
            error_return_type: self.error_return_type,
            warn_return_type: self.warn_return_type,
            warn_implicit_fallthrough: self.warn_implicit_fallthrough,
            library_builtins: self.library_builtins,
            deferred: Some(Deferred::default()),
            ..Self::for_unit(
                self.p,
                self.files,
                self.debug,
                self.library_builtin_symbols.clone(),
            )
        }
    }

    fn lower_body(&mut self, def: &FuncDef<'p>) -> Option<R<LoweredBody<'p>>> {
        let func = self.function(def);
        let deferred = std::mem::take(self.deferred.as_mut().expect("function worker"));
        let globals = std::mem::take(&mut self.worklist);
        for &g in &globals {
            self.used[g] = false;
        }
        for data in &deferred.data {
            if let DataEmission::String(id) = *data {
                self.strings_used[id] = false;
            }
        }
        self.anon.clear();
        self.generated_alignments.clear();
        self.srcfiles.clear();
        let decls = std::mem::take(&mut self.module.decls);
        let helpers = std::mem::take(&mut self.module.functions);
        let statics = std::mem::take(&mut self.static_locals);
        let warnings = std::mem::take(&mut self.warnings);
        let hints = std::mem::take(&mut self.branch_hints);
        if deferred.needs_module {
            return None;
        }
        Some(func.map(|func| LoweredBody {
            func,
            globals,
            deferred,
            decls,
            helpers,
            statics,
            warnings,
            hints,
        }))
    }

    pub(super) fn emit_body(&mut self, body: LoweredBody<'p>) -> Function {
        let LoweredBody {
            mut func,
            globals,
            deferred,
            decls,
            helpers,
            statics,
            warnings,
            hints,
        } = body;
        for global in globals {
            self.use_global(global);
        }
        let mut initializers = Vec::new();
        for data in deferred.data {
            match data {
                DataEmission::String(id) => {
                    self.string_symbol(id);
                }
                DataEmission::Initializer(bytes) => initializers.push(self.anon_data(&bytes)),
            }
        }
        if !initializers.is_empty() {
            func.rename_symbols(|name| {
                let index = name.strip_prefix(".init.")?.parse::<usize>().ok()?;
                Some(initializers[index].clone())
            });
        }
        for decl in decls {
            if !self.module.decls.iter().any(|d| d.name == decl.name) {
                self.module.decls.push(decl);
            }
        }
        for helper in helpers {
            if !self.module.has_symbol(&helper.name) {
                self.module.functions.push(helper);
            }
        }
        if self.lines {
            let files: Vec<_> = deferred
                .files
                .into_iter()
                .map(|file| {
                    self.srcloc(Loc {
                        file,
                        ..Loc::default()
                    })
                    .expect("debug enabled")
                    .file
                })
                .collect();
            func.remap_source_files(|file| files[file.index()]);
            let types: Vec<_> = deferred
                .types
                .into_iter()
                .map(|(ty, sugar)| self.debug_type(&ty, &sugar))
                .collect();
            func.debug_return = func.debug_return.and_then(|ty| types[ty.index()]);
            for var in &mut func.debug_vars {
                var.ty = types[var.ty.index()].expect("a void local");
            }
            for var in &mut func.debug_values {
                var.ty = types[var.ty.index()].expect("a void local");
            }
            self.static_locals.extend(statics);
        }
        self.warnings.extend(warnings);
        for (name, hints) in hints {
            self.branch_hints.entry(name).or_default().extend(hints);
        }
        func
    }
}
