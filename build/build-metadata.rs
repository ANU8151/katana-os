use std::process::Command;

fn resolve(
    value: Option<String>,
    command: impl FnOnce() -> Option<String>,
    fallback: &str,
) -> String {
    fn nonempty(value: String) -> Option<String> {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    value
        .and_then(nonempty)
        .or_else(|| command().and_then(nonempty))
        .unwrap_or_else(|| fallback.to_owned())
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

#[cfg(not(test))]
pub fn emit() {
    println!("cargo:rerun-if-changed=../../build/build-metadata.rs");
    for path in ["HEAD", "refs/heads", "packed-refs"] {
        if let Some(path) = output("git", &["rev-parse", "--git-path", path]) {
            let path = path.trim();
            if std::path::Path::new(path).exists() {
                println!("cargo:rerun-if-changed={path}");
            }
        }
    }
    for (key, program, args, fallback) in [
        (
            "KATANA_GIT_SHA",
            "git",
            &["rev-parse", "--short=12", "HEAD"][..],
            "dev",
        ),
        (
            "KATANA_BUILD_DATE",
            "date",
            &["-u", "+%Y-%m-%dT%H:%M:%SZ"][..],
            "unknown",
        ),
    ] {
        println!("cargo:rerun-if-env-changed={key}");
        let value = resolve(std::env::var(key).ok(), || output(program, args), fallback);
        println!("cargo:rustc-env={key}={value}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_provided_metadata() {
        assert_eq!(
            resolve(
                Some(" abcdef123456 ".into()),
                || panic!("unexpected lookup"),
                "dev"
            ),
            "abcdef123456"
        );
    }

    #[test]
    fn resolves_command_output_then_fallbacks() {
        assert_eq!(
            resolve(Some(" ".into()), || Some("abcdef123456\n".into()), "dev"),
            "abcdef123456"
        );
        assert_eq!(resolve(None, || None, "dev"), "dev");
        assert_eq!(resolve(None, || Some(" \n".into()), "unknown"), "unknown");
        if let Some(date) = output("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"]) {
            let date = resolve(None, || Some(date), "unknown");
            assert_eq!(date.len(), 20);
            assert!(date.ends_with('Z'));
            assert_eq!(date.as_bytes()[10], b'T');
        }
    }
}
