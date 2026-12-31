use harness_core::Error;

pub(crate) fn error(e: impl std::fmt::Display) -> Error {
    Error::Journal(e.to_string())
}

/// Why an attempt at something in the database failed.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The journal refuses it.
    Refused(Error),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for Failure {
    fn from(e: sqlx::Error) -> Self {
        Self::Database(e)
    }
}

impl Failure {
    /// The error to return, for a failure in `doing`.
    pub(crate) fn into_error(self, doing: &str) -> Error {
        match self {
            Self::Refused(e) => e,
            Self::Database(e) => error(format!("{doing}: {}", describe(&e))),
        }
    }

    /// Whether another attempt on another connection may succeed: the connection was lost, or the
    /// server is starting, stopping, a standby, out of a resource, or ended this transaction for
    /// the sake of another or of a timeout.
    pub(crate) fn is_transient(&self) -> bool {
        let e = match self {
            Self::Refused(_) => return false,
            Self::Database(sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut) => return true,
            Self::Database(sqlx::Error::Database(e)) => e,
            Self::Database(_) => return false,
        };
        let Some(code) = e.code() else { return false };
        match &*code {
            // The database was dropped.
            "57P04" => false,
            // A lock timeout, two transaction timeouts, a read-only server, and a prepared
            // statement that a connection pooler took to another connection.
            "55P03" | "25P03" | "25P04" | "25006" | "26000" => true,
            code => ["08", "40", "53", "57", "58"].contains(&code.get(..2).unwrap_or_default()),
        }
    }
}

/// `e` without what it may quote of an event or of the connection's credentials.
pub(crate) fn describe(e: &sqlx::Error) -> String {
    match e {
        sqlx::Error::Database(e) => {
            let code = e.code().unwrap_or_default();
            match code.get(..2) {
                // Bad data, a broken constraint, a login, and what a trigger raised: their
                // messages can quote values.
                Some("22" | "23" | "28" | "P0") | None => {
                    format!("the database refused it with SQLSTATE {code}")
                }
                Some(_) => format!("the database refused it with SQLSTATE {code}: {}", e.message()),
            }
        }
        sqlx::Error::Io(e) => format!("the connection to the database failed: {e}"),
        sqlx::Error::Tls(_) => "the TLS connection to the database failed".into(),
        sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed => e.to_string(),
        _ => "the database client failed".into(),
    }
}
