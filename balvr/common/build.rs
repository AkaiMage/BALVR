use std::{env, path::Path, process::Command};

fn git(source_dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(source_dir)
        .args(args)
        .output()
        .expect("Git is required to embed the BALVR build commit");
    assert!(
        output.status.success(),
        "Cannot determine the BALVR build commit; build from a Git checkout: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("Git output must be UTF-8")
        .trim()
        .to_owned()
}

fn main() {
    let source_dir = env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let source_dir = Path::new(&source_dir);

    println!("cargo:rerun-if-changed=build.rs");
    // Git resolves these paths for both normal checkouts and linked worktrees.
    // Watch refs as well as HEAD: committing on a branch does not change HEAD.
    for name in ["HEAD", "refs", "packed-refs"] {
        let path = git(
            source_dir,
            &["rev-parse", "--path-format=absolute", "--git-path", name],
        );
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }

    let commit = git(source_dir, &["rev-parse", "--short=9", "HEAD"]);
    println!("cargo:rustc-env=BALVR_GIT_COMMIT={commit}");
}
