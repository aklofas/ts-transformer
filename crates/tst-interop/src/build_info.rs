//! What this binary was built from.

/// The commit HEAD named when this binary was built (40 hex digits), or
/// `unknown` when git could not say. It names a commit, not the working
/// tree: changes not yet committed at the build are not recorded.
pub const BUILD_COMMIT: &str = env!("TST_INTEROP_BUILD_COMMIT");

#[cfg(test)]
mod tests {
    use super::BUILD_COMMIT;
    use std::process::Command;

    #[test]
    fn the_stamp_is_heads_commit() {
        let head = Command::new("git")
            .arg("-C")
            .arg(env!("CARGO_MANIFEST_DIR"))
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8(out.stdout).unwrap().trim().to_string());
        match head {
            Some(head) => assert_eq!(BUILD_COMMIT, head),
            None => assert_eq!(BUILD_COMMIT, "unknown"),
        }
    }
}
