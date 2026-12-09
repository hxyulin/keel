#![cfg(any(
    all(target_arch = "aarch64", target_os = "macos"),
    all(target_arch = "x86_64", target_os = "linux"),
))]

use super::{invoke, successful};
use keel_test_support::TempDir;
use std::{fs, path::Path, process::Command};

fn link_and_run(dir: &Path) -> Vec<u8> {
    successful(dir, &["link", "input.o", "-o", "program"]);
    let run = Command::new(dir.join("program"))
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    run.stdout
}

#[test]
fn profile_generation_use_and_stale_source() {
    let temp = TempDir::new("profile-layout");
    let dir = temp.path();
    fs::create_dir(dir.join("profiles")).unwrap();
    let source = r#"
extern int puts(const char *);
static int score(int x) {
    if (x > 4)
        return x - 1;
    return x + 5;
}
int main(int argc, char **argv) {
    return puts(score(argc) == 6 ? "six" : "different") < 0;
}
"#;
    fs::write(dir.join("input.c"), source).unwrap();
    let compile = |flag| successful(dir, &["cc", "-O0", flag, "-c", "input.c"]);
    compile("-fprofile-generate=profiles");
    let training = link_and_run(dir);
    assert_eq!(training, b"six\n");
    assert_eq!(link_and_run(dir), training);
    let shards: Vec<_> = fs::read_dir(dir.join("profiles"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(shards.len(), 2);
    let mut merge = vec!["profile", "merge", "-o", "profile.bin"];
    merge.extend(shards.iter().map(|path| path.to_str().unwrap()));
    successful(dir, &merge);

    let use_profile = "-fprofile-use=profile.bin";
    let fresh = invoke(dir, &["cc", "-O0", use_profile, "-c", "input.c"]);
    assert!(
        fresh.status.success() && fresh.stderr.is_empty(),
        "{fresh:?}"
    );
    assert_eq!(link_and_run(dir), training);

    let revised = source.replace(
        "    if (x > 4)",
        "    if (x == 1)\n        return 10;\n    if (x > 4)",
    );
    fs::write(dir.join("input.c"), revised).unwrap();
    let stale = invoke(dir, &["cc", "-O0", use_profile, "-c", "input.c"]);
    assert!(stale.status.success(), "{stale:?}");
    let warning = String::from_utf8(stale.stderr).unwrap();
    assert_eq!(
        warning.matches("ignoring stale PGO records").count(),
        1,
        "{warning}"
    );
    let with_stale = link_and_run(dir);
    successful(dir, &["cc", "-O0", "-c", "input.c"]);
    assert_eq!(link_and_run(dir), with_stale);
    assert_eq!(with_stale, b"different\n");
}
