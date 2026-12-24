//! Script layout and emission. Input identities survive aggregation so local
//! symbols and relocation places retain their original offsets.
use super::{Assignment, Command, Expr, Output, Phdr, Script};
use crate::{
    Result,
    elf::{
        Executable, Machine, Options, PAGE, Section, Symbol, SymbolPart, Unit, end, os_abi,
        reloc::x86_64, shdr, string, symbol_and_section_tables, symbol_record, write_file_header,
        write_program_header,
    },
};
use object::SymbolSection;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

/// An address in an output section, an absolute address or a plain number.
/// `n` is the full address in the first two cases.
#[derive(Clone, Copy, Debug)]
struct Value {
    n: u64,
    section: Option<usize>,
    absolute: bool,
}
impl Value {
    fn number(n: u64) -> Self {
        Self {
            n,
            section: None,
            absolute: false,
        }
    }
    fn absolute(n: u64) -> Self {
        Self {
            n,
            section: None,
            absolute: true,
        }
    }
    fn is_number(&self) -> bool {
        self.section.is_none() && !self.absolute
    }
}
/// Where an expression stands in the script.
#[derive(Clone, Copy)]
struct Scope {
    dot: u64,
    /// The output section whose body holds the expression.
    output: Option<usize>,
    /// A name refers to its last assignment before this layout step, or to its
    /// final one when there is none (a forward reference).
    step: usize,
}
enum Source {
    Expression(Expr, Scope),
    Captured(Value),
}
/// One assignment to a name.
struct Definition {
    step: usize,
    source: Source,
    provide: bool,
    /// The value, valid while the layout is at the recorded step.
    resolved: Cell<Option<(usize, Value)>>,
}
#[derive(Clone, Copy)]
struct Placement {
    output: usize,
    offset: u64,
}
struct OutputSection {
    name: String,
    vma: u64,
    lma: u64,
    offset: u64,
    size: u64,
    align: u64,
    flags: u64,
    kind: u32,
    data: Vec<u8>,
    phdrs: Vec<usize>,
    holes: Vec<(u64, u64)>,
}
struct Layout<'a> {
    inputs: &'a [Section<'a>],
    units: &'a [Unit<'a>],
    globals: &'a crate::elf::Globals<'a>,
    placements: Vec<Option<Placement>>,
    used: Vec<bool>,
    outputs: Vec<OutputSection>,
    /// Every assignment to each name, in script order.
    definitions: BTreeMap<String, Vec<Definition>>,
    used_provides: RefCell<BTreeSet<String>>,
    dot: u64,
    /// Counts layout mutations, which can change the value of an expression.
    step: usize,
    assertions: Vec<(Expr, Scope)>,
}

fn address_align(n: u64, alignment: u64) -> Result<u64> {
    if !alignment.is_power_of_two() {
        return Err(format!("invalid script alignment {alignment}").into());
    }
    n.checked_add(alignment - 1)
        .map(|v| v & !(alignment - 1))
        .ok_or("script address alignment overflow".into())
}
fn wildcard(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.as_bytes(), name.as_bytes());
    let (mut pi, mut ni, mut star, mut retry) = (0, 0, None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            retry = ni;
        } else if let Some(s) = star {
            retry += 1;
            ni = retry;
            pi = s + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}
impl Layout<'_> {
    fn symbol(&self, ui: usize, symbol: &Symbol, depth: usize) -> Result<Value> {
        if depth > 128 {
            return Err(format!(
                "cyclic script symbol expression involving `{}`",
                symbol.name
            )
            .into());
        }
        if symbol.global() && self.definitions.contains_key(symbol.name) {
            return self.named(symbol.name, usize::MAX, depth + 1);
        }
        if let Some((u, s)) = symbol.global_definition(self.globals) {
            return self.raw_symbol(u, &self.units[u].symbols[&s]);
        }
        self.raw_symbol(ui, symbol)
    }
    fn raw_symbol(&self, ui: usize, symbol: &Symbol) -> Result<Value> {
        match symbol.section {
            SymbolSection::Absolute => Ok(Value::absolute(symbol.value)),
            SymbolSection::Section(index) => {
                let input = self.units[ui]
                    .sections
                    .get(&index.0)
                    .ok_or_else(|| format!("reference to omitted section for `{}`", symbol.name))?;
                let place = self.placements[*input].ok_or_else(|| {
                    format!(
                        "reference to unplaced or discarded section for `{}`",
                        symbol.name
                    )
                })?;
                Ok(Value {
                    n: self.outputs[place.output]
                        .vma
                        .wrapping_add(place.offset)
                        .wrapping_add(symbol.value),
                    section: Some(place.output),
                    absolute: false,
                })
            }
            SymbolSection::Undefined if symbol.weak() => Ok(Value::absolute(0)),
            SymbolSection::Undefined if symbol.name == crate::elf::TLS_MODULE_BASE => self
                .outputs
                .iter()
                .find(|o| o.flags & 0x400 != 0)
                .map(|o| Value::absolute(o.vma))
                .ok_or_else(|| "TLS relocation without template".into()),
            _ => Err(format!("unresolved script symbol `{}`", symbol.name).into()),
        }
    }
    fn scope(&self, output: Option<usize>) -> Scope {
        Scope {
            dot: self.dot,
            output,
            step: self.step,
        }
    }
    /// The value of `name` as seen by an expression at layout step `step`.
    fn named(&self, name: &str, step: usize, depth: usize) -> Result<Value> {
        if depth > 128 {
            return Err(format!("cyclic script symbol expression involving `{name}`").into());
        }
        let Some(definitions) = self.definitions.get(name) else {
            let (ui, si) = self
                .globals
                .get(name)
                .ok_or_else(|| format!("unresolved script symbol `{name}`"))?;
            return self.raw_symbol(ui, &self.units[ui].symbols[&si]);
        };
        let earlier = definitions.partition_point(|d| d.step < step);
        let definition = &definitions[earlier.checked_sub(1).unwrap_or(definitions.len() - 1)];
        if definition.provide {
            self.used_provides.borrow_mut().insert(name.to_owned());
        }
        if let Some((step, value)) = definition.resolved.get()
            && step == self.step
        {
            return Ok(value);
        }
        let value = match &definition.source {
            Source::Captured(value) => *value,
            Source::Expression(expr, scope) => self.assigned(expr, *scope, depth + 1)?,
        };
        definition.resolved.set(Some((self.step, value)));
        Ok(value)
    }
    /// The address that `name = expr` assigns. Numbers become offsets in the
    /// enclosing output section, or absolute addresses outside of one.
    fn assigned(&self, expr: &Expr, scope: Scope, depth: usize) -> Result<Value> {
        let value = self.eval(expr, scope, depth)?;
        Ok(match scope.output {
            _ if !value.is_number() => value,
            None => Value::absolute(value.n),
            Some(index) => Value {
                n: self.outputs[index].vma.wrapping_add(value.n),
                section: Some(index),
                absolute: false,
            },
        })
    }
    /// Operators work on section offsets when one operand is an address in a
    /// section and the other is in the same section or a number, and on full
    /// addresses otherwise. Returns both operands and the origin they share.
    fn operands(&self, a: Value, b: Value) -> (u64, u64, Value) {
        let section = match (a.section, b.section) {
            (Some(i), Some(j)) if i == j => Some(i),
            (Some(i), None) if b.is_number() => Some(i),
            (None, Some(i)) if a.is_number() => Some(i),
            _ => None,
        };
        let origin = Value {
            n: section.map_or(0, |i| self.outputs[i].vma),
            section,
            absolute: section.is_none() && !(a.is_number() && b.is_number()),
        };
        let operand = |v: Value| v.n.wrapping_sub(v.section.map_or(0, |_| origin.n));
        (operand(a), operand(b), origin)
    }
    /// Evaluate with the rules of "The Section of an Expression" in the GNU ld
    /// manual.
    fn eval(&self, expr: &Expr, scope: Scope, depth: usize) -> Result<Value> {
        if depth > 256 {
            return Err("script expression recursion limit exceeded".into());
        }
        // Outside output sections a number is an absolute address. Inside one,
        // an absolute symbol is a number.
        let constant = |n| {
            if scope.output.is_some() {
                Value::number(n)
            } else {
                Value::absolute(n)
            }
        };
        let location = |n| Value {
            n,
            section: scope.output,
            absolute: scope.output.is_none(),
        };
        let relative = |origin: Value, n: u64| Value {
            n: origin.n.wrapping_add(n),
            ..origin
        };
        match expr {
            Expr::Number(n) => Ok(constant(*n)),
            Expr::Name(name) if name == "." => Ok(location(scope.dot)),
            Expr::Name(name) => {
                let value = self.named(name, scope.step, depth + 1)?;
                Ok(if value.absolute {
                    constant(value.n)
                } else {
                    value
                })
            }
            Expr::Unary(op, arg) => {
                let v = self.eval(arg, scope, depth + 1)?;
                let (n, _, origin) = self.operands(v, v);
                let n = match op.as_str() {
                    "~" => !n,
                    "-" => n.wrapping_neg(),
                    "+" => n,
                    "!" => u64::from(n == 0),
                    _ => unreachable!(),
                };
                Ok(relative(origin, n))
            }
            Expr::Binary(op, left, right) => {
                let left = self.eval(left, scope, depth + 1)?;
                if op == "||" && left.n != 0 {
                    return Ok(Value::number(1));
                }
                if op == "&&" && left.n == 0 {
                    return Ok(Value::number(0));
                }
                let right = self.eval(right, scope, depth + 1)?;
                let (a, b, origin) = self.operands(left, right);
                let n = match op.as_str() {
                    "+" => a.wrapping_add(b),
                    "-" => a.wrapping_sub(b),
                    "*" => a.wrapping_mul(b),
                    "/" | "%" if b == 0 => return Err("script division by zero".into()),
                    "/" => (a as i64).wrapping_div(b as i64) as u64,
                    "%" => (a as i64).wrapping_rem(b as i64) as u64,
                    "<<" => a
                        .checked_shl(b.try_into().unwrap_or(u32::MAX))
                        .ok_or("script shift out of range")?,
                    ">>" => a
                        .checked_shr(b.try_into().unwrap_or(u32::MAX))
                        .ok_or("script shift out of range")?,
                    "&" => a & b,
                    "|" => a | b,
                    "^" => a ^ b,
                    _ => {
                        return Ok(Value::number(u64::from(match op.as_str() {
                            "==" => a == b,
                            "!=" => a != b,
                            "<" => a < b,
                            ">" => a > b,
                            "<=" => a <= b,
                            ">=" => a >= b,
                            "||" | "&&" => right.n != 0,
                            _ => unreachable!(),
                        })));
                    }
                };
                // Only a number and an address together give an address.
                Ok(if left.is_number() != right.is_number() {
                    relative(origin, n)
                } else {
                    constant(n)
                })
            }
            Expr::Call(name, args) if matches!(name.as_str(), "ADDR" | "LOADADDR" | "SIZEOF") => {
                let Expr::Name(section) = &args[0] else {
                    return Err(format!("{name} requires an output section name").into());
                };
                let out = self
                    .outputs
                    .iter()
                    .position(|s| s.name == *section)
                    .ok_or_else(|| format!("{name}: unknown output section {section}"))?;
                let s = &self.outputs[out];
                Ok(match name.as_str() {
                    "ADDR" => Value {
                        n: s.vma,
                        section: Some(out),
                        absolute: false,
                    },
                    "LOADADDR" => Value::absolute(s.lma),
                    _ => Value::number(s.size),
                })
            }
            Expr::Call(name, args) => {
                let a = self.eval(&args[0], scope, depth + 1)?;
                match name.as_str() {
                    "ABSOLUTE" => Ok(Value::absolute(a.n)),
                    "ALIGN" if args.len() == 1 => Ok(location(address_align(scope.dot, a.n)?)),
                    _ => {
                        let b = self.eval(&args[1], scope, depth + 1)?;
                        let (a, b, origin) = self.operands(a, b);
                        let n = match name.as_str() {
                            "ALIGN" => address_align(a, b)?,
                            "MAX" => a.max(b),
                            "MIN" => a.min(b),
                            _ => unreachable!(),
                        };
                        Ok(relative(origin, n))
                    }
                }
            }
            Expr::Assert(condition, message) => {
                if self.eval(condition, scope, depth + 1)?.n == 0 {
                    Err(format!("linker script assertion failed: {message}").into())
                } else {
                    Ok(Value::number(1))
                }
            }
        }
    }
    fn assign(&mut self, a: &Assignment, output: Option<usize>) -> Result<()> {
        self.step += 1;
        let scope = self.scope(output);
        if a.name == "." {
            // ASSERT evaluates lazily and returns one when used as an expression.
            if matches!(a.expr, Expr::Assert(..)) {
                if output.is_some() {
                    return Err(
                        "ASSERT location assignments inside output sections are unsupported".into(),
                    );
                }
                self.assertions.push((a.expr.clone(), scope));
                self.dot = 1;
                return Ok(());
            }
            self.dot = self.assigned(&a.expr, scope, 0)?.n;
            if let Some(out) = output {
                if self.dot < scope.dot {
                    return Err(
                        "script location counter moves backwards inside output section".into(),
                    );
                }
                let size = self
                    .dot
                    .checked_sub(self.outputs[out].vma)
                    .ok_or("invalid output section size")?;
                end(0, size)?;
                let o = &mut self.outputs[out];
                o.holes.push((o.size, size));
                o.size = size;
            }
        } else if !a.provide
            || !self.globals.contains_key(a.name.as_str())
                && !self.definitions.contains_key(&a.name)
        {
            // Other expressions wait for forward references and final sizes. An
            // update takes the previous value now if it is known, so that a long
            // chain of updates needs no recursion.
            let update = self.definitions.contains_key(&a.name) && a.expr.references(&a.name);
            let captured = update.then(|| self.assigned(&a.expr, scope, 0).ok());
            let source = match captured.flatten() {
                Some(value) => Source::Captured(value),
                None => Source::Expression(a.expr.clone(), scope),
            };
            let definition = Definition {
                step: self.step,
                source,
                provide: a.provide,
                resolved: Cell::new(None),
            };
            self.definitions
                .entry(a.name.clone())
                .or_default()
                .push(definition);
        }
        self.step += 1;
        Ok(())
    }
    fn input(&mut self, patterns: &[(String, bool)], output: Option<usize>) -> Result<()> {
        self.step += 1;
        let mut matches: Vec<_> = self
            .inputs
            .iter()
            .enumerate()
            .filter(|(i, s)| {
                !self.used[*i]
                    && patterns.iter().any(|(pattern, _)| {
                        wildcard(
                            if pattern == "COMMON" {
                                ".bss.common"
                            } else {
                                pattern
                            },
                            &s.name,
                        )
                    })
            })
            .map(|(i, _)| i)
            .collect();
        if patterns.first().is_some_and(|(_, sort)| *sort) {
            matches.sort_by(|&a, &b| self.inputs[a].name.cmp(&self.inputs[b].name));
        }
        for index in matches {
            self.used[index] = true;
            let Some(out) = output else { continue };
            let input = &self.inputs[index];
            let address = address_align(self.dot, input.align)?;
            let offset = address
                .checked_sub(self.outputs[out].vma)
                .ok_or("script section offset underflow")?;
            let size = end(offset, input.size)?;
            let o = &mut self.outputs[out];
            o.holes.push((o.size, offset));
            o.size = size;
            o.align = o.align.max(input.align);
            if self.placements.iter().flatten().any(|p| p.output == out)
                && (o.flags ^ input.flags) & 0x400 != 0
            {
                return Err("TLS and non-TLS inputs cannot share a script output".into());
            }
            if o.flags & 0x400 != 0 && (o.kind == 8) != input.bss {
                return Err(
                    "initialized and zero-filled TLS require separate script outputs".into(),
                );
            }
            o.flags |= input.flags;
            if !input.bss {
                o.kind = input.kind;
            }
            self.placements[index] = Some(Placement {
                output: out,
                offset,
            });
            self.dot = address
                .checked_add(input.size)
                .ok_or("script address overflow")?;
        }
        Ok(())
    }
    fn output(
        &mut self,
        command: &Output,
        phdrs: &[Phdr],
        inherited: &mut Vec<usize>,
    ) -> Result<()> {
        self.step += 1;
        if command.name == "/DISCARD/" {
            for cmd in &command.body {
                let Command::Input(patterns) = cmd else {
                    return Err("only input selectors are supported in /DISCARD/".into());
                };
                self.input(patterns, None)?;
            }
            return Ok(());
        }
        if self.outputs.iter().any(|o| o.name == command.name) {
            return Err(format!("duplicate output section {}", command.name).into());
        }
        let used = &self.used;
        let alignment = command
            .body
            .iter()
            .filter_map(|c| {
                if let Command::Input(patterns) = c {
                    Some(patterns)
                } else {
                    None
                }
            })
            .flatten()
            .flat_map(|(p, _)| {
                self.inputs
                    .iter()
                    .enumerate()
                    .filter(move |(i, s)| {
                        !used[*i]
                            && wildcard(if p == "COMMON" { ".bss.common" } else { p }, &s.name)
                    })
                    .map(|(_, s)| s.align)
            })
            .max()
            .unwrap_or(1);
        let vma = if let Some(expr) = &command.address {
            self.eval(expr, self.scope(None), 0)?.n
        } else {
            address_align(self.dot, alignment)?
        };
        let out = self.outputs.len();
        if !command.phdrs.is_empty() {
            inherited.clear();
            for name in &command.phdrs {
                if name == "NONE" {
                    continue;
                }
                inherited.push(
                    phdrs
                        .iter()
                        .position(|p| p.name == *name)
                        .ok_or_else(|| format!("unknown PHDR `{name}`"))?,
                );
            }
        }
        if inherited.iter().filter(|&&i| phdrs[i].kind == 1).count() > 1 {
            return Err("an output section in multiple LOAD segments is unsupported".into());
        }
        let fill = if let Some(expr) = &command.fill {
            u32::try_from(self.eval(expr, self.scope(None), 0)?.n)
                .map_err(|_| "script fill exceeds 32 bits")?
                .to_be_bytes()
        } else {
            [0; 4]
        };
        let previous_delta = self
            .outputs
            .iter()
            .rev()
            .find(|o| o.flags & 2 != 0)
            .map_or(0, |o| o.vma.wrapping_sub(o.lma));
        self.outputs.push(OutputSection {
            name: command.name.clone(),
            vma,
            lma: vma.wrapping_sub(previous_delta),
            offset: 0,
            size: 0,
            align: alignment,
            flags: 0,
            kind: 8,
            data: Vec::new(),
            phdrs: inherited.clone(),
            holes: Vec::new(),
        });
        if let Some(expr) = &command.load {
            self.outputs[out].lma = self.eval(expr, self.scope(None), 0)?.n;
        } else if command.address.is_some() || command.info {
            self.outputs[out].lma = vma;
        }
        self.dot = vma;
        for c in &command.body {
            match c {
                Command::Assign(a) => self.assign(a, Some(out))?,
                Command::Assert(e) => {
                    self.assertions.push((e.clone(), self.scope(Some(out))));
                }
                Command::Input(patterns) => self.input(patterns, Some(out))?,
                Command::Output(_) => return Err("nested output sections are unsupported".into()),
            }
        }
        let o = &mut self.outputs[out];
        if o.size != 0 && o.flags == 0 {
            o.flags = 3;
        }
        if command.info {
            o.flags &= !2;
        }
        // A section containing only location-counter reservations is NOBITS.
        // A section with any file-backed input materializes all its holes.
        if o.kind != 8 {
            o.data.resize(o.size as usize, 0);
            for &(start, end) in &o.holes {
                for (i, byte) in o.data[start as usize..end as usize].iter_mut().enumerate() {
                    *byte = fill[i % 4];
                }
            }
        }
        self.dot = vma.checked_add(o.size).ok_or("script address overflow")?;
        self.step += 1;
        Ok(())
    }
}

pub(in crate::elf) fn link(
    mut script: Script,
    mut sections: Vec<Section>,
    mut units: Vec<Unit>,
    globals: crate::elf::Globals<'_>,
    commons: crate::elf::Commons<'_>,
    options: &Options,
    warnings: Vec<String>,
) -> Result<Executable> {
    let page = options.max_page_size.unwrap_or(PAGE);
    let entry_name = &options.entry;
    // Allocate common definitions before script matching, preserving input symbol IDs.
    let common_index = sections.len();
    let mut commons = crate::elf::selected_commons(&units, &globals, commons);
    // A local common of the same name also contributes to script storage.
    for symbol in units.iter().flat_map(|unit| unit.symbols.values()) {
        if !symbol.global()
            && symbol.section == SymbolSection::Common
            && let Some((size, align)) = commons.get_mut(symbol.name)
        {
            *size = (*size).max(symbol.size);
            *align = (*align).max(symbol.value.max(1));
        }
    }
    let mut common_offsets = BTreeMap::new();
    sections.push(crate::elf::common_section(
        commons,
        address_align,
        |name, size, offset| {
            common_offsets.insert(name, (size, offset));
        },
    )?);
    for unit in &mut units {
        let synthetic = unit
            .symbols
            .values()
            .filter_map(|s| s.section.index().map(|i| i.0))
            .max()
            .unwrap_or(0)
            .max(unit.sections.last_key().unwrap_or(0))
            + 1;
        unit.sections.insert(synthetic, common_index);
        for symbol in unit
            .symbols
            .values_mut()
            .filter(|s| s.section == SymbolSection::Common)
        {
            let Some(&(size, offset)) = common_offsets.get(symbol.name) else {
                continue;
            };
            symbol.section = SymbolSection::Section(object::SectionIndex(synthetic));
            symbol.value = offset;
            symbol.size = size;
        }
    }
    let imports = BTreeMap::new();
    let selected = crate::elf::selected::Index::new(&units, &globals, &imports, false);
    let tls_plan =
        crate::elf::tls::Plan::prepare(&mut sections, &units, &selected, false, false, false)?;
    // Bound orphan placement to the two compiler-generated classes present in
    // the pinned aggregate. Other orphans remain errors rather than guesses.
    for (name, anchors) in [
        (".eh_frame", &[".rodata", ".text"][..]),
        (".data.rel.ro", &[".data"][..]),
        (".got.tls", &[".data", ".tdata"][..]),
        (".text.tls", &[".text"][..]),
    ] {
        let selected = script.commands.iter().any(|c| match c {
            Command::Output(o) => o.body.iter().any(
                |c| matches!(c, Command::Input(ps) if ps.iter().any(|(p, _)| wildcard(p, name))),
            ),
            _ => false,
        });
        if !selected && sections.iter().any(|s| s.name == name && s.size != 0) {
            let anchor = anchors.iter().find_map(|anchor| script.commands.iter().position(|c| matches!(c, Command::Output(o) if o.name == *anchor)))
                .ok_or_else(|| format!("orphan {name} requires an explicit output section or supported placement anchor"))?;
            script.commands.insert(
                anchor + 1,
                Command::Output(Output {
                    name: name.into(),
                    address: None,
                    load: None,
                    body: vec![Command::Input(vec![(name.into(), false)])],
                    phdrs: Vec::new(),
                    fill: None,
                    info: false,
                }),
            );
        }
    }
    let mut layout = Layout {
        inputs: &sections,
        units: &units,
        globals: &globals,
        placements: vec![None; sections.len()],
        used: vec![false; sections.len()],
        outputs: Vec::new(),
        definitions: BTreeMap::new(),
        used_provides: RefCell::new(BTreeSet::new()),
        dot: 0,
        step: 0,
        assertions: Vec::new(),
    };
    let mut inherited = Vec::new();
    for command in &script.commands {
        match command {
            Command::Assign(a) => layout.assign(a, None)?,
            Command::Assert(e) => {
                let scope = layout.scope(None);
                layout.assertions.push((e.clone(), scope));
            }
            Command::Output(o) => layout.output(o, &script.phdrs, &mut inherited)?,
            Command::Input(_) => return Err("input selector outside output section".into()),
        }
    }
    for (i, input) in sections.iter().enumerate() {
        if !layout.used[i] && input.size != 0 {
            return Err(format!(
                "script leaves orphan input section `{}`; explicit placement is required",
                input.name
            )
            .into());
        }
    }
    for (expr, scope) in &layout.assertions {
        layout.eval(expr, *scope, 0)?;
    }
    // Resolve every ordinary script definition, including unused forward aliases.
    // PROVIDE is lazy, as GNU ld requires; unresolved unused provides are harmless.
    let final_value = |name| layout.named(name, usize::MAX, 0);
    let provided = |definitions: &[Definition]| definitions.iter().all(|d| d.provide);
    let mut script_values = BTreeMap::new();
    for (name, definitions) in &layout.definitions {
        if !provided(definitions) {
            script_values.insert(name.clone(), final_value(name)?);
        }
    }
    // Resolve input references first, including dependencies on other PROVIDEs.
    // A second pass emits every PROVIDE reached by input or script expressions.
    for (name, definitions) in &layout.definitions {
        if provided(definitions)
            && units
                .iter()
                .any(|u| u.symbols.values().any(|s| s.global() && s.name == *name))
        {
            final_value(name)?;
        }
    }
    for (name, definitions) in &layout.definitions {
        let used = layout.used_provides.borrow().contains(name);
        if provided(definitions) && used {
            script_values.insert(name.clone(), final_value(name)?);
        }
    }
    let entry = final_value(entry_name)?.n;
    // An absolute physical entry is valid when its LMA lies in executable code.
    if !layout.outputs.iter().any(|o| {
        o.flags & 4 != 0
            && (entry.wrapping_sub(o.vma) < o.size || entry.wrapping_sub(o.lma) < o.size)
    }) {
        return Err("script entry must lie in executable VMA or LMA".into());
    }
    emit(
        &mut layout,
        &tls_plan,
        &script.phdrs,
        &script_values,
        entry,
        warnings,
        page,
    )
}

/// A LOAD segment for a script without `PHDRS`, over the allocated outputs of
/// an index range.
struct Load {
    members: std::ops::Range<usize>,
    flags: u64,
}

/// One LOAD per allocated output. The kernel maps whole pages with the
/// permissions of one segment, so outputs sharing a page share a LOAD.
fn automatic_loads(outputs: &[OutputSection], page: u64) -> Vec<Load> {
    let mut loads: Vec<Load> = Vec::new();
    for (index, o) in outputs
        .iter()
        .enumerate()
        .filter(|(_, o)| o.size != 0 && o.flags & 2 != 0)
    {
        if let Some(load) = loads.last_mut() {
            let last = &outputs[load.members.end - 1];
            let last_byte = last.vma + (last.size - 1);
            if last_byte < o.vma
                && last_byte / page == o.vma / page
                && last.vma.wrapping_sub(last.lma) == o.vma.wrapping_sub(o.lma)
            {
                load.members.end = index + 1;
                load.flags |= o.flags;
                continue;
            }
        }
        loads.push(Load {
            members: index..index + 1,
            flags: o.flags,
        });
    }
    loads
}

fn emit(
    layout: &mut Layout<'_>,
    tls_plan: &crate::elf::tls::Plan,
    phdrs: &[Phdr],
    script_values: &BTreeMap<String, Value>,
    entry: u64,
    mut warnings: Vec<String>,
    page: u64,
) -> Result<Executable> {
    // With explicit PHDRS only those headers are emitted.
    let automatic = if phdrs.is_empty() {
        automatic_loads(&layout.outputs, page)
    } else {
        Vec::new()
    };
    for load in automatic.iter().filter(|load| load.flags & 5 == 5) {
        warnings.push(format!(
            "LOAD segment containing `{}` is writable and executable",
            layout.outputs[load.members.start].name
        ));
    }
    let automatic_load = |index| {
        automatic
            .iter()
            .position(|load| load.members.contains(&index))
    };
    let has_tls = layout.outputs.iter().any(|o| o.flags & 0x400 != 0);
    let automatic_tls = has_tls && phdrs.is_empty();
    if has_tls && !phdrs.is_empty() && phdrs.iter().filter(|p| p.kind == 7).count() != 1 {
        return Err("TLS script outputs require one PT_TLS header".into());
    }
    let phnum = phdrs.len().max(automatic.len()) + usize::from(automatic_tls);
    if 64 + phnum * 56 > page as usize {
        return Err("script program headers exceed first page".into());
    }
    let mut segment_alignments = BTreeMap::new();
    for (index, o) in layout
        .outputs
        .iter()
        .enumerate()
        .filter(|(_, o)| o.size != 0 && o.flags & 2 != 0)
    {
        let loads: Vec<_> = if phdrs.is_empty() {
            automatic_load(index).into_iter().collect()
        } else {
            o.phdrs
                .iter()
                .copied()
                .filter(|&i| phdrs[i].kind == 1)
                .collect()
        };
        for load in loads {
            let a = segment_alignments.entry(load).or_insert(page);
            *a = (*a).max(o.align);
        }
    }
    let mut cursor = page;
    let mut segment_origins: BTreeMap<usize, (u64, u64, u64)> = BTreeMap::new();
    let mut tls_origin = None;
    for (index, o) in layout.outputs.iter_mut().enumerate() {
        if o.size == 0 {
            continue;
        }
        let load = if phdrs.is_empty() {
            automatic_load(index)
        } else {
            o.phdrs.iter().copied().find(|&i| phdrs[i].kind == 1)
        };
        if o.flags & 2 != 0 {
            if let Some(load) = load {
                if let Some(&(vma, lma, offset)) = segment_origins.get(&load) {
                    let delta = o
                        .vma
                        .checked_sub(vma)
                        .ok_or("script segment VMA moves backwards")?;
                    if o.lma.checked_sub(lma) != Some(delta) {
                        return Err("script segment has inconsistent VMA/LMA delta".into());
                    }
                    o.offset = end(offset, delta)?;
                    if o.kind != 8 && o.offset < cursor {
                        return Err(
                            "script file-backed sections overlap or follow NOBITS within a segment"
                                .into(),
                        );
                    }
                } else {
                    let alignment = segment_alignments[&load];
                    o.offset = end(
                        address_align(cursor.saturating_sub(o.vma % alignment), alignment)?,
                        o.vma % alignment,
                    )?;
                    if o.offset < cursor {
                        o.offset = end(o.offset, alignment)?;
                    }
                    segment_origins.insert(load, (o.vma, o.lma, o.offset));
                }
            } else {
                o.offset = address_align(cursor, o.align)?;
            }
        } else {
            o.offset = address_align(cursor, o.align)?;
        }
        if o.flags & 0x400 != 0 {
            if let Some((vma, offset)) = tls_origin {
                o.offset = end(
                    offset,
                    o.vma
                        .checked_sub(vma)
                        .ok_or("TLS script VMA moves backwards")?,
                )?;
                if o.kind != 8 && o.offset < cursor {
                    return Err("TLS script file data overlaps".into());
                }
            } else {
                tls_origin = Some((o.vma, o.offset));
            }
        }
        if o.kind != 8 {
            cursor = end(o.offset, o.size)?;
        }
    }
    if layout
        .outputs
        .iter()
        .any(|o| o.size != 0 && o.flags & 0x400 == 0 && o.phdrs.iter().any(|&i| phdrs[i].kind == 7))
    {
        return Err("non-TLS output assigned to PT_TLS".into());
    }
    let tls_outputs: Vec<_> = layout
        .outputs
        .iter()
        .filter(|o| o.flags & 0x400 != 0)
        .collect();
    let tls = if let Some(first) = tls_outputs.first() {
        let alignment = tls_outputs.iter().map(|o| o.align).max().unwrap_or(1);
        if first.vma % alignment != 0 {
            return Err("script TLS base must satisfy template alignment".into());
        }
        let end = tls_outputs
            .iter()
            .map(|o| o.vma + o.size)
            .max()
            .unwrap_or(first.vma);
        let mut zero = false;
        for o in &tls_outputs {
            if zero && o.kind != 8 {
                return Err("initialized TLS follows zero-filled TLS".into());
            }
            zero |= o.kind == 8;
            if !phdrs.is_empty() && !o.phdrs.iter().any(|&p| phdrs[p].kind == 7) {
                return Err("TLS output is missing its PT_TLS assignment".into());
            }
        }
        if layout.outputs.iter().any(|o| {
            o.flags & 2 != 0
                && o.flags & 0x400 == 0
                && o.size != 0
                && o.vma < end
                && o.vma + o.size > first.vma
        }) {
            return Err("non-TLS output overlaps TLS template".into());
        }
        Some((first.vma, first.offset, end - first.vma, alignment))
    } else {
        None
    };
    let mut bytes = vec![0; cursor as usize];
    for o in &layout.outputs {
        if o.kind != 8 && o.size != 0 {
            bytes[o.offset as usize..(o.offset + o.size) as usize].copy_from_slice(&o.data);
        }
    }
    for (index, input) in layout.inputs.iter().enumerate() {
        if let Some(place) = layout.placements[index] {
            let o = &layout.outputs[place.output];
            if !input.bss && !input.data.is_empty() {
                let at = (o.offset + place.offset) as usize;
                bytes[at..at + input.data.len()].copy_from_slice(&input.data);
            }
        }
    }
    let address = |index: usize| -> Result<(u64, u64)> {
        let p = layout.placements[index].ok_or("TLS GOT input was discarded")?;
        let out = &layout.outputs[p.output];
        Ok((out.vma + p.offset, out.offset + p.offset))
    };
    if let Some((base, _, size, alignment)) = tls {
        tls_plan.emit_script(
            &mut bytes,
            address,
            |(u, i)| {
                layout
                    .raw_symbol(u, &layout.units[u].symbols[&i])?
                    .n
                    .checked_sub(base)
                    .ok_or("TLS symbol outside script template".into())
            },
            size,
            alignment,
        )?;
    }
    for (ui, unit) in layout.units.iter().enumerate() {
        for r in &unit.relocs {
            let Some(place) = layout.placements[r.section] else {
                continue;
            };
            let out = &layout.outputs[place.output];
            let symbol = unit
                .symbols
                .get(&r.symbol)
                .ok_or("relocation references invalid symbol index")?;
            let mut s = layout.symbol(ui, symbol, 0)?.n;
            let definition = if symbol.global() {
                layout
                    .globals
                    .get(symbol.name)
                    .map(|(u, i)| &layout.units[u].symbols[&i])
                    .unwrap_or(symbol)
            } else {
                symbol
            };
            if let Some(model) = crate::elf::tls::model(r.kind, false) {
                let key = if symbol.global() {
                    layout.globals.get(symbol.name).unwrap_or((ui, r.symbol))
                } else {
                    (ui, r.symbol)
                };
                s = tls_plan.script_address(key, model, address)?;
                if r.kind == 35 {
                    let at = (out.offset + place.offset + r.offset) as usize;
                    if bytes.get(at..at + 2) != Some(&[0xff, 0x10]) {
                        return Err("TLSDESC_CALL requires call *(%rax)".into());
                    }
                }
            } else if matches!(r.kind, 17 | 18 | 21 | 23) {
                if definition.info & 15 != object::elf::STT_TLS {
                    return Err("TLS relocation requires a TLS symbol".into());
                }
                let (base, _, size, alignment) = tls.ok_or("TLS relocation without template")?;
                s = s.checked_sub(base).ok_or("TLS symbol outside template")?;
                if matches!(r.kind, 18 | 23) {
                    s = s.wrapping_sub(address_align(size, alignment)?);
                }
            } else if definition.info & 15 == object::elf::STT_TLS {
                return Err("non-TLS script relocation against TLS symbol".into());
            }
            let p = out
                .vma
                .checked_add(place.offset)
                .and_then(|v| v.checked_add(r.offset))
                .ok_or("relocation place overflow")?;
            if x86_64::uses_got(r.kind) && r.kind != 22 {
                return Err(format!(
                    "{}: relocation {} requires unsupported script GOT/dynamic layout",
                    unit.name, r.kind
                )
                .into());
            }
            let field = x86_64::encode(r.kind, i128::from(s) + i128::from(r.addend), p).map_err(
                |e| match e {
                    x86_64::Error::Unsupported => {
                        format!("{}: unsupported x86-64 relocation {}", unit.name, r.kind)
                    }
                    x86_64::Error::Overflow => format!(
                        "{}: relocation {} overflow for `{}`",
                        unit.name, r.kind, symbol.name
                    ),
                },
            )?;
            let at = (out.offset + place.offset + r.offset) as usize;
            bytes[at..at + field.width].copy_from_slice(&field.bytes[..field.width]);
        }
    }
    if layout.outputs.iter().filter(|o| o.size != 0).count() + 4 >= 0xff00 {
        return Err("too many script output sections".into());
    }
    let mut names = vec![0];
    let mut headers = vec![[0; 64]];
    let mut section_indices = vec![0; layout.outputs.len()];
    for (index, o) in layout.outputs.iter().enumerate() {
        if o.size == 0 {
            continue;
        }
        section_indices[index] = headers.len() as u16;
        headers.push(shdr(
            string(&mut names, &o.name),
            o.kind,
            o.flags,
            o.vma,
            o.offset,
            o.size,
            0,
            0,
            o.align,
            if matches!(o.kind, 14..=16) { 8 } else { 0 },
        ));
    }
    let mut strings = vec![0];
    let mut symbols = vec![0; 24];
    let mut record = |name: &str, value: Value, size: u64, info: u8, other: u8| -> Result<()> {
        let index = value.section.map_or(0xfff1, |i| section_indices[i]);
        // Empty outputs have no section header; boundary symbols remain absolute.
        let index = if index == 0 { 0xfff1 } else { index };
        symbols.extend_from_slice(&symbol_record(
            string(&mut strings, name),
            info,
            other,
            index,
            if info & 15 == object::elf::STT_TLS {
                value.n - tls.ok_or("TLS symbol without template")?.0
            } else {
                value.n
            },
            size,
        ));
        Ok(())
    };
    let mut locals = 1;
    for (ui, symbol) in crate::elf::local_symbols(layout.units) {
        if let Ok(value) = layout.raw_symbol(ui, symbol) {
            record(symbol.name, value, symbol.size, symbol.info, symbol.other)?;
            locals += 1;
        }
    }
    for (name, (ui, si)) in crate::elf::ordered(layout.globals) {
        if script_values.contains_key(name) {
            continue;
        }
        let symbol = &layout.units[ui].symbols[&si];
        if let Ok(value) = layout.raw_symbol(ui, symbol) {
            record(name, value, symbol.size, symbol.info, symbol.other)?;
        }
    }
    for (name, value) in script_values {
        record(name, *value, 0, 0x10, 0)?;
    }
    let shoff = symbol_and_section_tables(
        &mut bytes,
        &mut headers,
        names,
        &[SymbolPart {
            symbols,
            strings,
            extended: Vec::new(),
        }],
        locals,
    )?;
    end(0, bytes.len() as u64)?;
    write_file_header(
        &mut bytes,
        Machine::X86_64,
        os_abi(layout.outputs.iter().map(|o| o.flags)),
        Some((entry, phnum)),
        (shoff, headers.len()),
    );
    for i in 0..phnum {
        let members: Vec<_> = layout
            .outputs
            .iter()
            .enumerate()
            .filter(|(index, o)| {
                o.size != 0
                    && o.flags & 2 != 0
                    && if phdrs.is_empty() {
                        if automatic_tls && i == automatic.len() {
                            o.flags & 0x400 != 0
                        } else {
                            automatic[i].members.contains(index)
                        }
                    } else {
                        o.phdrs.contains(&i)
                    }
            })
            .map(|(_, o)| o)
            .collect();
        let (kind, flags) = if phdrs.is_empty() {
            let flags = if automatic_tls && i == automatic.len() {
                0
            } else {
                automatic[i].flags
            };
            (
                if automatic_tls && i == automatic.len() {
                    7
                } else {
                    1
                },
                4 | if flags & 1 != 0 { 2 } else { 0 } | if flags & 4 != 0 { 1 } else { 0 },
            )
        } else {
            (phdrs[i].kind, phdrs[i].flags as u64)
        };
        if let Some(first) = members.first() {
            let file_end = members
                .iter()
                .filter(|o| o.kind != 8)
                .map(|o| o.offset + o.size)
                .max()
                .unwrap_or(first.offset);
            let memory_end = members.iter().map(|o| o.vma + o.size).max().unwrap();
            let alignment = members.iter().map(|o| o.align).max().unwrap_or(1);
            write_program_header(
                &mut bytes,
                i,
                (
                    kind,
                    flags as u32,
                    first.offset,
                    file_end - first.offset,
                    memory_end - first.vma,
                    if kind == 1 {
                        alignment.max(page)
                    } else {
                        alignment
                    },
                ),
                [first.vma, first.lma],
            );
        } else {
            write_program_header(&mut bytes, i, (kind, flags as u32, 0, 0, 0, 0), [0, 0]);
        }
    }
    Ok(Executable {
        bytes,
        warnings,
        map: None,
        pending_build_id: None,
    })
}
