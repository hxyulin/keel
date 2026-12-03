//! C types as debug types, for `-g`: a [`Ty`] with its [`Sugar`], which
//! adds the typedef names, enums and qualifiers.

use crate::types::*;
use crate::unit::Unit;
use keel_ir::fxhash::FxHashMap as HashMap;
use keel_ir::{DebugMember, DebugType, DebugTypeData, Encoding, EntityRef, MemberLocation, Module};

/// Adds C types to a module's debug type table, each once.
#[derive(Default)]
pub struct DebugTypes {
    bases: HashMap<&'static str, DebugType>,
    pointers: HashMap<Option<DebugType>, DebugType>,
    arrays: HashMap<(DebugType, Option<u64>), DebugType>,
    structs: HashMap<usize, DebugType>,
    typedefs: HashMap<usize, DebugType>,
    enums: HashMap<usize, DebugType>,
    /// By the type qualified and whether `volatile`.
    qualified: HashMap<(Option<DebugType>, bool), DebugType>,
    /// By the return type, the parameters and whether there can be more.
    functions: HashMap<(Option<DebugType>, Vec<DebugType>, bool), DebugType>,
}

fn push(module: &mut Module, data: DebugTypeData) -> DebugType {
    module.debug_types.push(data);
    DebugType::new(module.debug_types.len() - 1)
}

impl DebugTypes {
    /// The debug type of `ty` with `sugar`, `None` for `void`.
    pub fn get(
        &mut self,
        module: &mut Module,
        p: &Unit<'_>,
        ty: &Ty,
        sugar: &Sugar,
    ) -> Option<DebugType> {
        // DWARF 4 has no atomic types.
        let ty = ty.unatomic();
        match (sugar, ty) {
            (Sugar::Restrict(inner), _) => self.get(module, p, ty, inner),
            (Sugar::Typedef(i), _) => {
                if let Some(&dt) = self.typedefs.get(i) {
                    return Some(dt);
                }
                let def = &p.typedefs[*i];
                let target = self.get(module, p, &def.ty, &def.sugar);
                let dt = push(
                    module,
                    DebugTypeData::Typedef {
                        name: def.name.to_owned(),
                        ty: target,
                    },
                );
                self.typedefs.insert(*i, dt);
                Some(dt)
            }
            (Sugar::Enum(i), Ty::Int(_)) => {
                if let Some(&dt) = self.enums.get(i) {
                    return Some(dt);
                }
                let def = &p.enums[*i];
                let base = self.get(module, p, &def.ty, &Sugar::Plain)?;
                let dt = push(
                    module,
                    DebugTypeData::Enum {
                        name: def.tag.map(str::to_owned),
                        ty: base,
                        values: def.values.iter().map(|&(n, v)| (n.to_owned(), v)).collect(),
                    },
                );
                self.enums.insert(*i, dt);
                Some(dt)
            }
            (Sugar::Const(inner) | Sugar::Volatile(inner), _) => {
                let volatile = matches!(sugar, Sugar::Volatile(_));
                let inner = self.get(module, p, ty, inner);
                Some(*self.qualified.entry((inner, volatile)).or_insert_with(|| {
                    let data = if volatile {
                        DebugTypeData::Volatile(inner)
                    } else {
                        DebugTypeData::Const(inner)
                    };
                    push(module, data)
                }))
            }
            (Sugar::Ptr(inner), Ty::Ptr(pointee)) => {
                let pointee = self.get(module, p, pointee, inner);
                Some(self.pointer(module, pointee))
            }
            (Sugar::Array(inner), Ty::Array(a)) => {
                let elem = self.get(module, p, &a.elem, inner)?;
                Some(self.array(module, elem, a.len))
            }
            (Sugar::Func(ret), Ty::Func(f)) => Some(self.function(module, p, f, ret)),
            _ => self.plain(module, p, ty),
        }
    }

    fn pointer(&mut self, module: &mut Module, pointee: Option<DebugType>) -> DebugType {
        *self
            .pointers
            .entry(pointee)
            .or_insert_with(|| push(module, DebugTypeData::Pointer(pointee)))
    }

    fn array(&mut self, module: &mut Module, elem: DebugType, count: Option<u64>) -> DebugType {
        *self
            .arrays
            .entry((elem, count))
            .or_insert_with(|| push(module, DebugTypeData::Array { elem, count }))
    }

    fn function(
        &mut self,
        module: &mut Module,
        p: &Unit<'_>,
        ty: &FuncTy,
        ret: &Sugar,
    ) -> DebugType {
        let ret = self.get(module, p, &ty.ret, ret);
        let params: Vec<_> = ty
            .params
            .iter()
            .filter_map(|param| self.plain(module, p, param))
            .collect();
        let variadic = ty.variadic || !ty.has_prototype();
        *self
            .functions
            .entry((ret, params, variadic))
            .or_insert_with_key(|(_, params, _)| {
                push(
                    module,
                    DebugTypeData::Function {
                        ret,
                        params: params.clone(),
                        variadic,
                    },
                )
            })
    }

    /// `ty` with nothing more known.
    fn plain(&mut self, module: &mut Module, p: &Unit<'_>, ty: &Ty) -> Option<DebugType> {
        Some(match ty {
            Ty::Void => return None,
            Ty::Int(_) | Ty::Float | Ty::Double | Ty::LongDouble | Ty::Half => {
                let (name, encoding, size) = base(ty);
                *self.bases.entry(name).or_insert_with(|| {
                    push(
                        module,
                        DebugTypeData::Base {
                            name: name.into(),
                            encoding,
                            size,
                        },
                    )
                })
            }
            Ty::Ptr(pointee) => {
                let pointee = self.plain(module, p, pointee);
                self.pointer(module, pointee)
            }
            Ty::Vector(elem, shape) => {
                let elem = self.plain(module, p, elem)?;
                self.array(module, elem, Some(u64::from(shape.lanes())))
            }
            Ty::Complex(elem) => {
                let elem = self.plain(module, p, elem)?;
                self.array(module, elem, Some(2))
            }
            Ty::Array(a) => {
                let elem = self.plain(module, p, &a.elem)?;
                self.array(module, elem, a.len)
            }
            Ty::Func(f) => self.function(module, p, f, &Sugar::Plain),
            Ty::Atomic(t) => return self.plain(module, p, t),
            // Extended complex declarations describe two real components,
            // never a fictitious 32-byte scalar floating encoding.
            Ty::Opaque(o) if o.name == "_Complex __float128" => {
                let elem = self.plain(module, p, &crate::types::BINARY128)?;
                self.array(module, elem, Some(2))
            }
            Ty::Opaque(o) if o.name == "_Complex long double" => {
                let elem = self.plain(
                    module,
                    p,
                    &Ty::Opaque(&crate::types::OpaqueTy {
                        name: "long double",
                        size: o.size / 2,
                        align: o.align,
                    }),
                )?;
                self.array(module, elem, Some(2))
            }
            // Shown as a float of its size.
            Ty::Opaque(o) => *self.bases.entry(o.name).or_insert_with(|| {
                push(
                    module,
                    DebugTypeData::Base {
                        name: o.name.to_string(),
                        encoding: Encoding::Float,
                        size: o.size as u32,
                    },
                )
            }),
            Ty::Struct(id) => {
                if let Some(&dt) = self.structs.get(id) {
                    return Some(dt);
                }
                let def = &p.structs[*id];
                // Enter it before its members, which may point back to it.
                let dt = push(
                    module,
                    DebugTypeData::Struct {
                        name: def.tag.map(str::to_owned),
                        union: def.is_union,
                        size: None,
                        members: Vec::new(),
                    },
                );
                self.structs.insert(*id, dt);
                if def.complete {
                    let members = def
                        .members
                        .iter()
                        .map(|m| DebugMember {
                            name: m.name.map(str::to_owned),
                            ty: self.get(module, p, &m.ty, &m.sugar).expect("a void member"),
                            location: match m.bits {
                                None => MemberLocation::Byte(m.offset),
                                Some(b) => MemberLocation::Bits {
                                    offset: 8 * m.offset + u64::from(b.shift),
                                    size: b.width,
                                },
                            },
                        })
                        .collect();
                    if let DebugTypeData::Struct {
                        size, members: m, ..
                    } = &mut module.debug_types[dt.index()]
                    {
                        *size = Some(def.size);
                        *m = members;
                    }
                }
                dt
            }
        })
    }
}

/// A base type's C name, encoding and size.
fn base(ty: &Ty) -> (&'static str, Encoding, u32) {
    use Encoding::*;
    let Ty::Int(kind) = ty else {
        return match ty {
            Ty::Float => ("float", Float, 4),
            Ty::Double => ("double", Float, 8),
            Ty::LongDouble => ("long double", Float, 8),
            _ => ("_Float16", Float, 2),
        };
    };
    let (name, encoding) = match kind {
        IntKind::Bool => ("_Bool", Bool),
        IntKind::Char => ("char", SignedChar),
        IntKind::UPlainChar => ("char", UnsignedChar),
        IntKind::SChar => ("signed char", SignedChar),
        IntKind::UChar => ("unsigned char", UnsignedChar),
        IntKind::Short => ("short", Signed),
        IntKind::UShort => ("unsigned short", Unsigned),
        IntKind::Int => ("int", Signed),
        IntKind::UInt => ("unsigned int", Unsigned),
        IntKind::Long => ("long", Signed),
        IntKind::ULong => ("unsigned long", Unsigned),
        IntKind::LLong => ("long long", Signed),
        IntKind::ULLong => ("unsigned long long", Unsigned),
        IntKind::Int128 => ("__int128", Signed),
        IntKind::UInt128 => ("unsigned __int128", Unsigned),
    };
    (name, encoding, kind.size() as u32)
}
