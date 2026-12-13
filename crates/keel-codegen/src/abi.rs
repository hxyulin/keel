//! Darwin arm64 and base AAPCS64 argument/return placement.
//! The default helpers retain Darwin; Linux selects the base AAPCS64 rules.
//! The code generator turns these placements into moves.
//!
//! Scalars:
//!
//! - Named integers and pointers go in x0–x7, floats and vectors in v0–v7.
//!   Each class is counted on its own: `f(i64, f64, i64)` uses x0, d0 and x1.
//! - Once a class runs out, its arguments go on the stack in order, each at
//!   its natural size and alignment: Apple packs them, where standard AAPCS64
//!   gives each its own 8-byte slot.
//! - Darwin puts unnamed arguments on the stack. Promoted scalars use 8-byte
//!   slots except for `i128`, which uses a 16-byte slot aligned to 16. Vectors
//!   use their exact size and alignment. Linux uses the usual argument banks.
//!
//! Structs (`byval`), by [`classify`]:
//!
//! - A homogeneous aggregate of one to four floats of one type, or short
//!   vectors of one size, goes one member per FP register if enough remain. Otherwise
//!   it goes on the stack at its natural size and alignment, and the FP
//!   registers are closed to later arguments.
//! - Any other struct of up to 16 bytes goes in one or two general-purpose
//!   registers, 8 bytes each, if enough are left; otherwise on the stack,
//!   rounded up to 8 bytes and 8-aligned, closing the general registers.
//! - A bigger struct is copied by the caller, and its address is passed
//!   like a pointer argument.
//!
//! Struct results (`sret`) come back the same way: a homogeneous aggregate
//! in v0–v3, a small struct in x0 and x1, and anything bigger through
//! memory whose address the caller passes in x8.

use crate::regalloc::Loc;
use keel_ir::{CallConv, Layout, Purpose, Signature, Type};

/// How a struct crosses a call.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum StructClass {
    /// `count` floats or short vectors of type `ty`, one per FP register.
    Hfa { ty: Type, count: u32 },
    /// Up to 16 bytes in `count` general-purpose registers.
    Gprs { count: u32 },
    /// By address.
    Indirect,
}

/// Count the occupied homogeneous members without expanding arrays. A zero
/// count array contributes alignment but has no member type.
fn homogeneous_count(layout: &Layout, member: &mut Option<Type>) -> Option<u32> {
    match layout {
        Layout::Scalar(ty) if ty.is_float() || ty.is_vector() => {
            let first = *member.get_or_insert(*ty);
            (*ty == first || first.is_vector() && ty.is_vector() && first.bytes() == ty.bytes())
                .then_some(1)
        }
        Layout::Scalar(_) => None,
        Layout::Struct(fields) | Layout::Packed(fields) => {
            fields.iter().try_fold(0u32, |count, field| {
                count.checked_add(homogeneous_count(field, member)?)
            })
        }
        Layout::Array(_, 0) => Some(0),
        Layout::Array(element, n) => homogeneous_count(element, member)?.checked_mul(*n),
    }
}

/// Classify one AArch64 argument or return value.
pub fn classify(layout: &Layout) -> StructClass {
    let size = layout.size();
    let mut member = None;
    // With no overlapping fields, matching the total occupied size excludes
    // both internal and trailing padding. Each register is one member wide.
    if size <= 4 * 16
        && let Some(count @ 1..=4) = homogeneous_count(layout, &mut member)
        && let Some(ty) = member
        && let Some(bytes) = ty.bytes()
        && size == u64::from(count * bytes)
    {
        return StructClass::Hfa { ty, count };
    }
    match size {
        0 => StructClass::Gprs { count: 0 },
        size @ 1..=16 => StructClass::Gprs {
            count: size.div_ceil(8) as u32,
        },
        _ => StructClass::Indirect,
    }
}

/// Where one scalar, or one struct's address, is. An `i128` in registers
/// is in this one (its low half) and the next.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Slot {
    /// x0–x7 or v0–v7.
    Reg(Loc),
    /// At this offset from the caller's `sp` at the call.
    Stack(u32),
}

/// Where one argument goes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ArgLoc {
    /// A scalar.
    Value(Slot),
    /// A `byval` struct in registers: general registers holding 8 bytes
    /// each (the last maybe fewer), or FP registers holding one member each.
    InRegs(Vec<Loc>),
    /// A `byval` struct copied onto the stack at this offset.
    OnStack(u32),
    /// A `byval` struct too big for registers: the address of a copy.
    Copy(Slot),
    /// An `sret` result that comes back in these registers; nothing is
    /// passed for it.
    SretRegs(Vec<Loc>),
    /// An `sret` result written to memory at the address passed in x8.
    SretMemory,
}

/// An argument as the convention sees it.
#[derive(Copy, Clone, Debug)]
pub enum ArgKind<'a> {
    Value(Type),
    ByVal(&'a Layout),
    Sret(&'a Layout),
}

impl<'a> ArgKind<'a> {
    pub fn of(ty: Type, purpose: &'a Purpose) -> Self {
        match purpose {
            Purpose::Normal => ArgKind::Value(ty),
            Purpose::ByVal(layout) => ArgKind::ByVal(layout),
            Purpose::Sret(layout) => ArgKind::Sret(layout),
        }
    }
}

/// The registers a struct of class `class` occupies, starting at x0/v0:
/// where an `sret` result comes back.
fn result_regs(class: StructClass) -> Option<Vec<Loc>> {
    match class {
        StructClass::Hfa { count, .. } => Some((0..count as u8).map(Loc::FReg).collect()),
        StructClass::Gprs { count } => Some((0..count as u8).map(Loc::Reg).collect()),
        StructClass::Indirect => None,
    }
}

/// Where each result of `sig`, which has more than one, comes back.
///
/// `cc(c)` returns them where C returns a struct of them in natural
/// layout: one to four floats of one type in v0–v3, anything else of up
/// to 16 bytes in x0 and x1. Version 1 rejects the structs that would put
/// two results in one register, a float in a general register, or the
/// results in memory. `cc(fast)` places them as it places arguments:
/// integers and pointers in x0–x7, floats in v0–v7, each class counted on
/// its own. Both conventions place every signature `cc(c)` accepts alike.
pub fn multi_result_locs(sig: &Signature) -> Result<Vec<Loc>, String> {
    use crate::lowering::{ResultClass, multi_result_classes, result_registers, result_units};
    let classes = multi_result_classes(sig)?;
    if sig.cc == CallConv::Fast {
        return result_registers(sig, classes, &[0, 1, 2, 3, 4, 5, 6, 7]);
    }
    let layout = Layout::Struct(sig.returns.iter().map(|r| Layout::Scalar(r.ty)).collect());
    let units = match classify(&layout) {
        StructClass::Hfa { count, .. } => return Ok((0..count as u8).map(Loc::FReg).collect()),
        StructClass::Gprs { .. } if classes.iter().all(|&c| c == ResultClass::Int) => {
            result_units(&sig.returns)
        }
        _ => None,
    };
    units
        .map(|units| units.into_iter().map(|u| Loc::Reg(u as u8)).collect())
        .ok_or_else(|| {
            format!(
                "{sig}: C returns these results as a struct of them, which does not give each \
                 its own register of its class; use cc(fast) or an sret pointer"
            )
        })
}

/// Registers and stack used so far while placing arguments.
#[derive(Default)]
struct Cursor {
    /// Next general-purpose and FP argument register; 8 means none left.
    ints: u8,
    linux: bool,
    floats: u8,
    /// Bytes of stack arguments so far.
    stack: u32,
}

impl Cursor {
    fn stack(&mut self, size: u32, align: u32) -> u32 {
        let offset = self.stack.next_multiple_of(align);
        self.stack = offset + size;
        offset
    }

    fn scalar(&mut self, ty: Type) -> Slot {
        // An i128 takes the next two general registers (Apple does not
        // round up to an even one, as AAPCS64 does), or 16 aligned bytes
        // of stack, closing the general registers.
        if ty == Type::I128 {
            if self.linux {
                self.ints = self.ints.next_multiple_of(2);
            }
            return match Self::regs(&mut self.ints, 2, Loc::Reg) {
                Some(regs) => Slot::Reg(regs[0]),
                None => Slot::Stack(self.stack(16, 16)),
            };
        }
        let (next, class): (_, fn(u8) -> Loc) = if ty.is_float() || ty.is_vector() {
            (&mut self.floats, Loc::FReg)
        } else {
            (&mut self.ints, Loc::Reg)
        };
        if *next < 8 {
            *next += 1;
            return Slot::Reg(class(*next - 1));
        }
        let size = ty.bytes().unwrap_or(8);
        Slot::Stack(self.stack(
            if self.linux { size.max(8) } else { size },
            if self.linux { size.max(8) } else { size },
        ))
    }

    /// `count` consecutive registers of a class starting at `*next`, or
    /// `None` (closing the class) if they do not all fit.
    fn regs(next: &mut u8, count: u32, class: fn(u8) -> Loc) -> Option<Vec<Loc>> {
        if u32::from(*next) + count > 8 {
            *next = 8;
            return None;
        }
        let regs = (*next..*next + count as u8).map(class).collect();
        *next += count as u8;
        Some(regs)
    }

    fn by_val(&mut self, layout: &Layout) -> ArgLoc {
        match classify(layout) {
            StructClass::Indirect => ArgLoc::Copy(self.scalar(Type::Ptr)),
            StructClass::Hfa { ty, count } => {
                match Self::regs(&mut self.floats, count, Loc::FReg) {
                    Some(regs) => ArgLoc::InRegs(regs),
                    None => {
                        let size = ty.bytes().unwrap() * count;
                        let align = layout.align() as u32;
                        ArgLoc::OnStack(if self.linux {
                            self.stack(size.next_multiple_of(8), align.max(8))
                        } else {
                            self.stack(size, align)
                        })
                    }
                }
            }
            // Even a 16-byte aligned struct takes the next registers, with no
            // rounding to an even one: Apple differs from AAPCS64 here.
            StructClass::Gprs { count: 0 } => ArgLoc::InRegs(Vec::new()),
            StructClass::Gprs { count } => {
                if self.linux && layout.align() >= 16 {
                    self.ints = self.ints.next_multiple_of(2);
                }
                match Self::regs(&mut self.ints, count, Loc::Reg) {
                    Some(regs) => ArgLoc::InRegs(regs),
                    None => ArgLoc::OnStack(self.stack(8 * count, layout.align().max(8) as u32)),
                }
            }
        }
    }
}

/// Places arguments `args`, the first `named` of them named and the rest
/// variadic. Returns each one's location and the bytes of stack they take.
#[cfg(test)]
pub fn arg_locs(args: &[ArgKind], named: usize) -> (Vec<ArgLoc>, u32) {
    let mut locs = Vec::new();
    let stack = arg_locs_into(args.iter().copied(), named, &mut locs);
    (locs, stack)
}

/// [`arg_locs`] into `locs`, which it replaces.
#[cfg(test)]
pub fn arg_locs_into<'a>(
    args: impl IntoIterator<Item = ArgKind<'a>>,
    named: usize,
    locs: &mut Vec<ArgLoc>,
) -> u32 {
    arg_locs_into_for(args, named, false, locs)
}

pub fn arg_locs_for(args: &[ArgKind], named: usize, linux: bool) -> (Vec<ArgLoc>, u32) {
    let mut locs = Vec::new();
    let stack = arg_locs_into_for(args.iter().copied(), named, linux, &mut locs);
    (locs, stack)
}

/// Call-site placements shared by frame reservation and argument emission.
pub(crate) struct CallLayout {
    pub locations: Vec<ArgLoc>,
    pub copy_offsets: Vec<Option<u64>>,
    pub stack_bytes: u32,
    pub copy_bytes: u64,
}

impl CallLayout {
    pub fn new(args: &[ArgKind<'_>], named: usize, linux: bool) -> Self {
        let (locations, stack_bytes) = arg_locs_for(args, named, linux);
        let mut copy_bytes = 0u64;
        // Scalar calls need no copy-offset storage.
        let mut copy_offsets = Vec::new();
        for (i, (loc, kind)) in locations.iter().zip(args).enumerate() {
            if let (ArgLoc::Copy(_), ArgKind::ByVal(layout)) = (loc, kind) {
                copy_offsets.resize(args.len(), None);
                copy_bytes = copy_bytes.next_multiple_of(16);
                copy_offsets[i] = Some(copy_bytes);
                copy_bytes += layout.size();
            }
        }
        Self {
            locations,
            copy_offsets,
            stack_bytes,
            copy_bytes,
        }
    }
}

pub fn arg_locs_into_for<'a>(
    args: impl IntoIterator<Item = ArgKind<'a>>,
    named: usize,
    linux: bool,
    locs: &mut Vec<ArgLoc>,
) -> u32 {
    let mut cursor = Cursor {
        linux,
        ..Cursor::default()
    };
    locs.clear();
    locs.extend(args.into_iter().enumerate().map(|(i, arg)| match arg {
        ArgKind::Sret(layout) => match result_regs(classify(layout)) {
            Some(regs) => ArgLoc::SretRegs(regs),
            None => ArgLoc::SretMemory,
        },
        ArgKind::Value(Type::I128) if !linux && i >= named => {
            ArgLoc::Value(Slot::Stack(cursor.stack(16, 16)))
        }
        ArgKind::Value(ty) if !linux && i >= named && ty.is_vector() => {
            let bytes = ty.bytes().unwrap();
            ArgLoc::Value(Slot::Stack(cursor.stack(bytes, bytes)))
        }
        ArgKind::Value(_) if !linux && i >= named => ArgLoc::Value(Slot::Stack(cursor.stack(8, 8))),
        ArgKind::ByVal(layout) if !linux && i >= named => match classify(layout) {
            StructClass::Indirect => ArgLoc::Copy(Slot::Stack(cursor.stack(8, 8))),
            StructClass::Gprs { count: 0 } => ArgLoc::InRegs(Vec::new()),
            StructClass::Hfa { .. } | StructClass::Gprs { .. } => {
                let size = (layout.size() as u32).next_multiple_of(8);
                let align = (layout.align() as u32).max(8);
                ArgLoc::OnStack(cursor.stack(size, align))
            }
        },
        ArgKind::Value(ty) => ArgLoc::Value(cursor.scalar(ty)),
        ArgKind::ByVal(layout) => cursor.by_val(layout),
    }));
    cursor.stack
}

/// Register cursors after placing a variadic function's named parameters.
pub fn named_registers(args: &[ArgKind]) -> (u8, u8) {
    let mut cursor = Cursor {
        linux: true,
        ..Default::default()
    };
    for arg in args {
        match arg {
            ArgKind::Value(t) => {
                cursor.scalar(*t);
            }
            ArgKind::ByVal(l) => {
                cursor.by_val(l);
            }
            ArgKind::Sret(_) => {}
        }
    }
    (cursor.ints, cursor.floats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Layout::Scalar as t;

    fn s(fields: Vec<Layout>) -> Layout {
        Layout::Struct(fields)
    }

    #[test]
    fn classes() {
        let d2 = s(vec![t(Type::F64), t(Type::F64)]);
        assert_eq!(
            classify(&d2),
            StructClass::Hfa {
                ty: Type::F64,
                count: 2
            }
        );
        // Nesting and arrays count members, not fields.
        let nested = s(vec![t(Type::F32), Layout::Array(Box::new(t(Type::F32)), 3)]);
        assert_eq!(
            classify(&nested),
            StructClass::Hfa {
                ty: Type::F32,
                count: 4
            }
        );
        // Five floats are not an HFA, and 20 bytes is past 16.
        let five = Layout::Array(Box::new(t(Type::F32)), 5);
        assert_eq!(classify(&five), StructClass::Indirect);
        let mixed = s(vec![t(Type::F64), t(Type::I64)]);
        assert_eq!(classify(&mixed), StructClass::Gprs { count: 2 });
        let c3 = s(vec![t(Type::I8), t(Type::I8), t(Type::I8)]);
        assert_eq!(classify(&c3), StructClass::Gprs { count: 1 });
        let big = s(vec![t(Type::I64), t(Type::I64), t(Type::I64)]);
        assert_eq!(classify(&big), StructClass::Indirect);
        let large = Layout::Array(Box::new(d2), u32::MAX);
        assert_eq!(classify(&large), StructClass::Indirect);
    }

    /// The cases clang was checked against: a struct that no longer fits
    /// goes whole to the stack and closes its register class.
    #[test]
    fn struct_that_does_not_fit_closes_the_class() {
        let d2 = s(vec![t(Type::F64), t(Type::F64)]);
        let mut args: Vec<ArgKind> = (0..7).map(|_| ArgKind::Value(Type::F64)).collect();
        args.push(ArgKind::ByVal(&d2));
        args.push(ArgKind::Value(Type::F32));
        let (locs, stack) = arg_locs(&args, args.len());
        assert_eq!(locs[7], ArgLoc::OnStack(0));
        assert_eq!(locs[8], ArgLoc::Value(Slot::Stack(16)), "d7 is closed");
        assert_eq!(stack, 20);

        let f3 = s(vec![t(Type::F32), t(Type::F32), t(Type::F32)]);
        let mut args: Vec<ArgKind> = (0..8).map(|_| ArgKind::Value(Type::F64)).collect();
        args.extend([
            ArgKind::ByVal(&f3),
            ArgKind::Value(Type::F32),
            ArgKind::ByVal(&f3),
        ]);
        let (locs, _) = arg_locs(&args, args.len());
        // Apple packs a float aggregate on the stack at its own alignment.
        assert_eq!(
            locs[8..],
            [
                ArgLoc::OnStack(0),
                ArgLoc::Value(Slot::Stack(12)),
                ArgLoc::OnStack(16)
            ]
        );
        // AAPCS64 gives a 16-byte aligned one an aligned slot.
        let aligned = s(vec![
            Layout::Array(Box::new(t(Type::I128)), 0),
            Layout::Array(Box::new(t(Type::F32)), 4),
        ]);
        let mut args: Vec<ArgKind> = (0..9).map(|_| ArgKind::Value(Type::F64)).collect();
        args.push(ArgKind::ByVal(&aligned));
        assert_eq!(
            arg_locs_for(&args, args.len(), true).0[9],
            ArgLoc::OnStack(16)
        );

        let s16 = s(vec![t(Type::I64), t(Type::I64)]);
        let c3 = s(vec![t(Type::I8), t(Type::I8), t(Type::I8)]);
        let mut args: Vec<ArgKind> = (0..7).map(|_| ArgKind::Value(Type::I64)).collect();
        args.extend([
            ArgKind::ByVal(&s16),
            ArgKind::ByVal(&c3),
            ArgKind::Value(Type::I8),
        ]);
        let (locs, _) = arg_locs(&args, args.len());
        assert_eq!(
            locs[7..],
            [
                ArgLoc::OnStack(0),
                ArgLoc::OnStack(16),
                ArgLoc::Value(Slot::Stack(24))
            ]
        );
    }

    #[test]
    fn indirect_and_sret() {
        let big = s(vec![t(Type::I64), t(Type::I64), t(Type::I64)]);
        let d2 = s(vec![t(Type::F64), t(Type::F64)]);
        let args = [
            ArgKind::Sret(&big),
            ArgKind::ByVal(&big),
            ArgKind::Value(Type::I64),
        ];
        let (locs, _) = arg_locs(&args, args.len());
        assert_eq!(
            locs,
            [
                ArgLoc::SretMemory,
                ArgLoc::Copy(Slot::Reg(Loc::Reg(0))),
                ArgLoc::Value(Slot::Reg(Loc::Reg(1))),
            ]
        );
        let (locs, _) = arg_locs(&[ArgKind::Sret(&d2)], 1);
        assert_eq!(locs, [ArgLoc::SretRegs(vec![Loc::FReg(0), Loc::FReg(1)])]);
    }

    #[test]
    fn padded_float_structs_are_not_hfa_and_empty_structs_take_no_registers() {
        // `{ [0 x i128]; f32 }` has size 16 due to alignment padding, not 4.
        let padded_tail = s(vec![
            Layout::Array(Box::new(t(Type::I128)), 0),
            t(Type::F32),
        ]);
        assert_eq!(padded_tail.size(), 16);
        assert_eq!(classify(&padded_tail), StructClass::Gprs { count: 2 });

        // `{ f32; [0 x i64]; f32 }` has interior padding between the two floats.
        let padded_mid = s(vec![
            t(Type::F32),
            Layout::Array(Box::new(t(Type::I64)), 0),
            t(Type::F32),
        ]);
        assert_eq!(padded_mid.size(), 16);
        assert_eq!(classify(&padded_mid), StructClass::Gprs { count: 2 });

        // Empty structs (including aligned zero-size aggregates) take no registers or stack.
        let empty = s(vec![]);
        let aligned_empty = s(vec![Layout::Array(Box::new(t(Type::I128)), 0)]);
        for layout in [&empty, &aligned_empty] {
            assert_eq!(layout.size(), 0);
            assert_eq!(classify(layout), StructClass::Gprs { count: 0 });
            for linux in [false, true] {
                let args = [
                    ArgKind::Sret(layout),
                    ArgKind::Value(Type::I64),
                    ArgKind::ByVal(layout),
                    ArgKind::Value(Type::I64),
                ];
                let (locs, stack) = arg_locs_for(&args, args.len(), linux);
                assert_eq!(
                    locs,
                    [
                        ArgLoc::SretRegs(vec![]),
                        ArgLoc::Value(Slot::Reg(Loc::Reg(0))),
                        ArgLoc::InRegs(vec![]),
                        ArgLoc::Value(Slot::Reg(Loc::Reg(1))),
                    ]
                );
                assert_eq!(stack, 0);
            }
        }
    }

    #[test]
    fn darwin_variadic_i128_and_byval_placements() {
        let s16 = s(vec![t(Type::I64), t(Type::I64)]);
        let s24 = s(vec![t(Type::I64), t(Type::I64), t(Type::I64)]);
        let hfa3 = s(vec![t(Type::F32), t(Type::F32), t(Type::F32)]);
        let empty = s(vec![]);
        let args = [
            ArgKind::Value(Type::I32),  // named -> x0
            ArgKind::Value(Type::I32),  // variadic -> [sp + 0] (8 bytes)
            ArgKind::Value(Type::I128), // variadic -> [sp + 16] (16 bytes, 16-aligned)
            ArgKind::ByVal(&s16),       // variadic -> OnStack(32) (16 bytes)
            ArgKind::ByVal(&s24),       // variadic -> Copy(Stack(48)) (8 bytes pointer)
            ArgKind::ByVal(&hfa3),      // variadic -> OnStack(56) (12 -> 16 bytes)
            ArgKind::ByVal(&empty),     // variadic -> InRegs([]) (0 bytes)
            ArgKind::Value(Type::I64),  // variadic -> [sp + 72] (8 bytes)
        ];
        let (locs, stack) = arg_locs(&args, 1);
        assert_eq!(
            locs,
            [
                ArgLoc::Value(Slot::Reg(Loc::Reg(0))),
                ArgLoc::Value(Slot::Stack(0)),
                ArgLoc::Value(Slot::Stack(16)),
                ArgLoc::OnStack(32),
                ArgLoc::Copy(Slot::Stack(48)),
                ArgLoc::OnStack(56),
                ArgLoc::InRegs(vec![]),
                ArgLoc::Value(Slot::Stack(72)),
            ]
        );
        assert_eq!(stack, 80);
    }
}
