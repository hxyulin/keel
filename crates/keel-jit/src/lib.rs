//! In-process loader for keel's arm64 macOS link units.
//!
//! [`Jit::load`] links units with `keel_link::link_jit` into a Mach-O image
//! laid out at its final address in the JIT arena, copies it there and makes
//! it runnable: thread-local descriptors get a key, libunwind and debuggers
//! learn about the image, and initializers run. Names an image leaves
//! undefined resolve to earlier images, then [`Hooks::lookup`], then members
//! of archives added with [`Jit::add_archive`], then system libraries
//! through `dlsym`. See `README.md` for the design. The crate is empty on
//! hosts other than arm64 macOS.
#![cfg(all(target_arch = "aarch64", target_os = "macos"))]

pub mod compile;
mod dladdr;
mod executable;
mod gdb;
mod image;
pub mod lazy;
mod library;
mod mapped;
pub mod memory;
mod slots;
mod tlv;
mod unwind;

pub use library::{Library, LibraryKind};
pub use mapped::MappedFile;
use memory::{Arena, PAGE, WriteScope, invalidate_icache};
use std::collections::HashMap;
use std::ffi::{CString, c_char, c_int};
use std::sync::{Arc, Mutex, RwLock};

/// How references between JIT functions are resolved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Calls {
    /// References reach function bodies directly. A name is defined once.
    #[default]
    Direct,
    /// References to JIT-defined global functions go through the stand-in
    /// addresses [`Hooks::entry`] returns, so a later image can replace a
    /// function by defining its name again.
    Slots,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub calls: Calls,
    /// Bytes of address space for images and code blocks. At most 4 GiB,
    /// so that ADRP reaches across the whole arena.
    pub arena_size: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            calls: Calls::Direct,
            arena_size: 2 << 30,
        }
    }
}

/// Callbacks for replaceable and lazily compiled functions. Names are
/// Mach-O symbol names, with the C underscore.
pub trait Hooks: Send + Sync {
    /// The address of a name that no image defines, such as a function the
    /// frontend declared but has not compiled. Asked before archives and
    /// system libraries.
    fn lookup(&self, name: &str) -> Option<u64> {
        let _ = name;
        None
    }
    /// In [`Calls::Slots`] mode, the stand-in address for a JIT-defined
    /// global function, asked while the image that defines it is linked.
    fn entry(&self, name: &str) -> Option<u64> {
        let _ = name;
        None
    }
    /// The entry to use when importing a function from an earlier image.
    /// A new table can initialize a missing slot with the published `body`.
    /// Existing entries, including explicit lazy declarations, take precedence.
    fn prior_entry(&self, name: &str, _body: u64) -> Option<u64> {
        self.entry(name)
    }
    /// In [`Calls::Slots`] mode, for a load with
    /// [`LoadOptions::replaceable`], the 8-byte word holding the current
    /// address of `name`. GOT loads of the name use this word.
    fn slot(&self, name: &str) -> Option<u64> {
        let _ = name;
        None
    }
    /// In [`Calls::Slots`] mode, called after an image is written and
    /// before its symbols are published, with the body of each function
    /// that [`Hooks::entry`] gave an address.
    fn define(&self, name: &str, body: u64) {
        let _ = (name, body);
    }
}

/// Settings for one [`Jit::load_with`].
#[derive(Clone, Copy, Debug, Default)]
pub struct LoadOptions {
    /// Every unit reaches global functions through the GOT only to call
    /// them, and takes their addresses from pointers in data, as
    /// replaceable-function code generation does. GOT loads of a name then
    /// use its [`Hooks::slot`] word. Other code also takes addresses through
    /// the GOT, which must give the entry, so it loads without slots.
    pub replaceable: bool,
}

/// One input to [`Jit::load`].
#[derive(Debug)]
pub enum Unit<'a> {
    /// An owned link unit from keel-asm.
    Object {
        name: String,
        object: keel_object::Object,
    },
    /// Mach-O object bytes, such as clang output. The bytes may be borrowed,
    /// for example from a mapped file: the loader reads them only during
    /// [`Jit::load`].
    MachO {
        name: String,
        bytes: std::borrow::Cow<'a, [u8]>,
    },
}

/// A symbol defined by a loaded image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub address: u64,
    pub code: bool,
    pub weak: bool,
}

/// A loaded image, by load order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageId(pub usize);

#[derive(Default)]
struct State {
    archives: Vec<(String, Arc<[u8]>)>,
    /// `(base, size)` of each image, by [`ImageId`].
    images: Vec<(usize, usize)>,
    hooks: Option<Arc<dyn Hooks>>,
}

/// A JIT session: an arena, the symbols its images define, and the archives
/// later images may draw members from. Shareable across threads; loads are
/// serialized.
pub struct Jit {
    arena: Arena,
    options: Options,
    state: Mutex<State>,
    // Tables with unresolved entries can change under the loader lock.
    lazy_tables: Mutex<HashMap<usize, Arc<lazy::Functions>>>,
    /// Symbols, readable without waiting for a load. Only a load, which
    /// holds `state`, writes them.
    published: RwLock<HashMap<String, Symbol>>,
}

impl std::fmt::Debug for Jit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jit")
            .field("arena", &self.arena)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

enum Load<'a> {
    Image,
    Executable,
    Table(&'a lazy::Functions),
}

/// Resolution of one image's undefined names.
struct Resolver<'a> {
    standalone: bool,
    calls: Calls,
    replaceable: bool,
    symbols: &'a HashMap<String, Symbol>,
    hooks: Option<&'a dyn Hooks>,
}

/// The arena range of an image being linked. Check its definitions before
/// claiming the range, since mapping data over JIT pages is irreversible.
struct ArenaOutput<'a> {
    arena: &'a Arena,
    base: usize,
    /// The claimed size, a multiple of [`PAGE`].
    size: usize,
    segments: Vec<keel_link::JitSegment>,
    published: &'a HashMap<String, Symbol>,
    calls: Calls,
    executable: bool,
    image: Option<image::Image>,
}

impl ArenaOutput<'_> {
    /// The segment whose file bytes include `offset`.
    fn segment(&self, offset: usize) -> Option<&keel_link::JitSegment> {
        self.segments
            .iter()
            .find(|s| offset >= s.file_offset && offset - s.file_offset < s.file_size)
    }

    fn copy(&self, mut offset: usize, mut data: &[u8]) -> keel_link::Result<()> {
        while !data.is_empty() {
            let s = *self
                .segment(offset)
                .ok_or("JIT image write outside its segments")?;
            let count = data.len().min(s.file_offset + s.file_size - offset);
            let to = (s.address as usize + (offset - s.file_offset)) as *mut u8;
            let _scope = (s.name == "__TEXT").then(WriteScope::new);
            // SAFETY: claim mapped the image. Text is writable for this thread
            // inside the scope.
            // The caller writes disjoint file ranges until the image is placed.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), to, count) };
            offset += count;
            data = &data[count..];
        }
        Ok(())
    }
}

impl keel_link::JitOutput for ArenaOutput<'_> {
    fn layout(
        &mut self,
        segments: &[keel_link::JitSegment],
        image_size: usize,
    ) -> keel_link::Result<()> {
        let mut end = self.base;
        let mut file_end = 0;
        let mut segments = segments.to_vec();
        for s in &mut segments {
            let address = usize::try_from(s.address).map_err(|_| "JIT segment address")?;
            let size = s
                .vm_size
                .checked_next_multiple_of(PAGE)
                .ok_or("JIT segment size overflow")?;
            let next_file = s
                .file_offset
                .checked_add(s.file_size)
                .ok_or("JIT segment file offset overflow")?;
            if address < end
                || s.file_offset < file_end
                || next_file > image_size
                || s.file_size > s.vm_size
                || !address.is_multiple_of(PAGE)
                || !self.arena.contains(address, size)
            {
                return Err("JIT segment outside its image".into());
            }
            // contains checked the end. Keep the rounded size for claim.
            end = address + size;
            file_end = next_file;
            s.vm_size = size;
        }
        self.size = end - self.base;
        self.segments = segments;
        Ok(())
    }

    fn write(&mut self, offset: usize, data: &[u8]) -> keel_link::Result<()> {
        if self.image.is_none() {
            return Err("JIT image was not placed".into());
        }
        self.copy(offset, data)
    }

    fn write_image(&mut self, spans: &[(usize, &[u8])], size: usize) -> keel_link::Result<bool> {
        let image = image::parse(spans, self.executable, self.calls, self.published)?;
        self.claim()?;
        self.image = Some(image);
        self.copy_parallel(spans, size)
    }
}

impl ArenaOutput<'_> {
    fn claim(&self) -> keel_link::Result<()> {
        self.arena.claim_image(self.base, self.size)?;
        // Only __TEXT stays in MAP_JIT memory.
        for s in self.segments.iter().filter(|s| s.name != "__TEXT") {
            self.arena.map_data(s.address as usize, s.vm_size)?;
        }
        Ok(())
    }

    fn copy_parallel(&self, spans: &[(usize, &[u8])], size: usize) -> keel_link::Result<bool> {
        const MIN_PARALLEL_IMAGE: usize = 8 * 1024 * 1024;
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(4);
        if size < MIN_PARALLEL_IMAGE || workers < 2 {
            return Ok(false);
        }
        let step = size.div_ceil(workers).next_multiple_of(PAGE);
        let copy = |start: usize| -> keel_link::Result<()> {
            let end = (start + step).min(size);
            let first = spans.partition_point(|(offset, data)| offset + data.len() <= start);
            let _scope = WriteScope::new();
            // Claimed pages are zeroed and each worker owns a whole range of pages.
            for &(offset, data) in &spans[first..] {
                if offset >= end {
                    break;
                }
                let left = start.max(offset);
                let right = end.min(offset + data.len());
                self.copy(left, &data[left - offset..right - offset])?;
            }
            Ok(())
        };
        std::thread::scope(|scope| {
            let jobs: Vec<_> = (step..size)
                .step_by(step)
                .map(|start| scope.spawn(move || copy(start)))
                .collect();
            let first = copy(0);
            let rest = jobs
                .into_iter()
                .map(|job| job.join().expect("image writer panicked"));
            std::iter::once(first)
                .chain(rest)
                .collect::<keel_link::Result<()>>()
        })?;
        Ok(true)
    }
}

impl keel_link::JitSymbols for Resolver<'_> {
    fn prior(&mut self, name: &str) -> Option<u64> {
        if name == "__tlv_bootstrap" {
            return Some(tlv::thunk());
        }
        if let Some(symbol) = self.symbols.get(name) {
            if self.calls == Calls::Slots
                && symbol.code
                && let Some(entry) = self.hooks.and_then(|h| h.prior_entry(name, symbol.address))
            {
                return Some(entry);
            }
            return Some(symbol.address);
        }
        if let Some(address) = self.hooks.and_then(|h| h.lookup(name)) {
            return Some(address);
        }
        // Replacements for what dyld answers about the process, which
        // differs for JIT code.
        match name {
            "_dladdr" => Some(dladdr::address()),
            "__NSGetExecutablePath" => Some(executable::address()),
            _ => None,
        }
    }
    fn system(&mut self, name: &str) -> Option<u64> {
        dlsym(name)
    }
    fn standalone(&self) -> bool {
        self.standalone
    }
    fn redirects_definitions(&self) -> bool {
        self.calls == Calls::Slots && self.hooks.is_some()
    }
    fn redirect(&mut self, name: &str) -> Option<u64> {
        if self.calls != Calls::Slots {
            return None;
        }
        self.hooks?.entry(name)
    }
    fn slot(&mut self, name: &str) -> Option<u64> {
        if self.calls != Calls::Slots || !self.replaceable {
            return None;
        }
        self.hooks?.slot(name)
    }
}

/// Look up a Mach-O symbol name in the process's loaded libraries.
pub fn dlsym(name: &str) -> Option<u64> {
    // Mach-O names carry the C underscore; dlsym takes C names.
    let c = CString::new(name.strip_prefix('_')?).ok()?;
    // SAFETY: dlsym with a NUL-terminated name.
    let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c.as_ptr()) };
    (!address.is_null()).then_some(address as u64)
}

impl Jit {
    /// Reserve a new arena. Dropping an unused JIT releases its reservation.
    /// Once the arena holds images or code, it stays mapped for the process.
    ///
    /// # Errors
    /// Returns an error if the arena cannot be mapped.
    pub fn new(options: Options) -> Result<Self, String> {
        if options.arena_size > 4 << 30 {
            return Err("JIT arena must be at most 4 GiB".into());
        }
        Ok(Self {
            arena: Arena::new(options.arena_size)?,
            options,
            state: Mutex::new(State::default()),
            lazy_tables: Mutex::new(HashMap::new()),
            published: RwLock::new(HashMap::new()),
        })
    }

    pub fn arena(&self) -> &Arena {
        &self.arena
    }

    pub fn options(&self) -> &Options {
        &self.options
    }

    /// Sets the hooks for subsequent loads. Each [`lazy::Functions`] table
    /// continues to resolve and publish its own loads through itself.
    pub fn set_hooks(&self, hooks: Arc<dyn Hooks>) {
        let old = self
            .state
            .lock()
            .expect("JIT state lock")
            .hooks
            .replace(hooks);
        // A user-provided hook destructor can call back into the JIT.
        drop(old);
    }

    /// Make an archive's members available to later loads. A load extracts
    /// a member when it defines a name the load's units need and no image
    /// or hook defines.
    pub fn add_archive(&self, name: impl Into<String>, bytes: impl Into<Arc<[u8]>>) {
        self.state
            .lock()
            .expect("JIT state lock")
            .archives
            .push((name.into(), bytes.into()));
    }

    /// Check whether any archive registered on this session satisfies `predicate`
    /// without re-reading archive files from disk.
    pub fn any_archive(&self, mut predicate: impl FnMut(&[u8]) -> bool) -> bool {
        self.state
            .lock()
            .expect("JIT state lock")
            .archives
            .iter()
            .any(|(_, bytes)| predicate(bytes))
    }

    /// Find a native library as ld64 finds `-l<name>` (with
    /// [`LibraryKind::Dylib`]) or `-framework <name>`, searching
    /// `search_paths` in order, and make it available to later loads. A
    /// dylib, framework or text stub is opened with `dlopen` (a stub by its
    /// install name), so its symbols resolve through `dlsym`. A static
    /// archive is added as with [`Jit::add_archive`]. A name no search path
    /// has opens as a system library from the dyld shared cache, at
    /// `/usr/lib/lib<name>.dylib` or
    /// `/System/Library/Frameworks/<name>.framework/<name>`.
    ///
    /// # Errors
    /// Returns an error for an invalid name, an unreadable file, or a
    /// library dyld cannot open.
    pub fn load_library(
        &self,
        name: &str,
        kind: LibraryKind,
        search_paths: &[std::path::PathBuf],
    ) -> Result<Library, String> {
        if name.is_empty() || name.contains('/') || name.contains('\0') {
            return Err(format!("invalid library name `{name}`"));
        }
        let path = match library::find(name, kind, search_paths) {
            Some(path) if path.extension().is_some_and(|e| e == "a") => {
                let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                self.add_archive(path.to_string_lossy(), bytes);
                return Ok(Library::Archive(path));
            }
            Some(path) if path.extension().is_some_and(|e| e == "tbd") => {
                library::install_name(&path)?
            }
            Some(path) => path,
            None => library::system_path(name, kind),
        };
        library::open(&path)?;
        Ok(Library::Opened(path))
    }

    /// The address range `(start, size)` of a loaded image.
    pub fn image_range(&self, id: ImageId) -> Option<(usize, usize)> {
        self.state
            .lock()
            .expect("JIT state lock")
            .images
            .get(id.0)
            .copied()
    }

    /// The symbol an image defines under the Mach-O name `name`.
    pub fn symbol(&self, name: &str) -> Option<Symbol> {
        self.published
            .read()
            .expect("JIT symbol lock")
            .get(name)
            .copied()
    }

    /// The address of a symbol an image defines, or of a system symbol.
    pub fn lookup(&self, name: &str) -> Option<u64> {
        self.symbol(name).map(|s| s.address).or_else(|| dlsym(name))
    }

    /// Link `units` into one image, place it in the arena and run its
    /// initializers.
    ///
    /// # Errors
    /// Returns a link error, a duplicate definition in [`Calls::Direct`]
    /// mode, or a mapping failure. A failed load defines nothing.
    pub fn load(&self, units: Vec<Unit<'_>>) -> Result<ImageId, String> {
        self.load_with(units, LoadOptions::default())
    }

    /// [`Jit::load`] with explicit settings.
    ///
    /// # Errors
    /// As for [`Jit::load`].
    pub fn load_with(&self, units: Vec<Unit<'_>>, options: LoadOptions) -> Result<ImageId, String> {
        self.load_image(units, options, Load::Image)
    }

    /// Loads a standalone program, runs its initializers, and calls its main.
    /// The image retains its debugger and unwind records. Only the entry
    /// point is needed in the loader's symbol map.
    ///
    /// # Errors
    /// Returns an error if the JIT already has images or hooks, is not in
    /// direct-call mode, or cannot load the program or call its main.
    pub fn run_executable(self, units: Vec<Unit<'_>>, args: &[String]) -> Result<i32, String> {
        self.load_image(units, LoadOptions::default(), Load::Executable)?;
        self.run_main(args)
    }

    fn load_image(
        &self,
        units: Vec<Unit<'_>>,
        options: LoadOptions,
        load: Load<'_>,
    ) -> Result<ImageId, String> {
        let (id, initializers) = {
            let mut state = self.state.lock().expect("JIT state lock");
            if matches!(load, Load::Executable)
                && (self.options.calls != Calls::Direct
                    || !state.images.is_empty()
                    || state.hooks.is_some())
            {
                return Err(
                    "a standalone program requires a fresh direct JIT without hooks".into(),
                );
            }
            self.load_locked(&mut state, units, options, load)?
        };
        // Initializers may call back into the JIT, so they run unlocked.
        for initializer in initializers {
            // SAFETY: the image's initializer table holds function
            // pointers into the loaded image, which takes no arguments that
            // its C compiler relied on.
            let f: extern "C" fn() = unsafe { std::mem::transmute(initializer) };
            f();
        }
        Ok(id)
    }

    fn load_locked(
        &self,
        state: &mut State,
        units: Vec<Unit<'_>>,
        options: LoadOptions,
        load: Load<'_>,
    ) -> Result<(ImageId, Vec<usize>), String> {
        let executable = matches!(load, Load::Executable);
        let hooks: Option<&dyn Hooks> = match load {
            Load::Table(table) => Some(table),
            Load::Image | Load::Executable => state.hooks.as_deref(),
        };
        let image_name = units.first().map_or_else(String::new, |unit| match unit {
            Unit::Object { name, .. } | Unit::MachO { name, .. } => name.clone(),
        });
        let mut objects = Vec::new();
        let mut machos = Vec::new();
        for unit in units {
            match unit {
                Unit::Object { name, object } => {
                    objects.push(keel_link::ObjectInput { name, object })
                }
                Unit::MachO { name, bytes } => machos.push((name, bytes)),
            }
        }
        let inputs: Vec<_> = machos
            .iter()
            .map(|(name, bytes)| keel_link::Input { name, bytes })
            .chain(state.archives.iter().map(|(name, bytes)| keel_link::Input {
                name,
                bytes: bytes.as_ref(),
            }))
            .collect();
        let base = self.arena.next_image();
        let symbols = self.published.read().expect("JIT symbol lock");
        let mut resolver = Resolver {
            standalone: executable,
            calls: self.options.calls,
            replaceable: options.replaceable,
            symbols: &symbols,
            hooks,
        };
        // The linker writes the image straight into the arena.
        let mut output = ArenaOutput {
            arena: &self.arena,
            base,
            size: 0,
            segments: Vec::new(),
            published: &symbols,
            executable,
            calls: self.options.calls,
            image: None,
        };
        keel_link::link_jit(objects, &inputs, base as u64, &mut resolver, &mut output)
            .map_err(|e| e.message().to_owned())?;
        let size = output.size;
        if let Some(text) = output.segments.iter().find(|s| s.name == "__TEXT") {
            invalidate_icache(text.address as usize, text.file_size);
        }
        let image = output.image.ok_or("missing JIT image")?;
        let end = base + size;
        let tls = self.thread_locals(&image)?;
        if let Some(key) = tls {
            for s in image.sections.iter().filter(|s| s.kind() == 0x13) {
                for at in (s.address..s.end).step_by(24) {
                    // SAFETY: descriptors are 24-byte triples in this image's
                    // writable data, which nothing has used yet.
                    unsafe { ((at + 8) as *mut u64).write(key) };
                }
            }
        }
        // Read-only after placement, as dyld leaves them.
        for segment in image
            .segments
            .iter()
            .filter(|s| matches!(s.name.as_str(), "__DATA_CONST" | "__LINKEDIT"))
        {
            self.arena
                .protect_read_only(segment.address, segment.vm_size)?;
        }
        let text = image
            .segments
            .iter()
            .find(|s| s.name == "__TEXT")
            .ok_or("JIT image has no __TEXT")?;
        let section = |name: &str| {
            image
                .sections
                .iter()
                .find(|s| s.segment == "__TEXT" && s.name == name)
                .map_or((0, 0), |s| (s.address, s.end - s.address))
        };
        unwind::register(unwind::Image {
            start: text.address,
            end: text.address + text.vm_size,
            base,
            eh_frame: section("__eh_frame"),
            unwind_info: section("__unwind_info"),
        })?;
        gdb::register(base, size);
        let linkedit = image
            .segments
            .iter()
            .find(|s| s.name == "__LINKEDIT")
            .ok_or("JIT image has no __LINKEDIT")?;
        dladdr::register(base, end, &image_name, linkedit, image.symtab)?;
        let initializers = image
            .sections
            .iter()
            .filter(|s| s.kind() == 9)
            .flat_map(|s| (s.address..s.end).step_by(8))
            // SAFETY: initializer sections hold resolved function pointers.
            .map(|at| unsafe { (at as *const usize).read() })
            .collect();
        if self.options.calls == Calls::Slots
            && let Some(hooks) = hooks
        {
            for (name, symbol) in &image.definitions {
                if symbol.code && hooks.entry(name).is_some() {
                    hooks.define(name, symbol.address);
                }
            }
        }
        drop(symbols);
        self.published
            .write()
            .expect("JIT symbol lock")
            .extend(image.definitions);
        state.images.push((base, size));
        Ok((ImageId(state.images.len() - 1), initializers))
    }

    /// Register the image's TLS template and return its key, if it has
    /// thread-locals.
    fn thread_locals(&self, image: &image::Image) -> Result<Option<u64>, String> {
        if !image.sections.iter().any(|s| s.kind() == 0x13) {
            return Ok(None);
        }
        let mut start = usize::MAX;
        let mut end = 0;
        let mut data_end = 0;
        let mut alignment = 1;
        for section in image
            .sections
            .iter()
            .filter(|s| matches!(s.kind(), 0x11 | 0x12))
        {
            start = start.min(section.address);
            end = end.max(section.end);
            alignment = alignment.max(section.alignment);
            if section.kind() == 0x11 {
                data_end = data_end.max(section.end);
            }
        }
        if start == usize::MAX {
            // Descriptors without template data: every variable is empty.
            return tlv::register(Vec::new(), 0, 1).map(Some);
        }
        // SAFETY: the template lies in this image's mapped data.
        let data = unsafe {
            std::slice::from_raw_parts(start as *const u8, data_end.saturating_sub(start))
        }
        .to_vec();
        tlv::register(data, end - start, alignment).map(Some)
    }

    /// Set the path `_NSGetExecutablePath` reports to JIT code, or with
    /// `None` restore the process's own. Code outside JIT images always
    /// sees the process's path. Like the arguments [`Jit::run_main`] sets,
    /// the path belongs to the process, so it applies to the JIT code of
    /// every `Jit`.
    ///
    /// # Errors
    /// Returns an error when the path holds a NUL byte.
    pub fn set_executable_path(&self, path: Option<&std::path::Path>) -> Result<(), String> {
        let path = path
            .map(|path| {
                CString::new(path.as_os_str().as_encoded_bytes())
                    .map_err(|_| format!("{}: path contains a NUL byte", path.display()))
            })
            .transpose()?;
        executable::set(path);
        Ok(())
    }

    /// Call the C `main` of a loaded image with `args` (including the
    /// program name) and the process environment, and return its status.
    /// The process's `_NSGetArgv` and `getprogname` report these arguments.
    ///
    /// # Errors
    /// Returns an error if no image defines `_main`, an argument holds a NUL
    /// byte, the argument count exceeds `c_int`, or any JIT main is active.
    pub fn run_main(&self, args: &[String]) -> Result<i32, String> {
        static MAIN_LOCK: Mutex<()> = Mutex::new(());
        let main = self
            .symbol("_main")
            .filter(|s| s.code)
            .ok_or("no loaded image defines `main`")?;
        let argc = c_int::try_from(args.len()).map_err(|_| "too many arguments")?;
        let args: Vec<CString> = args
            .iter()
            .map(|a| CString::new(a.as_str()).map_err(|_| "argument contains a NUL byte"))
            .collect::<Result<_, _>>()?;
        // A host callback may enter another JIT or wait for a thread that
        // does. Never wait for the active main or change its arguments.
        let _guard = MAIN_LOCK.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => "another JIT main is active",
            std::sync::TryLockError::Poisoned(_) => "JIT main lock poisoned",
        })?;
        // argv must outlive main, which may store it; leak it.
        let argv: &'static mut [*mut c_char] = Box::leak(
            args.into_iter()
                .map(CString::into_raw)
                .chain([std::ptr::null_mut()])
                .collect(),
        );
        unsafe extern "C" {
            fn _NSGetArgc() -> *mut c_int;
            fn _NSGetArgv() -> *mut *mut *mut c_char;
            fn _NSGetEnviron() -> *mut *mut *mut c_char;
            fn setprogname(name: *const c_char);
        }
        // SAFETY: these return pointers to the process's own argument and
        // environment variables. The guard excludes other JIT mains through
        // the call below.
        let envp = unsafe {
            *_NSGetArgc() = argc;
            *_NSGetArgv() = argv.as_mut_ptr();
            if argc > 0 {
                setprogname(argv[0]);
            }
            *_NSGetEnviron()
        };
        let apple: [*const c_char; 1] = [std::ptr::null()];
        type Main = unsafe extern "C" fn(
            c_int,
            *mut *mut c_char,
            *mut *mut c_char,
            *const *const c_char,
        ) -> c_int;
        // SAFETY: `_main` is a code symbol of a loaded image with the C
        // signature of main.
        let main: Main = unsafe { std::mem::transmute(main.address as usize) };
        // SAFETY: argv and envp are NUL-terminated arrays of C strings.
        Ok(unsafe { main(argc, argv.as_mut_ptr(), envp, apple.as_ptr()) })
    }
}

/// Names the linker defines for its own use, never published.
pub(crate) fn is_linker_name(name: &str) -> bool {
    matches!(name, "__mh_dylib_header" | "___dso_handle")
        || name.starts_with("section$start$")
        || name.starts_with("section$end$")
}

#[cfg(test)]
mod image_output_tests {
    use keel_link::{JitOutput, JitSegment};

    use super::{Arena, ArenaOutput, PAGE};

    #[test]
    fn parallel_image_writes_cross_segments_and_preserve_padding() {
        if !std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2) {
            return;
        }
        let half = 4 * 1024 * 1024;
        let size = 2 * half;
        let arena = Arena::new(size + PAGE).unwrap();
        let base = arena.start();
        let mut output = ArenaOutput {
            arena: &arena,
            base,
            size: 0,
            segments: Vec::new(),
            published: &std::collections::HashMap::new(),
            executable: false,
            calls: super::Calls::Direct,
            image: None,
        };
        let segments = [
            JitSegment {
                name: "__TEXT",
                file_offset: 0,
                file_size: half,
                address: base as u64,
                vm_size: half,
            },
            JitSegment {
                name: "__DATA",
                file_offset: half,
                file_size: half,
                address: (base + half + PAGE) as u64,
                vm_size: half,
            },
        ];
        let overlap = [
            segments[0],
            JitSegment {
                file_offset: half - 1,
                ..segments[1]
            },
        ];
        assert!(output.layout(&overlap, size).is_err());
        output.layout(&segments, size).unwrap();
        let middle = vec![0x27; 2 * PAGE];
        let spans: &[(usize, &[u8])] = &[(0, &[0x13]), (half - PAGE, &middle), (size - 1, &[0x65])];
        output.claim().unwrap();
        assert!(output.copy_parallel(spans, size).unwrap());
        // SAFETY: both segments are mapped and all writers have joined.
        let [text, data] = segments
            .map(|s| unsafe { std::slice::from_raw_parts(s.address as *const u8, s.file_size) });
        assert_eq!(text[..2], [0x13, 0]);
        assert_eq!(text[half - PAGE..], middle[..PAGE]);
        assert_eq!(data[..PAGE], middle[PAGE..]);
        assert_eq!(data[PAGE], 0);
        assert_eq!(data[half - 2..], [0, 0x65]);
    }

    #[test]
    fn layout_rejects_segment_size_overflow() {
        let arena = Arena::new(64 * 1024).unwrap();
        let base = arena.start();
        let mut output = ArenaOutput {
            arena: &arena,
            base,
            size: 0,
            segments: Vec::new(),
            published: &std::collections::HashMap::new(),
            executable: false,
            calls: super::Calls::Direct,
            image: None,
        };
        let huge = [JitSegment {
            name: "__TEXT",
            file_offset: 0,
            file_size: 0,
            address: base as u64,
            vm_size: usize::MAX,
        }];
        let err = output.layout(&huge, 0).unwrap_err().to_string();
        assert!(err.contains("overflow"), "{err}");
    }
}
