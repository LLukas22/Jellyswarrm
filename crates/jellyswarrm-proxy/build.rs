use std::{
    env, fs,
    path::{Path, PathBuf},
};

const PLACEHOLDER: &str = "<!doctype html><html><body><h1>Jellyswarrm development build</h1><p>The web client is not built. Run <code>just ui</code> and rebuild.</p></body></html>\n";

/// Short hash of the commit being built, if it can be determined.
///
/// `JELLYSWARRM_BUILD_COMMIT` wins, for builds without git metadata. Otherwise the
/// metadata is read directly, because builds must not depend on the git command.
fn build_hash(repository: &Path) -> Option<String> {
    println!("cargo:rerun-if-env-changed=JELLYSWARRM_BUILD_COMMIT");
    env::var("JELLYSWARRM_BUILD_COMMIT")
        .ok()
        .and_then(|commit| short_hash(&commit))
        .or_else(|| short_hash(&head_commit(&repository.join(".git"))?))
}

fn short_hash(commit: &str) -> Option<String> {
    let hash = commit.trim().get(..7)?;
    hash.chars()
        .all(|c| c.is_ascii_hexdigit())
        .then(|| hash.to_string())
}

fn head_commit(dot_git: &Path) -> Option<String> {
    // In a linked worktree `.git` is a file that points at the real directory.
    let git_dir = match fs::read_to_string(dot_git) {
        Ok(link) => dot_git
            .parent()?
            .join(link.trim().strip_prefix("gitdir: ")?),
        Err(_) => dot_git.to_path_buf(),
    };
    // Branches are shared between worktrees, HEAD is not.
    let common_dir = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(path) => git_dir.join(path.trim()),
        Err(_) => git_dir.clone(),
    };

    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    rerun_if_changed(&git_dir.join("HEAD"));
    // Committing leaves HEAD itself untouched, but is always recorded here.
    rerun_if_changed(&git_dir.join("logs/HEAD"));

    let Some(branch) = head.trim().strip_prefix("ref: ") else {
        return Some(head);
    };
    let loose_ref = common_dir.join(branch);
    rerun_if_changed(&loose_ref);
    fs::read_to_string(loose_ref).ok().or_else(|| {
        fs::read_to_string(common_dir.join("packed-refs"))
            .ok()?
            .lines()
            .find_map(|line| {
                let (commit, name) = line.split_once(' ')?;
                (name == branch).then(|| commit.to_string())
            })
    })
}

/// Cargo reruns the build script every time if a tracked path does not exist.
fn rerun_if_changed(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn main() {
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=static");
    println!("cargo:rerun-if-env-changed=JELLYSWARRM_ALLOW_PLACEHOLDER_UI");

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    if let Some(hash) = build_hash(&manifest_dir.join("../..")) {
        println!("cargo:rustc-env=JELLYSWARRM_BUILD_HASH={hash}");
    }

    let static_dir = manifest_dir.join("static");
    let index = static_dir.join("index.html");

    // rust-embed requires an existing directory, even for check/test builds.
    if !index.is_file() {
        fs::create_dir_all(&static_dir).expect("Failed to create static/");
        fs::write(&index, PLACEHOLDER).expect("Failed to write development UI placeholder");
    }

    let contents = fs::read_to_string(&index).expect("Failed to read static/index.html");
    let placeholder = contents == PLACEHOLDER || contents.trim().is_empty();
    if placeholder {
        let release = env::var("PROFILE").as_deref() == Ok("release");
        let allow_placeholder = env::var("JELLYSWARRM_ALLOW_PLACEHOLDER_UI").as_deref() == Ok("1");
        assert!(
            !release || allow_placeholder,
            "Release builds require the web client. Run `just ui` first. For deliberately UI-less checks only, set JELLYSWARRM_ALLOW_PLACEHOLDER_UI=1."
        );
        println!("cargo:warning=Web client not built; embedding a development placeholder. Run `just ui` to build it.");
    }
}
