//! Shows an error with every cause behind it, as `message: cause: cause`.
//! Errors such as `reqwest`'s keep the real cause (a timeout, a refused
//! connection) in their sources, which their own message leaves out.
use std::{error::Error, fmt};

pub(crate) struct Report<'a, E: ?Sized>(&'a E);

impl<E: Error + ?Sized> fmt::Display for Report<'_, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(cause) = source {
            write!(f, ": {cause}")?;
            source = cause.source();
        }
        Ok(())
    }
}

/// `tracing::warn!(error = %error.report(), "…")`. Also reaches
/// `anyhow::Error` through its `Deref` to `dyn Error`.
pub(crate) trait ErrorReport: Error {
    fn report(&self) -> Report<'_, Self> {
        Report(self)
    }
}

impl<E: Error + ?Sized> ErrorReport for E {}

#[cfg(test)]
mod tests {
    use super::ErrorReport;

    #[test]
    fn lists_every_cause() {
        let error = anyhow::anyhow!("timed out").context("reading page");
        assert_eq!(error.report().to_string(), "reading page: timed out");
        let io = std::io::Error::other("refused");
        assert_eq!(io.report().to_string(), "refused");
    }
}
