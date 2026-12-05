//! Freestanding C compiled to a runtime module and executed under Node.
use keel_c::{Options, PreprocessOptions, compile, preprocess};
use keel_ir::Target;
use std::io::Write;
use std::process::{Command, Stdio};

/// Compile `source` with the embedded headers, export `exports`, instantiate
/// it with the JavaScript object `imports` as `env`, and run `assertions`.
/// The script sees `e` (exports), `u8`/`dv` (memory views) and `log` (an
/// array that host imports may push to).
fn run(source: &str, exports: &[&str], imports: &str, assertions: &str) {
    let target = Target::Wasm32UnknownUnknown;
    let text = preprocess(
        source,
        "runtime.c",
        &PreprocessOptions {
            target,
            ..Default::default()
        },
    )
    .unwrap();
    let module = compile(
        &text,
        "runtime.c",
        Options {
            target,
            debug_info: false,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("{e}\n{source}"));
    let bytes = keel_wasm::emit_wasm32_runtime_module(
        &module,
        &keel_wasm::Wasm32RuntimeOptions {
            memory: keel_wasm::Wasm32MemoryOptions {
                scalar: keel_wasm::Options {
                    exports: exports
                        .iter()
                        .map(|name| keel_wasm::Export {
                            name: (*name).into(),
                            function: (*name).into(),
                        })
                        .collect(),
                },
                pages: 1,
                export_name: "memory".into(),
            },
            data_floor: 1024,
            stack_bottom: 32768,
            stack_top: 65536,
        },
    )
    .unwrap_or_else(|e| panic!("{e}\n{module}"));
    let script = format!(
        r#"
const assert=require('assert/strict'), bytes=require('fs').readFileSync(0);
assert(WebAssembly.validate(bytes));
const log=[];
const e=new WebAssembly.Instance(new WebAssembly.Module(bytes),{{env:{imports}}}).exports;
const u8=new Uint8Array(e.memory.buffer), dv=new DataView(e.memory.buffer);
{assertions}
"#
    );
    let mut node = Command::new("node")
        .args(["-e", &script])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("existing Node");
    node.stdin.take().unwrap().write_all(&bytes).unwrap();
    let out = node.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn narrow_and_pointer_parameters_and_returns() {
    run(
        r#"
signed char sc(signed char x) { return x - 1; }
unsigned char uc(unsigned char x) { return x + 1; }
short sh(short x) { return x * 2; }
unsigned short ush(unsigned short x) { return x; }
_Bool truth(int x) { return x; }
static signed char inner(signed char a, unsigned char b) { return a + b; }
static unsigned char widen(void) { return 200; }
int call_narrow(int a, int b) { return inner(a, b) * 1000 + widen(); }
int sum(const int *p, int n) { int s = 0; for (int i = 0; i < n; i++) s += p[i]; return s; }
int *advance(int *p, int n) { return p + n; }
static char *find(char *s, char c) { while (*s && *s != c) s++; return s; }
long distance(char *s, char c) { return find(s, c) - s; }
"#,
        &[
            "sc",
            "uc",
            "sh",
            "ush",
            "truth",
            "call_narrow",
            "sum",
            "advance",
            "distance",
        ],
        "{}",
        r#"
assert.equal(e.sc(0),-1); assert.equal(e.sc(0x180),127); assert.equal(e.sc(-128),127);
assert.equal(e.uc(255),0); assert.equal(e.uc(-2),255);
assert.equal(e.sh(0x4000),-32768); assert.equal(e.ush(-1),65535);
assert.equal(e.truth(5),1); assert.equal(e.truth(0),0);
assert.equal(e.call_narrow(-1,255),-2000+200); assert.equal(e.call_narrow(0x17f,1),-128000+200);
for (let i=0;i<5;i++) dv.setInt32(8192+4*i,i*i-3,true);
assert.equal(e.sum(8192,5),15); assert.equal(e.sum(8192,0),0);
assert.equal(e.advance(8192,3),8204); assert.equal(e.advance(8192,-1),8188);
u8.set(Buffer.from('hello, world\0'),9000);
assert.equal(e.distance(9000,','.charCodeAt(0)),5); assert.equal(e.distance(9000,'z'.charCodeAt(0)),12);
"#,
    );
}
