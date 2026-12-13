//! Replaceable and lazily compiled functions on top of [`Calls::Slots`].
//!
//! [`Functions`] serves as the [`Jit`]'s [`Hooks`]. Every global function an
//! image defines gets an entry, and references to the
//! function resolve to that entry or, for GOT loads, to its slot word.
//! Loading an image that defines the name again replaces the function.
//!
//! A function the frontend [declares](Functions::declare) but has not
//! compiled starts with its slot on its entry's lazy path. The first call
//! reaches the resolver thunk with x16 naming the entry. The thunk saves the
//! argument registers (x0-x8, q0-q7), calls [`Functions::ensure`], restores
//! them and jumps to the body, so the original call continues with its
//! arguments, its stack arguments and its return address intact.
//!
//! One thread compiles a function. Others that call it meanwhile wait for
//! that compile and then continue into the body. A thread that reaches a lazy
//! entry while it is itself compiling that function would wait forever, so it
//! gets an error instead. A call cannot return an error to JIT code, so the
//! resolver prints it and aborts the process.
//!
//! The [`Jit`] keeps each table with entries alive through hook replacement.
//! Keep the JIT alive while code can reach an uncompiled entry.
//!
//! Names here are keel IR names, such as `main`; [`Hooks`] get Mach-O names.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::{self, JoinHandle, ThreadId};

use crate::compile::CompileOptions;
use crate::slots::{LAZY, SLOT, Slots};
use crate::{Calls, Hooks, ImageId, Jit, LoadOptions, Unit};

/// Gives the keel IR of a function on demand.
pub trait Source: Send + Sync {
    /// Lowers the function `name` to an optimized module that defines it.
    /// The module must not inline other global functions: a caller that
    /// inlined a callee keeps the old body when the callee is replaced.
    /// Putting one function in each module guarantees that.
    fn lower(&self, name: &str) -> Result<keel_ir::Module, String>;
}

/// Compiles and loads the function with the IR name given. It must define
/// the function, for example with [`Functions::replace`].
pub type Materialize = dyn Fn(&str) -> Result<(), String> + Send + Sync;

// Entry chunks outlive the JIT. Only the lazy path needs to look up an
// owner. Upgrade under the lock, then release it before invoking user code.
static OWNERS: LazyLock<Mutex<HashMap<usize, Weak<Functions>>>> = LazyLock::new(Mutex::default);

pub struct Functions {
    this: Weak<Functions>,
    jit: Weak<Jit>,
    options: CompileOptions,
    state: Mutex<State>,
    compiled: Condvar,
    materialize: OnceLock<Box<Materialize>>,
}

impl Drop for Functions {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = state.slots.owner() {
            OWNERS.lock().expect("lazy owners lock").remove(&key);
        }
    }
}

struct State {
    /// Entries by Mach-O name.
    slots: Slots,
    /// Entries being compiled, and by which thread.
    compiling: HashMap<u64, ThreadId>,
}

impl std::fmt::Debug for Functions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Functions").finish_non_exhaustive()
    }
}

unsafe extern "C" {
    fn keel_jit_lazy_entry();
}

fn mach_o(name: &str) -> String {
    format!("_{name}")
}

impl Functions {
    /// Installs new `Functions` as `jit`'s hooks. [`Functions::replace`] and
    /// [`Source`] modules compile with `options`, normally
    /// [`CompileOptions::replaceable`]. After another table is installed,
    /// loads through this table still use its own entries and definitions.
    ///
    /// # Errors
    /// Returns an error unless `jit` uses [`Calls::Slots`].
    pub fn attach(jit: &Arc<Jit>, options: CompileOptions) -> Result<Arc<Self>, String> {
        if jit.options().calls != Calls::Slots {
            return Err("replaceable functions need Calls::Slots".into());
        }
        let functions = Arc::new_cyclic(|this: &Weak<Functions>| Functions {
            this: this.clone(),
            jit: Arc::downgrade(jit),
            options,
            state: Mutex::new(State {
                slots: Slots::new(keel_jit_lazy_entry as *const () as u64),
                compiling: HashMap::new(),
            }),
            compiled: Condvar::new(),
            materialize: OnceLock::new(),
        });
        jit.set_hooks(functions.clone());
        Ok(functions)
    }

    /// Compiles lazy functions with `source`. It can be set once, and
    /// excludes [`Functions::set_materialize`].
    pub fn set_source(self: &Arc<Self>, source: Arc<dyn Source>) -> Result<(), String> {
        let this = Arc::downgrade(self);
        self.set_materialize(Box::new(move |name| {
            let functions = this.upgrade().ok_or("the functions were dropped")?;
            let module = source.lower(name)?;
            functions.load(name, &module).map(drop)
        }))
    }

    /// Sets the callback that compiles a lazy function. It can be set once.
    pub fn set_materialize(&self, materialize: Box<Materialize>) -> Result<(), String> {
        self.materialize
            .set(materialize)
            .map_err(|_| "a source is already set".to_owned())
    }

    /// Gives `name` an entry whose first call compiles it, and returns the
    /// entry. Calling an entry calls the function.
    pub fn declare(&self, name: &str) -> Result<u64, String> {
        self.declare_mach_o(&mach_o(name), None)
    }

    /// The entry for `name`, if it is declared or defined.
    pub fn entry(&self, name: &str) -> Option<u64> {
        self.lock().slots.get(&mach_o(name))
    }

    /// The slot word of `name`'s entry. Code compiled with replaceable
    /// functions loads its callee from this word, as from a GOT entry, and
    /// a lazy slot leads to the resolver just as the entry does.
    pub fn slot(&self, name: &str) -> Option<u64> {
        self.entry(name).map(|entry| entry + SLOT as u64)
    }

    /// Compiles `module` and loads it. Functions it defines that already
    /// exist are replaced: calls that start afterwards run the new body,
    /// and threads already in an old body finish there.
    pub fn replace(&self, module: &keel_ir::Module) -> Result<ImageId, String> {
        self.load("replacement", module)
    }

    /// Points `name`'s entry at `body`, creating the entry if needed. For
    /// code that is not loaded through the [`Jit`].
    pub fn define(&self, name: &str, body: u64) -> Result<u64, String> {
        let entry = self.declare(name)?;
        self.lock().slots.set(entry, body);
        Ok(entry)
    }

    /// Compiles `entry`'s function unless it already has a body, and returns
    /// the body.
    ///
    /// # Errors
    /// Returns an error for unknown entries, recursion or failed compilation.
    pub fn ensure(&self, entry: u64) -> Result<u64, String> {
        let me = thread::current().id();
        let mut state = self.lock();
        let name = loop {
            let name = state.slots.name(entry).ok_or("unknown lazy entry")?;
            let body = state.slots.body(entry);
            if body != entry + LAZY {
                return Ok(body);
            }
            let name = name.strip_prefix('_').unwrap_or(name);
            match state.compiling.get(&entry) {
                Some(&owner) if owner == me => {
                    return Err(format!("`{name}` was called while compiling itself"));
                }
                Some(_) => state = self.compiled.wait(state).expect("lazy state lock"),
                None => break name.to_owned(),
            }
        };
        state.compiling.insert(entry, me);
        drop(state);
        // A panicking prefetch must wake waiters before unwinding the worker.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match self.materialize.get() {
                Some(materialize) => materialize(&name),
                None => Err("no source is set".to_owned()),
            }
        }));
        let mut state = self.lock();
        state.compiling.remove(&entry);
        self.compiled.notify_all();
        match result {
            Ok(result) => result.map_err(|e| format!("cannot compile `{name}`: {e}"))?,
            Err(panic) => {
                drop(state);
                std::panic::resume_unwind(panic);
            }
        }
        let body = state.slots.body(entry);
        if body == entry + LAZY {
            return Err(format!("compiling `{name}` did not define it"));
        }
        Ok(body)
    }

    /// Compiles `name` on a new thread, so a later call finds it ready. A call
    /// made during the compile waits for it.
    pub fn prefetch(
        self: &Arc<Self>,
        name: &str,
    ) -> Result<JoinHandle<Result<u64, String>>, String> {
        let entry = self
            .entry(name)
            .ok_or_else(|| format!("`{name}` is not declared"))?;
        let this = Arc::clone(self);
        Ok(thread::spawn(move || this.ensure(entry)))
    }

    fn load(&self, unit: &str, module: &keel_ir::Module) -> Result<ImageId, String> {
        let object = crate::compile::module(module, &self.options)?;
        let replaceable = self.options.emission.replaceable_functions;
        self.jit()?.load_image(
            vec![Unit::Object {
                name: unit.to_owned(),
                object,
            }],
            LoadOptions { replaceable },
            crate::Load::Table(self),
        )
    }

    fn declare_mach_o(&self, name: &str, body: Option<u64>) -> Result<u64, String> {
        let jit = self.jit()?;
        let mut state = self.lock();
        if state.slots.owner().is_some() {
            return state.slots.entry(jit.arena(), name, body);
        }
        let table = self.this.upgrade().ok_or("the functions were dropped")?;
        let entry = state.slots.entry(jit.arena(), name, body)?;
        let key = state.slots.owner().expect("allocated entry chunk");
        jit.lazy_tables
            .lock()
            .expect("lazy tables lock")
            .push(table);
        OWNERS
            .lock()
            .expect("lazy owners lock")
            .insert(key, self.this.clone());
        Ok(entry)
    }

    fn jit(&self) -> Result<Arc<Jit>, String> {
        self.jit
            .upgrade()
            .ok_or_else(|| "the JIT was dropped".to_owned())
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("lazy state lock")
    }
}

impl Hooks for Functions {
    fn lookup(&self, name: &str) -> Option<u64> {
        self.lock().slots.get(name)
    }
    fn entry(&self, name: &str) -> Option<u64> {
        // The loader reports an error for a name it cannot redirect; an
        // arena too full for an entry chunk fails the load the same way.
        self.declare_mach_o(name, None).ok()
    }
    fn prior_entry(&self, name: &str, body: u64) -> Option<u64> {
        self.declare_mach_o(name, Some(body)).ok()
    }
    fn slot(&self, name: &str) -> Option<u64> {
        self.lock().slots.get(name).map(|entry| entry + SLOT as u64)
    }
    fn define(&self, name: &str, body: u64) {
        let state = self.lock();
        let entry = state
            .slots
            .get(name)
            .expect("the loader asked for an entry first");
        state.slots.set(entry, body);
    }
}

/// Called by the thunk with the chunk's owner word and x16 (`entry + LAZY`).
/// The thunk names it by symbol rather than through an asm operand.
#[unsafe(no_mangle)]
extern "C" fn keel_jit_lazy_resolve(owner: usize, lazy: u64) -> u64 {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let functions = OWNERS
            .lock()
            .expect("lazy owners lock")
            .get(&owner)
            .and_then(Weak::upgrade)
            .ok_or("lazy JIT session ended")?;
        functions.ensure(lazy - LAZY)
    }));
    match result {
        Ok(Ok(body)) => body,
        Ok(Err(error)) => {
            eprintln!("keel-jit: {error}");
            std::process::abort()
        }
        Err(_) => {
            eprintln!("keel-jit: a lazy compile panicked");
            std::process::abort()
        }
    }
}

// The lazy path's thunk. On entry x16 = entry + LAZY, x30 is the original
// caller's return address and the argument registers hold the call's
// arguments. Stack arguments stay where they are because sp is restored.
std::arch::global_asm!(
    ".text",
    ".p2align 2",
    ".globl _keel_jit_lazy_entry",
    "_keel_jit_lazy_entry:",
    ".cfi_startproc",
    "stp x29, x30, [sp, #-16]!",
    ".cfi_def_cfa_offset 16",
    ".cfi_offset w30, -8",
    ".cfi_offset w29, -16",
    "mov x29, sp",
    ".cfi_def_cfa w29, 16",
    "sub sp, sp, #208",
    "stp x0, x1, [sp, #0]",
    "stp x2, x3, [sp, #16]",
    "stp x4, x5, [sp, #32]",
    "stp x6, x7, [sp, #48]",
    "str x8, [sp, #64]",
    "stp q0, q1, [sp, #80]",
    "stp q2, q3, [sp, #112]",
    "stp q4, q5, [sp, #144]",
    "stp q6, q7, [sp, #176]",
    "and x9, x16, #0xffffffffffffc000",
    "ldr x0, [x9, #8]",
    "mov x1, x16",
    "bl _keel_jit_lazy_resolve",
    "mov x16, x0",
    "ldp q6, q7, [sp, #176]",
    "ldp q4, q5, [sp, #144]",
    "ldp q2, q3, [sp, #112]",
    "ldp q0, q1, [sp, #80]",
    "ldr x8, [sp, #64]",
    "ldp x6, x7, [sp, #48]",
    "ldp x4, x5, [sp, #32]",
    "ldp x2, x3, [sp, #16]",
    "ldp x0, x1, [sp, #0]",
    "mov sp, x29",
    "ldp x29, x30, [sp], #16",
    "br x16",
    ".cfi_endproc",
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Options;
    use crate::slots::tests::{RET, body};
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    type Sum = extern "C" fn(i64, i64, i64, i64, i64, i64, i64, i64, f64, f64, i64) -> i64;

    fn attached() -> (Arc<Jit>, Arc<Functions>) {
        let jit = Arc::new(
            Jit::new(Options {
                calls: Calls::Slots,
                arena_size: 256 * 1024,
            })
            .unwrap(),
        );
        let functions = Functions::attach(&jit, CompileOptions::replaceable()).unwrap();
        (jit, functions)
    }

    /// x0 + ... + x7 + the stack argument + d0 + d1, truncated.
    fn sum(functions: &Functions) -> u64 {
        let mut words: Vec<u32> = (1..8).map(|n| 0x8b00_0000 | (n << 16)).collect();
        words.extend([
            0xf940_03e9, // ldr x9, [sp]
            0x8b09_0000, // add x0, x0, x9
            0x9e78_0009, // fcvtzs x9, d0
            0x8b09_0000,
            0x9e78_0029, // fcvtzs x9, d1
            0x8b09_0000,
            RET,
        ]);
        body(functions.jit().unwrap().arena(), &words)
    }

    fn call(entry: u64) -> i64 {
        // SAFETY: the entry leads to `sum`, which has this signature.
        let f: Sum = unsafe { std::mem::transmute(entry) };
        f(1, 2, 3, 4, 5, 6, 7, 8, 9.5, 10.5, 11)
    }

    /// Functions whose materialize defines `sum` after `delay`, counting calls.
    fn counting(delay: Duration) -> (Arc<Jit>, Arc<Functions>, Arc<AtomicUsize>) {
        let (jit, functions) = attached();
        let count = Arc::new(AtomicUsize::new(0));
        let weak = Arc::downgrade(&functions);
        let calls = Arc::clone(&count);
        let materialize = move |name: &str| {
            calls.fetch_add(1, Ordering::SeqCst);
            thread::sleep(delay);
            let functions = weak.upgrade().unwrap();
            let body = sum(&functions);
            functions.define(name, body).map(drop)
        };
        functions.set_materialize(Box::new(materialize)).unwrap();
        (jit, functions, count)
    }

    #[test]
    fn first_call_compiles_and_keeps_its_arguments() {
        let (_jit, functions, count) = counting(Duration::ZERO);
        let entry = functions.declare("sum").unwrap();
        assert_eq!(call(entry), 66);
        assert_eq!(call(entry), 66);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_ne!(functions.lock().slots.body(entry), entry + LAZY);
    }

    #[test]
    fn a_replaced_table_lives_until_session_teardown() {
        let (jit, functions, calls) = counting(Duration::ZERO);
        let entry = functions.declare("sum").unwrap();
        let key = functions.lock().slots.owner().unwrap();
        let weak = Arc::downgrade(&functions);
        Functions::attach(&jit, CompileOptions::default()).unwrap();
        drop(functions);
        assert_eq!(call(entry), 66);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(jit);
        assert!(weak.upgrade().is_none());
        assert!(!OWNERS.lock().unwrap().contains_key(&key));
        assert_eq!(call(entry), 66);
    }

    #[test]
    fn loads_from_the_slot_reach_the_resolver_and_then_the_body() {
        let (_jit, functions, count) = counting(Duration::ZERO);
        functions.declare("sum").unwrap();
        let slot = functions.slot("sum").unwrap();
        // A tail call as replaceable code makes it, with the slot's address
        // in place of the GOT load: x16 = slot; ldr x16, [x16]; br x16.
        let mut words: Vec<u32> = (0..4)
            .map(|hw| {
                let op = if hw == 0 { 0xd280_0000 } else { 0xf280_0000 };
                op | (hw << 21) | (((slot >> (16 * hw)) as u32 & 0xffff) << 5) | 16
            })
            .collect();
        words.extend([0xf940_0210, 0xd61f_0200]);
        let caller = body(functions.jit().unwrap().arena(), &words);
        assert_eq!(call(caller), 66);
        assert_eq!(call(caller), 66);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn concurrent_first_calls_compile_once() {
        let (_jit, functions, count) = counting(Duration::from_millis(50));
        let entry = functions.declare("sum").unwrap();
        let start = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    call(entry)
                })
            })
            .collect();
        for t in threads {
            assert_eq!(t.join().unwrap(), 66);
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn prefetch_compiles_before_the_first_call() {
        let (_jit, functions, count) = counting(Duration::ZERO);
        let entry = functions.declare("sum").unwrap();
        let body = functions.prefetch("sum").unwrap().join().unwrap().unwrap();
        assert_ne!(body, entry + LAZY);
        assert_eq!(call(entry), 66);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unknown_and_foreign_entries_leave_the_session_usable() {
        let (_jit, functions, _) = counting(Duration::ZERO);
        let local = functions.declare("sum").unwrap();
        let (_other, table) = attached();
        let foreign = table.declare("sum").unwrap();
        for entry in [0, foreign] {
            assert!(functions.ensure(entry).is_err());
        }
        assert!(functions.ensure(local).is_ok());
        assert_eq!(call(local), 66);
    }

    #[test]
    fn errors_leave_the_function_lazy_and_retryable() {
        let (_jit, functions) = attached();
        let attempts = Arc::new(AtomicUsize::new(0));
        let weak = Arc::downgrade(&functions);
        let tries = Arc::clone(&attempts);
        let materialize = move |name: &str| {
            let functions = weak.upgrade().unwrap();
            let entry = functions.entry(name).unwrap();
            match tries.fetch_add(1, Ordering::SeqCst) {
                0 => Err("lowering failed".to_owned()),
                1 => functions.ensure(entry).map(drop),
                2 => panic!("materializer panicked"),
                _ => {
                    let body = sum(&functions);
                    functions.define(name, body).map(drop)
                }
            }
        };
        functions.set_materialize(Box::new(materialize)).unwrap();
        let entry = functions.declare("f").unwrap();
        let err = functions.ensure(entry).unwrap_err();
        assert_eq!(err, "cannot compile `f`: lowering failed");
        let err = functions.ensure(entry).unwrap_err();
        assert_eq!(
            err,
            "cannot compile `f`: `f` was called while compiling itself"
        );
        assert!(functions.prefetch("f").unwrap().join().is_err());
        let (send, receive) = std::sync::mpsc::channel();
        let retry = thread::spawn(move || send.send(functions.ensure(entry)).unwrap());
        receive
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        retry.join().unwrap();
        assert_eq!(call(entry), 66);
    }
}
