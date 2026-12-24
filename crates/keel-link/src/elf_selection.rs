//! Ordered archive selection for the native ELF linker.
use crate::Input;

/// An input or archive-selection control in command-line order.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Request<'a> {
    /// A concrete object, regular archive, or shared library.
    File { name: &'a str, bytes: &'a [u8] },
    /// Include every member of subsequent archives.
    WholeArchive,
    /// Restore demand-driven selection for subsequent archives.
    NoWholeArchive,
    /// Begin a group whose archives are searched to a fixed point.
    StartGroup,
    /// End the most recent group.
    EndGroup,
    /// List subsequent shared libraries in `DT_NEEDED` only when a strong
    /// reference from a selected object binds to them.
    AsNeeded,
    /// List subsequent shared libraries unconditionally, the default.
    NoAsNeeded,
    /// Save the whole-archive and as-needed settings.
    PushState,
    /// Restore the most recently saved settings.
    PopState,
    /// Extract the archive member that defines this symbol, as if an earlier
    /// input referred to it. The position does not matter.
    Undefined(&'a str),
    /// Redirect references to a symbol, as `--wrap` does. The position does not
    /// matter.
    Wrap(&'a Wrap),
}

/// One `--wrap=SYMBOL`. An object's undefined reference to `SYMBOL` resolves to
/// `__wrap_SYMBOL`, and one to `__real_SYMBOL` resolves to `SYMBOL`. References
/// from the object that defines the symbol keep their own definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrap {
    pub(crate) symbol: String,
    pub(crate) wrapper: String,
    pub(crate) real: String,
}

impl Wrap {
    /// Wrap `symbol`.
    pub fn new(symbol: &str) -> Self {
        Self {
            symbol: symbol.into(),
            wrapper: format!("__wrap_{symbol}"),
            real: format!("__real_{symbol}"),
        }
    }
}

/// Selected objects and shared libraries, borrowing the original input storage.
///
/// Pass this to [`crate::elf::link_selected`] or
/// [`crate::elf::relocatable::link_selected`] to reuse preparation. Archives have
/// already been expanded; shared libraries retain their first encounter order.
pub struct Selection<'a> {
    pub(crate) inputs: Vec<(String, &'a [u8])>,
    pub(crate) prepared: crate::elf::Prepared<'a>,
    pub(crate) entry: String,
}

impl std::fmt::Debug for Selection<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Selection")
            .field("inputs", &self.inputs)
            .finish()
    }
}

impl Selection<'_> {
    /// Borrow the selected concrete inputs for a native ELF link.
    pub fn inputs(&self) -> Vec<Input<'_>> {
        self.inputs
            .iter()
            .map(|(name, bytes)| Input { name, bytes })
            .collect()
    }
}
