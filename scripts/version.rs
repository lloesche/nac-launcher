// Shared build-script helper included by `crates/nac-launcher/build.rs` and
// `crates/nac-launcher-install/build.rs` to compute `NAC_VERSION` from the workspace version,
// `NAC_RELEASE_TAG` or `NAC_BUILD_NUMBER` (the fourth number of a development build), and git HEAD.

fn emit_version() {
    println!("cargo::rerun-if-env-changed=NAC_RELEASE_TAG");
    println!("cargo::rerun-if-env-changed=NAC_BUILD_NUMBER");
    watch_git_head();
    let pkg_ver = env!("CARGO_PKG_VERSION");
    let setting = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
    let tag = setting("NAC_RELEASE_TAG");
    let build = setting("NAC_BUILD_NUMBER");
    let version = match tag {
        Some(t) => {
            assert!(build.is_none(), "a tagged release has no NAC_BUILD_NUMBER");
            let expected = format!("v{pkg_ver}");
            assert!(
                t == expected,
                "NAC_RELEASE_TAG is {t:?}, but workspace Cargo.toml version is {pkg_ver:?} \
                 (expected {expected:?})"
            );
            pkg_ver.to_owned()
        }
        None => {
            let mut version = pkg_ver.to_owned();
            if let Some(build) = build {
                let number: u64 = build.parse().expect("NAC_BUILD_NUMBER is a number");
                version.push_str(&format!(".{number}"));
            }
            if let Some(sha) = short_git_sha() {
                version.push_str(&format!("+{sha}"));
            }
            version
        }
    };
    println!("cargo::rustc-env=NAC_VERSION={version}");
}

fn watch_git_head() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let Some(repo_root) = manifest_dir.parent().and_then(|p| p.parent()) else {
        return;
    };
    let dot_git = repo_root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let Ok(text) = std::fs::read_to_string(&dot_git) else { return };
        let Some(rest) = text.trim().strip_prefix("gitdir:") else { return };
        let path = std::path::PathBuf::from(rest.trim());
        if path.is_absolute() { path } else { repo_root.join(path) }
    } else {
        return;
    };

    let head = git_dir.join("HEAD");
    if !head.is_file() {
        return;
    }
    println!("cargo::rerun-if-changed={}", head.display());
    if let Ok(head_text) = std::fs::read_to_string(&head)
        && let Some(sym) = head_text.trim().strip_prefix("ref:")
    {
        let sym = sym.trim();
        let ref_file = git_dir.join(sym);
        if ref_file.is_file() {
            println!("cargo::rerun-if-changed={}", ref_file.display());
        } else {
            // Worktree refs often live in the common git dir (commondir) or packed-refs.
            let common = std::fs::read_to_string(git_dir.join("commondir"))
                .ok()
                .map(|c| {
                    let p = std::path::PathBuf::from(c.trim());
                    if p.is_absolute() { p } else { git_dir.join(p) }
                })
                .unwrap_or_else(|| git_dir.clone());
            let common_ref = common.join(sym);
            if common_ref.is_file() {
                println!("cargo::rerun-if-changed={}", common_ref.display());
            }
            let packed = common.join("packed-refs");
            if packed.is_file() {
                println!("cargo::rerun-if-changed={}", packed.display());
            }
        }
    }
}

fn short_git_sha() -> Option<String> {
    if let Ok(sha) = std::env::var("GITHUB_SHA") {
        let s = sha.trim();
        if s.len() >= 7 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(s[..7].to_owned());
        }
    }
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (!sha.is_empty()).then_some(sha)
}
