// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Mapping between `OpenShell` sandbox IDs and sbx sandbox names.
//!
//! The driver only ever touches sbx sandboxes whose name starts with the
//! configured prefix, so a sandbox the operator created by hand is never
//! stopped, adopted or removed.

use tonic::Status;

pub const DEFAULT_PREFIX: &str = "osh-sbx-";

/// sbx accepts 2 to 63 characters.
const MAX_NAME_LEN: usize = 63;
const MIN_PREFIX_LEN: usize = 3;
const MAX_PREFIX_LEN: usize = 24;

/// Check an operator-supplied prefix. It guards every other sandbox on the
/// host, so a very short or odd one is refused.
pub fn validate_prefix(prefix: &str) -> Result<(), String> {
    let valid_chars = prefix
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    let starts_alnum = prefix
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    if !(MIN_PREFIX_LEN..=MAX_PREFIX_LEN).contains(&prefix.len()) || !valid_chars || !starts_alnum {
        return Err(format!(
            "name_prefix {prefix:?} must be {MIN_PREFIX_LEN} to {MAX_PREFIX_LEN} ASCII letters, digits, hyphens or periods, starting with a letter or digit"
        ));
    }
    Ok(())
}

/// The sbx name for an `OpenShell` sandbox ID. IDs that sbx cannot name are
/// refused rather than hashed, so the mapping stays reversible.
pub fn sbx_name(prefix: &str, sandbox_id: &str) -> Result<String, Status> {
    let representable = !sandbox_id.is_empty()
        && sandbox_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
        && sandbox_id
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric());
    if !representable {
        return Err(Status::invalid_argument(format!(
            "sandbox id {sandbox_id:?} cannot be used as an sbx sandbox name"
        )));
    }
    let name = format!("{prefix}{sandbox_id}");
    if name.len() > MAX_NAME_LEN {
        return Err(Status::invalid_argument(format!(
            "sandbox id {sandbox_id:?} is too long for an sbx sandbox name ({MAX_NAME_LEN} characters at most with prefix {prefix:?})"
        )));
    }
    Ok(name)
}

/// The `OpenShell` sandbox ID of an sbx sandbox the driver owns.
pub fn owned_id<'a>(prefix: &str, sbx_name: &'a str) -> Option<&'a str> {
    sbx_name.strip_prefix(prefix).filter(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "0d8e6c52-5d0f-4a39-8f3a-6c3a2f0f6a11";

    #[test]
    fn uuid_ids_map_and_round_trip() {
        let name = sbx_name(DEFAULT_PREFIX, UUID).unwrap();
        assert_eq!(name, format!("osh-sbx-{UUID}"));
        assert!(name.len() <= MAX_NAME_LEN);
        assert_eq!(owned_id(DEFAULT_PREFIX, &name), Some(UUID));
    }

    #[test]
    fn only_prefixed_names_are_owned() {
        assert_eq!(owned_id(DEFAULT_PREFIX, "spike1"), None);
        assert_eq!(owned_id(DEFAULT_PREFIX, "osh-sbx-"), None);
        assert_eq!(owned_id(DEFAULT_PREFIX, "my-osh-sbx-a"), None);
        assert_eq!(owned_id(DEFAULT_PREFIX, "osh-sbx-a"), Some("a"));
    }

    #[test]
    fn unrepresentable_ids_are_refused_not_hashed() {
        for id in ["", "a/b", "a b", "a_b", "a.", "-", "\u{fc}n\u{ef}", "a\nb"] {
            assert!(sbx_name(DEFAULT_PREFIX, id).is_err(), "{id:?}");
        }
        let long = "a".repeat(60);
        assert_eq!(
            sbx_name(DEFAULT_PREFIX, &long).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }

    #[test]
    fn prefixes_are_validated() {
        assert!(validate_prefix("osh-sbx-").is_ok());
        assert!(validate_prefix("ci.7-").is_ok());
        for prefix in ["", "a", "ab", "-abc", "a b c", "a_b_c", &"x".repeat(25)] {
            assert!(validate_prefix(prefix).is_err(), "{prefix:?}");
        }
    }
}
