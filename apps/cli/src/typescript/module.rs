//! One generated JavaScript module with its type declarations, and the
//! ownership warning that starts every generated file.

use std::path::Path;

use anyhow::Result;

use crate::output::{self, StagedHost};

/// One generated JavaScript module and its type declarations.
#[derive(Debug, Default)]
pub(super) struct Module {
    /// The JavaScript that runs.
    pub(super) javascript: String,
    /// The declarations that TypeScript reads.
    pub(super) declarations: String,
}

impl Module {
    /// Stage `<stem>.js` and `<stem>.d.ts` under `directory`.
    pub(super) fn stage(
        &self,
        directory: &Path,
        stem: &str,
        staged: &mut StagedHost,
    ) -> Result<()> {
        staged.write(
            directory.join(format!("{stem}.js")),
            generated_typescript(&self.javascript),
        )?;
        staged.write(
            directory.join(format!("{stem}.d.ts")),
            generated_typescript(&self.declarations),
        )
    }
}

/// Prefix generated JavaScript or declarations with the ownership warning.
#[must_use]
pub(super) fn generated_typescript(source: &str) -> String {
    format!("{}\n{source}", output::banner("//", ""))
}
