//! The two people of a test instance, known by the SHA-256 of their tokens.

use std::fmt;

use hyper::HeaderMap;
use hyper::header::AUTHORIZATION;
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Person {
    LeaseHolder,
    /// Holds a role and no lease.
    RoleHolder,
}

/// The SHA-256 of a token. It is never printed.
#[derive(Clone, Copy)]
pub struct Digest([u8; 32]);

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Digest")
    }
}

impl Digest {
    /// 64 hex digits, or none.
    pub fn parse(hex: &str) -> Option<Self> {
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let mut digest = [0; 32];
        for (byte, pair) in digest.iter_mut().zip(hex.as_bytes().chunks(2)) {
            let pair = std::str::from_utf8(pair).ok()?;
            *byte = u8::from_str_radix(pair, 16).ok()?;
        }
        Some(Self(digest))
    }

    fn of(token: &[u8]) -> Self {
        Self(Sha256::digest(token).into())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct People {
    lease_holder: Digest,
    role_holder: Digest,
}

impl People {
    /// Refused where the two are one, which would make a role holder the lease holder.
    pub fn new(lease_holder: Digest, role_holder: Digest) -> Option<Self> {
        let same = bool::from(lease_holder.0.ct_eq(&role_holder.0));
        (!same).then_some(Self {
            lease_holder,
            role_holder,
        })
    }

    /// Whose bearer token the request carries, where it carries exactly one.
    pub(crate) fn authenticate(&self, headers: &HeaderMap) -> Option<Person> {
        let mut given = headers.get_all(AUTHORIZATION).iter();
        let value = given.next()?.as_bytes();
        if given.next().is_some() {
            return None;
        }
        let (scheme, token) = value.split_at_checked(7)?;
        if !scheme.eq_ignore_ascii_case(b"bearer ") || token.is_empty() {
            return None;
        }
        let sent = Digest::of(token);
        // Both are compared, whatever the first says.
        let lease_holder = sent.0.ct_eq(&self.lease_holder.0);
        let role_holder = sent.0.ct_eq(&self.role_holder.0);
        if bool::from(lease_holder) {
            Some(Person::LeaseHolder)
        } else if bool::from(role_holder) {
            Some(Person::RoleHolder)
        } else {
            None
        }
    }
}
