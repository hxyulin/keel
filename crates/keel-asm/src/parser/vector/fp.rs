use super::super::float::{self, Form};
use super::{Shape, count, finish};
use crate::FieldId;

pub(super) fn instruction(op: &str, form: Form, a: &[&str]) -> Result<Option<u32>, String> {
    if !a
        .first()
        .is_some_and(|s| *s != "sp" && s.starts_with(['v', 's', 'd']))
    {
        return Ok(None);
    }
    let high = op.ends_with('2');
    let root = if high { &op[..op.len() - 1] } else { op };
    if matches!(root, "fcvtn" | "fcvtl" | "fcvtxn") {
        count(a, 2, 2)?;
        let d = Shape::parse(a[0])?;
        let n = Shape::parse(a[1])?;
        if d.scalar || n.scalar {
            if root != "fcvtxn" || high || !d.scalar || !n.scalar || d.size != 2 || n.size != 3 {
                return Err("invalid scalar precision conversion".into());
            }
        } else if root == "fcvtl" {
            if d.q != 1
                || n.q != u32::from(high)
                || d.size != n.size + 1
                || !matches!(n.size, 1 | 2)
            {
                return Err("invalid widening FP arrangements".into());
            }
        } else if n.q != 1
            || d.q != u32::from(high)
            || n.size != d.size + 1
            || !matches!(d.size, 1 | 2)
            || root == "fcvtxn" && d.size != 2
        {
            return Err("invalid narrowing FP arrangements".into());
        }
        let class = if d.scalar {
            "asisdmisc_N"
        } else if root == "fcvtl" {
            "asimdmisc_L"
        } else {
            "asimdmisc_N"
        };
        return finish(
            &format!("{}_{class}", root.to_ascii_uppercase()),
            &[
                (FieldId::Rd, d.number),
                (FieldId::Rn, n.number),
                (FieldId::Q, u32::from(high)),
                (
                    FieldId::sz,
                    if root == "fcvtl" {
                        n.size - 1
                    } else {
                        d.size - 1
                    },
                ),
            ],
        )
        .map(Some);
    }
    if high {
        return Ok(None);
    }
    if op == "fmov" && a[0].starts_with('v') {
        count(a, 2, 2)?;
        let d = Shape::parse(a[0])?;
        d.valid_vector()?;
        if d.size < 2 {
            return Err("vector FP immediate requires S/D".into());
        }
        let imm = super::super::float::float_immediate(super::super::float::immediate(a[1])?)?;
        let mut fields = super::immediate_fields(imm);
        fields.extend_from_slice(&[(FieldId::Rd, d.number), (FieldId::Q, d.q)]);
        return finish(
            if d.size == 2 {
                "FMOV_asimdimm_S_s"
            } else {
                "FMOV_asimdimm_D2_d"
            },
            &fields,
        )
        .map(Some);
    }
    let unary = form.unary();
    let ternary = matches!(
        form,
        Form::ScalarBinary | Form::Accumulate | Form::Binary | Form::ZeroCompare | Form::Pairwise
    ) && op != "fnmul";
    if !unary && !ternary || a.get(2).is_some_and(|s| s.contains('[')) {
        return Ok(None);
    }
    let d = Shape::parse(a[0])?;
    if d.scalar {
        if matches!(
            form,
            Form::ScalarUnary | Form::ScalarBinary | Form::Accumulate | Form::Pairwise
        ) {
            return Ok(None);
        }
        if form == Form::FromInteger && a.get(1).is_some_and(|s| s.starts_with(['w', 'x'])) {
            return Ok(None);
        }
        if form == Form::UnsignedEstimate {
            return Err("integer reciprocal estimate requires vectors".into());
        }
    } else {
        d.valid_vector()?;
    }
    if d.size < 2 || form == Form::UnsignedEstimate && d.size != 2 || op == "frecpx" && !d.scalar {
        return Err("invalid FP element size or register class".into());
    }
    let arity = if unary { 2 } else { 3 };
    count(a, arity, arity)?;
    let mut n = d.matching(a[1])?;
    let zero = !unary && a[2].starts_with('#');
    if zero && (form != Form::ZeroCompare || float::immediate(a[2])?.to_bits() != 0) {
        return Err("FP SIMD comparison immediate must be #0.0".into());
    }
    let mut m = if !unary && !zero {
        let m = d.matching(a[2])?;
        Some(m)
    } else {
        None
    };
    let actual = order_comparison(op, &mut n, &mut m);
    let mut fields = vec![
        (FieldId::Rd, d.number),
        (FieldId::Rn, n.number),
        (FieldId::Q, d.q),
        (FieldId::sz, d.size - 2),
    ];
    if let Some(m) = m {
        fields.push((FieldId::Rm, m.number));
    }
    finish(&simd_form(actual, d, unary, zero), &fields).map(Some)
}

pub(super) fn order_comparison<'a>(
    op: &'a str,
    first: &mut Shape,
    second: &mut Option<Shape>,
) -> &'a str {
    if let Some(second) = second {
        let alias = match op {
            "fcmlt" => "fcmgt",
            "fcmle" => "fcmge",
            _ => return op,
        };
        std::mem::swap(first, second);
        alias
    } else {
        op
    }
}

pub(super) fn simd_form(op: &str, dest: Shape, unary: bool, zero: bool) -> String {
    let class = match (dest.scalar, unary || zero) {
        (true, true) => "asisdmisc",
        (true, false) => "asisdsame",
        (false, true) => "asimdmisc",
        (false, false) => "asimdsame",
    };
    let extension = if dest.size == 1 { "fp16" } else { "" };
    let tag = if zero {
        "FZ"
    } else if unary {
        "R"
    } else {
        "only"
    };
    format!("{}_{class}{extension}_{tag}", op.to_ascii_uppercase())
}

pub(super) fn reduction(op: &str, form: Form, a: &[&str]) -> Result<Option<u32>, String> {
    let full = form == Form::Reduction
        || matches!(
            op,
            "addv" | "saddlv" | "uaddlv" | "smaxv" | "sminv" | "umaxv" | "uminv"
        );
    let pair = (op == "addp" || form == Form::Pairwise)
        && a.first()
            .is_some_and(|s| s.starts_with(['b', 'h', 's', 'd']));
    if !full && !pair {
        return Ok(None);
    }
    count(a, 2, 2)?;
    let d = Shape::parse(a[0])?;
    let n = Shape::parse(a[1])?;
    if !d.scalar || n.scalar {
        return Err("SIMD reduction requires scalar destination and vector source".into());
    }
    let fp = op.starts_with('f');
    let long = matches!(op, "saddlv" | "uaddlv");
    if fp {
        if pair {
            if !matches!(n.size, 2 | 3) || n.lanes() != 2 || d.size != n.size {
                return Err("FP pair reduction requires two S/D lanes".into());
            }
        } else if n.size != 2 || n.q != 1 || d.size != 2 {
            return Err("FP reduction requires S destination and 4S source".into());
        }
    } else if pair {
        if d.size != 3 || n.size != 3 || n.q != 1 {
            return Err("scalar addp requires D and 2D".into());
        }
    } else if n.size > 2 || n.size == 2 && n.q == 0 || d.size != n.size + u32::from(long) {
        return Err("invalid integer reduction arrangements".into());
    }
    let class = if pair {
        if fp {
            "asisdpair_only_SD"
        } else {
            "asisdpair_only"
        }
    } else if fp {
        "asimdall_only_SD"
    } else {
        "asimdall_only"
    };
    finish(
        &format!("{}_{class}", op.to_ascii_uppercase()),
        &[
            (FieldId::Rd, d.number),
            (FieldId::Rn, n.number),
            (FieldId::Q, n.q),
            (FieldId::size, n.size),
            (FieldId::sz, n.size.saturating_sub(2)),
        ],
    )
    .map(Some)
}
