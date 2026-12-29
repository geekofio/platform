use std::future::Future;

/// A signed identity token (a JWT). It has no `Debug` or `Display`.
pub struct IdentityToken(String);

impl IdentityToken {
    pub fn new(jwt: impl Into<String>) -> Self {
        Self(jwt.into())
    }

    pub(crate) fn into_secret(self) -> String {
        self.0
    }
}

/// The identity token could not be had. It holds a short code and never a token.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("no identity token: {code}")]
pub struct IdentityError {
    code: String,
}

impl IdentityError {
    /// Anything that is not a plain error code is replaced, so that no secret can be carried.
    pub fn new(code: &str) -> Self {
        let plain =
            code.len() <= 64 && !code.is_empty() && code.bytes().all(|b| b.is_ascii_alphabetic());
        Self {
            code: if plain { code } else { "Unknown" }.to_owned(),
        }
    }

    pub fn code(&self) -> &str {
        &self.code
    }
}

/// Where identity tokens come from.
pub trait IdentitySource: Send + Sync + 'static {
    /// Returns a token that has never been returned before: the API takes each one once.
    fn identity_token(&self) -> impl Future<Output = Result<IdentityToken, IdentityError>> + Send;
}

#[cfg(test)]
mod tests {
    use super::IdentityError;

    #[test]
    fn only_a_plain_code_is_kept() {
        let longest = "a".repeat(64);
        for kept in ["AccessDenied", "x", longest.as_str()] {
            assert_eq!(IdentityError::new(kept).code(), kept);
        }
        let long = "a".repeat(65);
        for dropped in [
            "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.c2ln",
            "",
            "a b",
            long.as_str(),
        ] {
            assert_eq!(IdentityError::new(dropped).code(), "Unknown", "{dropped}");
        }
    }
}
