//! Feeding one AAC access unit to the decoder.
//!
//! Kept apart from the hardware backend, which only builds for the camera, so
//! the offset arithmetic is covered by host tests.

/// The part of `access_unit` the decoder has not consumed yet.
///
/// The decoder reports how many of the bytes it was last given are still unread,
/// and those are always the access unit's tail. Passing the start again, as the
/// reference engine did, feeds a body larger than the decoder's input buffer a
/// second time instead of its remainder. A count larger than the access unit is
/// clamped, so a misreporting decoder cannot make this index out of bounds.
pub fn unread_tail(access_unit: &[u8], bytes_valid: usize) -> &[u8] {
    &access_unit[access_unit.len() - bytes_valid.min(access_unit.len())..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unread_bytes_are_the_tail() {
        let unit = [1_u8, 2, 3, 4, 5];
        assert_eq!(unread_tail(&unit, 5), &unit[..]);
        assert_eq!(unread_tail(&unit, 2), &[4, 5]);
        assert_eq!(unread_tail(&unit, 0), &[] as &[u8]);
        assert_eq!(unread_tail(&unit, 9), &unit[..]);
    }
}
