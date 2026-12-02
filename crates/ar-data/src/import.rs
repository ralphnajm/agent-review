//! What went wrong bringing a domain's files from before the data layer in,
//! such as files a newer build wrote. While a domain's import has a problem,
//! its actions refuse to write (so nothing made meanwhile collides with what
//! wasn't imported), and the app says why instead of showing it empty.

use serde::{Deserialize, Serialize};

use crate::{Action, Actor, Entity, Error, Reader, Refused, Tx};

/// Why `domain`'s files weren't imported, until an import works.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportProblem {
    pub domain: String,
    pub reason: String,
    /// When it was found (Unix seconds).
    pub at: i64,
}

impl Entity for ImportProblem {
    const KIND: &'static str = "import_problem";
    fn id(&self) -> String {
        self.domain.clone()
    }
}

/// Notes that `domain`'s import failed, for `reason`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportFailed {
    pub domain: String,
    pub reason: String,
}

impl Action for ImportFailed {
    fn name(&self) -> &'static str {
        "import.failed"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != Actor::App {
            return Err(Refused::NotAllowed("only the app imports".into()));
        }
        let problem = ImportProblem { domain: self.domain.clone(), reason: self.reason.clone(), at: tx.now() };
        if tx.read().get::<ImportProblem>(&self.domain).ok().flatten().map(|known| known.reason)
            != Some(problem.reason.clone())
        {
            tx.put(&problem);
        }
        Ok(())
    }
}

/// Why `domain`'s import failed, if it did and hasn't worked since.
pub fn problem(read: &Reader<'_>, domain: &str) -> Result<Option<String>, Error> {
    Ok(read.get::<ImportProblem>(domain)?.map(|problem| problem.reason))
}

/// Refuses a write to `domain` while its import has a problem.
pub fn refuse_while_unimported(tx: &Tx<'_>, domain: &str) -> Result<(), Refused> {
    match problem(&tx.read(), domain) {
        Ok(None) => Ok(()),
        Ok(Some(reason)) => Err(Refused::NotAllowed(format!(
            "The {domain} from before weren't brought in ({reason}), so they can't change until that's resolved"
        ))),
        Err(err) => Err(Refused::Invalid(err.to_string())),
    }
}
