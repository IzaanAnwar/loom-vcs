use std::fmt::Display;

/// Errors from loom-vcs. Engine errors carry the engine's message as text, so no engine type leaks into the API.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{context}: {message}")]
    Engine { context: String, message: String },
    #[error("{context}: {source}")]
    Io { context: String, source: std::io::Error },
    #[error("refused: {0}")]
    Refused(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// A path that must never run did: the store is untouched, and the cause is in loom-vcs, not the request.
    #[error("bug: {0}")]
    Bug(String),
    /// What needs the store alone found it open elsewhere; the message names who has it.
    #[error("busy: {0}")]
    Busy(String),
    /// What a read needed is gone: a later write and a sweep passed the head it read from, or, when the head did not
    /// move, the store is damaged. A reader reads the head again and starts over.
    #[error("stale: {0}")]
    Stale(String),
    /// The store's file system cannot keep its locks, so two writers could both believe they are the only one.
    #[error("store-fs: {0}")]
    StoreFs(String),
    /// The write would make visible again a version of a change of ours that a later one replaced. Nothing was
    /// published; the old version's content is restored into the change instead.
    #[error("superseded: {0}")]
    Superseded(String),
    /// The write would rewrite a commit that is not ours to rewrite: on trunk, a tag, someone else's branch, or written
    /// by another store. Nothing was published.
    #[error("immutable: {0}")]
    Immutable(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub(crate) fn engine(context: impl Into<String>) -> impl FnOnce(&dyn Display) -> Error {
        let context = context.into();
        move |err| Error::Engine { context, message: err.to_string() }
    }

    pub(crate) fn io(context: impl Display) -> impl FnOnce(std::io::Error) -> Error {
        let context = context.to_string();
        move |source| Error::Io { context, source }
    }
}

/// Maps any displayable engine error into [`Error::Engine`] with a context.
pub(crate) trait EngineContext<T> {
    fn ctx(self, context: &str) -> Result<T>;
}

impl<T, E: Display> EngineContext<T> for std::result::Result<T, E> {
    fn ctx(self, context: &str) -> Result<T> {
        self.map_err(|err| Error::engine(context)(&err))
    }
}
