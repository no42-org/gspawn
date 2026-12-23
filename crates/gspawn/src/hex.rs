/*
 * Copyright 2026 Ronny Trommer <ronny@no42.org>
 * SPDX-License-Identifier: MIT
 */

//! Bytes as text, for hashes on the wire and in records.

/// `bytes` as lower-case hex, two digits per byte.
pub(crate) fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_byte_becomes_two_lower_case_digits() {
        assert_eq!(lower_hex(&[0x00, 0x0a, 0xff, 0x7f]), "000aff7f");
        assert_eq!(lower_hex(&[]), "");
    }
}
