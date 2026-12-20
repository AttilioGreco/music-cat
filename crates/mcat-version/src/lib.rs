pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const COMMIT: &str = env!("MCAT_COMMIT");
pub const BUILT: &str = env!("MCAT_BUILT");
pub const LONG: &str = env!("MCAT_LONG");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_contains_build_metadata() {
        let commit = if COMMIT.is_empty() {
            String::new()
        } else {
            format!("{COMMIT}, ")
        };
        assert_eq!(LONG, format!("{VERSION} ({commit}built {BUILT})"));
    }
}
