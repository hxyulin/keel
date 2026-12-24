//! GNU `extern inline` bodies feed the inliner and are never emitted.
use std::{fs, path::Path, process::Command};

// The bodies differ from the external definitions so that each call shows
// which one it reached.
const SOURCE: &str = r#"
#define GNU extern inline __attribute__((gnu_inline))
static int offset = 5;
GNU int leaf(int x) { return x + 1; }
GNU int outer(int x) { return leaf(x) * 2; }
GNU int unused(int x) { return x + offset; }
extern int real_wrapped(int) __asm__(PREFIX "wrapped");
GNU int wrapped(int x) { return real_wrapped(x) + 1000; }
GNU __attribute__((noinline)) int distinct(int x) { return x + 2; }
int call_leaf(int x) { return leaf(x); }
int call_outer(int x) { return outer(x); }
int call_wrapped(int x) { return wrapped(x); }
int call_distinct(int x) { return distinct(x); }
int (*address(void))(int) { return leaf; }
int (*stored)(int) = outer;
"#;
const RUNNER: &str = r#"
int leaf(int x) { return x + 100; }
int outer(int x) { return x + 200; }
int unused(int x) { return x + 300; }
int wrapped(int x) { return x + 400; }
int distinct(int x) { return x + 500; }
extern int call_leaf(int), call_outer(int), call_wrapped(int), call_distinct(int);
extern int (*address(void))(int), (*stored)(int);
int main(void) {
  if (call_leaf(1) != LEAF) return 1;
  if (call_outer(1) != OUTER) return 2;
  if (call_wrapped(1) != 401) return 3;
  if (call_distinct(1) != 501) return 4;
  if (address()(1) != 101 || stored(1) != 201) return 5;
  return 0;
}
"#;

#[test]
fn calls_inline_and_other_uses_stay_external() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("gnu-extern-inline");
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("source.c");
    let runner = dir.join("runner.c");
    let prefix = if cfg!(target_os = "macos") { "_" } else { "" };
    fs::write(&source, format!("#define PREFIX \"{prefix}\"\n{SOURCE}")).unwrap();
    fs::write(&runner, RUNNER).unwrap();
    let cases: [(&str, &[&str], bool); 5] = [
        ("O0", &["-O0"], false),
        ("Os", &["-Os"], false),
        ("O2", &["-O2"], true),
        ("O3", &["-O3"], true),
        // The pass that drops the bodies does not run here.
        ("bisect", &["-O3", "--opt-bisect-limit", "0"], false),
    ];
    for (name, options, inlines) in cases {
        let ir = Command::new(env!("CARGO_BIN_EXE_keel"))
            .arg("cc")
            .args(options)
            .arg("--emit-ir")
            .arg(&source)
            .output()
            .unwrap();
        let text = String::from_utf8(ir.stdout).unwrap();
        assert!(
            ir.status.success(),
            "{}",
            String::from_utf8_lossy(&ir.stderr)
        );
        let module = keel_ir::parse(&text).unwrap();
        for body in ["leaf", "outer", "unused", "wrapped", "distinct"] {
            assert!(
                !module.functions.iter().any(|f| f.name == body),
                "{name} emits {body}"
            );
        }
        let object = dir.join(format!("{name}.o"));
        let built = Command::new(env!("CARGO_BIN_EXE_keel"))
            .arg("cc")
            .args(options)
            .arg("-c")
            .arg(&source)
            .arg("-o")
            .arg(&object)
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        let exe = dir.join(name);
        let (leaf, outer) = if inlines { (2, 4) } else { (101, 201) };
        let linked = Command::new("clang")
            .arg("-w")
            .arg(format!("-DLEAF={leaf}"))
            .arg(format!("-DOUTER={outer}"))
            .args([&runner, &object])
            .arg("-o")
            .arg(&exe)
            .output()
            .unwrap();
        assert!(
            linked.status.success(),
            "{}",
            String::from_utf8_lossy(&linked.stderr)
        );
        let run = Command::new(&exe).status().unwrap();
        assert!(run.success(), "{name}: {run}");
    }
}
