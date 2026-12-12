use crate::{Input, Result, read::Object};
use std::borrow::Cow;

/// Parsed metadata for one ordinary arm64 Darwin Mach-O object.
///
/// The value borrows the original bytes. Keep them immutable until this value
/// is dropped. Preparation keeps decoded symbols and section descriptors.
/// Section data and packed relocation records stay in the original bytes.
#[derive(Debug)]
pub struct PreparedObject<'a>(Object<'a>);

impl<'a> PreparedObject<'a> {
    /// Parse one thin arm64 Mach-O object for use with [`crate::link_signed_prepared`].
    ///
    /// # Errors
    ///
    /// Rejects archives and malformed object metadata. Link-dependent checks,
    /// including symbol and relocation resolution, still run at link time.
    pub fn parse(input: Input<'a>) -> Result<Self> {
        Object::parse_packed(input.name, input.bytes, true).map(Self)
    }

    pub(crate) fn for_link(&self, retain_debug: bool, dead_strip: bool) -> Object<'_> {
        let object = &self.0;
        let mut link = Object {
            name: object.name.clone(),
            sections: object.sections.clone(),
            symbols: Cow::Borrowed(&object.symbols),
            unwind: Vec::new(),
            minimum: object.minimum,
            debug_bytes: object.debug_bytes.filter(|_| retain_debug),
            subsections: object.subsections,
        };
        if dead_strip {
            link.decode_relocations();
        } else {
            // Use the same overlap checker as fresh file links.
            for section in &mut link.sections {
                section.descending_relocations = false;
            }
        }
        link
    }
}

/// A positional input to [`crate::link_signed_prepared`].
#[derive(Clone, Copy, Debug)]
pub enum MachOInput<'a> {
    /// Ordinary Mach-O object or archive bytes to read for this link.
    Bytes(Input<'a>),
    /// A caller-owned object with reusable metadata.
    Prepared(&'a PreparedObject<'a>),
}

impl<'a> MachOInput<'a> {
    pub(crate) fn archive(self) -> Option<Input<'a>> {
        match self {
            Self::Bytes(input) if input.bytes.starts_with(b"!<arch>\n") => Some(input),
            _ => None,
        }
    }
}
