# keel-jit

An in-process loader for arm64 macOS. It links keel's link units (and Mach-O
objects and archives) into memory in the current process, resolves their
symbols and runs them. `keel run` uses it to run C programs without writing
an executable. The crate is empty on other hosts.

## Loading an image

`Jit::load` takes a set of units and makes them one image:

1. keel-link's Mach-O linker links the units in its JIT mode
   (`keel_link::link_jit`). The image is an `MH_DYLIB` laid out at its final
   address in the JIT arena, so it needs no rebasing. Symbol resolution,
   archive extraction, commons, weak definitions, C-string merging, GOT and
   stubs, TLV descriptors and `__unwind_info` are the file linker's.
2. Names the units leave undefined resolve, in order, to earlier images, to
   `Hooks::lookup`, to members of archives added with `Jit::add_archive`, to
   section boundaries, and to system libraries through `dlsym`. The linker
   writes the resolved addresses into GOT entries, pointers and direct
   references, so the image has no dyld binds or rebases. A branch that cannot
   reach its target goes through the image's stub.
3. The loader copies the segments into the arena, gives the image's
   thread-locals a key, makes `__DATA_CONST` and `__LINKEDIT` read-only,
   registers unwind information and the debugger entry, publishes the
   image's external definitions and runs its `__mod_init_func` initializers.

A later load resolves against everything published so far, so a program can
grow one image at a time. Hidden (private extern) definitions are published
too: all images of a `Jit` form one linkage unit. In `Calls::Direct` mode a
second strong definition of a name is an error. The first weak definition
wins; a later image's references to its own weak copy stay with that copy.
A failed load publishes nothing, but its arena range is not reused.

## Memory

The arena (2 GiB by default, at most 4 GiB so ADRP reaches across it) is one
`MAP_JIT` mapping. `MAP_JIT | MAP_FIXED` over a reservation fails on macOS,
so the loader instead maps an image's data segments over the arena with
ordinary anonymous read-write pages. Data then stays writable while a
thread runs JIT code: `pthread_jit_write_protect_np` only switches `MAP_JIT`
pages, and only for the calling thread. `__TEXT` stays in `MAP_JIT` memory
and is written inside a `memory::WriteScope`, followed by
`sys_icache_invalidate`. Images grow from the start of the arena and
`Arena::alloc_code` blocks from its end.

## Thread-local data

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

## Unwinding

Each image carries the linker's `__unwind_info`, with DWARF-mode entries
pointing into its `__eh_frame`, as in a linked file. The loader registers one
callback with `__unw_add_find_dynamic_unwind_sections` (libunwind in macOS 14
and later) that returns an image's sections for an address in its `__TEXT`.
C++ exceptions and Rust panics unwind through JIT frames with the same
compact encodings, personalities and LSDAs as in a linked program.
`__register_frame` is not used: it only covers DWARF FDEs, and keel emits
compact unwind.

## Debugging

The loader implements the GDB JIT interface: `__jit_debug_descriptor` and
`__jit_debug_register_code`. Each image is registered with itself as the
symbol file, since it is a complete Mach-O dylib with a symbol table, linked
at the address where it runs. lldb reads the interface on macOS only after
`settings set plugin.jit-loader.gdb.enable on`.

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
thread that called `load`, under the loader's lock. After placing an image the loader calls `Hooks::define` with
each body. Defining an existing function name again in Slots mode replaces it.

## Limits

- arm64 macOS only. ELF and x86-64 Linux need an ELF JIT link mode in
  keel-link, `.tdata`/`.tbss` TLS (TLSDESC or a `__tls_get_addr`
  replacement) and `__register_frame` for `.eh_frame`.
- Images are never unloaded, and initializers run but terminators
  (`__mod_term_func`) do not; `atexit` handlers run at process exit.
- Weak definitions do not coalesce across images.
