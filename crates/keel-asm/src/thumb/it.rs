//! IT suffix validation and condition mask encoding.

use super::{Error, condition};

#[derive(Default)]
pub(super) struct It {
    state: u16,
    line: usize,
}

impl It {
    pub(super) fn active(&self) -> bool {
        self.state != 0
    }

    pub(super) fn finish(&self) -> Result<(), Error> {
        if self.active() {
            return Err(Error::new(self.line, "unfinished IT block"));
        }
        Ok(())
    }

    pub(super) fn begin(&mut self, tail: &str, args: &str, line: usize) -> Result<u16, Error> {
        let cond = condition(&args.to_ascii_lowercase())
            .ok_or_else(|| Error::new(line, "invalid IT condition"))?;
        if tail.len() > 3 || self.active() {
            return Err(Error::new(line, "invalid IT block"));
        }
        // Arm DDI 0403E.e, IT T1. The lowest set mask bit marks the final slot.
        let mut mask = 1 << (3 - tail.len());
        for (i, part) in tail.bytes().enumerate() {
            let low = match part {
                b't' => cond & 1,
                b'e' => (cond & 1) ^ 1,
                _ => return Err(Error::new(line, "invalid IT suffix")),
            };
            mask |= low << (3 - i);
        }
        self.state = (cond << 4) | mask;
        self.line = line;
        Ok(0xbf00 | self.state)
    }

    pub(super) fn consume<'a>(
        &mut self,
        op: &'a str,
        operands: &[&str],
        line: usize,
    ) -> Result<&'a str, Error> {
        let narrow = op.ends_with(".n");
        let name = op.strip_suffix(".n").unwrap_or(op);
        let bad = || Error::new(line, "instruction condition does not match IT block");
        let (op, suffix) = name
            .split_at_checked(name.len().saturating_sub(2))
            .ok_or_else(bad)?;
        if op.contains('.') || (narrow && matches!(op, "movw" | "movt" | "bl" | "sdiv" | "udiv")) {
            return Err(Error::new(
                line,
                "invalid instruction width suffix in IT block",
            ));
        }
        if condition(suffix) != Some(self.state >> 4) {
            return Err(bad());
        }
        self.state = if self.state & 7 == 0 {
            0
        } else {
            (self.state & 0xe0) | ((self.state << 1) & 31)
        };
        if matches!(
            super::branch_kind(op),
            Some(super::BranchKind::Conditional(_))
        ) {
            return Err(bad());
        }
        if matches!(op, "b" | "bl" | "bx") && self.active() {
            return Err(Error::new(line, "a branch must end its IT block"));
        }
        // The narrow forms with implicit flag updates preserve flags inside IT.
        Ok(match (op, operands) {
            ("mov", [_, imm]) if imm.starts_with('#') => "movs",
            ("add" | "sub", [sp, _]) if sp.eq_ignore_ascii_case("sp") => op,
            ("add", [_, sp, _]) if sp.eq_ignore_ascii_case("sp") => op,
            ("add", [_, imm]) if imm.starts_with('#') => "adds",
            ("add", [_, _, _]) => "adds",
            ("sub", _) => "subs",
            ("and", _) => "ands",
            ("orr", _) => "orrs",
            ("eor", _) => "eors",
            ("mul", _) => "muls",
            ("lsl", _) => "lsls",
            ("lsr", _) => "lsrs",
            ("asr", _) => "asrs",
            (
                "movs" | "adds" | "subs" | "ands" | "orrs" | "eors" | "muls" | "lsls" | "lsrs"
                | "asrs" | "bkpt",
                _,
            ) => return Err(Error::new(line, "unsupported instruction inside IT")),
            _ => op,
        })
    }
}
