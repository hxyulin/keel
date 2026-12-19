//! Mach-O final layout, placement and registration.
use super::*;
use memory::{PAGE, WriteScope, invalidate_icache};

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

impl Jit {
    pub(super) fn load_locked(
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
