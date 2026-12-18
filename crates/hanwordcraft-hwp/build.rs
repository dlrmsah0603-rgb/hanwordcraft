use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("wasm32") {
        return;
    }
    println!("cargo:rerun-if-env-changed=HANWORDCRAFT_STRICT_RHWP_REV");

    let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") else {
        return;
    };
    let Some(workspace_root) = Path::new(&manifest_dir).parent().and_then(Path::parent) else {
        return;
    };

    let rev_file = workspace_root.join("rhwp-original.rev");
    println!("cargo:rerun-if-changed={}", rev_file.display());

    let rhwp_dir = workspace_root.join("rhwp_original");
    let head_file = rhwp_dir.join(".git").join("HEAD");
    if head_file.exists() {
        println!("cargo:rerun-if-changed={}", head_file.display());
        if let Ok(head_contents) = std::fs::read_to_string(&head_file)
            && let Some(ref_rel) = head_contents.trim().strip_prefix("ref: ")
        {
            let ref_path = rhwp_dir.join(".git").join(ref_rel.trim());
            if ref_path.exists() {
                println!("cargo:rerun-if-changed={}", ref_path.display());
            }
        }
    }

    let strict = std::env::var("HANWORDCRAFT_STRICT_RHWP_REV").is_ok_and(|v| v.eq_ignore_ascii_case("1") || v.eq_ignore_ascii_case("true"));

    let expected = match std::fs::read_to_string(&rev_file) {
        Ok(text) => text.trim().to_ascii_lowercase(),
        Err(e) => {
            report(strict, &format!("failed to read {}: {e}", rev_file.display()));
            return;
        }
    };

    if expected.len() != 40 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        report(strict, &format!("invalid commit SHA in {}: '{expected}'", rev_file.display()));
        return;
    }

    let actual = match git_head(&rhwp_dir) {
        Ok(sha) => sha,
        Err(reason) => {
            report(
                strict,
                &format!(
                    "could not verify rhwp_original HEAD against pinned {expected}: {reason}. Run scripts/setup-rhwp.ps1 (or scripts/setup-rhwp.sh)."
                ),
            );
            return;
        }
    };

    if actual != expected {
        report(
            strict,
            &format!(
                "rhwp_original HEAD mismatch: expected {expected}, found {actual}. Run scripts/setup-rhwp.ps1 -Sync (or scripts/setup-rhwp.sh --sync)."
            ),
        );
    }
}

fn git_head(dir: &PathBuf) -> Result<String, String> {
    let output = Command::new("git").arg("-C").arg(dir).args(["rev-parse", "HEAD"]).output().map_err(|e| format!("failed to run git: {e}"))?;
    if !output.status.success() {
        return Err(format!("git rev-parse HEAD exited with {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_ascii_lowercase())
}

fn report(strict: bool, msg: &str) {
    if strict {
        eprintln!("error: {msg}");
        std::process::exit(1);
    } else {
        println!("cargo:warning={msg}");
    }
}
