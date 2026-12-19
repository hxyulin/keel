//! Replaceable and lazily compiled functions on top of [`Calls::Slots`].
//!
//! [`Functions`] serves as the [`Jit`]'s [`Hooks`]. Every global function an
//! image defines gets an entry, and references to the
//! function resolve to that entry or, for GOT loads, to its slot word.
//! Loading an image that defines the name again replaces the function.
//!
//! A function the frontend [declares](Functions::declare) but has not
//! compiled starts with its slot on its entry's lazy path. The first call
//! reaches the resolver with the entry in x16 on arm64 or r11 on x86-64. It saves the
//! argument registers, calls [`Functions::ensure`], restores
//! them and jumps to the body, so the original call continues with its
//! arguments, its stack arguments and its return address intact.
//!
//! One thread compiles a function. Others that call it meanwhile wait for
//! that compile and then continue into the body. A thread that reaches a lazy
//! entry while it is itself compiling that function would wait forever, so it
//! gets an error instead. A call cannot return an error to JIT code, so the
//! resolver prints it and aborts the process.
//!
//! The [`Jit`] keeps tables with unresolved entries alive through hook replacement.
//! Keep the JIT alive while code can reach an uncompiled entry.
//!
//! Names here are keel IR names, such as `main`; [`Hooks`] get native names.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::{self, JoinHandle, ThreadId};

use crate::compile::CompileOptions;
use crate::slots::{Binding, LAZY, Owner, SLOT, Slots};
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

pub struct Functions {
    this: Weak<Functions>,
    jit: Weak<Jit>,
    options: CompileOptions,
    state: Mutex<State>,
    compiled: Condvar,
    materialize: OnceLock<Box<Materialize>>,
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

fn native_name(name: &str) -> String {
    if cfg!(target_os = "linux") {
        name.into()
    } else {
        ["_", name].concat()
    }
}

fn source_name(name: &str) -> &str {
    if cfg!(target_os = "linux") {
        name
    } else {
        name.strip_prefix('_').unwrap_or(name)
    }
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
        self.bind(&native_name(name), Binding::Lazy)
    }

    /// The entry for `name`, if it is declared or defined.
    pub fn entry(&self, name: &str) -> Option<u64> {
        let name = native_name(name);
        self.lock().slots.get(&name)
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
        self.bind(&native_name(name), Binding::Define(body))
    }

    /// Compiles `entry`'s function unless it already has a body, and returns
    /// the body.
    ///
    /// # Errors
    /// Returns an error for unknown entries, recursion or failed compilation.
    pub fn ensure(&self, entry: u64) -> Result<u64, String> {
        let me = thread::current().id();
        let mut state = self.lock();
        let (name, slot) = loop {
            let (name, slot) = state.slots.lookup(entry).ok_or("unknown lazy entry")?;
            let body = slot.load(Ordering::Acquire);
            if body != entry + LAZY {
                return Ok(body);
            }
            match state.compiling.get(&entry) {
                Some(&owner) if owner == me => {
                    let name = source_name(name);
                    return Err(format!("`{name}` was called while compiling itself"));
                }
                Some(_) => state = self.compiled.wait(state).expect("lazy state lock"),
                None => break (name.clone(), slot),
            }
        };
        state.compiling.insert(entry, me);
        drop(state);
        let name = source_name(&name);
        // A panicking prefetch must wake waiters before unwinding the worker.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match self.materialize.get() {
                Some(materialize) => materialize(name),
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
        let body = slot.load(Ordering::Acquire);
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
        let replaceable = cfg!(target_os = "macos") && self.options.emission.replaceable_functions;
        self.jit()?.load_image(
            vec![Unit::Object {
                name: unit.to_owned(),
                object,
            }],
            LoadOptions { replaceable },
            crate::Load::Table(self),
        )
    }

    fn bind(&self, name: &str, binding: Binding) -> Result<u64, String> {
        let jit = self.jit()?;
        let mut state = self.lock();
        // Check for an unwrapped table before publishing a new lazy slot.
        let pinned = state.slots.needs_source();
        let table = if pinned {
            None
        } else {
            Some(self.this.upgrade().ok_or("the functions were dropped")?)
        };
        let entry = state.slots.entry(jit.arena(), &self.this, name, binding)?;
        if pinned != state.slots.needs_source() {
            // Serialize transitions with declarations and definitions. A
            // resolver already in flight holds its own strong reference.
            let mut tables = jit.lazy_tables.lock().expect("lazy tables lock");
            let key = self.this.as_ptr() as usize;
            if let Some(table) = table {
                tables.insert(key, table);
            } else {
                tables.remove(&key);
            }
        }
        Ok(entry)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn stage_entries(
        &self,
        entries: &[(&str, u64)],
        install: impl FnOnce(&[u64]) -> Result<(), String>,
    ) -> Result<(), String> {
        let jit = self.jit()?;
        self.lock()
            .slots
            .stage(jit.arena(), &self.this, entries, install)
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
    #[cfg(target_os = "linux")]
    fn functions(&self) -> Option<&Self> {
        Some(self)
    }

    fn lookup(&self, name: &str) -> Option<u64> {
        self.lock().slots.get(name)
    }
    fn entry(&self, name: &str) -> Option<u64> {
        // The loader reports an error for a name it cannot redirect; an
        // arena too full for an entry chunk fails the load the same way.
        self.bind(name, Binding::Lazy).ok()
    }
    fn prior_entry(&self, name: &str, body: u64) -> Option<u64> {
        self.bind(name, Binding::Import(body)).ok()
    }
    fn slot(&self, name: &str) -> Option<u64> {
        self.lock().slots.get(name).map(|entry| entry + SLOT as u64)
    }
    fn define(&self, name: &str, body: u64) {
        self.bind(name, Binding::Define(body))
            .expect("the loader asked for an entry first");
    }
}

/// # Safety
/// The thunk passes its permanent owner record and x16 (`entry + LAZY`).
#[unsafe(no_mangle)]
unsafe extern "C" fn keel_jit_lazy_resolve(owner: &Owner, lazy: u64) -> u64 {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let entry = lazy - LAZY;
        if let Some(functions) = owner.get() {
            return functions.ensure(entry);
        }
        // Another call may have published the last body and released
        // the table after this call branched to the thunk.
        // SAFETY: the thunk supplied a real entry. Its slot stays mapped.
        let body = unsafe { crate::slots::slot(entry) }.load(Ordering::Acquire);
        (body != lazy)
            .then_some(body)
            .ok_or_else(|| "lazy JIT session ended".into())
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
#[cfg(target_os = "macos")]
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

#[cfg(target_os = "linux")]
// Preserve SysV integer and SSE arguments, including AL for variadic calls.
// Seven pushes align the stack for the resolver. Tail jumping keeps the
// original return address and all arguments passed on the stack in place.
std::arch::global_asm!(r"
    .text
    .globl keel_jit_lazy_entry
    keel_jit_lazy_entry:
    .cfi_startproc
    push rax
    .cfi_adjust_cfa_offset 8
    .cfi_offset rax, -16
    push rdi
    .cfi_adjust_cfa_offset 8
    .cfi_offset rdi, -24
    push rsi
    .cfi_adjust_cfa_offset 8
    .cfi_offset rsi, -32
    push rdx
    .cfi_adjust_cfa_offset 8
    .cfi_offset rdx, -40
    push rcx
    .cfi_adjust_cfa_offset 8
    .cfi_offset rcx, -48
    push r8
    .cfi_adjust_cfa_offset 8
    .cfi_offset r8, -56
    push r9
    .cfi_adjust_cfa_offset 8
    .cfi_offset r9, -64
    sub rsp, 128
    .cfi_adjust_cfa_offset 128
    movdqu [rsp+0], xmm0
    movdqu [rsp+16], xmm1
    movdqu [rsp+32], xmm2
    movdqu [rsp+48], xmm3
    movdqu [rsp+64], xmm4
    movdqu [rsp+80], xmm5
    movdqu [rsp+96], xmm6
    movdqu [rsp+112], xmm7
    mov rsi, r11
    and r11, -{chunk}
    mov rdi, [r11+{chunk}+8]
    call keel_jit_lazy_resolve
    mov r11, rax
    movdqu xmm0, [rsp+0]
    movdqu xmm1, [rsp+16]
    movdqu xmm2, [rsp+32]
    movdqu xmm3, [rsp+48]
    movdqu xmm4, [rsp+64]
    movdqu xmm5, [rsp+80]
    movdqu xmm6, [rsp+96]
    movdqu xmm7, [rsp+112]
    add rsp, 128
    .cfi_adjust_cfa_offset -128
    pop r9
    .cfi_restore r9
    .cfi_adjust_cfa_offset -8
    pop r8
    .cfi_restore r8
    .cfi_adjust_cfa_offset -8
    pop rcx
    .cfi_restore rcx
    .cfi_adjust_cfa_offset -8
    pop rdx
    .cfi_restore rdx
    .cfi_adjust_cfa_offset -8
    pop rsi
    .cfi_restore rsi
    .cfi_adjust_cfa_offset -8
    pop rdi
    .cfi_restore rdi
    .cfi_adjust_cfa_offset -8
    pop rax
    .cfi_restore rax
    .cfi_adjust_cfa_offset -8
    jmp r11
    .cfi_endproc
",chunk=const crate::slots::CHUNK);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Options;
    #[cfg(target_os = "macos")]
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
    #[cfg(target_os = "macos")]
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

    #[cfg(target_os = "linux")]
    fn sum(_: &Functions) -> u64 {
        extern "C" fn add(
            a: i64,
            b: i64,
            c: i64,
            d: i64,
            e: i64,
            f: i64,
            g: i64,
            h: i64,
            i: f64,
            j: f64,
            k: i64,
        ) -> i64 {
            a + b + c + d + e + f + g + h + i as i64 + j as i64 + k
        }
        add as *const () as u64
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
        assert!(!functions.lock().slots.needs_source());
    }

    #[test]
    fn a_replaced_table_lives_until_its_last_lazy_call() {
        let (jit, functions, calls) = counting(Duration::ZERO);
        let entry = functions.declare("sum").unwrap();
        let owner = functions.lock().slots.owner();
        let weak = Arc::downgrade(&functions);
        Functions::attach(&jit, CompileOptions::default()).unwrap();
        // A completed table can acquire another pending declaration.
        let address = functions.ensure(entry).unwrap();
        assert!(jit.lazy_tables.lock().unwrap().is_empty());
        let other = functions.declare("other").unwrap();
        assert_eq!(functions.declare("other").unwrap(), other);
        functions.define("sum", address).unwrap();
        drop(functions);
        assert!(owner.get().is_some());
        assert_eq!(call(other), 66);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(weak.upgrade().is_none());
        assert!(owner.get().is_none());
        // Simulate a thread that branched before the final publication.
        // SAFETY: both words are from the same permanent entry chunk.
        let late = unsafe { keel_jit_lazy_resolve(owner, entry + LAZY) };
        assert_eq!(late, address);
        drop(jit);
        assert_eq!(call(entry), 66);
    }

    #[test]
    fn shutdown_releases_pending_tables() {
        let (jit, functions) = attached();
        functions.declare("pending").unwrap();
        let owner = functions.lock().slots.owner();
        drop(functions);
        drop(jit);
        assert!(owner.get().is_none());
    }

    #[test]
    fn an_unwrapped_table_cannot_publish_an_orphaned_entry() {
        let (jit, functions) = attached();
        Functions::attach(&jit, CompileOptions::default()).unwrap();
        let table = Arc::try_unwrap(functions).unwrap();
        assert!(table.declare("orphan").is_err());
        assert!(table.entry("orphan").is_none());
    }

    #[test]
    #[cfg(target_os = "macos")]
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
        let (jit, functions, count) = counting(Duration::from_millis(50));
        let entry = functions.declare("sum").unwrap();
        Functions::attach(&jit, CompileOptions::default()).unwrap();
        drop(functions);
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
