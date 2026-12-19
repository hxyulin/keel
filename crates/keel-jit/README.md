# keel-jit

An in-process loader for arm64 macOS and x86-64 Linux. `Jit::load` links
native code into the current process. Use `compile::module` and `Unit::Object`
for Keel IR, or pass native object bytes with `Unit::MachO` on macOS and
`Unit::Elf` on Linux. Only load trusted code. The `keel run` command
currently uses the macOS loader.

## Linux x86-64

Use ELF symbol names such as `main` and `strlen`. The loader resolves imports
against earlier images, `Hooks::lookup`, registered archives and finally
`dlsym`. `Jit::load_library` searches each directory for `lib<name>.so`
then `lib<name>.a` and falls back to opening `lib<name>.so` by name.
`run_executable` roots archive selection at `main`. `run_main` passes the
supplied arguments and the process environment to the entry point.

`keel_link::elf::relocatable::link_jit` selects archive members and merges
ELF units. The loader places allocated sections in an anonymous arena
reserved with `PROT_NONE`. The 2 GiB limit keeps RIP-relative references in range. It makes the claimed pages writable, applies
RELA relocations, then seals code and branch stubs RX, constants and TLS
templates read-only, and mutable data RW. Out-of-range PLT calls use nearby
indirect jumps. GOT entries, branch targets and TLS descriptors occupy
read-only pages separate from executable stubs. The loader registers
each terminated `.eh_frame` table with `__register_frame` and runs
`.init_array` functions in priority order after releasing the load lock.

The loader expects GNU `libgcc_s` semantics for `__register_frame`. One
call registers every FDE in a terminated table. LLVM `libunwind` variants
that expect one FDE per call are unsupported.

The built-in function table stages new entries until the image is sealed.
On failure the loader discards provisional pages and restores the arena
reservation. Custom hooks own any side effects of their callbacks.
If either definition of a name is weak, the first published definition
wins across images, as on macOS.

Compile external objects with `-fPIC`. The loader supports general-dynamic
and local-dynamic TLS for JIT definitions. Its `__tls_get_addr` replacement
copies an image's aligned template on first access in each thread. Keel IR
uses a TLSGD helper for each referenced TLS variable. Fixed thread-pointer
offsets, TLS in host libraries and TLSDESC are unsupported.

In `Calls::Slots` mode, a 24-byte x86-64 entry jumps through a writable word
at the same offset in a separate 16 KiB chunk. Replacement updates that
word atomically. Linux uses stable entries for both compile options. On
first call the lazy path passes its address in r11. The thunk preserves
the SysV integer arguments, RAX and XMM0–XMM7. The thunk does not save the upper
parts of YMM or ZMM registers. Lazy calls cannot pass arguments in those lanes.

## Loading a Mach-O image on macOS

`Jit::load` takes a set of units and makes them one image:

1. keel-link's Mach-O linker links the units in its JIT mode
   (`keel_link::link_jit`). The image is an `MH_DYLIB` laid out at its final
   address in the JIT arena, so it needs no rebasing. After checking the final
   definitions, the loader claims the arena range and maps the data pages. The
   linker writes each segment straight to its address. Symbol resolution,
   archive extraction, commons, weak definitions, C-string merging, GOT and
   stubs, TLV descriptors and `__unwind_info` are the file linker's.
2. Names the units leave undefined resolve, in order, to earlier images, to
   `Hooks::lookup`, to members of archives added with `Jit::add_archive`, to
   section boundaries, and to system libraries through `dlsym`. The linker
   writes the resolved addresses into GOT entries, pointers and direct
   references, so the image has no dyld binds or rebases. A branch that cannot
   reach its target goes through the image's stub.
3. The loader gives the image's thread-locals a key, makes `__DATA_CONST` and `__LINKEDIT` read-only,
   registers unwind information and the debugger entry, publishes the
   image's external definitions and runs its `__mod_init_func` initializers.

A later load resolves against everything published so far, so a program can
grow one image at a time. Hidden (private extern) definitions are published
too: all images of a `Jit` form one linkage unit. In `Calls::Direct` mode a
second strong definition of a name is an error. The first weak definition
wins; a later image's references to its own weak copy stay with that copy.
A failed load publishes nothing. The loader checks duplicate definitions,
section bounds, TLS descriptors and initializer records before it claims
space. A failure after placement still consumes the claimed range.

`Jit::run_executable` loads one program into a fresh direct-call JIT. It
extracts `_main` from an archive when needed. Only the entry point enters the
loader's symbol map. Debuggers and `dladdr` retain the full symbol table.

`Jit::load_library` makes a native library available to later loads. It
searches the given directories as ld64 searches for `-l<name>`
(`lib<name>.tbd`, `.dylib`, then `.a` in each directory) or for
`-framework <name>` (`<name>.framework/<name>.tbd`, then the binary). It
opens a dylib or framework binary with `dlopen(RTLD_NOW | RTLD_GLOBAL)`, so
`dlsym` finds its names. A text stub opens by its `install-name`, which dyld
finds in the shared cache. An archive is added as with `Jit::add_archive`. A
name in no directory opens as `/usr/lib/lib<name>.dylib` or
`/System/Library/Frameworks/<name>.framework/<name>`.

## Memory on macOS

`MappedFile::open` is unsafe. Use it only if every writer will leave the
underlying file unchanged until the mapping drops. Replacing the path with a
new file by rename is fine. If another process may write or truncate the
file, give the JIT owned bytes instead.

```rust
let bytes = std::fs::read(path)?;
let unit = keel_jit::Unit::MachO { name, bytes: bytes.into() };
```

The arena (2 GiB by default, at most 4 GiB so ADRP reaches across it) is one
`MAP_JIT` mapping. `MAP_JIT | MAP_FIXED` over a reservation fails on macOS,
so the loader instead maps an image's data segments over the arena with
ordinary anonymous read-write pages. Data then stays writable while a
thread runs JIT code: `pthread_jit_write_protect_np` only switches `MAP_JIT`
pages, and only for the calling thread. `__TEXT` stays in `MAP_JIT` memory
and is written inside a `memory::WriteScope`, followed by
`sys_icache_invalidate`. Images grow from the start of the arena and
`Arena::alloc_code` blocks from its end. Dropping an unused arena releases its
reservation. After the first image or code allocation the mapping stays live
until process exit, since code pointers and debugger registrations can outlive
the session.

## Thread-local data on macOS

Mach-O code reaches a thread-local through a three-word descriptor in
`__thread_vars`: a thunk, a key and an offset into the image's TLS template
(`__thread_data` then `__thread_bss`). dyld fills the thunk and key only for
images it loads. The JIT resolves the descriptors' `__tlv_bootstrap` to its
own thunk and gives each image with thread-locals one pthread key, written
into every descriptor. The thunk reads the thread's block for that key from
the thread-specific data array at `TPIDRRO_EL0`, as `pthread_getspecific`
does. On a thread's first access it allocates the block, copies the template
and stores the block with `pthread_setspecific`; the key's destructor frees
it at thread exit. The slow path saves every register except x0, x16 and x17,
which callers of the thunk assume. Thread-local initializer functions
(`__thread_init`, used by C++ `thread_local` with dynamic initialization) are
rejected.

## Unwinding on macOS

Each image carries the linker's `__unwind_info`, with DWARF-mode entries
pointing into its `__eh_frame`, as in a linked file. The loader registers one
callback with `__unw_add_find_dynamic_unwind_sections` (libunwind in macOS 14
and later) that returns an image's sections for an address in its `__TEXT`.
C++ exceptions and Rust panics unwind through JIT frames with the same
compact encodings, personalities and LSDAs as in a linked program.
`__register_frame` is not used: it only covers DWARF FDEs, and keel emits
compact unwind.

## Debugging on macOS

The loader implements the GDB JIT interface: `__jit_debug_descriptor` and
`__jit_debug_register_code`. Each image is registered with itself as the
symbol file, since it is a complete Mach-O dylib with a symbol table, linked
at the address where it runs. lldb reads the interface on macOS only after
`settings set plugin.jit-loader.gdb.enable on`.

dyld cannot describe JIT addresses, so the loader resolves JIT references to
`dladdr` to its own function before trying `dlsym`. For an address inside a
JIT image it reports the image's first unit name and base address, and the
nearest symbol at or before the address from the image's symbol table, local
or external. The first lookup in an image sorts its symbols by address;
the names stay in the image's string table. Other addresses go to the real
`dladdr`. Units given as
`keel_object::Object` carry no names for local functions, so such an address
reports the nearest external symbol before it.

The loader also replaces `_NSGetExecutablePath` for JIT code. After
`Jit::set_executable_path(Some(path))`, it reports `path` with the real
function's contract: 0 and the NUL-terminated path when `*bufsize` is large
enough, otherwise -1 with `*bufsize` set to the size needed. A host that runs
programs from its own image files sets this so that a program that starts
itself again starts the image. The path belongs to the process, as the
arguments `run_main` sets do. Code outside JIT images always gets the real
function.

Only one JIT main can run in a process at a time. A nested or concurrent
`run_main` returns an error immediately and leaves the active main's arguments
unchanged. Another call can start after that main returns.

## Replaceable functions

`Calls::Slots` and `Hooks` let a frontend replace functions and compile them
lazily. For each global function an image defines, `Hooks::entry` may give a
stand-in address: references reach the function through it, while unwind
records keep naming the body. For a load with `LoadOptions::replaceable`,
whose code calls global functions through the GOT and takes their addresses
only from pointers in data, `Hooks::slot` names the word holding the
function's current address; GOT loads and stubs use that word instead of an
image GOT entry. Other code also takes function addresses through the GOT,
which must then give the entry, so it loads without slots. Hooks run on the
thread that called `load`, under the loader's lock. After placing an image
the loader calls `Hooks::define` with each body. Defining an existing
function name again in Slots mode replaces it.

`Functions::attach` installs a new table as the JIT's hooks in Slots mode.
Ordinary loads use the current hooks. A table's lazy loads and
`Functions::replace` use that table for resolution and publication, even
after another table takes over. The images share the JIT's symbol map.
When a table imports a function without an entry of its own, it starts
with the published body. Later replacements affect only that table's calls.

### Entries on macOS

Every global function gets a 24-byte entry in `MAP_JIT` memory, allocated in
16 KiB chunks from the arena:

```text
entry+0   ldr  x16, entry+16    load the slot
entry+4   br   x16
entry+8   ldr  x17, chunk+0     lazy path: load the resolver thunk
entry+12  br   x17              x16 = entry+8 names the function
entry+16  .quad body            the slot; entry+8 until compiled
```

Within one table the entry is the function's address. Function pointers
stay equal across replacements.
`Functions::replace` compiles a module and loads it; each function it
defines that already exists gets one atomic 8-byte store to its slot. The
store is to data, so it needs no instruction cache maintenance. Calls that
start afterwards run the new body, while threads already in an old body
finish there. Old bodies are never freed.

### Calls through the slot on macOS

Code compiled without changes reaches another image's function with a `bl`
to its entry, which then jumps to the body. `CompileOptions::replaceable()`
instead sets keel-codegen's `replaceable_functions`: calls and tail calls to
global functions load the callee from the GOT into x16 and branch through
it, and the replaceable load makes that GOT word the slot. Codegen then also
drops what assumes a callee's body: module-local preserved-register proofs,
call-setup outlining and the compile-speed direct emitter. `compile::module`
rewrites each `symbol_addr` of a function in such code into a load from a
private pointer word, which the loader resolves to the entry, so that the
GOT carries only calls.

On an Apple M-series core, a clang-built recursive `fib` costs 3.5% more per
call through the slot than with a direct `bl`, and 21-23% more with a `bl`
to an entry (whether the entry loads the slot or is a patched `b`). On keel
code under the JIT (`fib`, a loop calling a small hash step, and building
and freeing binary trees, each over 16 code placements), calls through the
slot are within 2.2% of direct calls. A `bl` to an entry ranges from 24%
faster than direct (the hash loop) to equal, so it depends more on the code
around it.

The frontend must not inline one global function into another: a caller
that inlined a callee keeps the old body after a replacement. Lowering one
function per module guarantees that.

### Lazy compilation

`Functions::declare` gives a function an entry whose slot points at the
entry's own lazy path. On macOS the first call reaches a thunk with x16 naming the
entry. The thunk saves x0-x8 and q0-q7, calls the resolver, restores them
and jumps to the body, so the call continues with its register arguments,
its stack arguments and its return address. The resolver asks the
`Source` set with `Functions::set_source` for the function's keel IR,
compiles it and loads it, which defines the body. One thread compiles a
function; other threads that call it meanwhile wait for that compile. A
thread that calls a function while it is compiling that same function gets
an error. A call cannot return an error to JIT code, so the resolver prints
the error and aborts the process. `Functions::prefetch` compiles a declared
function on a new thread ahead of its first call.

Each table keeps a weak reference to itself in its first entry chunk.
The resolver locks that record only long enough to upgrade the reference.
Separate tables resolve independently. Compiled calls go straight through
the slot. If the final definition releases a table while another call is
entering the resolver, that call reads the published body from the slot.

## Limits

- Linux AArch64 is unsupported. The GDB JIT interface, JIT-aware
  `dladdr` and executable-path override are macOS-only.
- Images are never unloaded, and initializers run but terminators
  (`__mod_term_func`) do not; `atexit` handlers run at process exit.
- Weak definitions do not coalesce across images.
- Replacement swaps code only. A replacement that changes a function's
  signature or the layout of data it shares with old code is the
  frontend's to handle; data definitions cannot be replaced.
- Keep the JIT alive while code may reach a lazy entry. After hook replacement
  the JIT retains the old table and source only while entries still need
  compilation. The last definition releases that reference. Declaring another
  lazy function retains the table again. Calling an unresolved entry after
  its table expires aborts like other lazy compilation failures.
