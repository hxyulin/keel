use super::control::condition;
use super::storage::{encode_named, lower, upper};
use super::text::Trim;
use super::{count, reg};
use crate::FieldId;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    Move,
    ScalarUnary,
    Unary,
    UnsignedEstimate,
    FromInteger,
    ToInteger,
    Precision,
    ScalarBinary,
    Accumulate,
    Binary,
    ZeroCompare,
    Pairwise,
    Reduction,
    MultiplyAdd,
    Compare,
    ConditionalCompare,
    Select,
    Other,
}

impl Form {
    pub(super) fn of(op: &str) -> Self {
        match op {
            "fmov" => Self::Move,
            "fabs" | "fneg" | "fsqrt" | "frintn" | "frintm" | "frintp" | "frintz" | "frinta"
            | "frintx" | "frinti" => Self::ScalarUnary,
            "frecpe" | "frecpx" | "frsqrte" => Self::Unary,
            "urecpe" | "ursqrte" => Self::UnsignedEstimate,
            "scvtf" | "ucvtf" => Self::FromInteger,
            "fcvtns" | "fcvtnu" | "fcvtas" | "fcvtau" | "fcvtps" | "fcvtpu" | "fcvtms"
            | "fcvtmu" | "fcvtzs" | "fcvtzu" => Self::ToInteger,
            "fcvt" => Self::Precision,
            "fadd" | "fsub" | "fmul" | "fdiv" | "fmin" | "fmax" | "fminnm" | "fmaxnm" | "fnmul" => {
                Self::ScalarBinary
            }
            "fmla" | "fmls" => Self::Accumulate,
            "fmulx" | "facgt" | "facge" | "fabd" | "frecps" | "frsqrts" => Self::Binary,
            "fcmeq" | "fcmgt" | "fcmge" | "fcmlt" | "fcmle" => Self::ZeroCompare,
            "faddp" | "fmaxp" | "fminp" | "fmaxnmp" | "fminnmp" => Self::Pairwise,
            "fmaxv" | "fminv" | "fmaxnmv" | "fminnmv" => Self::Reduction,
            "fmadd" | "fmsub" | "fnmadd" | "fnmsub" => Self::MultiplyAdd,
            "fcmp" | "fcmpe" => Self::Compare,
            "fccmp" | "fccmpe" => Self::ConditionalCompare,
            "fcsel" => Self::Select,
            _ => Self::Other,
        }
    }

    pub(super) fn unary(self) -> bool {
        matches!(
            self,
            Self::ScalarUnary
                | Self::Unary
                | Self::UnsignedEstimate
                | Self::FromInteger
                | Self::ToInteger
        )
    }

    pub(super) fn scalar(self, op: &str) -> bool {
        match self {
            Self::ScalarUnary => op != "frinti",
            Self::ScalarBinary => op != "fnmul",
            Self::Move
            | Self::FromInteger
            | Self::ToInteger
            | Self::Precision
            | Self::MultiplyAdd
            | Self::Compare
            | Self::ConditionalCompare
            | Self::Select => true,
            _ => false,
        }
    }
}

fn fp(text: &str) -> Result<(u32, &'static str), String> {
    let text = lower(text);
    let tag = match text.as_bytes().first() {
        Some(b's') => "S",
        Some(b'd') => "D",
        _ => {
            return Err(format!(
                "expected S/D floating-point register, got `{text}`"
            ));
        }
    };
    let number = text[1..]
        .parse::<u32>()
        .map_err(|_| format!("invalid FP register `{text}`"))?;
    if number > 31 {
        return Err(format!("invalid FP register `{text}`"));
    }
    Ok((number, tag))
}
fn registers(args: &[&str]) -> Result<(Vec<u32>, &'static str), String> {
    let pairs = args.iter().map(|s| fp(s)).collect::<Result<Vec<_>, _>>()?;
    let tag = pairs[0].1;
    if pairs.iter().any(|r| r.1 != tag) {
        return Err("floating-point register widths must match".into());
    }
    Ok((pairs.iter().map(|r| r.0).collect(), tag))
}
pub(super) fn immediate(text: &str) -> Result<f64, String> {
    text.trim_fast()
        .strip_prefix('#')
        .unwrap_or(text.trim_fast())
        .trim_fast()
        .parse::<f64>()
        .map_err(|_| format!("invalid floating-point immediate `{text}`"))
}

/// VFPExpandImm: sign, an expanded exponent, and four mantissa bits. All
/// representable S/D constants are exact in f64; reject approximation.
pub(super) fn float_immediate(value: f64) -> Result<u32, String> {
    for imm in 0u32..256 {
        let b = (imm >> 6) & 1;
        let exponent = ((b ^ 1) << 10) | (if b == 1 { 0xff << 2 } else { 0 }) | ((imm >> 4) & 3);
        let bits =
            (u64::from(imm >> 7) << 63) | (u64::from(exponent) << 52) | (u64::from(imm & 15) << 48);
        if f64::from_bits(bits).to_bits() == value.to_bits() {
            return Ok(imm);
        }
    }
    Err("immediate is not an encodable scalar floating-point constant".into())
}

pub(super) fn fixed_scale(text: &str, width: u32, zero_error: &str) -> Result<u32, String> {
    let bits = super::unsigned(text, i64::from(width))?;
    if bits == 0 {
        return Err(zero_error.into());
    }
    Ok(64 - bits)
}

pub(super) fn instruction(form: Form, op: &str, args: &[&str]) -> Result<u32, String> {
    match form {
        Form::Move => {
            count(args, 2, 2)?;
            if args[1].starts_with('#') {
                let (d, tag) = fp(args[0])?;
                return encode_named(
                    format_args!("FMOV_{tag}_floatimm"),
                    &[
                        (FieldId::Rd, d),
                        (FieldId::imm8, float_immediate(immediate(args[1])?)?),
                    ],
                );
            }
            match (fp(args[0]), fp(args[1])) {
                (Ok(d), Ok(n)) => {
                    if d.1 != n.1 {
                        return Err("fmov FP register widths must match".into());
                    }
                    encode_named(
                        format_args!("FMOV_{}_floatdp1", d.1),
                        &[(FieldId::Rd, d.0), (FieldId::Rn, n.0)],
                    )
                }
                (Ok(d), Err(_)) => {
                    let n = reg(args[1], false, true)?;
                    if n.bits != if d.1 == "S" { 32 } else { 64 } {
                        return Err("fmov requires S/W or D/X register pairs".into());
                    }
                    encode_named(
                        format_args!("FMOV_{}{}_float2int", d.1, n.bits),
                        &[(FieldId::Rd, d.0), (FieldId::Rn, n.number)],
                    )
                }
                (Err(_), Ok(n)) => {
                    let d = reg(args[0], false, true)?;
                    if d.bits != if n.1 == "S" { 32 } else { 64 } {
                        return Err("fmov requires S/W or D/X register pairs".into());
                    }
                    encode_named(
                        format_args!("FMOV_{}{}_float2int", d.bits, n.1),
                        &[(FieldId::Rd, d.number), (FieldId::Rn, n.0)],
                    )
                }
                _ => Err("fmov requires a floating-point register".into()),
            }
        }
        Form::ScalarUnary => {
            count(args, 2, 2)?;
            let (r, tag) = registers(args)?;
            encode_named(
                format_args!("{}_{tag}_floatdp1", upper(op)),
                &[(FieldId::Rd, r[0]), (FieldId::Rn, r[1])],
            )
        }
        Form::ScalarBinary | Form::Select => {
            let arity = if form == Form::Select { 4 } else { 3 };
            count(args, arity, arity)?;
            let (r, tag) = registers(&args[..3])?;
            let mut fields = vec![
                (FieldId::Rd, r[0]),
                (FieldId::Rn, r[1]),
                (FieldId::Rm, r[2]),
            ];
            let form = if form == Form::Select {
                fields.push((FieldId::cond, condition(args[3])?));
                "floatsel"
            } else {
                "floatdp2"
            };
            encode_named(format_args!("{}_{tag}_{form}", upper(op)), &fields)
        }
        Form::MultiplyAdd => {
            count(args, 4, 4)?;
            let (r, tag) = registers(args)?;
            encode_named(
                format_args!("{}_{tag}_floatdp3", upper(op)),
                &[
                    (FieldId::Rd, r[0]),
                    (FieldId::Rn, r[1]),
                    (FieldId::Rm, r[2]),
                    (FieldId::Ra, r[3]),
                ],
            )
        }
        Form::Compare => {
            count(args, 2, 2)?;
            let (n, tag) = fp(args[0])?;
            let mut fields = vec![(FieldId::Rn, n)];
            let zero = if args[1].starts_with('#') {
                if immediate(args[1])?.to_bits() != 0 {
                    return Err("floating-point comparisons only accept immediate #0.0".into());
                }
                "Z"
            } else {
                let m = fp(args[1])?;
                if m.1 != tag {
                    return Err("FP comparison register widths must match".into());
                }
                fields.push((FieldId::Rm, m.0));
                ""
            };
            encode_named(format_args!("{}_{tag}{zero}_floatcmp", upper(op)), &fields)
        }
        Form::Precision => {
            count(args, 2, 2)?;
            let d = fp(args[0])?;
            let n = fp(args[1])?;
            if d.1 == n.1 {
                return Err("fcvt requires different FP widths".into());
            }
            encode_named(
                format_args!("FCVT_{}{}_floatdp1", d.1, n.1),
                &[(FieldId::Rd, d.0), (FieldId::Rn, n.0)],
            )
        }
        Form::ConditionalCompare => {
            count(args, 4, 4)?;
            let n = fp(args[0])?;
            let m = fp(args[1])?;
            if n.1 != m.1 {
                return Err("floating-point register widths must match".into());
            }
            encode_named(
                format_args!("{}_{}_floatccmp", upper(op), n.1),
                &[
                    (FieldId::Rn, n.0),
                    (FieldId::Rm, m.0),
                    (FieldId::nzcv, super::unsigned(args[2], 15)?),
                    (FieldId::cond, condition(args[3])?),
                ],
            )
        }
        Form::FromInteger | Form::ToInteger => {
            count(args, 2, 3)?;
            let to_int = form == Form::ToInteger;
            let (rd, rn, precision, width) = if to_int {
                let d = reg(args[0], false, true)?;
                let (n, precision) = fp(args[1])?;
                (d.number, n, precision, d.bits)
            } else {
                let (d, precision) = fp(args[0])?;
                let n = reg(args[1], false, true)?;
                (d, n.number, precision, n.bits)
            };
            let mut fields = [(FieldId::Rd, rd), (FieldId::Rn, rn), (FieldId::scale, 0)];
            let (kind, fields) = if args.len() == 3 {
                if to_int && !matches!(op, "fcvtzs" | "fcvtzu") {
                    return Err("fixed-point conversion requires round toward zero".into());
                }
                fields[2].1 = fixed_scale(args[2], width, "fixed-point scale must be positive")?;
                ("float2fix", fields.as_slice())
            } else {
                ("float2int", &fields[..2])
            };
            if to_int {
                encode_named(
                    format_args!("{}_{width}{precision}_{kind}", upper(op)),
                    fields,
                )
            } else {
                encode_named(
                    format_args!("{}_{precision}{width}_{kind}", upper(op)),
                    fields,
                )
            }
        }
        _ => Err(format!("unsupported instruction `{op}`")),
    }
}
