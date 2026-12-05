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

#[test]
fn float_and_double_values() {
    run(
        r#"
#include <float.h>
double avg(const double *p, int n) {
    double s = 0;
    for (int i = 0; i < n; i++) s += p[i];
    return n ? s / n : 0;
}
float scale(float x, float k) { return x * k; }
double mix(float a, double b, int i, unsigned u, long long l, unsigned long long ul) {
    return a + b + i + u + l + ul;
}
int to_int(double x) { return (int)x; }
unsigned to_uint(float x) { return (unsigned)x; }
long long to_ll(double x) { return (long long)x; }
unsigned long long to_ull(double x) { return (unsigned long long)x; }
int compare(double a, double b) {
    return (a < b) | (a <= b) << 1 | (a > b) << 2 | (a >= b) << 3 | (a == b) << 4 | (a != b) << 5;
}
static const double table[3] = {1.5, -2.25, DBL_MAX};
static float ftable[2] = {0.5f, 3.0f};
double lookup(int i) { return table[i]; }
float bump(int i) { ftable[i] += 1.0f; return ftable[i]; }
double negate(double x) { return -x; }
float narrow_back(double x) { return (float)x; }
double from_narrow(signed char c, unsigned short s) { return c + (double)s; }
double magnitude(double x) { return x > 0 ? x : -x; }
int is_nan(double x) { return x != x; }
static double square(double x) { return x * x; }
double hypot2(double a, double b) { double t = square(a); t += square(b); return t; }
"#,
        &[
            "avg",
            "scale",
            "mix",
            "to_int",
            "to_uint",
            "to_ll",
            "to_ull",
            "compare",
            "lookup",
            "bump",
            "negate",
            "narrow_back",
            "from_narrow",
            "magnitude",
            "is_nan",
            "hypot2",
        ],
        "{}",
        r#"
[1,2,3,4].forEach((x,i)=>dv.setFloat64(8192+8*i,x,true));
assert.equal(e.avg(8192,4),2.5); assert.equal(e.avg(8192,0),0);
assert.equal(e.scale(1.5,2),3); assert.equal(e.scale(0.1,3),Math.fround(Math.fround(0.1)*Math.fround(3)));
assert.equal(e.mix(0.5,0.25,-1,-1,-(2n**40n),2n**63n),0.5+0.25+(-1)+4294967295+(-(2**40))+2**63);
assert.equal(e.to_int(-3.9),-3); assert.equal(e.to_uint(3.7),3); assert.equal(e.to_uint(4e9)>>>0,4000000000);
assert.equal(e.to_ll(-1e18),-1000000000000000000n);
assert.equal(BigInt.asUintN(64,e.to_ull(2**63)),2n**63n);
assert.equal(e.compare(1,2),35); assert.equal(e.compare(2,2),26); assert.equal(e.compare(NaN,1),32);
assert.equal(e.lookup(1),-2.25); assert.equal(e.lookup(2),Number.MAX_VALUE);
assert.equal(e.bump(0),1.5); assert.equal(e.bump(0),2.5); assert.equal(e.bump(1),4);
assert.ok(Object.is(e.negate(0),-0));
assert.equal(e.narrow_back(0.1),Math.fround(0.1));
assert.equal(e.from_narrow(-1,65535),65534); assert.equal(e.from_narrow(0x80,0),-128);
assert.equal(e.magnitude(-2),2); assert.equal(e.is_nan(NaN),1); assert.equal(e.is_nan(1),0);
assert.equal(e.hypot2(3,4),25);
"#,
    );
}

#[test]
fn function_pointers_and_indirect_calls() {
    run(
        r#"
typedef int (*binop)(int, int);
static int add(int a, int b) { return a + b; }
static int sub(int a, int b) { return a - b; }
static int mul(int a, int b) { return a * b; }
static const binop ops[] = { add, sub, mul };
int apply(int op, int a, int b) { return ops[op](a, b); }
static binop pick(int op) { return op ? sub : add; }
int dynamic(int op, int a, int b) { binop f = pick(op); return f(a, b); }
struct handler { const char *name; double (*fn)(double); };
static double twice(double x) { return 2 * x; }
static double half(double x) { return x / 2; }
static struct handler handlers[2] = {{0, twice}, {0, half}};
double run_handler(int i, double x) { return handlers[i].fn(x); }
void set_handler(int i, int which) { handlers[i].fn = which ? half : twice; }
int is_null(binop f) { return f == 0; }
int call_ptr(binop f, int a, int b) { return f(a, b); }
static signed char narrow_fn(signed char c) { return c; }
int narrow_through(int x) { signed char (*f)(signed char) = narrow_fn; return f(x); }
unsigned long address_of_add(void) { return (unsigned long)add; }
"#,
        &[
            "apply",
            "dynamic",
            "run_handler",
            "set_handler",
            "is_null",
            "call_ptr",
            "narrow_through",
            "address_of_add",
        ],
        "{}",
        r#"
assert.equal(e.apply(0,6,3),9); assert.equal(e.apply(1,6,3),3); assert.equal(e.apply(2,6,3),18);
assert.equal(e.dynamic(0,6,3),9); assert.equal(e.dynamic(1,6,3),3);
assert.equal(e.run_handler(0,3),6); assert.equal(e.run_handler(1,3),1.5);
e.set_handler(0,1); assert.equal(e.run_handler(0,3),1.5);
assert.equal(e.is_null(0),1); assert.equal(e.is_null(e.address_of_add()),0);
assert.equal(e.call_ptr(e.address_of_add(),2,3),5);
assert.throws(()=>e.call_ptr(0,2,3),WebAssembly.RuntimeError);
assert.equal(e.narrow_through(0x1ff),-1);
"#,
    );
}

#[test]
fn undefined_functions_are_env_imports() {
    run(
        r#"
int putchar(int c);
double host_scale(double x, int *out);
int never_called(int);
int print(const char *s) {
    int n = 0;
    while (*s) { putchar(*s++); n++; }
    return n;
}
double use_scale(double x) { int out = 0; double r = host_scale(x, &out); return r + out; }
int (*putchar_ptr(void))(int) { return putchar; }
int call_via(int (*f)(int), int c) { return f(c); }
static int (*const table[1])(int) = { putchar };
int via_table(int c) { return table[0](c); }
"#,
        &["print", "use_scale", "putchar_ptr", "call_via", "via_table"],
        "{ putchar(c){ log.push(c); return c; }, host_scale(x,p){ dv.setInt32(p,7,true); return x*2; } }",
        r#"
assert.deepEqual(WebAssembly.Module.imports(new WebAssembly.Module(bytes)).map(i=>i.module+'.'+i.name).sort(),
  ['env.host_scale','env.putchar']);
u8.set(Buffer.from('hi!\0'),9000);
assert.equal(e.print(9000),3); assert.deepEqual(log,[104,105,33]);
assert.equal(e.use_scale(1.5),10);
assert.equal(e.call_via(e.putchar_ptr(),65),65); assert.equal(e.via_table(66),66);
assert.deepEqual(log.slice(3),[65,66]);
"#,
    );
}

#[test]
fn large_initializers_record_copies_and_memory_builtins() {
    run(
        r#"
struct big { int v[40]; double d; };
static struct big global_big;
int big_local(int k) {
    int a[100] = {1, 2, 3};
    char s[100] = "hello";
    char t[8] = "test";
    a[99] = k;
    return a[0] + a[2] + a[50] + a[99] + s[4] + s[50] + t[3];
}
void copy_big(struct big *dst, const struct big *src) { *dst = *src; }
int store_global(int k) {
    struct big b = {{0}};
    b.v[39] = k;
    b.d = 1.5;
    global_big = b;
    struct big c = global_big;
    return c.v[39] + (int)c.d;
}
void *copy_bytes(void *d, const void *s, unsigned long n) { return __builtin_memcpy(d, s, n); }
void *fill_bytes(void *d, int c, unsigned long n) { return __builtin_memset(d, c, n); }
void *move_bytes(void *d, const void *s, unsigned long n) { return __builtin_memmove(d, s, n); }
"#,
        &[
            "big_local",
            "copy_big",
            "store_global",
            "copy_bytes",
            "fill_bytes",
            "move_bytes",
        ],
        "{}",
        r#"
assert.equal(e.big_local(1000),1+3+0+1000+111+0+116);
for (let i=0;i<168;i++) u8[8192+i]=i;
e.copy_big(12288,8192); assert.deepEqual(u8.slice(12288,12288+168),u8.slice(8192,8192+168));
assert.equal(e.store_global(41),42);
u8.fill(0,20000,20020);
assert.equal(e.fill_bytes(20001,0x1ff,3),20001); assert.deepEqual([...u8.slice(20000,20005)],[0,255,255,255,0]);
assert.equal(e.copy_bytes(20010,20001,4),20010); assert.deepEqual([...u8.slice(20010,20014)],[255,255,255,0]);
assert.equal(e.move_bytes(20002,20001,4),20002); assert.deepEqual([...u8.slice(20000,20007)],[0,255,255,255,255,0,0]);
assert.throws(()=>e.copy_bytes(65535,0,2),WebAssembly.RuntimeError);
"#,
    );
}
