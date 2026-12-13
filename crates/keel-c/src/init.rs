//! Initializers, flattened into (offset, value) items.
//!
//! The rules, from C11 6.7.9: a braced list initializes an aggregate's
//! elements or members in order; a designator (`[3] =`, `.x =`) moves to
//! another one, and the next undesignated item continues after it. A
//! nested aggregate without its own braces takes as many items from the
//! enclosing list as it needs ("brace elision"), unless the item is an
//! expression of its own struct type, which initializes it whole. Anything
//! not mentioned is zero.

use crate::ast::*;
use crate::expr::mk;
use crate::lex::Tok;
use crate::parse::{Parser, R};
use crate::types::*;
use crate::{Error, Loc};

/// Where a sub-object is.
#[derive(Copy, Clone)]
struct Slot<'a> {
    ty: Ty<'a>,
    sugar: Sugar<'a>,
    offset: u64,
    bits: Option<BitField>,
    static_storage: bool,
}

/// Arrays derive child positions on demand; record children retain member order.
enum SubSlots<'a> {
    Array {
        elem: Ty<'a>,
        sugar: Sugar<'a>,
        offset: u64,
        size: u64,
        len: u64,
        static_storage: bool,
    },
    Members(Vec<Slot<'a>>),
}

impl<'a> SubSlots<'a> {
    fn get(&self, index: usize) -> Option<Slot<'a>> {
        match self {
            Self::Array {
                elem,
                sugar,
                offset,
                size,
                len,
                static_storage,
            } => ((index as u64) < *len).then(|| Slot {
                ty: *elem,
                sugar: *sugar,
                offset: offset + index as u64 * size,
                bits: None,
                static_storage: *static_storage,
            }),
            Self::Members(slots) => slots.get(index).copied(),
        }
    }
}

impl<'a> Parser<'a> {
    /// The initializer after `=` for an object of type `ty`. Returns the
    /// items and the type, completed if it was an array of unknown length.
    pub(crate) fn initializer(
        &mut self,
        ty: &Ty<'a>,
        sugar: Sugar<'a>,
        static_storage: bool,
    ) -> R<(Init<'a>, Ty<'a>)> {
        let mut items = Vec::new();
        let slot = Slot {
            ty: *ty.unatomic(),
            sugar,
            offset: 0,
            bits: None,
            static_storage,
        };
        let count = self.init_braced_or_expr(&slot, &mut items)?;
        let ty = match ty {
            Ty::Array(ArrayTy {
                elem, len: None, ..
            }) => {
                self.checked_array_size(elem, count, self.loc())?;
                self.array_type(*elem, Some(count))
            }
            _ => *ty,
        };
        Ok((
            Init {
                items: self.slice(&items),
            },
            ty,
        ))
    }

    /// GNU constant compound-literal copies in static storage, including
    /// block-scope static objects. Scalar leaves still undergo data constant
    /// checks; addresses of automatic compound literals are never promoted.
    pub(crate) fn static_initializer(&mut self, init: Init<'a>) -> Init<'a> {
        fn append<'a>(parser: &Parser<'a>, init: Init<'a>, base: u64, out: &mut Vec<InitItem<'a>>) {
            for item in init.items {
                match *item {
                    InitItem::Expr {
                        offset,
                        expr,
                        bits: None,
                    } if (expr.ty.is_struct() || expr.ty.is_scalar())
                        && !expr.sugar.is_volatile(&parser.typedefs) =>
                    {
                        match expr.kind {
                            ExprKind::UnionCast(value, bits) => {
                                if let ExprKind::Global(g) = value.kind
                                    && parser.globals[g].compound_literal
                                    && value.ty.is_struct()
                                    && !value.sugar.is_volatile(&parser.typedefs)
                                    && let Some(init) = parser.globals[g].init
                                {
                                    append(parser, init, base + offset, out);
                                    continue;
                                }
                                let nested = Init {
                                    items: parser.slice(&[InitItem::Expr {
                                        offset: 0,
                                        expr: value,
                                        bits,
                                    }]),
                                };
                                append(parser, nested, base + offset, out);
                            }
                            ExprKind::CompoundLit(_, nested) => {
                                append(parser, *nested, base + offset, out)
                            }
                            _ => out.push(InitItem::Expr {
                                offset: base + offset,
                                expr,
                                bits: None,
                            }),
                        }
                    }
                    InitItem::Expr { offset, expr, bits } => out.push(InitItem::Expr {
                        offset: base + offset,
                        expr,
                        bits,
                    }),
                    InitItem::Bytes { offset, bytes } => out.push(InitItem::Bytes {
                        offset: base + offset,
                        bytes,
                    }),
                }
            }
        }
        let mut items = Vec::new();
        append(self, init, 0, &mut items);
        Init {
            items: self.slice(&items),
        }
    }

    /// One initializer for `slot`: a braced list, a string for a character
    /// array, or an expression. Returns how many array elements it gave.
    fn init_braced_or_expr(&mut self, slot: &Slot<'a>, items: &mut Vec<InitItem<'a>>) -> R<u64> {
        if let Some(n) = self.init_string(slot, items)? {
            return Ok(n);
        }
        if self.eat("{") {
            if let Some(n) = self.init_string(slot, items)? {
                self.eat(",");
                self.expect("}")?;
                return Ok(n);
            }
            return self.nested(crate::parse::BRACKET, |p| p.init_list(slot, items));
        }
        if let Some(expr) = self.lone_int_initializer(slot.ty) {
            items.push(InitItem::Expr {
                offset: slot.offset,
                expr: self.node(expr),
                bits: slot.bits,
            });
            return Ok(1);
        }
        let e = self.assign()?;
        // Brace elision applies only inside a braced list.
        if matches!(slot.ty, Ty::Array(..)) {
            return Err(array_initializer_error(e.loc));
        }
        self.init_with(slot, e, items)?;
        Ok(1)
    }

    /// A string literal initializing a character array, if that is what
    /// comes next. Returns the number of characters with the terminator.
    fn init_string(&mut self, slot: &Slot<'a>, items: &mut Vec<InitItem<'a>>) -> R<Option<u64>> {
        let Ty::Array(&ArrayTy { elem, len, .. }) = slot.ty else {
            return Ok(None);
        };
        let elem_size = match elem {
            Ty::Int(k) if matches!(k.size_with_layout(self.c_layout), 1 | 2 | 4) => {
                k.size_with_layout(self.c_layout) as usize
            }
            _ => return Ok(None),
        };
        if !matches!(self.peek(), Tok::Str { .. }) {
            return Ok(None);
        }
        let e = self.assign()?;
        let ExprKind::Str(i) = e.kind else {
            return Err(Error::new(e.loc, "expected a string literal"));
        };
        let mut bytes = self.strings[i].bytes;
        let unit = usize::from(self.strings[i].unit);
        if unit != elem_size {
            return Err(Error::new(e.loc, "string literal of the wrong width"));
        }
        // Character arrays accept narrow string literals (`_Bool` is not a
        // character type). Equal storage width does not make long32 a wchar_t
        // alias on non-native layouts, while preserving permissive native LP64
        // signedness for wide strings.
        let compatible = if unit == 1 {
            matches!(
                elem,
                Ty::Int(IntKind::Char | IntKind::SChar | IntKind::UChar | IntKind::UPlainChar)
            )
        } else {
            self.c_layout == CDataLayout::NATIVE_LP64
                || matches!(e.ty, Ty::Array(a) if a.elem == elem)
        };
        if !compatible {
            return Err(Error::new(e.loc, "incompatible string element type"));
        }
        let count = (bytes.len() / unit) as u64;
        if let Some(n) = len {
            bytes = &bytes[..bytes.len().min((n * elem_size as u64) as usize)];
        }
        items.push(InitItem::Bytes {
            offset: slot.offset,
            bytes,
        });
        Ok(Some(count))
    }

    /// An expression initializing `slot`: the whole of it if it is a
    /// scalar or the expression has its struct type, else its first scalar
    /// with the rest taken from the enclosing list.
    fn init_with(&mut self, slot: &Slot<'a>, e: Expr<'a>, items: &mut Vec<InitItem<'a>>) -> R<()> {
        if slot.ty.is_scalar() || ((slot.ty.is_struct() || slot.ty.is_vector()) && e.ty == slot.ty)
        {
            // GNU permits a static aggregate to copy a constant compound
            // literal. Flatten its initializer, retaining scalar constant and
            // binding checks in data lowering rather than folding a read.
            if self.fs.is_none()
                && e.ty == slot.ty
                && !e.sugar.is_volatile(&self.typedefs)
                && let ExprKind::Global(g) = e.kind
                && self.globals[g].compound_literal
                && let Some(init) = &self.globals[g].init
            {
                for item in init.items {
                    items.push(match *item {
                        InitItem::Expr { offset, expr, bits } => InitItem::Expr {
                            offset: slot.offset + offset,
                            expr,
                            bits: bits.or(slot.bits),
                        },
                        InitItem::Bytes { offset, bytes } => InitItem::Bytes {
                            offset: slot.offset + offset,
                            bytes,
                        },
                    });
                }
                return Ok(());
            }
            self.check_enum_conversion(e, self.enum_identity(slot.sugar));
            let expr = self.convert_for_assign(e, &slot.ty)?;
            items.push(InitItem::Expr {
                offset: slot.offset,
                expr: self.node(expr),
                bits: slot.bits,
            });
            return Ok(());
        }
        if !matches!(slot.ty, Ty::Array(..) | Ty::Struct(_)) {
            return Err(Error::new(e.loc, "cannot initialize this type"));
        }
        self.init_elided(slot, Some(e), items)
    }

    /// The sub-objects of an aggregate, in initialization order.
    fn sub_slots(&self, slot: &Slot<'a>) -> SubSlots<'a> {
        match slot.ty {
            Ty::Array(&ArrayTy {
                elem, len: Some(n), ..
            }) => SubSlots::Array {
                elem: *elem.unatomic(),
                sugar: slot.sugar.array_element(&self.typedefs, self.arena),
                offset: slot.offset,
                size: self.size_of(&elem),
                len: n,
                static_storage: slot.static_storage,
            },
            Ty::Vector(elem, shape) => SubSlots::Members(
                (0..shape.lanes())
                    .map(|i| Slot {
                        ty: *elem,
                        sugar: Sugar::Plain,
                        offset: slot.offset + u64::from(i) * self.size_of(elem),
                        bits: None,
                        static_storage: slot.static_storage,
                    })
                    .collect(),
            ),
            Ty::Struct(id) => {
                let def = &self.structs[id];
                let named = def
                    .members
                    .iter()
                    .filter(|m| m.takes_initializer())
                    .map(|m| Slot {
                        ty: *m.ty.unatomic(),
                        sugar: m.sugar,
                        offset: slot.offset + m.offset,
                        bits: m.bits,
                        static_storage: slot.static_storage,
                    });
                SubSlots::Members(if def.is_union {
                    named.take(1).collect()
                } else {
                    named.collect()
                })
            }
            _ => SubSlots::Members(Vec::new()),
        }
    }

    /// An aggregate without braces, filled from the enclosing list, `first`
    /// already parsed.
    fn init_elided(
        &mut self,
        slot: &Slot<'a>,
        first: Option<Expr<'a>>,
        items: &mut Vec<InitItem<'a>>,
    ) -> R<()> {
        self.check_positional_init(slot, first.map_or_else(|| self.loc(), |e| e.loc))?;
        let mut first = first;
        let subs = self.sub_slots(slot);
        let mut i = 0;
        while let Some(sub) = subs.get(i) {
            if i > 0 {
                // Continue only with another undesignated item of this list.
                let more = self.is(",")
                    && !matches!(
                        self.peek_at(1),
                        Tok::Punct("}") | Tok::Punct(".") | Tok::Punct("[")
                    );
                if !more {
                    break;
                }
                self.advance();
            }
            self.init_item(&sub, first.take(), items)?;
            i += 1;
        }
        match first {
            Some(e) if matches!(slot.ty, Ty::Array(..)) => Err(array_initializer_error(e.loc)),
            _ => Ok(()),
        }
    }

    fn check_positional_init(&self, slot: &Slot<'a>, loc: Loc) -> R<()> {
        if let Ty::Struct(id) = slot.ty
            && self.structs[id].designated_init
        {
            return Err(Error::new(
                loc,
                "struct requires field designators [-Wdesignated-init]",
            ));
        }
        Ok(())
    }

    /// An undesignated item of a list for `slot`.
    fn init_item(
        &mut self,
        slot: &Slot<'a>,
        pre: Option<Expr<'a>>,
        items: &mut Vec<InitItem<'a>>,
    ) -> R<()> {
        if let Some(e) = pre {
            return self.init_with(slot, e, items);
        }
        if self.is("{") || slot.ty.is_scalar() {
            self.init_braced_or_expr(slot, items)?;
            return Ok(());
        }
        if self.init_string(slot, items)?.is_some() {
            return Ok(());
        }
        let e = self.assign()?;
        self.init_with(slot, e, items)
    }

    /// A braced list for `slot`, after the `{`. Returns the number of
    /// array elements initialized.
    fn init_list(&mut self, slot: &Slot<'a>, items: &mut Vec<InitItem<'a>>) -> R<u64> {
        if slot.ty.is_scalar() {
            if !self.eat("}") {
                if let Ty::Complex(&part) = slot.ty
                    && !self.is("{")
                {
                    self.init_complex(slot, part, items)?;
                } else {
                    self.init_braced_or_expr(slot, items)?;
                }
                self.eat(",");
                self.expect("}")?;
            }
            return Ok(1);
        }
        let unbounded = match slot.ty {
            Ty::Array(ArrayTy {
                elem, len: None, ..
            }) => Some((*elem, slot.sugar.array_element(&self.typedefs, self.arena))),
            _ => None,
        };
        let subs = self.sub_slots(slot);
        // Static integer literals only need their final bytes. Automatic
        // objects keep their individual stores.
        let pack = if slot.static_storage
            && let Ty::Array(a) = slot.ty
            && let Ty::Int(kind) = a.elem
        {
            let width = kind.size_with_layout(self.c_layout) as usize;
            (width <= 8).then_some((width, kind == IntKind::Bool))
        } else {
            None
        };
        let mut bytes = Vec::new();
        let mut start = 0;
        let mut next = 0usize;
        let mut count = 0u64;
        while !self.eat("}") {
            let loc = self.loc();
            // GNU's `[first ... last] =` initializes each of a range.
            let mut range = (1, 0);
            let designated = self.is("[") || self.is(".");
            let sub = if designated {
                let (index, sub, n) = self.designation(slot)?;
                next = index + n - 1;
                range = (n, self.size_of(&sub.ty));
                sub
            } else if let Some((elem, sugar)) = unbounded {
                self.checked_array_size(&elem, next as u64 + 1, loc)?;
                Slot {
                    ty: *elem.unatomic(),
                    sugar,
                    offset: slot
                        .offset
                        .checked_add(next as u64 * self.size_of(&elem))
                        .ok_or_else(|| Error::new(loc, "initializer size overflow"))?,
                    bits: None,
                    static_storage: slot.static_storage,
                }
            } else {
                self.check_positional_init(slot, loc)?;
                match subs.get(next) {
                    Some(s) => s,
                    None => return Err(Error::new(loc, "too many initializers")),
                }
            };
            let literal = if let Some((width, boolean)) = pack
                && !designated
                && let Tok::Int { value, .. } = self.peek()
                && self.next_is_initializer_delimiter()
            {
                self.advance();
                // The literal's type holds its value. Keel's conversion to a
                // non-boolean integer keeps the low bits of that value.
                let value = if boolean {
                    u64::from(value != 0)
                } else {
                    value
                };
                Some((value, width))
            } else {
                None
            };
            if literal.is_none() && !bytes.is_empty() {
                items.push(InitItem::Bytes {
                    offset: start,
                    bytes: self.slice(&bytes),
                });
                bytes.clear();
            }
            let first = items.len();
            if let Some((value, width)) = literal {
                if bytes.is_empty() {
                    start = sub.offset;
                }
                bytes.extend_from_slice(&value.to_le_bytes()[..width]);
            } else if self.is("[") || self.is(".") {
                // `.a.b = ` or `[1].x =`: designators into the sub-object.
                self.designated_rest(&sub, items)?;
            } else {
                self.eat("=");
                self.init_item(&sub, None, items)?;
            }
            let (n, stride) = range;
            // Only a range with extra elements needs a replication snapshot.
            if n > 1 {
                let one: Vec<InitItem<'a>> = items[first..].to_vec();
                for k in 1..n as u64 {
                    items.extend(one.iter().cloned().map(|mut item| {
                        match &mut item {
                            InitItem::Expr { offset, .. } | InitItem::Bytes { offset, .. } => {
                                *offset += k * stride
                            }
                        }
                        item
                    }));
                }
            }
            next += 1;
            count = count.max(next as u64);
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
            self.release_tokens();
        }
        if !bytes.is_empty() {
            items.push(InitItem::Bytes {
                offset: start,
                bytes: self.slice(&bytes),
            });
        }
        Ok(count)
    }

    /// A braced initializer of a complex value, after the `{`: one value, or
    /// Clang's real and imaginary parts, which `CMPLX` in Apple's
    /// `<complex.h>` uses.
    fn init_complex(
        &mut self,
        slot: &Slot<'a>,
        part: Ty<'a>,
        items: &mut Vec<InitItem<'a>>,
    ) -> R<()> {
        let mut value = self.assign()?;
        if self.is(",") && !matches!(self.peek_at(1), Tok::Punct("}")) {
            self.advance();
            let real = self.convert_for_assign(value, &part)?;
            let imaginary = self.assign()?;
            let imaginary = self.convert_for_assign(imaginary, &part)?;
            value = mk(
                ExprKind::Builtin(Builtin::Complex, self.slice(&[real, imaginary])),
                slot.ty,
                real.loc,
            );
        }
        self.init_with(slot, value, items)
    }

    /// The first designator of an item: which sub-object of `slot`, its
    /// index in initialization order, and how many elements from it a
    /// range designator (`[2 ... 5]`) covers.
    fn designation(&mut self, slot: &Slot<'a>) -> R<(usize, Slot<'a>, usize)> {
        let loc = self.loc();
        if self.eat("[") {
            // A value outside i64 is out of range for any array.
            let i = self.const_int()?.to_i64().unwrap_or(-1);
            let last = if self.eat("...") {
                self.const_int()?.to_i64().unwrap_or(-1)
            } else {
                i
            };
            self.expect("]")?;
            let Ty::Array(&ArrayTy { elem, len, .. }) = slot.ty else {
                return Err(Error::new(loc, "`[]` designator for a non-array"));
            };
            if i < 0 || last < i || len.is_some_and(|n| last as u64 >= n) {
                return Err(Error::new(loc, "array designator out of range"));
            }
            self.checked_array_size(&elem, last as u64 + 1, loc)?;
            let sub = Slot {
                ty: *elem.unatomic(),
                sugar: slot.sugar.array_element(&self.typedefs, self.arena),
                offset: slot
                    .offset
                    .checked_add(i as u64 * self.size_of(&elem))
                    .ok_or_else(|| Error::new(loc, "initializer size overflow"))?,
                bits: None,
                static_storage: slot.static_storage,
            };
            return Ok((i as usize, sub, (last as u64 - i as u64 + 1) as usize));
        }
        self.expect(".")?;
        let name = self.ident()?;
        let Ty::Struct(id) = slot.ty else {
            return Err(Error::new(loc, "`.` designator for a non-struct"));
        };
        // A member of an anonymous member counts as that one's position.
        let Some(found) = self.structs[id].find(name, &self.structs, &self.typedefs, self.arena)
        else {
            return Err(Error::new(loc, format!("no member `{name}`")));
        };
        let sub = Slot {
            ty: *found.member.ty.unatomic(),
            sugar: found.member.sugar,
            offset: slot.offset + found.offset,
            bits: found.member.bits,
            static_storage: slot.static_storage,
        };
        Ok((found.position, sub, 1))
    }

    /// Further designators, then `=` and the initializer.
    fn designated_rest(&mut self, slot: &Slot<'a>, items: &mut Vec<InitItem<'a>>) -> R<()> {
        if self.is("[") || self.is(".") {
            let loc = self.loc();
            let (_, sub, n) = self.designation(slot)?;
            if n > 1 {
                return Err(Error::new(loc, "a range designator must come first"));
            }
            return self.designated_rest(&sub, items);
        }
        self.expect("=")?;
        self.init_item(slot, None, items)
    }
}

fn array_initializer_error(loc: Loc) -> Error {
    Error::new(
        loc,
        "array initializer must be an initializer list or string literal",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strings::Strings;

    #[test]
    fn block_static_literals_pack_but_automatic_literals_keep_stores() {
        let source = "
            int get(unsigned i) {
                static const unsigned char stored[] = {1, 258, 3, [1] = 11, 12, 2 + 5, 200};
                const unsigned char automatic[] = {1, 2, 3};
                return stored[i] + automatic[i];
            }
        ";
        let arena = bumpalo::Bump::new();
        let mut p = Parser::new(
            source,
            "initializers.c",
            crate::Options::default().target,
            Strings::new(&arena),
        );
        p.translation_unit().unwrap();

        let stored = p.globals.iter().find(|g| g.symbol == "get.stored").unwrap();
        assert!(matches!(stored.ty, Ty::Array(a) if a.len == Some(5)));
        assert!(matches!(
            stored.init.unwrap().items,
            [
                InitItem::Bytes {
                    offset: 0,
                    bytes: [1, 2, 3]
                },
                InitItem::Expr { offset: 1, .. },
                InitItem::Bytes {
                    offset: 2,
                    bytes: [12]
                },
                InitItem::Expr { offset: 3, .. },
                InitItem::Bytes {
                    offset: 4,
                    bytes: [200]
                },
            ]
        ));

        let Stmt::Init(_, init, _) = p.funcs[0].body[0] else {
            panic!("expected an automatic initializer");
        };
        assert!(matches!(
            init.items,
            [
                InitItem::Expr { offset: 0, .. },
                InitItem::Expr { offset: 1, .. },
                InitItem::Expr { offset: 2, .. },
            ]
        ));
    }
}
