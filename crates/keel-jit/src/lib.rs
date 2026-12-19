//! In-process loading for arm64 macOS and x86-64 Linux.
//! See the crate README for target formats and resolution order.
#![cfg(any(
    all(target_arch = "aarch64", target_os = "macos"),
    all(target_arch = "x86_64", target_os = "linux")
))]

pub mod compile;
#[cfg(target_os = "macos")]
mod dladdr;
#[cfg(target_os = "linux")]
mod elf;
#[cfg(target_os = "macos")]
mod executable;
#[cfg(target_os = "macos")]
mod gdb;
#[cfg(target_os = "macos")]
mod image;
pub mod lazy;
mod library;
mod mapped;
pub mod memory;
mod slots;
#[cfg(target_os = "macos")]
mod tlv;
#[cfg(target_os = "macos")]
mod unwind;

pub use library::{Library, LibraryKind};
pub use mapped::MappedFile;
use memory::Arena;
#[cfg(target_os = "macos")]
mod macho;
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
    /// Bytes of address space for images and code blocks. At most 2 GiB on x86-64
    /// for RIP-relative addressing and 4 GiB on arm64 for ADRP.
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
/// native symbol names, including the C underscore on Mach-O.
pub trait Hooks: Send + Sync {
    /// Allow the ELF loader to stage built-in entries under the table lock.
    #[cfg(target_os = "linux")]
    #[doc(hidden)]
    fn functions(&self) -> Option<&lazy::Functions> {
        None
    }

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
        object: compile::Object,
    },
    /// Mach-O object bytes, such as clang output. The bytes may be borrowed,
    /// for example from a mapped file: the loader reads them only during
    /// [`Jit::load`].
    #[cfg(target_os = "macos")]
    MachO {
        name: String,
        bytes: std::borrow::Cow<'a, [u8]>,
    },
    /// Relocatable ELF bytes, borrowed only for the duration of the load.
    #[cfg(target_os = "linux")]
    Elf {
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
    #[cfg(target_os = "linux")]
    tls: HashMap<String, (elf::Tls, bool)>,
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

/// Look up a native symbol name in the process's loaded libraries.
pub fn dlsym(name: &str) -> Option<u64> {
    // Mach-O names carry the C underscore; dlsym takes C names.
    #[cfg(target_os = "macos")]
    let name = name.strip_prefix('_')?;
    let c = CString::new(name).ok()?;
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
        #[cfg(target_arch = "x86_64")]
        if options.arena_size > 2 << 30 {
            return Err("x86-64 JIT arena must be at most 2 GiB".into());
        }
        #[cfg(target_arch = "aarch64")]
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

    /// Linux searches each directory for `lib<name>.so` then `lib<name>.a`
    /// and falls back to `dlopen("lib<name>.so")`. Frameworks require macOS.
    /// On macOS, find a native library as ld64 finds `-l<name>` (with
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
    /// library the dynamic loader cannot open.
    pub fn load_library(
        &self,
        name: &str,
        kind: LibraryKind,
        search_paths: &[std::path::PathBuf],
    ) -> Result<Library, String> {
        if name.is_empty() || name.contains('/') || name.contains('\0') {
            return Err(format!("invalid library name `{name}`"));
        }
        #[cfg(target_os = "linux")]
        if kind == LibraryKind::Framework {
            return Err("frameworks require macOS".into());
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

    /// The symbol an image defines under the native name `name`.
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

    /// Set the path `_NSGetExecutablePath` reports to JIT code, or with
    /// `None` restore the process's own. Code outside JIT images always
    /// sees the process's path. Like the arguments [`Jit::run_main`] sets,
    /// the path belongs to the process, so it applies to the JIT code of
    /// every `Jit`.
    ///
    /// # Errors
    /// Returns an error when the path holds a NUL byte.
    #[cfg(target_os = "macos")]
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
    /// On macOS, `_NSGetArgv` and `getprogname` report these arguments.
    ///
    /// # Errors
    /// Returns an error if no image defines `main`, an argument holds a NUL
    /// byte, the argument count exceeds `c_int`, or any JIT main is active.
    pub fn run_main(&self, args: &[String]) -> Result<i32, String> {
        static MAIN_LOCK: Mutex<()> = Mutex::new(());
        let main = self
            .symbol(if cfg!(target_os = "linux") {
                "main"
            } else {
                "_main"
            })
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
        #[cfg(target_os = "linux")]
        let envp = {
            unsafe extern "C" {
                static mut environ: *mut *mut c_char;
            }
            // SAFETY: libc supplies the process environment.
            unsafe { environ }
        };
        #[cfg(target_os = "macos")]
        let envp = {
            unsafe extern "C" {
                fn _NSGetArgc() -> *mut c_int;
                fn _NSGetArgv() -> *mut *mut *mut c_char;
                fn _NSGetEnviron() -> *mut *mut *mut c_char;
                fn setprogname(name: *const c_char);
            }
            // SAFETY: these return pointers to the process's own argument and
            // environment variables. The guard excludes other JIT mains through
            // the call below.
            unsafe {
                *_NSGetArgc() = argc;
                *_NSGetArgv() = argv.as_mut_ptr();
                if argc > 0 {
                    setprogname(argv[0]);
                }
                *_NSGetEnviron()
            }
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
#[cfg(target_os = "macos")]
pub(crate) fn is_linker_name(name: &str) -> bool {
    matches!(name, "__mh_dylib_header" | "___dso_handle")
        || name.starts_with("section$start$")
        || name.starts_with("section$end$")
}
