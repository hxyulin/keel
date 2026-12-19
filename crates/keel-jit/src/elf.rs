//! Final placement of the ELF relocatable output from keel-link.
use super::*;
#[cfg(target_arch = "x86_64")]
#[path = "elf/x86_64.rs"]
mod arch;
use crate::memory::{PAGE, protect};
use libc::{PROT_EXEC, PROT_READ, PROT_WRITE};
use object::elf::*;
use object::{Object, ObjectSection, ObjectSymbol, SectionFlags, SymbolKind, SymbolSection};
use std::cell::RefCell;

#[derive(Clone, Copy)]
struct Section {
    address: usize,
    size: usize,
    protection: i32,
    tls: bool,
    frame: bool,
}

fn reserve(end: &mut usize, size: usize, align: usize) -> Result<usize, String> {
    if align > 1 && !align.is_power_of_two() {
        return Err("invalid ELF alignment".into());
    }
    let address = end
        .checked_next_multiple_of(align.max(1))
        .ok_or("ELF alignment overflow")?;
    *end = address.checked_add(size).ok_or("ELF size overflow")?;
    Ok(address)
}

#[derive(Clone, Copy)]
pub(super) struct Tls {
    start: usize,
    size: usize,
    align: usize,
    offset: usize,
}

thread_local! {
    static BLOCKS: RefCell<HashMap<usize,Box<[u8]>>> = RefCell::default();
}

// Each TLSGD pair points to a private descriptor instead of a glibc module.
extern "C" fn tls_address(desc: &Tls) -> *mut u8 {
    BLOCKS.with_borrow_mut(|blocks| {
        let bytes = blocks.entry(desc.start).or_insert_with(|| {
            let mut bytes = vec![0; desc.size + desc.align].into_boxed_slice();
            let padding = bytes.as_ptr().align_offset(desc.align);
            // SAFETY: the template spans permanently mapped, contiguous TLS pages.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    desc.start as *const u8,
                    bytes.as_mut_ptr().add(padding),
                    desc.size,
                )
            };
            bytes
        });
        bytes
            .as_mut_ptr()
            .wrapping_add(bytes.as_ptr().align_offset(desc.align) + desc.offset)
    })
}

#[derive(Default)]
struct Target {
    body: u64,
    address: u64,
    tls: Option<Tls>,
    slot: Option<u64>,
}

struct Layout {
    sections: HashMap<object::SectionIndex, Section>,
    arrays: Vec<(u32, usize, usize)>,
    template: Tls,
    end: usize,
}

fn layout(file: &object::File<'_>, base: usize) -> Result<Layout, String> {
    let mut end = base;
    let mut sections = HashMap::new();
    let mut arrays = Vec::new();
    let mut tls_start = 0;
    let tls_align = file
        .sections()
        .filter(
            |s| matches!(s.flags(),SectionFlags::Elf{sh_flags} if sh_flags&u64::from(SHF_TLS)!=0),
        )
        .map(|s| s.align() as usize)
        .max()
        .unwrap_or(1)
        .max(1);
    // Keep TLS contiguous. Page boundaries isolate writable and executable sections.
    for tls in [false, true] {
        for section in file.sections() {
            let SectionFlags::Elf { sh_flags: flags } = section.flags() else {
                unreachable!()
            };
            let has = |flag: u32| flags & u64::from(flag) != 0;
            if !has(SHF_ALLOC) || has(SHF_TLS) != tls {
                continue;
            }
            let name = section.name().map_err(|e| e.to_string())?;
            let size = section.size() as usize;
            let exec = has(SHF_EXECINSTR);
            if exec && (has(SHF_WRITE) || tls) {
                return Err(format!("invalid executable section {name}"));
            }
            let frame = name == ".eh_frame";
            let align = if tls && tls_start == 0 {
                tls_align
            } else {
                section.align() as usize
            };
            let address = reserve(
                &mut end,
                size.checked_add(if frame { 4 } else { 0 })
                    .ok_or("section overflow")?,
                if tls && tls_start != 0 {
                    align
                } else {
                    align.max(PAGE)
                },
            )?;
            if tls && tls_start == 0 {
                tls_start = address;
            }
            if section.kind() == object::SectionKind::Elf(SHT_INIT_ARRAY)
                || name == ".init_array"
                || name.starts_with(".init_array.")
            {
                if !size.is_multiple_of(8) {
                    return Err("invalid ELF initializer array".into());
                }
                let priority = name
                    .strip_prefix(".init_array.")
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(65535);
                arrays.push((priority, address, size));
            }
            let protection = PROT_READ
                | if exec {
                    PROT_EXEC
                } else if has(SHF_WRITE) && !tls && !name.starts_with(".data.rel.ro") {
                    PROT_WRITE
                } else {
                    0
                };
            sections.insert(
                section.index(),
                Section {
                    address,
                    size,
                    protection,
                    tls,
                    frame,
                },
            );
        }
    }
    let template = Tls {
        start: tls_start,
        size: if tls_start == 0 { 0 } else { end - tls_start },
        align: tls_align,
        offset: 0,
    };
    Ok(Layout {
        sections,
        arrays,
        template,
        end,
    })
}

fn relocate(
    file: &object::File<'_>,
    sections: &HashMap<object::SectionIndex, Section>,
    table: usize,
    mut stubs: usize,
    targets: &HashMap<object::SymbolIndex, Target>,
) -> Result<(), String> {
    let mut next = table;
    for section in file.sections() {
        let Some(dest) = sections.get(&section.index()) else {
            continue;
        };
        // SAFETY: the claimed image is writable and unpublished. Contributions
        // occupy disjoint ranges. Anonymous pages already zero-fill BSS.
        let bytes = unsafe { std::slice::from_raw_parts_mut(dest.address as *mut u8, dest.size) };
        let data = section.data().map_err(|e| e.to_string())?;
        bytes
            .get_mut(..data.len())
            .ok_or("oversized ELF section")?
            .copy_from_slice(data);
        for (offset, r) in section.relocations() {
            let object::RelocationFlags::Elf { r_type: kind } = r.flags() else {
                unreachable!()
            };
            if kind == 0 {
                continue;
            }
            let object::RelocationTarget::Symbol(index) = r.target() else {
                return Err(format!("unsupported relocation target {:?}", r.target()));
            };
            let target = targets
                .get(&index)
                .ok_or("relocation to discarded section")?;
            let offset = offset as usize;
            let field = bytes.get_mut(offset..).ok_or("invalid relocation offset")?;
            let place = dest.address + offset;
            let aux = next;
            next += arch::RECORD;
            // SAFETY: one 32-byte aligned record was reserved per relocation.
            let record = unsafe { &mut *(aux as *mut [u8; arch::RECORD]) };
            let body;
            let target = if dest.frame {
                body = Target {
                    address: target.body,
                    ..Default::default()
                };
                &body
            } else {
                target
            };
            arch::relocate(field, place, kind, r.addend(), target, record, stubs)?;
            if arch::branch(kind) {
                stubs += arch::STUB;
            }
        }
    }
    Ok(())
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
            Load::Table(t) => Some(t),
            _ => state.hooks.as_deref(),
        };
        let slots = hooks.filter(|_| self.options.calls == Calls::Slots);
        let published = self.published.read().expect("JIT symbol lock");
        let inputs: Vec<_> = units
            .iter()
            .map(|unit| match unit {
                Unit::Object { name, object } => keel_link::Input {
                    name,
                    bytes: object,
                },
                Unit::Elf { name, bytes } => keel_link::Input { name, bytes },
            })
            .chain(
                state
                    .archives
                    .iter()
                    .map(|(name, bytes)| keel_link::Input { name, bytes }),
            )
            .collect();

        let cache = RefCell::new(HashMap::new());
        let lookup = |name: &str| {
            hooks.and_then(|h| {
                *cache
                    .borrow_mut()
                    .entry(name.to_owned())
                    .or_insert_with(|| h.lookup(name))
            })
        };
        let available = |name: &str| {
            published.contains_key(name) || state.tls.contains_key(name) || lookup(name).is_some()
        };
        let linked = keel_link::elf::relocatable::link_jit(
            &inputs,
            arch::MACHINE,
            if executable { "main" } else { "" },
            &available,
        )
        .map_err(String::from)?;
        let file = object::File::parse(&*linked.bytes).map_err(|e| e.to_string())?;
        let base = self.arena.next_image();
        let Layout {
            sections,
            mut arrays,
            template,
            mut end,
        } = layout(&file, base)?;
        let mut targets = HashMap::new();
        let mut entries = Vec::new();
        let mut indices = Vec::new();
        let mut redirected = Vec::new();
        let mut definitions = HashMap::new();
        let mut tls_defs = HashMap::new();
        reserve(&mut end, 0, PAGE)?;
        // Debug-only references and file symbols need no runtime address.
        let mut count = 0usize;
        let mut branches = 0;
        let mut required = std::collections::HashSet::new();
        for section in file
            .sections()
            .filter(|s| sections.contains_key(&s.index()))
        {
            for (_, relocation) in section.relocations() {
                count += 1;
                if let object::RelocationFlags::Elf { r_type } = relocation.flags()
                    && arch::branch(r_type)
                {
                    branches += 1;
                }
                if let object::RelocationTarget::Symbol(index) = relocation.target() {
                    required.insert(index);
                }
            }
        }
        for symbol in file.symbols() {
            if symbol.is_undefined() && !required.contains(&symbol.index()) {
                continue;
            }
            let name = symbol.name().map_err(|e| e.to_string())?;
            let mut target = Target::default();
            let mut code = symbol.kind() == SymbolKind::Text;
            let body = match symbol.section() {
                SymbolSection::Undefined => {
                    if let Some((tls, _)) = state.tls.get(name) {
                        target.tls = Some(*tls);
                        0
                    } else if let Some(prior) = published.get(name) {
                        code = prior.code;
                        if code && slots.is_some() {
                            entries.push((name, prior.address));
                            indices.push(symbol.index());
                        }
                        prior.address
                    } else if name == "__tls_get_addr" {
                        tls_address as *const () as u64
                    } else if let Some(address) = lookup(name).or_else(|| dlsym(name)) {
                        address
                    } else if symbol.is_weak() {
                        0
                    } else {
                        return Err(format!("undefined symbol `{name}`"));
                    }
                }
                SymbolSection::Absolute => symbol.address(),
                SymbolSection::Common => {
                    reserve(&mut end, symbol.size() as usize, symbol.address() as usize)? as u64
                }
                SymbolSection::Section(index) => {
                    let Some(section) = sections.get(&index) else {
                        continue;
                    };
                    if symbol.address() > section.size as u64 {
                        return Err(format!("symbol outside section: {name}"));
                    }
                    let address = section.address as u64 + symbol.address();
                    if section.tls {
                        target.tls = Some(Tls {
                            offset: address as usize - template.start,
                            ..template
                        });
                    }
                    code |=
                        section.protection & PROT_EXEC != 0 && symbol.kind() == SymbolKind::Unknown;
                    address
                }
                _ => continue,
            };
            target.body = body;
            target.address = body;
            if !symbol.is_undefined() && symbol.is_global() && !name.is_empty() {
                let old = published.get(name);
                let duplicate = old.is_some() || state.tls.contains_key(name);
                if !(duplicate
                    && (symbol.is_weak()
                        || old.is_some_and(|s| s.weak)
                        || state.tls.get(name).is_some_and(|(_, weak)| *weak)))
                {
                    if duplicate
                        && !(code
                            && self.options.calls == Calls::Slots
                            && old.is_some_and(|s| s.code))
                    {
                        return Err(format!("duplicate definition `{name}`"));
                    }
                    if let Some(tls) = target.tls {
                        tls_defs.insert(name.to_owned(), (tls, symbol.is_weak()));
                    } else if !executable || name == "main" {
                        definitions.insert(
                            name.to_owned(),
                            Symbol {
                                address: body,
                                code,
                                weak: symbol.is_weak(),
                            },
                        );
                        if code && slots.is_some() {
                            entries.push((name, body));
                            indices.push(symbol.index());
                            redirected.push((name, body));
                        }
                    }
                }
            }
            if options.replaceable {
                target.slot = slots.and_then(|h| h.slot(name));
            }
            targets.insert(symbol.index(), target);
        }
        if executable && !definitions.get("main").is_some_and(|s| s.code) {
            return Err("no loaded image defines `main`".into());
        }

        let table = reserve(
            &mut end,
            count
                .checked_mul(arch::RECORD)
                .ok_or("ELF table overflow")?,
            PAGE,
        )?;
        let stubs = reserve(&mut end, branches * arch::STUB, PAGE)?;
        reserve(&mut end, 0, PAGE)?;
        let size = end - base;
        let mut initializers = Vec::new();
        let functions = slots.and_then(Hooks::functions);
        arrays.sort_by_key(|a| a.0);
        self.arena.install_image(base, size, || {
            let mut finish = |addresses: &[u64], seal: bool| -> Result<(), String> {
                for ((&index, &address), &(name, _)) in indices.iter().zip(addresses).zip(&entries)
                {
                    let target = targets.get_mut(&index).expect("planned function");
                    target.address = address;
                    if options.replaceable {
                        target.slot = if functions.is_some() {
                            Some(address + crate::slots::SLOT as u64)
                        } else {
                            slots.and_then(|h| h.slot(name))
                        };
                    }
                }
                relocate(&file, &sections, table, stubs, &targets)?;
                initializers.clear();

                for &(_, address, size) in &arrays {
                    for offset in (0..size).step_by(8) {
                        // SAFETY: initializer section length was checked above.
                        let function =
                            unsafe { ((address + offset) as *const usize).read_unaligned() };
                        if !sections.values().any(|s| {
                            s.protection & PROT_EXEC != 0
                                && (s.address..s.address + s.size).contains(&function)
                        }) {
                            return Err("invalid ELF initializer".into());
                        }
                        initializers.push(function);
                    }
                }
                if !seal {
                    return Ok(());
                }
                for section in sections.values().filter(|section| !section.tls) {
                    protect(
                        section.address,
                        section.size + if section.frame { 4 } else { 0 },
                        section.protection,
                    )?;
                }
                protect(template.start, template.size, PROT_READ)?;
                protect(table, stubs - table, PROT_READ)?;
                protect(stubs, end - stubs, PROT_READ | PROT_EXEC)?;
                unsafe extern "C" {
                    fn __register_frame(begin: *const u8);
                }
                for frame in sections.values().filter(|s| s.frame && s.size != 0) {
                    // SAFETY: the relocated frame table has an extra zero terminator and
                    // remains mapped for the lifetime of the process.
                    unsafe { __register_frame(frame.address as *const u8) };
                }

                Ok(())
            };
            match (functions, slots) {
                (_, None) => finish(&[], true),
                (Some(table), _) => {
                    table.stage_entries(&entries, |addresses| finish(addresses, true))
                }
                (None, Some(h)) => {
                    // Validate the image before invoking external entry providers.
                    finish(&[], false)?;
                    let addresses = entries
                        .iter()
                        .map(|&(name, body)| {
                            if definitions.contains_key(name) {
                                h.entry(name)
                            } else {
                                h.prior_entry(name, body)
                            }
                            .ok_or_else(|| format!("cannot allocate JIT entry for `{name}`"))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    finish(&addresses, true)
                }
            }
        })?;
        if let Some(h) = slots {
            for (name, body) in redirected {
                h.define(name, body);
            }
        }
        drop(published);
        self.published
            .write()
            .expect("JIT symbol lock")
            .extend(definitions);
        state.tls.extend(tls_defs);
        state.images.push((base, size));
        Ok((ImageId(state.images.len() - 1), initializers))
    }
}
