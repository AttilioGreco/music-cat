use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use chrono::{DateTime, Utc};

fn main() {
    let workspace = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    // Builds without a checkout, such as the Nix package, pass the commit themselves.
    let given = env::var("MCAT_COMMIT")
        .ok()
        .filter(|commit| !commit.is_empty());
    let mut commit = given
        .clone()
        .or_else(|| git(&workspace, &["rev-parse", "--short=7", "HEAD"]))
        .unwrap_or_default();
    if given.is_none()
        && !commit.is_empty()
        && git(
            &workspace,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--untracked-files=no",
            ],
        )
        .is_some_and(|status| !status.is_empty())
    {
        commit.push_str("-dirty");
    }

    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let built = env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|epoch| epoch.parse().ok())
        .and_then(DateTime::from_timestamp_secs)
        .unwrap_or_else(Utc::now)
        .format("%Y-%m-%d %H:%M UTC");
    let long = if commit.is_empty() {
        format!("{version} (built {built})")
    } else {
        format!("{version} ({commit}, built {built})")
    };
    println!("cargo:rustc-env=MCAT_COMMIT={commit}");
    println!("cargo:rustc-env=MCAT_BUILT={built}");
    println!("cargo:rustc-env=MCAT_LONG={long}");

    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    println!("cargo:rerun-if-env-changed=MCAT_COMMIT");
    for name in ["crates", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={}", workspace.join(name).display());
    }
    if let Some(git_dir) = git(&workspace, &["rev-parse", "--absolute-git-dir"]) {
        watch_git(
            Path::new(&git_dir),
            &["HEAD", "index", "refs", "packed-refs"],
        );
        if let Some(common_dir) = git(
            &workspace,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ) && common_dir != git_dir
        {
            watch_git(Path::new(&common_dir), &["refs", "packed-refs"]);
        }
    }
}

fn watch_git(dir: &Path, names: &[&str]) {
    for name in names {
        let path = dir.join(name);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn git(workspace: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(workspace)
        .args(args)
        .output()
        .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned()
    })
}
