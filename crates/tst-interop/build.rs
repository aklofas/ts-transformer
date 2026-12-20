//! Stamps the binary with the commit HEAD names when it is built
//! (`build_info::BUILD_COMMIT`), so a soak's results can name the judge that
//! wrote them and `soak.sh` can refuse a binary another checkout built.

use std::path::{Path, PathBuf};
use std::process::Command;

/// `git -C dir <args>`'s trimmed output, `None` when git fails or prints
/// nothing.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn main() {
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let commit = git(&dir, &["rev-parse", "HEAD"])
        .filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=TST_INTEROP_BUILD_COMMIT={commit}");

    // The files a new commit or a checkout writes: HEAD itself, the branch
    // it names (none when detached) and the packed refs. Watching them
    // also stops cargo rerunning this script for every source edit. A
    // watched file that does not exist yet (a branch held only in the
    // packed refs) reruns it on every build, which keeps the stamp right.
    let mut watched = vec!["HEAD".to_string(), "packed-refs".to_string()];
    if let Some(name) = git(&dir, &["rev-parse", "--symbolic-full-name", "HEAD"])
        && name.starts_with("refs/")
    {
        watched.push(name);
    }
    println!("cargo:rerun-if-changed=build.rs");
    for name in watched {
        if let Some(path) = git(&dir, &["rev-parse", "--git-path", &name]) {
            println!("cargo:rerun-if-changed={}", dir.join(path).display());
        }
    }
}
