//! Updates that keep the changes of this copy. The official installer would replace them, so the source of the new
//! release is merged with the source this program was built from, and compiled on this computer. That happens in
//! `target/update`, a worktree of its own: the source folder and its branches stay as they are.
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const SOURCE: &str = "https://github.com/madriztra/Madify-Source";
const WORK: &str = "target/update";
/// No console window, and below normal priority: compiling takes minutes.
const QUIET: u32 = 0x0800_0000 | 0x4000;

/// The folder with our source. A program that was built by an update comes from the worktree inside it.
fn root() -> &'static Path {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    if here.ends_with(WORK) { here.ancestors().nth(2).unwrap_or(here) } else { here }
}

/// Whether this computer has that source. A copy given to someone else must not offer updates: it cannot build them,
/// and the official installer would remove the changes.
pub fn possible() -> bool {
    root().join(".git").exists()
}

fn run(c: &mut Command) -> Result<String, String> {
    let name = c.get_program().to_string_lossy().into_owned();
    let o = c.creation_flags(QUIET).output().map_err(|e| format!("{name}: {e}"))?;
    if o.status.success() {
        return Ok(String::from_utf8_lossy(&o.stdout).trim().into());
    }
    let all = String::from_utf8_lossy(&o.stderr).into_owned();
    let lines: Vec<&str> = all.lines().filter(|l| !l.trim().is_empty()).collect();
    // The first error says what is wrong; without one, the last lines do.
    let from = lines.iter().position(|l| l.starts_with("error") || l.starts_with("fatal")).unwrap_or(lines.len().saturating_sub(6));
    Err(format!("{name}: {}", lines[from..].iter().take(6).copied().collect::<Vec<_>>().join("\n")))
}

fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(["-c", "user.name=Madify", "-c", "user.email=madify@localhost"]).env("GIT_TERMINAL_PROMPT", "0");
    c
}

/// Our source as it is now, saved or not, as a commit that no branch knows about.
fn snapshot(root: &Path) -> Result<String, String> {
    let index = root.join("target/update.index");
    std::fs::create_dir_all(root.join("target")).map_err(|e| e.to_string())?;
    let own = |a: &[&str]| run(git(root).args(a).env("GIT_INDEX_FILE", &index));
    own(&["read-tree", "HEAD"])?;
    own(&["add", "-A"])?;
    let tree = own(&["write-tree"])?;
    let _ = std::fs::remove_file(&index);
    run(git(root).args(["commit-tree", &tree, "-p", "HEAD", "-m", "Patch"]))
}

/// The source of `version` with our changes on top. Returns the folder it is in.
fn merge(root: &Path, source: &str, version: &str) -> Result<PathBuf, String> {
    const UP: &str = "refs/madify/upstream";
    run(git(root).args(["fetch", "--no-tags", source, &format!("+main:{UP}")]))?;
    let line = format!("version = \"{version}\"");
    let all = run(git(root).args(["log", "--format=%H", "-30", UP, "--", "Cargo.toml"]))?;
    let has = |c: &&str| run(git(root).args(["show", &format!("{c}:Cargo.toml")])).is_ok_and(|t| t.lines().any(|l| l.trim() == line));
    let release = all.lines().find(has).ok_or(format!("The source code of {version} is not on GitHub yet."))?;
    let ours = snapshot(root)?;

    let work = root.join(WORK);
    if work.join(".git").exists() {
        run(git(&work).args(["reset", "--hard"]))?;
        run(git(&work).args(["clean", "-fd"]))?;
        run(git(&work).args(["checkout", "--detach", release]))?;
    } else {
        run(git(root).args(["worktree", "prune"]))?;
        run(git(root).args(["worktree", "add", "--detach"]).arg(&work).arg(release))?;
    }
    if let Err(e) = run(git(&work).args(["merge", "--no-ff", "--no-commit", &ours])) {
        let open = run(git(&work).args(["diff", "--name-only", "--diff-filter=U"]))?;
        let files: Vec<&str> = open.lines().filter(|f| *f != "Cargo.lock").collect();
        if open.is_empty() {
            return Err(e);
        }
        if !files.is_empty() {
            return Err(format!("Madify {version} changed the same lines as our patch:\n{}", files.join("\n")));
        }
        // Cargo brings our list of packages up to date by itself.
        run(git(&work).args(["checkout", "--theirs", "Cargo.lock"]))?;
    }
    Ok(work)
}

/// Build the installer of `version` with our changes in it.
pub fn build(version: &str) -> Result<PathBuf, String> {
    let root = root();
    if !possible() {
        return Err(format!("The source folder is missing: {}", root.display()));
    }
    let work = merge(root, SOURCE, version)?;
    // A folder of its own: the program that is running now may be the one in target/release.
    let out = root.join("target/update-build");
    let cargo = |package: &str| run(Command::new("cargo").current_dir(&work).args(["build", "--release", "-p", package]).env("CARGO_TARGET_DIR", &out));
    cargo("madify")?;
    let dist = work.join("dist");
    std::fs::create_dir_all(&dist).and_then(|_| std::fs::copy(out.join("release/madify.exe"), dist.join("Madify.exe"))).map_err(|e| e.to_string())?;
    cargo("madify-setup")?;
    Ok(out.join("release/madify-setup.exe"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_stays() {
        let dir = std::env::temp_dir().join(format!("madify-patched-{}", std::process::id()));
        let (up, own) = (dir.join("up"), dir.join("own"));
        std::fs::create_dir_all(&up).unwrap();
        let put = |d: &Path, f: &str, t: &str| std::fs::write(d.join(f), t).unwrap();
        let read = |d: &Path, f: &str| std::fs::read_to_string(d.join(f)).unwrap().replace('\r', "");
        let release = |v: &str, text: &str| {
            put(&up, "Cargo.toml", &format!("[package]\nversion = \"{v}\"\n"));
            put(&up, "Cargo.lock", &format!("madify {v}\n"));
            put(&up, "a.rs", text);
            run(git(&up).args(["add", "-A"])).unwrap();
            run(git(&up).args(["commit", "-m", v])).unwrap();
        };
        run(git(&up).args(["init", "-b", "main"])).unwrap();
        put(&up, ".gitignore", "target\n");
        release("1.0.0", "1\n2\n3\n4\n5\n");
        run(git(&dir).arg("clone").arg(&up).arg(&own)).unwrap();
        // Our changes are not committed, and one file is new.
        put(&own, "a.rs", "1\n2\n3\n4\nours\n");
        put(&own, "b.rs", "new\n");
        put(&own, "Cargo.lock", "madify 1.0.0 ours\n");
        let before = run(git(&own).args(["status", "--short"])).unwrap();

        release("1.0.1", "theirs\n2\n3\n4\n5\n");
        let from = up.to_str().unwrap();
        for _ in 0..2 {
            let w = merge(&own, from, "1.0.1").unwrap();
            assert_eq!((read(&w, "a.rs").as_str(), read(&w, "b.rs").as_str()), ("theirs\n2\n3\n4\nours\n", "new\n"));
            assert_eq!(read(&w, "Cargo.lock"), "madify 1.0.0 ours\n");
            assert!(read(&w, "Cargo.toml").contains("1.0.1"));
        }
        // A commit after the release is not part of it.
        release("1.0.2", "theirs\n2\n3\n4\nclash\n");
        assert!(!read(&merge(&own, from, "1.0.1").unwrap(), "a.rs").contains("clash"));
        assert!(merge(&own, from, "1.0.2").unwrap_err().contains("a.rs"));
        assert!(merge(&own, from, "1.0.3").unwrap_err().contains("not on GitHub"));
        assert_eq!(run(git(&own).args(["status", "--short"])).unwrap(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
