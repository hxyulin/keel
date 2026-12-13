//! Static data: the bytes and relocations of objects with static storage.

use super::*;
use crate::eval::{Comma, Eval, Folded};
use crate::int_const::Policy;
use std::collections::BTreeMap;
use std::ops::Bound;

fn write_le(bytes: &mut [u8], v: u128) {
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = (v >> (8 * i)) as u8;
    }
}

/// Disjoint byte intervals in ascending start-offset order. Uncovered bytes are zero.
#[derive(Default)]
struct SparseBytes {
    segments: BTreeMap<usize, Vec<u8>>,
}

impl SparseBytes {
    /// Overwrites `offset..offset + data.len()` with `data`, coalescing adjacent
    /// and overlapping intervals while skipping all-zero writes into empty space.
    fn write(&mut self, offset: usize, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let end = offset + data.len();
        let has_left_overlap = self
            .segments
            .range(..=offset)
            .next_back()
            .is_some_and(|(&s, buf)| s + buf.len() > offset);
        let has_right_overlap = self.segments.range(offset..end).next().is_some();
        if !has_left_overlap && !has_right_overlap && data.iter().all(|&b| b == 0) {
            return;
        }

        let base_start = if let Some((&s, buf)) = self.segments.range(..=offset).next_back()
            && s + buf.len() >= offset
        {
            s
        } else {
            offset
        };

        let trailing_keys: Vec<usize> = self
            .segments
            .range((Bound::Excluded(base_start), Bound::Included(end)))
            .map(|(&k, _)| k)
            .collect();
        let mut tail_suffix = Vec::new();
        for k in trailing_keys {
            let seg = self.segments.remove(&k).unwrap();
            let seg_end = k + seg.len();
            if seg_end > end {
                tail_suffix = seg[end - k..].to_vec();
            }
        }

        if base_start < offset {
            let buf = self.segments.get_mut(&base_start).unwrap();
            let rel_start = offset - base_start;
            let rel_end = end - base_start;
            if rel_end <= buf.len() {
                buf[rel_start..rel_end].copy_from_slice(data);
                if !tail_suffix.is_empty() {
                    buf.extend_from_slice(&tail_suffix);
                }
            } else {
                buf.resize(rel_start, 0);
                buf.extend_from_slice(data);
                buf.extend_from_slice(&tail_suffix);
            }
        } else if let Some(buf) = self.segments.get_mut(&offset) {
            if data.len() <= buf.len() {
                buf[..data.len()].copy_from_slice(data);
                if !tail_suffix.is_empty() {
                    buf.extend_from_slice(&tail_suffix);
                }
            } else {
                buf.clear();
                buf.extend_from_slice(data);
                buf.extend_from_slice(&tail_suffix);
            }
        } else {
            let mut buf = Vec::with_capacity(data.len() + tail_suffix.len());
            buf.extend_from_slice(data);
            buf.extend_from_slice(&tail_suffix);
            self.segments.insert(offset, buf);
        }
    }

    /// Reads `offset..offset + out.len()`, filling uncovered bytes with zero.
    fn read(&self, offset: usize, out: &mut [u8]) {
        out.fill(0);
        if out.is_empty() {
            return;
        }
        let end = offset + out.len();
        let left = self
            .segments
            .range(..offset)
            .next_back()
            .filter(|&(&s, buf)| s + buf.len() > offset);
        for (&seg_start, buf) in left.into_iter().chain(self.segments.range(offset..end)) {
            let lo = seg_start.max(offset);
            let hi = (seg_start + buf.len()).min(end);
            out[lo - offset..hi - offset].copy_from_slice(&buf[lo - seg_start..hi - seg_start]);
        }
    }

    /// Emits `DataItem::{Zero, Bytes}` for `[start, end)`, preserving the 16-byte
    /// zero-run threshold without materializing uncovered gaps.
    fn emit_range(&self, items: &mut Vec<DataItem>, start: usize, end: usize) {
        if start >= end {
            return;
        }
        let mut cur = start;
        let mut pending_zeros = 0usize;
        let flush_zeros = |items: &mut Vec<DataItem>, zeros: &mut usize| {
            let z = std::mem::take(zeros);
            if z == 0 {
                return;
            }
            match items.last_mut() {
                Some(DataItem::Zero(prev)) => *prev += z as u32,
                _ => items.push(DataItem::Zero(z as u32)),
            }
        };
        let emit_slice = |items: &mut Vec<DataItem>, pending_zeros: &mut usize, slice: &[u8]| {
            let mut i = 0;
            while i < slice.len() {
                let zeros = slice[i..].iter().take_while(|&&b| b == 0).count();
                if zeros > 0 {
                    *pending_zeros += zeros;
                    i += zeros;
                    continue;
                }
                let mut run_end = i;
                while run_end < slice.len() {
                    let run = slice[run_end..].iter().take_while(|&&b| b == 0).count();
                    if run >= 16 || (run_end + run == slice.len() && run > 0) {
                        break;
                    }
                    run_end += run.max(1);
                }
                let chunk = &slice[i..run_end];
                if *pending_zeros > 0
                    && *pending_zeros < 16
                    && let Some(DataItem::Bytes(prev)) = items.last_mut()
                {
                    prev.resize(prev.len() + *pending_zeros, 0);
                    prev.extend_from_slice(chunk);
                    *pending_zeros = 0;
                } else {
                    flush_zeros(items, pending_zeros);
                    if let Some(DataItem::Bytes(prev)) = items.last_mut() {
                        prev.extend_from_slice(chunk);
                    } else {
                        items.push(DataItem::Bytes(chunk.to_vec()));
                    }
                }
                i = run_end;
            }
        };

        let left = self
            .segments
            .range(..start)
            .next_back()
            .filter(|&(&s, buf)| s + buf.len() > start);
        for (&seg_start, buf) in left.into_iter().chain(self.segments.range(start..end)) {
            let lo = seg_start.max(cur);
            let hi = (seg_start + buf.len()).min(end);
            if lo > cur {
                pending_zeros += lo - cur;
            }
            emit_slice(
                items,
                &mut pending_zeros,
                &buf[lo - seg_start..hi - seg_start],
            );
            cur = hi;
        }
        if cur < end {
            pending_zeros += end - cur;
        }
        flush_zeros(items, &mut pending_zeros);
    }
}

impl<'p> Gen<'p> {
    /// A defined object: its bytes, with relocations for addresses.
    pub(super) fn data(&mut self, g: usize, record_references: bool) -> R<DataObject> {
        let global = &self.p.globals[g];
        let types = self.types();
        let nominal = types.size(&global.ty);
        let items = global.init.as_ref().map_or(&[][..], |i| i.items);
        fn flexible_start(defs: &[StructDef<'_>], ty: Ty<'_>) -> Option<u64> {
            let Ty::Struct(id) = ty else { return None };
            let def = defs.get(id)?;
            if def.is_union {
                return None;
            }
            let member = def.members.last()?;
            match member.ty {
                Ty::Array(array) if array.len.is_none() => Some(member.offset),
                ty => flexible_start(defs, ty)?.checked_add(member.offset),
            }
        }
        let flexible = flexible_start(self.p.structs, global.ty);
        let mut initialized = 0;
        for item in items {
            let (offset, width) = match item {
                InitItem::Bytes { offset, bytes } => (*offset, bytes.len() as u64),
                InitItem::Expr { offset, expr, bits } => (
                    *offset,
                    bits.map_or_else(
                        || types.size(&expr.ty),
                        |field| u64::from(field.shift + field.width).div_ceil(8),
                    ),
                ),
            };
            let end = offset
                .checked_add(width)
                .ok_or_else(|| Error::new(Loc::default(), "static initializer extent overflows"))?;
            if end > nominal && !flexible.is_some_and(|start| offset >= start) {
                return Err(Error::new(
                    Loc::default(),
                    "initializer exceeds static object storage",
                ));
            }
            initialized = initialized.max(end);
        }
        let size = usize::try_from(nominal.max(initialized))
            .ok()
            .filter(|&size| size <= u32::MAX as usize)
            .ok_or_else(|| {
                Error::new(
                    Loc::default(),
                    "static object storage exceeds the supported size",
                )
            })?;
        let align = if self.p.c_layout.pointer_bytes() == 4
            && matches!(global.ty, Ty::Array(_))
            && size >= 16
        {
            global.align.max(16)
        } else {
            global.align.max(1)
        } as u32;
        let pointer_bytes = self.p.c_layout.pointer_bytes() as usize;
        let mut bytes = SparseBytes::default();
        let mut relocs: BTreeMap<usize, (String, i64)> = BTreeMap::new();
        for item in items {
            // A later initializer replaces the addresses in its place.
            let (start, end) = match item {
                InitItem::Bytes { offset, bytes } => (*offset, *offset + bytes.len() as u64),
                InitItem::Expr {
                    offset,
                    expr,
                    bits: None,
                } => (*offset, *offset + self.types().size(&expr.ty)),
                InitItem::Expr {
                    offset,
                    bits: Some(field),
                    ..
                } => (
                    offset + u64::from(field.shift / 8),
                    offset + u64::from(field.shift + field.width).div_ceil(8),
                ),
            };
            while let Some((&old, _)) = relocs.range(..end as usize).next_back()
                && old + pointer_bytes > start as usize
            {
                relocs.remove(&old);
            }
            match item {
                InitItem::Bytes { offset, bytes: b } => {
                    bytes.write(*offset as usize, b);
                }
                InitItem::Expr { offset, expr, bits } => {
                    let offset = *offset as usize;
                    // All declarations have merged: only final strong binding
                    // proves a global address nonnull in a static initializer.
                    let nonnull = |g: usize| self.p.globals[g].weak.is_none();
                    let folded = Eval::new(self.p.c_layout, &nonnull, Policy::CONSTANT)
                        .with_strings(self.p.strings)
                        .eval(expr, Comma::Constant);
                    let Some(Folded { value, .. }) = folded else {
                        return Err(Error::new(expr.loc, "initializer is not a constant"));
                    };
                    let width = self.types().size(&expr.ty) as usize;
                    match value {
                        Const::Int(v) => match bits {
                            Some(bf) => {
                                // Write the field itself, including a possible ninth byte for
                                // an unaligned 64-bit field. Never touch its declared unit's tail.
                                let byte_start = offset + (bf.shift / 8) as usize;
                                let byte_end = offset + (bf.shift + bf.width).div_ceil(8) as usize;
                                let len = byte_end - byte_start;
                                let mut buf = [0u8; 24];
                                bytes.read(byte_start, &mut buf[..len]);
                                for bit in 0..bf.width {
                                    let target = bf.shift + bit;
                                    let byte =
                                        &mut buf[(target / 8) as usize - (bf.shift / 8) as usize];
                                    let mask = 1 << (target % 8);
                                    *byte =
                                        (*byte & !mask) | (((v.bits() >> bit) as u8 & 1) * mask);
                                }
                                bytes.write(byte_start, &buf[..len]);
                            }
                            // The value is extended to 128 bits as its type's
                            // signedness says.
                            None => {
                                let mut buf = [0u8; 16];
                                write_le(&mut buf[..width], v.bits());
                                bytes.write(offset, &buf[..width]);
                            }
                        },
                        Const::Complex(r, i) => {
                            let Ty::Complex(elem) = expr.ty else {
                                unreachable!()
                            };
                            let n = width / 2;
                            let mut buf = [0u8; 16];
                            for (index, f) in [r, i].into_iter().enumerate() {
                                let bits = if *elem == Ty::Float {
                                    u128::from(crate::eval::f32_literal(f).to_bits())
                                } else {
                                    u128::from(f.to_bits())
                                };
                                write_le(&mut buf[index * n..(index + 1) * n], bits);
                            }
                            bytes.write(offset, &buf[..width]);
                        }
                        Const::Float(f) => {
                            let v = if expr.ty == Ty::Float {
                                u128::from(crate::eval::f32_literal(f).to_bits())
                            } else {
                                u128::from(f.to_bits())
                            };
                            let mut buf = [0u8; 16];
                            write_le(&mut buf[..width], v);
                            bytes.write(offset, &buf[..width]);
                        }
                        Const::Addr(base, addend) | Const::Reloc(base, addend) => {
                            if bits.is_some() {
                                return Err(Error::new(
                                    expr.loc,
                                    "address relocation in a bit-field initializer is not supported",
                                ));
                            }
                            if width != pointer_bytes
                                || (pointer_bytes == 4 && !matches!(expr.ty, Ty::Ptr(_)))
                            {
                                return Err(Error::new(expr.loc, "address in a narrow integer"));
                            }
                            let symbol = match base {
                                Base::Global(target) => {
                                    if record_references {
                                        self.use_global(target);
                                    }
                                    self.p.globals[target].symbol.to_owned()
                                }
                                Base::Str(s) => {
                                    if record_references {
                                        self.string_symbol(s)
                                    } else {
                                        "placement.validation.string".into()
                                    }
                                }
                            };
                            relocs.insert(offset, (symbol, addend));
                        }
                    }
                }
            }
        }
        let mut items = Vec::new();
        let mut pos = 0;
        for (offset, (symbol, addend)) in relocs {
            if offset < pos
                || offset
                    .checked_add(pointer_bytes)
                    .is_none_or(|end| end > size)
            {
                return Err(Error::new(
                    Loc::default(),
                    "pointer relocations overlap or exceed object storage",
                ));
            }
            bytes.emit_range(&mut items, pos, offset);
            let Ok(addend) = u32::try_from(addend) else {
                return Err(Error::new(
                    Loc::default(),
                    format!(
                        "`{}`: pointer relocation addend {addend} from `{symbol}` is outside 0..=4294967295",
                        global.name
                    ),
                ));
            };
            items.push(DataItem::Ptr { symbol, addend });
            pos = offset + pointer_bytes;
        }
        bytes.emit_range(&mut items, pos, size);
        if items.is_empty() {
            items.push(DataItem::Zero(1));
        }
        Ok(DataObject {
            name: global.symbol.to_owned(),
            thread_local: global.thread_local,
            local: global.internal,
            weak: global.weak.is_some(),
            weak_odr: false,
            hidden: global.hidden(),
            retain: global.retain.is_some(),
            literal: false,
            section: global.section,
            init: Some(DataInit {
                constant: global.is_const && !global.thread_local,
                align,
                items,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_sparse_static_array_emits_compact_items() {
        let src = "static char buf[1 << 28] = { [268435455] = 1 };\n\
                   char read_tail(void) { return buf[268435455]; }\n";
        let module = crate::compile(src, "sparse.c", crate::Options::default()).unwrap();
        let buf = module
            .data
            .iter()
            .find(|d| d.name == "buf")
            .expect("static buf emitted");
        let init = buf.init.as_ref().expect("buf has initializer");
        assert_eq!(
            init.items,
            vec![DataItem::Zero(268_435_455), DataItem::Bytes(vec![1])]
        );
    }

    #[test]
    fn sparse_overwrites_relocs_and_bitfields_match_dense_image() {
        let src = "int target;\n\
                   struct Bits { unsigned a : 3; unsigned b : 5; unsigned c : 4; };\n\
                   static struct Bits bits = { .a = 5, .b = 19, .c = 10 };\n\
                   static char arr[64] = { [0] = 1, [2] = 2, [60] = 7, [60] = 0, [63] = 9 };\n\
                   static int *ptrs[32] = { [30] = &target };\n\
                   void *use_all(void) { return (void *)&bits + (arr[0] - arr[60]) + (ptrs[30] != 0); }\n";
        let module = crate::compile(src, "sparse_mix.c", crate::Options::default()).unwrap();

        let bits = module.data.iter().find(|d| d.name == "bits").unwrap();
        assert_eq!(
            bits.init.as_ref().unwrap().items,
            vec![
                DataItem::Bytes(vec![(5u8) | (19u8 << 3), 10u8]),
                DataItem::Zero(2),
            ]
        );

        let arr = module.data.iter().find(|d| d.name == "arr").unwrap();
        assert_eq!(
            arr.init.as_ref().unwrap().items,
            vec![
                DataItem::Bytes(vec![1, 0, 2]),
                DataItem::Zero(60),
                DataItem::Bytes(vec![9]),
            ]
        );

        let ptrs = module.data.iter().find(|d| d.name == "ptrs").unwrap();
        assert_eq!(
            ptrs.init.as_ref().unwrap().items,
            vec![
                DataItem::Zero(30 * 8),
                DataItem::Ptr {
                    symbol: "target".into(),
                    addend: 0,
                },
                DataItem::Zero(8),
            ]
        );
    }
}
